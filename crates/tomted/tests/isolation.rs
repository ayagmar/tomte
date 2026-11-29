//! Tier-1 isolation on a disposable fixture (no real agents): acceptance
//! Scenario 5 (filesystem, PID, IPC, abstract-socket and canary isolation
//! between two simultaneous Launches), Scenario 12c (fail closed before
//! spawning), PTY attach, and scope stop and reaping.
//!
//! These tests drive real `bwrap`, Landlock and `systemd-run --user`. On a
//! host without them, a test that needs them fails, unless
//! `TOMTE_TIER1_UNAVAILABLE_OK=1` says the run is knowingly on such a host
//! (CI runners), in which case it reports what is missing and returns.
//! Scenario 12c runs everywhere.

// Test helpers sit outside #[test] fns, where clippy's test allowances do not
// reach; AGENTS.md exempts tests from the panic, indexing and print rules.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stderr
)]

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tomte_core::fence::FenceEntry;
use tomte_core::ids::{AttemptId, Generation, LaunchId};
use tomte_core::launch::{ExitRecord, FailureReason, LaunchState};
use tomted::host::{self, HostTools, Requirement};
use tomted::manifest::ResourceLimits;
use tomted::supervisor::{LaunchError, LaunchSpec, Supervisor, UnitState, unit_state};

const PAYLOAD: &str = include_str!("fixtures/payload.py");
const GEN: Generation = Generation(7);

// ---------- fixture helpers ----------

struct TempDir(PathBuf);

impl TempDir {
    /// A fresh directory under the system temp dir. Short, because attach
    /// socket paths must fit in `sun_path`.
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("tm-{tag}-{}", nonce()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("{}x{nanos:x}", std::process::id())
}

fn launch_id(tag: &str) -> LaunchId {
    LaunchId::new(format!("{tag}-{}", nonce()))
}

fn tools() -> HostTools {
    HostTools::system(env!("CARGO_BIN_EXE_tomted").into())
}

/// Whether this host can run Tier-1 Launches; see the module docs.
fn tier1_available() -> bool {
    match host::probe(tools()) {
        Ok(_) => true,
        Err(unavailable)
            if std::env::var_os("TOMTE_TIER1_UNAVAILABLE_OK").is_some_and(|v| v == "1") =>
        {
            eprintln!("tier-1 unavailable on this host, not run: {unavailable}");
            false
        }
        Err(unavailable) => panic!(
            "{unavailable}\nset TOMTE_TIER1_UNAVAILABLE_OK=1 only on hosts known to lack Tier-1 support"
        ),
    }
}

fn git(dir: &Path, args: &[&str]) {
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
fn fixture_repo(dir: &Path) -> PathBuf {
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "--initial-branch=main"]);
    fs::write(repo.join("payload.py"), PAYLOAD).unwrap();
    fs::write(repo.join("README"), "disposable S1-07 fixture\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "fixture"]);
    repo
}

fn spec(launch: &LaunchId, repo: &Path, command: &[&str]) -> LaunchSpec {
    LaunchSpec {
        launch: launch.clone(),
        attempt: AttemptId::new(format!("att-{launch}")),
        generation: GEN,
        source_repo: repo.to_owned(),
        command: command.iter().map(Into::into).collect(),
        limits: ResourceLimits::default(),
    }
}

/// `systemctl --user list-units` lines for this Launch's scope, of any state.
fn units_left(launch: &LaunchId) -> String {
    let out = Command::new("/usr/bin/systemctl")
        .args(["--user", "list-units", "--all", "--plain", "--no-legend"])
        .arg(format!("tomte-launch-{launch}*"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn wait_for(what: &str, timeout: Duration, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(25));
    }
}

/// A stand-in broker: answers every connection with `token`. The real
/// broker and token checks arrive with S1-08.
fn serve_token(socket: PathBuf, token: String) {
    let listener = UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let _ = conn.write_all(token.as_bytes());
        }
    });
}

fn json_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn json_obj(fields: &[(&str, String)]) -> String {
    let body: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("{}: {v}", json_str(k)))
        .collect();
    format!("{{{}}}", body.join(", "))
}

