//! Git subprocesses against the managed repository.
//!
//! Every invocation runs with hooks disabled, system and global config
//! ignored, automatic GC off and `core.fsync=all` (ADR-0001 §3), and with the
//! caller's `GIT_DIR`-style variables removed, so the repository is exactly
//! the one given.

use std::ffi::OsStr;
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

    /// The absolute Git directory, which identifies the repository.
    pub fn git_dir(&self) -> Result<String> {
        let out = self.run(["rev-parse", "--absolute-git-dir"], None)?;
        Ok(text(&out).trim().to_owned())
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
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(fail(format!(
                "{}: {}",
                out.status,
                text(&out.stderr).trim()
            )))
        }
    }

    /// Reads `name` exactly: absent, or the object it points at.
    pub fn read_ref(&self, name: &RefName) -> Result<RefValue> {
        let out = self.run(
            [
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                name.as_str(),
            ],
            None,
        )?;
        for line in text(&out).lines() {
            if let Some((oid, refname)) = line.split_once(' ')
                && refname == name.as_str()
            {
                return parse_oid(oid).map(RefValue::At);
            }
        }
        Ok(RefValue::Absent)
    }

    /// Lists the refs under `prefix` (such as `refs/tomte/tasks/`), sorted.
    pub fn list_refs(&self, prefix: &str) -> Result<Vec<(RefName, Oid)>> {
        let out = self.run(
            ["for-each-ref", "--format=%(objectname) %(refname)", prefix],
            None,
        )?;
        let mut refs = Vec::new();
        for line in text(&out).lines() {
            let (oid, refname) = line.split_once(' ').ok_or_else(|| Error::Git {
                args: "for-each-ref".into(),
                detail: format!("unexpected line {line:?}"),
            })?;
            refs.push((RefName::new(refname), parse_oid(oid)?));
        }
        refs.sort();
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
        cmd.args(["update-ref", "-m", message, name.as_str(), new.as_str()])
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
        self.run(["update-ref", "-d", name.as_str(), expected.as_str()], None)
            .map(drop)
    }

    /// Writes a bundle of `refs` (and every object they reach) to `path`.
    pub fn bundle_create(&self, path: &Path, refs: &[RefName]) -> Result<()> {
        let mut args = vec![
            "bundle".to_owned(),
            "create".into(),
            "--quiet".into(),
            path.to_string_lossy().into_owned(),
        ];
        args.extend(refs.iter().map(|r| r.as_str().to_owned()));
        self.run(args, None).map(drop)
    }

    /// Checks a bundle and fetches its `refs/tomte/*` refs as they are.
    pub fn bundle_fetch(&self, path: &Path) -> Result<()> {
        let path = path.to_string_lossy().into_owned();
        self.run(["bundle", "verify", "--quiet", &path], None)?;
        self.run(
            [
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                &path,
                "refs/tomte/*:refs/tomte/*",
            ],
            None,
        )
        .map(drop)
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
