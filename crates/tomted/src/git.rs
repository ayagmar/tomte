//! Git subprocesses against the managed repository.
//!
//! Every invocation runs with hooks disabled, system and global config
//! ignored, automatic GC off and `core.fsync=all` (ADR-0001 §3), and with the
//! caller's `GIT_DIR`-style variables removed, so the repository is exactly
//! the one given.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use tomte_core::ids::{Oid, RefName, RefValue};

use crate::error::{Error, Result};

/// Variables that would redirect Git away from the given repository.
const REDIRECTING_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// The author and committer of every task operation commit.
const IDENTITY: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "tomte"),
    ("GIT_AUTHOR_EMAIL", "tomte@localhost"),
    ("GIT_COMMITTER_NAME", "tomte"),
    ("GIT_COMMITTER_EMAIL", "tomte@localhost"),
];

/// The managed repository.
#[derive(Debug, Clone)]
pub struct Git {
    repo: PathBuf,
}

impl Git {
    /// Opens `repo`, refusing a path that is not a Git repository.
    pub fn open(repo: &Path) -> Result<Self> {
        let git = Self {
            repo: repo.to_path_buf(),
        };
        match git.run(["rev-parse", "--absolute-git-dir"], None) {
            Ok(_) => Ok(git),
            Err(Error::Git { .. }) => Err(Error::NotARepo(repo.to_path_buf())),
            Err(other) => Err(other),
        }
    }