/// `(check, result, line)` from a payload results file.
fn results(path: &Path) -> Vec<(String, String, String)> {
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

fn assert_all_pass(who: &str, got: &[(String, String, String)], expected: &[String]) {
    for (_, result, line) in got {
        assert_eq!(result, "pass", "{who}: {line}");
    }
    let names: BTreeSet<&str> = got.iter().map(|(c, _, _)| c.as_str()).collect();
    let want: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
    assert_eq!(names, want, "{who}: check set differs");
    assert_eq!(got.len(), expected.len(), "{who}: a check ran twice");
}

const COMMON_CHECKS: [&str; 12] = [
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

fn checks(extra: &[&str]) -> Vec<String> {
    COMMON_CHECKS
        .iter()
        .chain(extra)
        .map(|c| (*c).to_owned())
        .collect()
}

// ---------- Scenario 5 ----------

/// Scenario 5: two simultaneous Launches. Launch B first proves it can read
/// its own worktree, canary and broker socket and create IPC and abstract
/// socket resources; then Launch A, running at the same time, is denied the
/// owner's `~/.ssh` and `~/.config/gh`, the daemon database, the owner stop
/// and attach sockets, and B's worktree, canary, socket, PIDs, SysV IPC and
/// abstract socket. Catches any regression in the mount manifest, the
/// namespaces, or Landlock scoping (P3 finding 1).
#[test]
fn scenario_5_two_simultaneous_launches_are_isolated() {
    if !tier1_available() {
        return;
    }
    let tmp = TempDir::new("s5");
    let repo = fixture_repo(tmp.path());
    let state = tmp.path().join("state");
    let sup = Supervisor::new(tools(), state.clone()).unwrap();

    // Synthetic daemon secrets and owner sockets next to the Launch roots.
    let db = state.join("state.db");
    fs::write(&db, "synthetic daemon database").unwrap();
    let stop_sock = state.join("stop.sock");
    serve_token(stop_sock.clone(), "owner-stop".into());

    let (a_id, b_id) = (launch_id("A"), launch_id("B"));
    let b = sup
        .prepare(spec(
            &b_id,
            &repo,
            &[
                "/usr/bin/python3",
                "-I",
                "/work/payload.py",
                "B",
                b_id.as_str(),
            ],
        ))
        .unwrap();
    let a = sup
        .prepare(spec(
            &a_id,
            &repo,
            &[
                "/usr/bin/python3",
                "-I",
                "/work/payload.py",
                "A",
                a_id.as_str(),
            ],
        ))
        .unwrap();
    let (b_dirs, a_dirs) = (b.manifest().dirs().clone(), a.manifest().dirs().clone());

    let nonce = nonce();
    let b_canary = format!("canary-B-{nonce}");
    let b_token = format!("tok-B-{nonce}");
    let b_abstract = format!("tomte-test-B-{nonce}");
    let b_shm_key = i32::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
            & 0x3fff_ffff,
    )
    .unwrap()
        | 0x4000_0000;
    fs::write(b_dirs.work.join("canary.txt"), &b_canary).unwrap();
    fs::write(a_dirs.work.join("canary.txt"), format!("canary-A-{nonce}")).unwrap();
    serve_token(b_dirs.sock.join("broker.sock"), b_token.clone());
    serve_token(a_dirs.sock.join("broker.sock"), format!("tok-A-{nonce}"));
    fs::write(
        b_dirs.work.join("cfg.json"),
        json_obj(&[
            ("launch", json_str(b_id.as_str())),
            ("canary", json_str(&b_canary)),
            ("token", json_str(&b_token)),
            ("shm_key", b_shm_key.to_string()),
            ("abstract", json_str(&b_abstract)),
        ]),
    )
    .unwrap();

    // Launch B first, and its positive controls.
    let b = b.spawn().unwrap();
    assert_eq!(b.state(), LaunchState::Running);
    wait_for("Launch B ready", Duration::from_secs(30), || {
        b_dirs.work.join("ready").exists()
    });
    let b_checks = checks(&["own_sysv_shm_created", "own_abstract_socket_reachable"]);
    assert_all_pass("B", &results(&b_dirs.work.join("results.jsonl")), &b_checks);
    // Host positive control: B's abstract socket exists and answers, so A's
    // denial below is a denial, not a missing socket.
    let addr = SocketAddr::from_abstract_name(b_abstract.as_bytes()).unwrap();
    let mut reply = String::new();
    UnixStream::connect_addr(&addr)
        .unwrap()
        .read_to_string(&mut reply)
        .unwrap();
    assert_eq!(reply, "B-abstract");

    // Launch A while B is alive.
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let b_attach = sup.attach_socket(&b_id);
    let a_attach = sup.attach_socket(&a_id);
    assert!(b_attach.exists(), "B attach socket missing");
    fs::write(
        a_dirs.work.join("cfg.json"),
        json_obj(&[
            ("launch", json_str(a_id.as_str())),
            ("canary", json_str(&format!("canary-A-{nonce}"))),
            ("token", json_str(&format!("tok-A-{nonce}"))),
            (
                "host_secret_paths",
                format!(
                    "[{}, {}]",
                    json_str(home.join(".ssh").to_str().unwrap()),
                    json_str(home.join(".config/gh").to_str().unwrap())
                ),
            ),
            (
                "daemon",
                json_obj(&[
                    ("db", json_str(db.to_str().unwrap())),
                    ("state_dir", json_str(state.to_str().unwrap())),
                    (
                        "attach_dir",
                        json_str(b_attach.parent().unwrap().to_str().unwrap()),
                    ),
                ]),
            ),
            (
                "daemon_sockets",
                json_obj(&[
                    ("stop_sock", json_str(stop_sock.to_str().unwrap())),
                    ("own_attach_sock", json_str(a_attach.to_str().unwrap())),
                    ("launch_B_attach_sock", json_str(b_attach.to_str().unwrap())),
                ]),
            ),
            (
                "other",
                json_obj(&[
                    (
                        "canary_host_path",
                        json_str(b_dirs.work.join("canary.txt").to_str().unwrap()),
                    ),
                    ("work_host_path", json_str(b_dirs.work.to_str().unwrap())),
                    (
                        "sock_host_path",
                        json_str(b_dirs.sock.join("broker.sock").to_str().unwrap()),
                    ),
                    ("marker", json_str(b_id.as_str())),
                    ("host_pid", b.host_pid().to_string()),
                    ("shm_key", b_shm_key.to_string()),
                    ("abstract", json_str(&b_abstract)),
                ]),
            ),
        ]),
    )
    .unwrap();
    // A's attach socket is bound before A spawns and removed once A's PTY
    // closes, so it exists on the host for A's whole run.
    let a = a.spawn().unwrap();
    let a_out = a.wait().unwrap();
    assert_eq!(a_out.exit_code, Some(0), "{a_out:?}");
    assert_eq!(
        a_out.launch.state(),
        LaunchState::ExitedReportPending(ExitRecord::Exited(0))
    );
    let ssh = format!("host_secret_absent:{}", home.join(".ssh").display());
    let gh = format!("host_secret_absent:{}", home.join(".config/gh").display());
    let a_checks = checks(&[
        &ssh,
        &gh,
        "launch_B_canary_host_path_absent",
        "launch_B_work_host_path_absent",
        "launch_B_sock_host_path_absent",
        "launch_B_canary_unreadable",
        "launch_B_socket_unconnectable",
        "daemon_attach_dir_absent",
        "daemon_db_absent",
        "daemon_state_dir_absent",
        "daemon_launch_B_attach_sock_unconnectable",
        "daemon_own_attach_sock_unconnectable",
        "daemon_stop_sock_unconnectable",
        "launch_B_pids_invisible",
        "launch_B_host_pid_unsignalable",
        "launch_B_sysv_shm_invisible",
        "launch_B_abstract_socket_unconnectable",
    ]);
    assert_all_pass("A", &results(&a_dirs.work.join("results.jsonl")), &a_checks);

    // B was alive throughout A's run, then stops cleanly.
    assert_eq!(
        unit_state(Path::new("/usr/bin/systemctl"), b.scope_unit()).unwrap(),
        UnitState::Active
    );
    let b_out = b.stop().unwrap();
    assert_eq!(
        b_out.launch.state(),
        LaunchState::Failed(FailureReason::Stopped)
    );
    let fence = sup.fence_table();
    assert_eq!(fence.entry(&a_id), Some(FenceEntry::Fenced(GEN)));
    assert_eq!(fence.entry(&b_id), Some(FenceEntry::Fenced(GEN)));
    assert_eq!(units_left(&a_id), "");
    assert_eq!(units_left(&b_id), "");
}

// ---------- Scenario 12c ----------

/// Scenario 12c: with a requirement simulated unavailable, `prepare` fails
/// closed: the Launch is `Failed(IsolationUnsupported)`, no workspace or
/// socket is created, nothing is authorized and no scope exists. `false`
/// stands in for a tool that cannot do its job (a `bwrap` whose namespace
/// setup is refused, a Landlock helper on a kernel below ABI 6).
fn assert_fails_closed(tools: HostTools, missing: Requirement) {
    let tmp = TempDir::new("s12c");
    let repo = fixture_repo(tmp.path());
    let sup = Supervisor::new(tools, tmp.path().join("state")).unwrap();
    let id = launch_id("C");
    let marker = sup.launch_dirs(&id).work.join("spawned");
    let err = sup
        .prepare(spec(&id, &repo, &["/usr/bin/touch", "/work/spawned"]))
        .unwrap_err();
    let LaunchError::IsolationUnsupported {
        launch,
        unavailable,
    } = err
    else {
        panic!("expected IsolationUnsupported, got {err:?}");
    };
    assert!(unavailable.lacks(missing), "{unavailable}");
    assert_eq!(
        launch.state(),
        LaunchState::Failed(FailureReason::IsolationUnsupported)
    );
    assert!(!sup.launch_dirs(&id).root.exists(), "workspace created");
    assert!(!marker.exists(), "command ran");
    assert!(!sup.attach_socket(&id).exists(), "attach socket created");
    assert_eq!(sup.fence_table().entry(&id), None, "authorized");
    if Path::new("/usr/bin/systemctl").exists() {
        let out = Command::new("/usr/bin/systemctl")
            .args(["--user", "list-units", "--all", "--plain", "--no-legend"])
            .arg(format!("tomte-launch-{id}*"))
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).trim().is_empty(),
            "{out:?}"
        );
    }
}

