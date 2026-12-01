//! The broker's daemon-owned trusted bare repository (ADR-0002 §3).
//!
//! Git never runs with its working directory or `GIT_DIR` inside a Launch's
//! workspace, and never reads the Launch's config, hooks, attributes or refs.
//! A candidate enters in two steps:
//!
//! 1. [`TrustedRepo::import`] copies the object files of the Launch's private
//!    clone (loose objects, and `.pack`/`.idx` files) into a fresh staging
//!    repository the daemon creates. Every directory and file is opened with
//!    `O_NOFOLLOW` relative to its parent, so a symlink anywhere is refused,
//!    and only regular files are read (`O_NONBLOCK`, so a FIFO cannot stall
//!    the daemon). `info/alternates`, commit graphs, bitmaps, multi-pack
//!    indexes, grafts and shallow files are never copied.
//! 2. The trusted repository fetches **the exact requested object id** from
//!    the staging repository with `transfer.fsckObjects`, which recomputes
//!    every object id and checks connectivity, and pins it under
//!    `refs/tomte/candidates/<op>/head`. No ref of the Launch is ever read,
//!    so moving a branch after (or before) the request changes nothing.
//!
//! Every command runs with a cleared environment, `GIT_CONFIG_NOSYSTEM`,
//! `GIT_CONFIG_GLOBAL=/dev/null`, hooks pointed at `/dev/null`, fsmonitor
//! off, replace refs ignored, and only the `file` and `https` transports.

use std::ffi::{CStr, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use rustix::fs::{CWD, Dir, FileType, Mode, OFlags, fstat, openat};
use tomte_core::ids::{BranchName, Oid, RefName, RefValue, Remote};

use tomte_core::write_paths::{RepoPath, TreeEdit, WritePathSet};

use crate::cmd;
use crate::error::{Error, Result, io_at};
use crate::forge::ForgeToken;

/// Most bytes of object files one import copies.
pub const MAX_IMPORT_BYTES: u64 = 512 << 20;
/// Most object files one import copies.
pub const MAX_IMPORT_FILES: u64 = 100_000;
/// Budget for a fetch, ls-remote or validation command.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Options every trusted Git command runs with.
const TRUSTED_CONFIG: &[&str] = &[
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.fsync=all",
    "transfer.fsckObjects=true",
    "protocol.allow=never",
    "protocol.file.allow=always",
    "protocol.https.allow=always",
    "credential.helper=",
    "gc.auto=0",
    "maintenance.auto=false",
    "submodule.recurse=false",
];

/// The change rules a candidate must meet against its target base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidatePolicy {
    /// Paths the candidate may not add, change or delete. An entry ending in
    /// `/` is a directory prefix; any other entry is a file or a directory.
    pub forbidden_paths: Vec<String>,
    /// Most files the change may touch.
    pub max_changed_files: u64,
    /// Most bytes of new file content the change may carry.
    pub max_diff_bytes: u64,
}

impl Default for CandidatePolicy {
    /// CI workflows and repository settings (`.github/`) and submodule
    /// configuration (`.gitmodules`) are protected; at most 1000 files and
    /// 8 MiB of new content.
    fn default() -> Self {
        Self {
            forbidden_paths: vec![".github/".into(), ".gitmodules".into()],
            max_changed_files: 1000,
            max_diff_bytes: 8 << 20,
        }
    }
}