    /// The absolute common Git directory, shared by every linked worktree,
    /// which identifies the repository and its ref namespace.
    pub fn common_dir(&self) -> Result<PathBuf> {
        let out = self.run(
            ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            None,
        )?;
        Ok(PathBuf::from(text(&out).trim()))
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.repo);
        cmd.args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsync=all",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ]);
        for var in REDIRECTING_ENV {
            cmd.env_remove(var);
        }
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0");
        cmd
    }

    fn run<I, S>(&self, args: I, stdin: Option<&[u8]>) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.run_strict(args, stdin, false)
    }

    /// Runs Git; with `quiet_required`, any stderr output (such as
    /// `for-each-ref` skipping a broken ref) is a failure too.
    fn run_strict<I, S>(
        &self,
        args: I,
        stdin: Option<&[u8]>,
        quiet_required: bool,
    ) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<_> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        let shown = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let fail = |detail: String| Error::Git {
            args: shown.clone(),
            detail,
        };
        let mut cmd = self.command();
        cmd.args(&args).envs(IDENTITY.iter().copied());
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| fail(e.to_string()))?;
        if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(input).map_err(|e| fail(e.to_string()))?;
        }
        let out = child.wait_with_output().map_err(|e| fail(e.to_string()))?;
        if out.status.success() && !(quiet_required && !out.stderr.is_empty()) {
            Ok(out.stdout)
        } else {
            Err(fail(format!(
                "{}: {}",
                out.status,
                text(&out.stderr).trim()
            )))
        }
    }

    /// Inspect the checkout before any agent receives it. Tree paths are NUL delimited.
    pub(crate) fn admission_base(
        &self,
    ) -> Result<(
        Oid,
        std::collections::BTreeSet<tomte_core::write_paths::RepoPath>,
    )> {
        let head = self.run(["rev-parse", "--verify", "HEAD^{commit}"], None)?;
        let oid = Oid::parse(text(&head).trim())
            .map_err(|_| Error::Invalid("invalid checkout HEAD".into()))?;
        let tree = self.run(["ls-tree", "-rz", oid.as_str()], None)?;
        let mut links = std::collections::BTreeSet::new();
        for entry in tree
            .split(|b| *b == 0)
            .filter(|e| e.starts_with(b"120000 "))
        {
            let path = entry
                .splitn(2, |b| *b == b'\t')
                .nth(1)
                .and_then(|p| std::str::from_utf8(p).ok())
                .ok_or_else(|| Error::Invalid("unrepresentable symlink path".into()))?;
            links.insert(
                path.to_owned()
                    .try_into()
                    .map_err(|e: &str| Error::Invalid(e.into()))?,
            );
        }
        Ok((oid, links))
    }

    pub(crate) fn ancestors(&self, head: &Oid) -> Result<std::collections::BTreeSet<Oid>> {
        let out = self.run(["--no-replace-objects", "rev-list", head.as_str()], None)?;
        text(&out)
            .lines()
            .map(|line| {
                Oid::parse(line).map_err(|_| Error::Invalid("invalid ancestry record".into()))
            })
            .collect()
    }

    /// Reads `name` exactly: absent, or the object it points at. A symbolic
    /// ref or a broken ref is an error, never absence.
    pub fn read_ref(&self, name: &RefName) -> Result<RefValue> {
        Ok(self
            .query_refs(name.as_str())?
            .into_iter()
            .find(|(refname, _)| refname == name)
            .map_or(RefValue::Absent, |(_, oid)| RefValue::At(oid)))
    }

    /// Lists the refs under `prefix` (such as `refs/tomte/tasks/`), sorted.
    /// Fails closed on symbolic or broken refs, so a damaged ref is never
    /// silently left out.
    pub fn list_refs(&self, prefix: &str) -> Result<Vec<(RefName, Oid)>> {
        let mut refs = self.query_refs(prefix)?;
        refs.sort();
        Ok(refs)
    }

    fn query_refs(&self, pattern: &str) -> Result<Vec<(RefName, Oid)>> {
        let out = self.run_strict(
            [
                "for-each-ref",
                "--format=%(objectname)%00%(symref)%00%(refname)",
                pattern,
            ],
            None,
            true,
        )?;
        let mut refs = Vec::new();
        for line in text(&out).lines() {
            let fail = |detail: String| Error::Git {
                args: format!("for-each-ref {pattern}"),
                detail,
            };
            let mut fields = line.split('\0');
            let (Some(oid), Some(symref), Some(refname), None) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(fail(format!("unexpected line {line:?}")));
            };
            if !symref.is_empty() {
                return Err(fail(format!(
                    "{refname} is a symbolic ref to {symref}; Tomte refs must be direct"
                )));
            }
            refs.push((RefName::new(refname)?, parse_oid(oid)?));
        }
        Ok(refs)
    }

    /// Writes `content` as a blob.
    pub fn write_blob(&self, content: &[u8]) -> Result<Oid> {
        let out = self.run(["hash-object", "-w", "--stdin"], Some(content))?;
        parse_oid(text(&out).trim())
    }

    /// Writes a tree holding one file `name` -> `blob`.
    pub fn write_single_file_tree(&self, name: &str, blob: &Oid) -> Result<Oid> {
        let entry = format!("100644 blob {blob}\t{name}\n");
        let out = self.run(["mktree"], Some(entry.as_bytes()))?;
        parse_oid(text(&out).trim())
    }

    /// Writes a commit of `tree` with at most one parent.
    pub fn write_commit(&self, tree: &Oid, parent: Option<&Oid>, message: &str) -> Result<Oid> {
        let mut args = vec!["commit-tree".to_owned(), tree.to_string()];
        if let Some(parent) = parent {
            args.push("-p".into());
            args.push(parent.to_string());
        }
        args.push("-m".into());
        args.push(message.into());
        let out = self.run(args, None)?;
        parse_oid(text(&out).trim())
    }

    /// The commits from the root to `tip`, each with its parents, oldest first.
    pub fn first_parent_chain(&self, tip: &Oid) -> Result<Vec<(Oid, Vec<Oid>)>> {
        let out = self.run(["rev-list", "--reverse", "--parents", tip.as_str()], None)?;
        let mut chain = Vec::new();
        for line in text(&out).lines() {
            let mut oids = line.split(' ').map(parse_oid);
            let commit = oids.next().ok_or_else(|| Error::Git {
                args: "rev-list".into(),
                detail: "empty line".into(),
            })??;
            let parents = oids.collect::<Result<Vec<_>>>()?;
            chain.push((commit, parents));
        }
        Ok(chain)
    }

    /// The content of `path` in `commit`'s tree.
    pub fn read_file(&self, commit: &Oid, path: &str) -> Result<Vec<u8>> {
        self.run(["cat-file", "blob", &format!("{commit}:{path}")], None)
    }

    /// Lists the paths in `commit`'s root tree.
    pub fn tree_paths(&self, commit: &Oid) -> Result<Vec<String>> {
        let out = self.run(["ls-tree", "--name-only", commit.as_str()], None)?;
        Ok(text(&out).lines().map(str::to_owned).collect())
    }

    /// Starts the ref CAS `git update-ref <ref> <new> <old>` as a child that
    /// inherits `quiescence_lock` as its stdin, so the lock is held for as
    /// long as the child lives, even after this process dies.
    pub fn spawn_cas(
        &self,
        name: &RefName,
        expected_old: &RefValue,
        new: &Oid,
        message: &str,
        quiescence_lock: File,
    ) -> std::io::Result<Child> {
        let mut cmd = self.command();
        cmd.args([
            "update-ref",
            "--no-deref",
            "-m",
            message,
            name.as_str(),
            new.as_str(),
        ])
        .arg(old_arg(expected_old, new))
        .stdin(Stdio::from(quiescence_lock))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        cmd.spawn()
    }

    /// Creates `name` at `new`, refusing if it exists. For retention refs
    /// only; task refs change through journaled intents.
    pub fn create_ref(&self, name: &RefName, new: &Oid, message: &str) -> Result<()> {
        let zero = zero_oid(new);
        self.run(
            [
                "update-ref",
                "--no-deref",
                "-m",
                message,
                name.as_str(),
                new.as_str(),
                zero.as_str(),
            ],
            None,
        )
        .map(drop)
    }

    /// Deletes the retention ref `name` if it still points at `expected`.
    /// Never used on task refs, which are only tombstoned (ADR-0001 §2).
    pub fn delete_retention_ref(&self, name: &RefName, expected: &Oid) -> Result<()> {
        if !name.as_str().starts_with(crate::engine::STAGING_PREFIX) {
            return Err(Error::Invalid(format!(
                "refusing to delete non-retention ref {name}"
            )));
        }
        self.run(
            [
                "update-ref",
                "--no-deref",
                "-d",
                name.as_str(),
                expected.as_str(),
            ],
            None,
        )
        .map(drop)
    }

    /// Writes a bundle of `refs` (and every object they reach) to `path`.
    pub fn bundle_create(&self, path: &Path, refs: &[RefName]) -> Result<()> {
        let mut args: Vec<OsString> = vec!["bundle".into(), "create".into(), "--quiet".into()];
        args.push(path.into());
        args.extend(refs.iter().map(|r| OsString::from(r.as_str())));
        self.run(args, None).map(drop)
    }

    /// Verifies a bundle and lists the refs it carries, sorted.
    pub fn bundle_heads(&self, path: &Path) -> Result<Vec<(RefName, Oid)>> {
        let verify: [&OsStr; 4] = [
            "bundle".as_ref(),
            "verify".as_ref(),
            "--quiet".as_ref(),
            path.as_os_str(),
        ];
        self.run(verify, None)?;
        let list: [&OsStr; 3] = ["bundle".as_ref(), "list-heads".as_ref(), path.as_os_str()];
        let out = self.run(list, None)?;
        let mut heads = Vec::new();
        for line in text(&out).lines() {
            let (oid, name) = line.split_once(' ').ok_or_else(|| Error::Git {
                args: "bundle list-heads".into(),
                detail: format!("unexpected line {line:?}"),
            })?;
            heads.push((RefName::new(name)?, parse_oid(oid)?));
        }
        heads.sort();
        Ok(heads)
    }

    /// Fetches a bundle's `refs/tomte/*` refs as they are, all or none.
    /// The fetch child inherits `quiescence_lock` as its stdin, like the
    /// task CAS, so a restore resumed after a crash can tell whether it is
    /// still running.
    pub fn bundle_fetch(&self, path: &Path, quiescence_lock: File) -> Result<()> {
        let args: [&OsStr; 7] = [
            "fetch".as_ref(),
            "--quiet".as_ref(),
            "--atomic".as_ref(),
            "--no-tags".as_ref(),
            "--no-write-fetch-head".as_ref(),
            path.as_os_str(),
            "refs/tomte/*:refs/tomte/*".as_ref(),
        ];
        let fail = |detail: String| Error::Git {
            args: "fetch <bundle> refs/tomte/*:refs/tomte/*".into(),
            detail,
        };
        let out = self
            .command()
            .args(args)
            .stdin(Stdio::from(quiescence_lock))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .and_then(Child::wait_with_output)
            .map_err(|e| fail(e.to_string()))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(fail(format!(
                "{}: {}",
                out.status,
                text(&out.stderr).trim()
            )))
        }
    }

    /// The object id `path`'s content would have as a blob (nothing is
    /// written), used as a content digest.
    pub fn hash_file(&self, path: &Path) -> Result<Oid> {
        let args: [&OsStr; 3] = ["hash-object".as_ref(), "--".as_ref(), path.as_os_str()];
        let out = self.run(args, None)?;
        parse_oid(text(&out).trim())
    }
}

/// The `<old>` argument of `update-ref`: the zero id of `new`'s hash length
/// requires the ref to be absent.
fn old_arg(expected_old: &RefValue, new: &Oid) -> String {
    match expected_old {
        RefValue::Absent => zero_oid(new),
        RefValue::At(oid) => oid.to_string(),
    }
}

fn zero_oid(like: &Oid) -> String {
    "0".repeat(like.as_str().len())
}

fn parse_oid(hex: &str) -> Result<Oid> {
    Oid::parse(hex).map_err(|e| Error::Git {
        args: "parse".into(),
        detail: format!("invalid object id {hex:?}: {e:?}"),
    })
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