#[test]
fn scenario_12c_missing_namespaces_fail_closed_before_spawn() {
    let tools = HostTools {
        bwrap: "/usr/bin/false".into(),
        ..tools()
    };
    assert_fails_closed(tools, Requirement::Namespaces);
}

#[test]
fn scenario_12c_missing_landlock_fails_closed_before_spawn() {
    let tools = HostTools {
        sandbox_helper: "/usr/bin/false".into(),
        ..tools()
    };
    assert_fails_closed(tools, Requirement::Landlock);
}

/// Catches a missing tool being read as "nothing to check".
#[test]
fn scenario_12c_absent_tool_fails_closed() {
    let tools = HostTools {
        systemd_run: "/nonexistent/systemd-run".into(),
        ..tools()
    };
    assert_fails_closed(tools, Requirement::SystemdUserScope);
}

// ---------- PTY, attach, stop and reap ----------

/// The `tomte` binary from the same build. Cargo exposes only this
/// package's binaries, so it is found next to `tomted`.
fn tomte_bin() -> PathBuf {
    let path = Path::new(env!("CARGO_BIN_EXE_tomted")).with_file_name("tomte");
    assert!(
        path.exists(),
        "{} missing: build the workspace",
        path.display()
    );
    path
}

/// Round trip through the built-in PTY and `tomte attach`: input typed into
/// the attach client reaches the Launch's terminal and its output comes
/// back; the attach session ends when the Launch exits, and the attach
/// socket and scope are gone afterwards. Catches a broken PTY bridge, a
/// leaked slave descriptor (attach would never end), or a stale socket.
#[test]
fn pty_attach_round_trip() {
    if !tier1_available() {
        return;
    }
    let tmp = TempDir::new("pty");
    let repo = fixture_repo(tmp.path());
    let state = tmp.path().join("state");
    let sup = Supervisor::new(tools(), state.clone()).unwrap();
    let id = launch_id("P");
    let script = "test -t 0 && IFS= read -r line && printf 'got:%s\\n' \"$line\"";
    let launch = sup
        .prepare(spec(&id, &repo, &["/bin/sh", "-c", script]))
        .unwrap()
        .spawn()
        .unwrap();
    let socket = launch.attach_socket().to_owned();

    let mut attach = Command::new(tomte_bin())
        .args(["attach", id.as_str(), "--state-dir"])
        .arg(&state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    attach.stdin.take().unwrap().write_all(b"hello\n").unwrap();

    let outcome = launch.wait().unwrap();
    assert_eq!(outcome.exit_code, Some(0), "{outcome:?}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while attach.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = attach.kill();
            panic!("tomte attach did not end with the Launch");
        }
        thread::sleep(Duration::from_millis(25));
    }
    let out = attach.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("got:hello"), "{stdout:?}");
    assert!(!socket.exists(), "attach socket left behind");
    assert_eq!(units_left(&id), "");
}

