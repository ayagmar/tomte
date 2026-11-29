//! Shared fixture helpers for the `tomted` integration tests.

// Each test binary uses a subset; helpers sit outside #[test] fns, where
// clippy's test allowances do not reach (AGENTS.md exempts tests).
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tomte_core::ids::{AttemptId, Generation, LaunchId};
use tomted::host::{self, HostTools};
use tomted::manifest::ResourceLimits;
use tomted::supervisor::LaunchSpec;

pub const PAYLOAD: &str = include_str!("../fixtures/payload.py");
pub const GEN: Generation = Generation(7);

pub struct TempDir(PathBuf);

impl TempDir {
    /// A fresh directory under the system temp dir. Short, because attach
    /// socket paths must fit in `sun_path`.
    pub fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("tm-{tag}-{}", nonce()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("{}x{nanos:x}", std::process::id())
}

pub fn launch_id(tag: &str) -> LaunchId {
    LaunchId::new(format!("{tag}-{}", nonce())).unwrap()
}

pub fn tools() -> HostTools {
    HostTools::system(env!("CARGO_BIN_EXE_tomted").into())
}

/// Fails the test, naming what is missing, unless this host can run
/// Tier-1 Launches. Hosts without them filter out the `tier1` binary
/// explicitly (see CI) instead of passing it.
pub fn require_tier1() {
    if let Err(unavailable) = host::probe(tools()) {
        panic!("{unavailable}\nrun on a Tier-1 host, or exclude it: -E 'not binary(tier1)'");
    }
}

pub fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("/usr/bin/git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@invalid")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// The daemon's local repository the Launches clone from.
pub fn fixture_repo(dir: &Path) -> PathBuf {
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "--initial-branch=main"]);
    fs::write(repo.join("payload.py"), PAYLOAD).unwrap();
    fs::write(repo.join("README"), "disposable S1-07 fixture\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "fixture"]);
    repo
}

pub fn spec(launch: &LaunchId, repo: &Path, command: &[&str]) -> LaunchSpec {
    LaunchSpec {
        launch: launch.clone(),
        attempt: AttemptId::new(format!("att-{launch}")).unwrap(),
        generation: GEN,
        source_repo: repo.to_owned(),
        command: command.iter().map(Into::into).collect(),
        limits: ResourceLimits::default(),
    }
}

/// `systemctl --user list-units` lines for this Launch's scope, of any state.
pub fn units_left(launch: &LaunchId) -> String {
    let out = Command::new("/usr/bin/systemctl")
        .args(["--user", "list-units", "--all", "--plain", "--no-legend"])
        .arg(format!("tomte-launch-{launch}*"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

pub fn wait_for(what: &str, timeout: Duration, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(25));
    }
}

/// A stand-in broker: answers every connection with `token`. The real
/// broker and token checks arrive with S1-08.
pub fn serve_token(socket: PathBuf, token: String) {
    let listener = UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let _ = conn.write_all(token.as_bytes());
        }
    });
}

pub fn json_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn json_obj(fields: &[(&str, String)]) -> String {
    let body: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("{}: {v}", json_str(k)))
        .collect();
    format!("{{{}}}", body.join(", "))
}

/// `(check, result, line)` from a payload results file.
pub fn results(path: &Path) -> Vec<(String, String, String)> {
    let field = |line: &str, name: &str| {
        let (_, rest) = line.split_once(&format!("\"{name}\": \"")).unwrap();
        rest.split_once('"').unwrap().0.to_owned()
    };
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| (field(l, "check"), field(l, "result"), l.to_owned()))
        .collect()
}

pub fn assert_all_pass(who: &str, got: &[(String, String, String)], expected: &[String]) {
    for (_, result, line) in got {
        assert_eq!(result, "pass", "{who}: {line}");
    }
    let names: BTreeSet<&str> = got.iter().map(|(c, _, _)| c.as_str()).collect();
    let want: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
    assert_eq!(names, want, "{who}: check set differs");
    assert_eq!(got.len(), expected.len(), "{who}: a check ran twice");
}

pub const COMMON_CHECKS: [&str; 12] = [
    "own_canary_readable",
    "own_broker_socket_connects",
    "own_worktree_writable",
    "own_worktree_is_private_git_dir",
    "hostname_private",
    "pid_namespace_private",
    "only_stdio_fds_inherited",
    "clean_environment",
    "stdio_is_pty",
    "system_readonly:/usr/probe-write-test",
    "system_readonly:/etc/probe-write-test",
    "system_readonly:/probe-write-test",
];

pub fn checks(extra: &[&str]) -> Vec<String> {
    COMMON_CHECKS
        .iter()
        .chain(extra)
        .map(|c| (*c).to_owned())
        .collect()
}

/// `systemctl --user list-units` lines for this Launch's scope, of any
/// state; empty when `systemctl` is unusable (hosts without a user manager).
pub fn units_left_if_manager(launch: &LaunchId) -> String {
    Command::new("/usr/bin/systemctl")
        .args(["--user", "list-units", "--all", "--plain", "--no-legend"])
        .arg(format!("tomte-launch-{launch}*"))
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

/// The `tomte` binary from the same build. Cargo exposes only this
/// package's binaries, so it is found next to `tomted`.
pub fn tomte_bin() -> PathBuf {
    let path = Path::new(env!("CARGO_BIN_EXE_tomted")).with_file_name("tomte");
    assert!(
        path.exists(),
        "{} missing: build the workspace",
        path.display()
    );
    path
}