impl CandidatePolicy {
    fn forbids(&self, path: &str) -> bool {
        self.forbidden_paths.iter().any(|rule| {
            if rule.ends_with('/') {
                path.starts_with(rule.as_str())
            } else {
                path == rule
                    || path
                        .strip_prefix(rule.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        })
    }
}

/// Why a candidate was refused before anything was journaled or pushed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// The object is not a commit.
    NotACommit,
    /// The candidate is the target base itself: nothing to land.
    IsBase,
    /// The candidate does not descend from the target base.
    NotDescendant,
    /// The change touches a forbidden path.
    ForbiddenPath,
    /// A changed entry is not within the builder's pinned write set.
    OutsideGrant,
    /// The change adds, changes or removes a submodule.
    Submodule,
    /// The change touches more files than allowed.
    TooManyFiles,
    /// The change carries more new content than allowed.
    DiffTooLarge,
}

impl Rejection {
    /// The code the broker answers with.
    pub fn code(self) -> &'static str {
        match self {
            Self::NotACommit => "not-a-commit",
            Self::IsBase => "no-change",
            Self::NotDescendant => "not-based-on-target",
            Self::ForbiddenPath => "forbidden-path",
            Self::OutsideGrant => "outside-admitted-write-paths",
            Self::Submodule => "submodule-change",
            Self::TooManyFiles => "too-many-files",
            Self::DiffTooLarge => "diff-too-large",
        }
    }
}

/// What the pushed candidate was checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidCandidate {
    /// The exact commit.
    pub commit: Oid,
    /// Its tree.
    pub tree: Oid,
    /// The target base it descends from.
    pub base: Oid,
}

/// How a push ended.
#[derive(Debug)]
pub enum PushExit {
    /// Exited 0: the remote reported the branch updated.
    Applied,
    /// The remote explicitly rejected the update (stale lease, declined).
    Rejected(String),
    /// Exited non-zero without an explicit rejection.
    Ambiguous(String),
    /// Ran past its budget; its process group was killed.
    TimedOut,
}

/// The daemon-owned bare repository.
#[derive(Debug, Clone)]
pub struct TrustedRepo {
    dir: PathBuf,
    git: PathBuf,
    /// The token and the HTTPS remote it authenticates to.
    auth: Option<(String, ForgeToken)>,
}

impl TrustedRepo {
    /// Opens the bare repository at `dir`, creating it (mode `0700`) with no
    /// template if it does not exist. `token`, if any, authenticates to
    /// `remote` only, which must then be an `https://` URL; it is passed to
    /// Git through its environment, scoped to that URL.
    pub fn open(
        git: &Path,
        dir: &Path,
        remote: &Remote,
        token: Option<ForgeToken>,
    ) -> Result<Self> {
        let auth = match token {
            Some(token) if remote.as_str().starts_with("https://") => {
                Some((remote.as_str().to_owned(), token))
            }
            Some(_) => {
                return Err(Error::Invalid(format!(
                    "a forge token is only sent over HTTPS; {remote} is not an https:// URL"
                )));
            }
            None => None,
        };
        let repo = Self {
            dir: dir.to_path_buf(),
            git: git.to_path_buf(),
            auth,
        };
        if !dir.join("HEAD").exists() {
            crate::workspace::private_dir(dir).map_err(io_at(dir))?;
            repo.init_bare(dir)?;
        }
        Ok(repo)
    }