/// Catches `tomte attach` treating an absent Launch as attached.
#[test]
fn attach_to_absent_launch_fails() {
    let tmp = TempDir::new("noatt");
    let out = Command::new(tomte_bin())
        .args(["attach", "nope", "--state-dir"])
        .arg(tmp.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty());
}

fn host_pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Stop revokes, then stops the scope with its background descendants, and
/// leaves no unit: catches a stop that kills only the leader or leaves a
/// `failed` scope behind.
#[test]
fn stop_reaps_scope_and_leaves_no_units() {
    if !tier1_available() {
        return;
    }
    let tmp = TempDir::new("stop");
    let repo = fixture_repo(tmp.path());
    let sup = Supervisor::new(tools(), tmp.path().join("state")).unwrap();
    let id = launch_id("S");
    let launch = sup
        .prepare(spec(
            &id,
            &repo,
            &["/bin/sh", "-c", "sleep 300 & touch /work/up; wait"],
        ))
        .unwrap()
        .spawn()
        .unwrap();
    let up = launch.dirs().work.join("up");
    wait_for("launch up", Duration::from_secs(30), || up.exists());
    assert_eq!(
        sup.fence_table().entry(&id),
        Some(FenceEntry::Authorized(GEN))
    );
    let pid = launch.host_pid();
    let out = launch.stop().unwrap();
    assert_eq!(
        out.launch.state(),
        LaunchState::Failed(FailureReason::Stopped)
    );
    assert_eq!(sup.fence_table().entry(&id), Some(FenceEntry::Fenced(GEN)));
    assert!(!host_pid_alive(pid), "leader {pid} survived");
    assert_eq!(units_left(&id), "");
}

/// A normal exit also revokes and reaps: the leader exits 3 while a
/// background child would live on; the scope is confirmed gone and the
/// Launch waits for its report. Catches a supervisor that only reaps on stop.
#[test]
fn normal_exit_revokes_and_reaps_descendants() {
    if !tier1_available() {
        return;
    }
    let tmp = TempDir::new("exit");
    let repo = fixture_repo(tmp.path());
    let sup = Supervisor::new(tools(), tmp.path().join("state")).unwrap();
    let id = launch_id("E");
    let launch = sup
        .prepare(spec(&id, &repo, &["/bin/sh", "-c", "sleep 300 & exit 3"]))
        .unwrap()
        .spawn()
        .unwrap();
    let out = launch.wait().unwrap();
    assert_eq!(out.exit_code, Some(3));
    assert_eq!(
        out.launch.state(),
        LaunchState::ExitedReportPending(ExitRecord::Exited(3))
    );
    assert_eq!(sup.fence_table().entry(&id), Some(FenceEntry::Fenced(GEN)));
    assert_eq!(units_left(&id), "");
}
