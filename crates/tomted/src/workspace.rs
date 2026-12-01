//! The Launch's private workspace: a standalone Git clone with its own Git
//! directory, never a linked worktree into a shared `.git` (ADR-0002 §2).
//!
//! The clone copies objects instead of hardlinking them: a hardlinked object
//! shares its inode with the source repository, so a Launch could `chmod` and
//! rewrite the daemon's object. Git runs with a scrubbed environment and no
//! templates, so no host config or hook runs.

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::cmd;
use crate::manifest::LaunchDirs;

/// Budget for the clone.
const CLONE_TIMEOUT: Duration = Duration::from_secs(120);

/// Creates `path` and its missing parents with mode `0700`.
pub fn private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Creates the Launch's directories and clones `source` into `dirs.work`.
/// Fails if the Launch root already exists: a Launch id is used once.
pub fn create(git: &Path, source: &Path, dirs: &LaunchDirs) -> io::Result<()> {
    if let Some(parent) = dirs.root.parent() {
        private_dir(parent)?;
    }
    DirBuilder::new().mode(0o700).create(&dirs.root)?;
    let populated = populate(git, source, dirs);
    if populated.is_err() {
        let _ = remove(dirs);
    }
    populated
}

fn populate(git: &Path, source: &Path, dirs: &LaunchDirs) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(&dirs.sock)?;
    git_ok(
        git,
        Command::new(git)
            .args(["clone", "--quiet", "--no-hardlinks", "--template=", "--"])
            .arg(source)
            .arg(&dirs.work),
    )?;
    // The clone's only remote is a host path, meaningless inside the sandbox.
    git_ok(
        git,
        Command::new(git)
            .arg("-C")
            .arg(&dirs.work)
            .args(["remote", "remove", "origin"]),
    )
}

/// Fetch only the two assigned objects from the daemon-owned repository, then
/// check out the exact evaluated head. No remote is installed in the clone.
pub(crate) fn checkout_pair(
    git: &Path,
    trusted: &Path,
    work: &Path,
    binding: &tomte_core::evidence::EvidenceBinding,
) -> io::Result<()> {
    git_ok(
        git,
        Command::new(git)
            .arg("-C")
            .arg(work)
            .args([
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                "--no-write-fetch-head",
                "--",
            ])
            .arg(trusted)
            .args([binding.head_oid.as_str(), binding.base_oid.as_str()]),
    )?;
    git_ok(
        git,
        Command::new(git).arg("-C").arg(work).args([
            "checkout",
            "--quiet",
            "--detach",
            binding.head_oid.as_str(),
            "--",
        ]),
    )
}

/// Removes the Launch root. The scope must already be reaped.
pub fn remove(dirs: &LaunchDirs) -> io::Result<()> {
    match fs::remove_dir_all(&dirs.root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn git_ok(git: &Path, cmd: &mut Command) -> io::Result<()> {
    cmd.env_clear()
        .env("PATH", "/usr/bin")
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    let ran = cmd::run(cmd, CLONE_TIMEOUT)?;
    if ran.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{} failed: {}",
            git.display(),
            ran.describe()
        )))
    }
}