    /// The repository directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn base_command(&self) -> Command {
        let mut cmd = Command::new(&self.git);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/nonexistent")
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .stdin(Stdio::null());
        for option in TRUSTED_CONFIG {
            cmd.args(["-c", option]);
        }
        cmd
    }

    /// A command against `git_dir`, run from inside it.
    fn command_in(&self, git_dir: &Path) -> Command {
        let mut cmd = self.base_command();
        cmd.current_dir(git_dir).env("GIT_DIR", git_dir);
        if let Some((url, token)) = &self.auth {
            // Header auth for the configured remote only (Git's per-URL
            // `http.<url>.*`), through the environment so the token never
            // appears in an argument list.
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", format!("http.{url}.extraHeader"))
                .env(
                    "GIT_CONFIG_VALUE_0",
                    format!(
                        "Authorization: Basic {}",
                        base64(format!("x-access-token:{}", token.secret()).as_bytes())
                    ),
                );
        }
        cmd
    }

    fn run_in<I, S>(&self, git_dir: &Path, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = self.command_in(git_dir);
        command.args(args);
        run(&mut command)
    }

    fn run<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.run_in(&self.dir, args)
    }

    fn init_bare(&self, dir: &Path) -> Result<()> {
        let mut command = self.base_command();
        command
            .args(["init", "--quiet", "--bare", "--template="])
            .arg(dir);
        run(&mut command).map(drop)
    }

    /// Copies the object files of the Launch clone at `work` into a fresh
    /// staging repository, fetches exactly `candidate` from it and pins it at
    /// `pin` (module docs). The staging repository is removed afterwards.
    pub fn import(
        &self,
        work: &Path,
        staging: &Path,
        candidate: &Oid,
        pin: &RefName,
    ) -> Result<()> {
        if staging.exists() {
            fs::remove_dir_all(staging).map_err(io_at(staging))?;
        }
        let imported = self.import_via(work, staging, candidate, pin);
        let removed = fs::remove_dir_all(staging).map_err(io_at(staging));
        imported.and(removed)
    }

    fn import_via(
        &self,
        work: &Path,
        staging: &Path,
        candidate: &Oid,
        pin: &RefName,
    ) -> Result<()> {
        if let Some(parent) = staging.parent() {
            crate::workspace::private_dir(parent).map_err(io_at(parent))?;
        }
        self.init_bare(staging)?;
        // Only this daemon-written repository serves the fetch: let it serve
        // an object no ref names.
        self.run_in(staging, ["config", "uploadpack.allowAnySHA1InWant", "true"])?;
        let mut budget = Budget {
            bytes: MAX_IMPORT_BYTES,
            files: MAX_IMPORT_FILES,
        };
        copy_objects(work, &staging.join("objects"), &mut budget)
            .map_err(|e| Error::Invalid(format!("candidate objects of {}: {e}", work.display())))?;
        let mut url = std::ffi::OsString::from("file://");
        url.push(staging);
        self.run([
            OsStr::new("fetch"),
            OsStr::new("--quiet"),
            OsStr::new("--no-tags"),
            OsStr::new("--no-write-fetch-head"),
            OsStr::new("--no-recurse-submodules"),
            OsStr::new("--no-auto-gc"),
            &url,
            OsStr::new(&format!("+{candidate}:{pin}")),
        ])
        .map(drop)
    }

    /// Fetches `branch` of `remote` and pins it at `pin`, returning its
    /// object: the trusted target base.
    pub fn fetch_base(&self, remote: &Remote, branch: &BranchName, pin: &RefName) -> Result<Oid> {
        self.run([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--no-auto-gc",
            remote.as_str(),
            &format!("+refs/heads/{branch}:{pin}"),
        ])?;
        self.resolve(pin.as_str())
    }

    /// Validates the pinned candidate against the trusted base and
    /// `policy`: a commit, not the base itself, descending from it, whose
    /// change from the base touches no forbidden path or submodule and stays
    /// within the file and byte caps. The outer error is a Git failure; the
    /// inner one the candidate's rejection.
    pub fn validate(
        &self,
        candidate: &Oid,
        base: &Oid,
        policy: &CandidatePolicy,
    ) -> Result<Result<ValidCandidate, Rejection>> {
        self.validate_paths(candidate, base, policy, &WritePathSet::default())
    }

    pub fn validate_paths(
        &self,
        candidate: &Oid,
        base: &Oid,
        policy: &CandidatePolicy,
        paths: &WritePathSet,
    ) -> Result<Result<ValidCandidate, Rejection>> {
        let kind = self.run(["cat-file", "-t", candidate.as_str()])?;
        if kind.trim() != "commit" {
            return Ok(Err(Rejection::NotACommit));
        }
        if candidate == base {
            return Ok(Err(Rejection::IsBase));
        }
        let mut ancestor = self.command_in(&self.dir);
        ancestor.args([
            "merge-base",
            "--is-ancestor",
            base.as_str(),
            candidate.as_str(),
        ]);
        let ran = cmd::run(&mut ancestor, COMMAND_TIMEOUT).map_err(io_at(&self.dir))?;
        match ran.status.code() {
            Some(0) => {}
            Some(1) => return Ok(Err(Rejection::NotDescendant)),
            _ => return Err(git_error("merge-base --is-ancestor", &ran.describe())),
        }
        if let Err(rejection) = self.check_diff(base, candidate, policy, paths)? {
            return Ok(Err(rejection));
        }
        Ok(Ok(ValidCandidate {
            commit: candidate.clone(),
            tree: self.resolve(&format!("{candidate}^{{tree}}"))?,
            base: base.clone(),
        }))
    }

    /// The path and size rules on `base..candidate`.
    fn check_diff(
        &self,
        base: &Oid,
        candidate: &Oid,
        policy: &CandidatePolicy,
        paths: &WritePathSet,
    ) -> Result<Result<(), Rejection>> {
        let raw = self.run([
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            base.as_str(),
            candidate.as_str(),
        ])?;
        let mut fields = raw.split('\0');
        let mut files = 0u64;
        let mut new_blobs = String::new();
        while let Some(meta) = fields.next() {
            if meta.is_empty() {
                continue;
            }
            let path = fields
                .next()
                .ok_or_else(|| git_error("diff-tree", "entry without a path"))?;
            // `:<old mode> <new mode> <old oid> <new oid> <status>`
            let mut meta = meta.trim_start_matches(':').split(' ');
            let (Some(old_mode), Some(new_mode), Some(_), Some(new_oid)) =
                (meta.next(), meta.next(), meta.next(), meta.next())
            else {
                return Err(git_error("diff-tree", "unexpected entry"));
            };
            if old_mode == "160000" || new_mode == "160000" {
                return Ok(Err(Rejection::Submodule));
            }
            // --no-renames represents a move as deletion plus addition, so neither
            // endpoint can escape this check. Never authorize a lossy path spelling.
            let Ok(entry) = RepoPath::try_from(path.to_owned()) else {
                return Ok(Err(Rejection::OutsideGrant));
            };
            if paths.check_diff(&[TreeEdit::Changed(entry)]).is_err() {
                return Ok(Err(Rejection::OutsideGrant));
            }
            if policy.forbids(path) {
                return Ok(Err(Rejection::ForbiddenPath));
            }
            files = files.saturating_add(1);
            if files > policy.max_changed_files {
                return Ok(Err(Rejection::TooManyFiles));
            }
            if new_oid.bytes().any(|b| b != b'0') {
                new_blobs.push_str(new_oid);
                new_blobs.push('\n');
            }
        }
        let sizes = self.run_stdin(
            &["cat-file", "--batch-check=%(objectsize)"],
            new_blobs.into_bytes(),
        )?;
        let mut bytes = 0u64;
        for line in sizes.lines() {
            let size: u64 = line
                .trim()
                .parse()
                .map_err(|_| git_error("cat-file --batch-check", line))?;
            bytes = bytes.saturating_add(size);
        }
        Ok(if bytes > policy.max_diff_bytes {
            Err(Rejection::DiffTooLarge)
        } else {
            Ok(())
        })
    }

    pub(crate) fn checkout_pair(
        &self,
        work: &Path,
        binding: &tomte_core::evidence::EvidenceBinding,
    ) -> Result<()> {
        crate::workspace::checkout_pair(&self.git, &self.dir, work, binding).map_err(io_at(work))
    }

    pub(crate) fn low_risk(
        &self,
        binding: &tomte_core::evidence::EvidenceBinding,
        paths: &[String],
        policy: &CandidatePolicy,
    ) -> Result<bool> {
        if paths.is_empty() {
            return Ok(false);
        }
        let changed = self.changed_paths(&binding.base_oid, &binding.head_oid)?;
        Ok(!changed.is_empty()
            && changed
                .iter()
                .all(|p| !policy.forbids(p) && paths.contains(p)))
    }

    /// A scoped recheck cannot cover paths outside the original candidate diff.
    pub(crate) fn recheck_scope(
        &self,
        base: &Oid,
        old: &Oid,
        new: &Oid,
    ) -> Result<tomte_core::review::ScopeAssessment> {
        let within = self.changed_paths(base, old)?;
        Ok(if self.changed_paths(old, new)?.is_subset(&within) {
            tomte_core::review::ScopeAssessment::WithinScope
        } else {
            tomte_core::review::ScopeAssessment::ScopeExpanded
        })
    }

    fn changed_paths(&self, from: &Oid, to: &Oid) -> Result<std::collections::BTreeSet<String>> {
        let raw = self.run([
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            from.as_str(),
            to.as_str(),
        ])?;
        if raw.contains(char::REPLACEMENT_CHARACTER) || (!raw.is_empty() && !raw.ends_with('\0')) {
            return Err(Error::Admission(
                "cannot classify non-UTF-8 or incomplete paths".into(),
            ));
        }
        Ok(raw.split_terminator('\0').map(str::to_owned).collect())
    }

    /// The object `rev` names in the trusted repository.
    pub fn resolve(&self, rev: &str) -> Result<Oid> {
        let out = self.run(["rev-parse", "--verify", "--end-of-options", rev])?;
        parse_oid(out.trim())
    }

    /// Every ref under `prefix` (which ends in `/`).
    pub fn refs(&self, prefix: &str) -> Result<Vec<RefName>> {
        self.run(["for-each-ref", "--format=%(refname)", prefix])?
            .lines()
            .map(|line| Ok(RefName::new(line)?))
            .collect()
    }

    /// Deletes a pin, if present.
    pub fn unpin(&self, pin: &RefName) -> Result<()> {
        self.run(["update-ref", "--no-deref", "-d", pin.as_str()])
            .map(drop)
    }

    /// The content digest Git would give `bytes` as a blob (nothing written).
    pub fn digest(&self, bytes: &[u8]) -> Result<Oid> {
        let out = self.run_stdin(&["hash-object", "--stdin"], bytes.to_vec())?;
        parse_oid(out.trim())
    }

    /// Runs Git in the trusted repository with `input` on its stdin, written
    /// from another thread so a large input cannot deadlock on the output.
    fn run_stdin(&self, args: &[&str], input: Vec<u8>) -> Result<String> {
        let mut command = self.command_in(&self.dir);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd::spawn(&mut command).map_err(io_at(&self.dir))?;
        let writer = child.stdin.take().map(|mut stdin| {
            std::thread::spawn(move || {
                let _ = stdin.write_all(&input);
            })
        });
        let out = child.wait_with_output().map_err(io_at(&self.dir))?;
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        if !out.status.success() {
            return Err(git_error(
                &args.join(" "),
                &String::from_utf8_lossy(&out.stderr),
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Reads `branch` on `remote` with `git ls-remote`: the authoritative
    /// remote observation.
    pub fn ls_remote(&self, remote: &Remote, branch: &BranchName) -> Result<RefValue> {
        let name = format!("refs/heads/{branch}");
        let out = self.run(["ls-remote", "--refs", remote.as_str(), &name])?;
        for line in out.lines() {
            if let Some((oid, refname)) = line.split_once('\t')
                && refname == name
            {
                return Ok(RefValue::At(parse_oid(oid)?));
            }
        }
        Ok(RefValue::Absent)
    }

    /// Starts `git push` of exactly `candidate` to `branch` on `remote`, with
    /// a lease requiring the remote branch to be `expected_old`. The child
    /// leads its own process group (so a timeout kills every descendant) and
    /// inherits `quiescence_lock` as its stdin, so the lock is held while it
    /// lives, even after this process dies.
    pub fn spawn_push(
        &self,
        remote: &Remote,
        branch: &BranchName,
        candidate: &Oid,
        expected_old: &RefValue,
        quiescence_lock: File,
    ) -> io::Result<Child> {
        let lease = match expected_old {
            RefValue::Absent => format!("--force-with-lease=refs/heads/{branch}:"),
            RefValue::At(old) => format!("--force-with-lease=refs/heads/{branch}:{old}"),
        };
        let mut command = self.command_in(&self.dir);
        command
            .args([
                "push",
                "--porcelain",
                "--no-verify",
                &lease,
                remote.as_str(),
            ])
            .arg(format!("{candidate}:refs/heads/{branch}"))
            .stdin(Stdio::from(quiescence_lock))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        cmd::spawn(&mut command)
    }
}

/// Waits for a push child for up to `timeout`, killing its whole process
/// group on timeout, and classifies how it ended.
pub fn wait_push(mut child: Child, branch: &BranchName, timeout: Duration) -> PushExit {
    let group = rustix::process::Pid::from_child(&child);
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out = std::thread::spawn(move || read_all(stdout.as_mut()));
    let err = std::thread::spawn(move || read_all(stderr.as_mut()));
    let deadline = std::time::Instant::now().checked_add(timeout);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if deadline.is_some_and(|d| std::time::Instant::now() < d) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
                let _ = child.wait();
                return PushExit::TimedOut;
            }
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    if status.success() {
        return PushExit::Applied;
    }
    // Porcelain: `!\t<src>:<dst>\t[rejected] (stale info)` or
    // `[remote rejected] (<reason>)` is the remote's explicit refusal.
    let dst = format!(":refs/heads/{branch}\t");
    let rejected = stdout.lines().find(|line| {
        line.starts_with('!')
            && line.contains(&dst)
            && (line.contains("\t[rejected]") || line.contains("\t[remote rejected]"))
    });
    match rejected {
        Some(line) => PushExit::Rejected(line.trim().to_owned()),
        None => PushExit::Ambiguous(format!("{status}: {}", stderr.trim())),
    }
}

/// Whether every process of a push's group is gone: the group leader was
/// reaped by [`wait_push`], and no descendant remains in its group.
pub fn group_gone(leader_pid: u32) -> bool {
    let Some(pid) = i32::try_from(leader_pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    matches!(
        rustix::process::test_kill_process_group(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

struct Budget {
    bytes: u64,
    files: u64,
}

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

fn open_dir<P: rustix::path::Arg>(parent: impl std::os::fd::AsFd, name: P) -> io::Result<OwnedFd> {
    Ok(openat(parent, name, DIR_FLAGS, Mode::empty())?)
}

/// Copies `<work>/.git/objects`' loose objects and pack files into `dest`
/// (module docs). `work` is the daemon-created mount point of the Launch's
/// clone; everything below it is Launch-controlled and opened without
/// following symlinks.
fn copy_objects(work: &Path, dest: &Path, budget: &mut Budget) -> io::Result<()> {
    let root = open_dir(CWD, work)?;
    let git_dir = open_dir(&root, ".git")?;
    let objects = open_dir(&git_dir, "objects")?;
    for entry in Dir::read_from(&objects)? {
        let entry = entry?;
        let Some(name) = utf8(entry.file_name()) else {
            continue;
        };
        if name.len() == 2 && is_hex(name) {
            let Ok(sub) = open_dir(&objects, name) else {
                continue;
            };
            for object in Dir::read_from(&sub)? {
                let object = object?;
                if let Some(file) = utf8(object.file_name())
                    && (file.len() == 38 || file.len() == 62)
                    && is_hex(file)
                {
                    copy_file(&sub, file, &dest.join(name), budget)?;
                }
            }
        } else if name == "pack" {
            let Ok(packs) = open_dir(&objects, "pack") else {
                continue;
            };
            for pack in Dir::read_from(&packs)? {
                let pack = pack?;
                if let Some(file) = utf8(pack.file_name())
                    && is_pack_file(file)
                {
                    copy_file(&packs, file, &dest.join("pack"), budget)?;
                }
            }
        }
    }
    Ok(())
}

fn copy_file(dir: &OwnedFd, name: &str, dest_dir: &Path, budget: &mut Budget) -> io::Result<()> {
    // A symlink (ELOOP) or anything that is not a regular file is skipped:
    // it can only point outside the Launch's objects.
    let Ok(fd) = openat(dir, name, FILE_FLAGS, Mode::empty()) else {
        return Ok(());
    };
    let stat = fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Ok(());
    }
    let size = u64::try_from(stat.st_size).unwrap_or(u64::MAX);
    budget.files = budget
        .files
        .checked_sub(1)
        .ok_or_else(|| io::Error::other("too many object files"))?;
    budget.bytes = budget
        .bytes
        .checked_sub(size)
        .ok_or_else(|| io::Error::other("object files exceed the import size limit"))?;
    fs::create_dir_all(dest_dir)?;
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest_dir.join(name))?;
    // Never copy more than the size checked against the budget.
    let copied = io::copy(&mut File::from(fd).take(size), &mut out)?;
    if copied != size {
        return Err(io::Error::other(format!(
            "{name} changed size while copied"
        )));
    }
    Ok(())
}

fn utf8(name: &CStr) -> Option<&str> {
    name.to_str().ok()
}

fn is_hex(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_pack_file(name: &str) -> bool {
    let stem = name
        .strip_suffix(".pack")
        .or_else(|| name.strip_suffix(".idx"));
    stem.and_then(|s| s.strip_prefix("pack-"))
        .is_some_and(|hash| (hash.len() == 40 || hash.len() == 64) && is_hex(hash))
}

fn read_all(pipe: Option<&mut impl io::Read>) -> String {
    let mut buf = Vec::new();
    if let Some(pipe) = pipe {
        let _ = pipe.read_to_end(&mut buf);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn run(command: &mut Command) -> Result<String> {
    // The arguments after the fixed trusted `-c` options.
    let shown = command
        .get_args()
        .skip(TRUSTED_CONFIG.len() * 2)
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let ran = cmd::run(command, COMMAND_TIMEOUT).map_err(|e| git_error(&shown, &e.to_string()))?;
    if ran.status.success() {
        Ok(ran.stdout)
    } else {
        Err(git_error(&shown, &ran.describe()))
    }
}

fn git_error(args: &str, detail: &str) -> Error {
    Error::Git {
        args: args.to_owned(),
        detail: detail.to_owned(),
    }
}

fn parse_oid(hex: &str) -> Result<Oid> {
    Oid::parse(hex).map_err(|e| git_error("parse", &format!("invalid object id {hex:?}: {e:?}")))
}

/// Standard base64 with padding, for Git's HTTP basic auth header.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk.first().copied().unwrap_or(0),
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                let index = usize::try_from((n >> shift) & 63).unwrap_or(0);
                out.push(char::from(ALPHABET.get(index).copied().unwrap_or(b'=')));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_pads_every_tail_length() {
        for (plain, encoded) in [
            ("", ""),
            ("M", "TQ=="),
            ("Ma", "TWE="),
            ("Man", "TWFu"),
            ("Many", "TWFueQ=="),
            ("Many!", "TWFueSE="),
            ("x-access-token:t0k", "eC1hY2Nlc3MtdG9rZW46dDBr"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }

    #[test]
    fn only_pack_and_index_files_are_copied() {
        let hash = "a".repeat(40);
        assert!(is_pack_file(&format!("pack-{hash}.pack")));
        assert!(is_pack_file(&format!("pack-{hash}.idx")));
        for skipped in ["bitmap", "rev", "keep", "promisor", "mtimes"] {
            assert!(!is_pack_file(&format!("pack-{hash}.{skipped}")));
        }
        assert!(!is_pack_file("multi-pack-index"));
        assert!(!is_pack_file("pack-../x.pack"));
    }
}
