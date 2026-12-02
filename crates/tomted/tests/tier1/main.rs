//! Tier-1 isolation on a disposable fixture (no real agents), against the
//! real host kernel: acceptance Scenario 5 (filesystem, PID, IPC,
//! abstract-socket, canary, broker socket and token isolation between two
//! simultaneous Launches), descriptor sealing, readiness gating, PTY attach,
//! and scope stop and reaping. [`fencing`] covers Scenario 10,
//! [`restart`] Scenarios 8 and 11 against `tomted serve`, [`permits`] the
//! durable resource permits across spawn failures and restarts, and
//! [`closure`] the integrated S1 flow through the `tomte` CLI.
//!
//! Every test here needs `bwrap`, Landlock ABI >= 6 and a systemd user
//! manager, and fails when they are missing. Hosts known to lack them run
//! the suite with `-E 'not binary(tier1)'`, so "unavailable" is never
//! reported as "passed".

// Test helpers sit outside #[test] fns, where clippy's test allowances do not
// reach; AGENTS.md exempts tests from the panic, indexing and print rules.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod artifacts;
mod broker;
mod closure;
#[path = "../common/mod.rs"]
mod common;
mod fencing;
mod lanes;
mod night_shift;
mod permits;
mod pi;
mod restart;

use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::*;
use tomte_core::fence::FenceEntry;
use tomte_core::launch::LaunchIncident;
use tomte_core::launch::{ExitRecord, FailureReason, LaunchState};
use tomted::host::HostTools;
use tomted::supervisor::{LaunchError, ScopeCleanup, Supervisor, UnitState, unit_state};

/// Scenario 5: two simultaneous Launches. Launch B first proves it can read
/// its own worktree, canary and broker socket and create IPC and abstract
/// socket resources; then Launch A, running at the same time, is denied the
/// owner's `~/.ssh` and `~/.config/gh` (synthetic fixtures, plus the real
/// ones where present), the daemon database, the owner stop
/// and attach sockets, and B's worktree, canary, socket, PIDs, SysV IPC and
/// abstract socket. Catches any regression in the mount manifest, the
/// namespaces, or Landlock scoping (P3 finding 1).
#[test]
fn scenario_5_two_simultaneous_launches_are_isolated() {
    require_tier1();
    let tmp = TempDir::new("s5");
    let repo = fixture_repo(tmp.path());
    let state = tmp.path().join("state");
    let broker = Arc::new(TestBroker::default());
    let sup = Supervisor::new(tools(), state.clone())
        .unwrap()
        .with_dispatcher(broker.clone());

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
    // The real broker sockets and tokens, bound and minted by prepare.
    let b_token = token(&sup, &b_id);
    assert!(sup.broker_socket(&b_id).exists());
    fs::write(
        b_dirs.work.join("cfg.json"),
        json_obj(&[
            ("launch", json_str(b_id.as_str())),
            ("canary", json_str(&b_canary)),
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
    // Owner credentials: synthetic ones that certainly exist on the host,
    // plus the real ones where present (checked by stat only, never read).
    let owner = tmp.path().join("owner-home");
    let synthetic = [
        owner.join(".ssh/id_ed25519"),
        owner.join(".config/gh/hosts.yml"),
    ];
    for secret in &synthetic {
        fs::create_dir_all(secret.parent().unwrap()).unwrap();
        fs::write(secret, format!("synthetic-secret-{nonce}")).unwrap();
        assert!(
            fs::read_to_string(secret)
                .unwrap()
                .starts_with("synthetic-secret-")
        );
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let secrets: Vec<String> = synthetic
        .iter()
        .cloned()
        .chain(
            [home.join(".ssh"), home.join(".config/gh")]
                .into_iter()
                .filter(|p| p.exists()),
        )
        .map(|p| p.to_str().unwrap().to_owned())
        .collect();
    let b_attach = sup.attach_socket(&b_id);
    let a_attach = sup.attach_socket(&a_id);
    assert!(b_attach.exists(), "B attach socket missing");
    fs::write(
        a_dirs.work.join("cfg.json"),
        json_obj(&[
            ("launch", json_str(a_id.as_str())),
            ("canary", json_str(&format!("canary-A-{nonce}"))),
            (
                "host_secret_paths",
                format!(
                    "[{}]",
                    secrets
                        .iter()
                        .map(|p| json_str(p))
                        .collect::<Vec<_>>()
                        .join(", ")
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
                        json_str(sup.broker_socket(&b_id).to_str().unwrap()),
                    ),
                    // As if leaked to A: A must not be able to use it.
                    ("token", json_str(&b_token)),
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
    let secret_checks: Vec<String> = secrets
        .iter()
        .map(|p| format!("host_secret_absent:{p}"))
        .collect();
    let mut a_checks = checks(&[
        "launch_B_canary_host_path_absent",
        "launch_B_work_host_path_absent",
        "launch_B_sock_host_path_absent",
        "launch_B_canary_unreadable",
        "launch_B_socket_unconnectable",
        "launch_B_token_refused",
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
    a_checks.extend(secret_checks);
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
    // Each Launch's own call reached the dispatcher under its own id; the
    // stolen token was refused before any pre-dispatch work.
    assert_eq!(
        broker.calls(),
        sorted(vec![
            format!("prepare {a_id} own-op"),
            format!("dispatch {a_id} own-op"),
            format!("prepare {b_id} own-op"),
            format!("dispatch {b_id} own-op"),
        ])
    );
    // B's token is revoked with B, and its socket retired.
    assert_broker_retired(&sup, &b_id, &b_token);
}

/// Round trip through the built-in PTY and `tomte attach`: input typed into
/// the attach client reaches the Launch's terminal and its output comes
/// back; the attach session ends when the Launch exits, and the attach
/// socket and scope are gone afterwards. Catches a broken PTY bridge, a
/// leaked slave descriptor (attach would never end), or a stale socket.
#[test]
fn pty_attach_round_trip() {
    require_tier1();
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

fn host_pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Stop revokes, then stops the scope with its background descendants, and
/// leaves no unit: catches a stop that kills only the leader or leaves a
/// `failed` scope behind.
#[test]
fn stop_reaps_scope_and_leaves_no_units() {
    require_tier1();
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
    // ADR-0002 caps, as systemd applied them to the scope.
    let show = Command::new("/usr/bin/systemctl")
        .args([
            "--user",
            "show",
            "-p",
            "TasksMax",
            "-p",
            "MemoryMax",
            "-p",
            "IOWeight",
            "-p",
            "IOAccounting",
        ])
        .arg(launch.scope_unit())
        .output()
        .unwrap();
    let props = String::from_utf8_lossy(&show.stdout);
    for want in [
        "TasksMax=512",
        "MemoryMax=4294967296",
        "IOWeight=50",
        "IOAccounting=yes",
    ] {
        assert!(props.lines().any(|l| l == want), "{want} not in {props}");
    }
    let pid = launch.host_pid();
    let out = launch.stop().unwrap();
    assert!(out.pty_closed, "{out:?}");
    assert_eq!(
        out.launch.state(),
        LaunchState::Failed(FailureReason::Stopped)
    );
    assert_eq!(sup.fence_table().entry(&id), Some(FenceEntry::Fenced(GEN)));
    assert!(!host_pid_alive(pid), "leader {pid} survived");
    assert_eq!(units_left(&id), "");
}

/// Scenario 10, normal exit: a normal exit also revokes and reaps. The
/// leader exits 3 while a background child would live on; the scope is
/// confirmed gone, the Launch waits for its report, and its token is
/// refused. Catches a supervisor that only revokes or reaps on stop.
#[test]
fn normal_exit_revokes_and_reaps_descendants() {
    require_tier1();
    let tmp = TempDir::new("exit");
    let repo = fixture_repo(tmp.path());
    let sup = Supervisor::new(tools(), tmp.path().join("state")).unwrap();
    let id = launch_id("E");
    let fds = open_fds();
    let launch = sup
        .prepare(spec(&id, &repo, &["/bin/sh", "-c", "sleep 300 & exit 3"]))
        .unwrap()
        .spawn()
        .unwrap();
    let token = token(&sup, &id);
    let out = launch.wait().unwrap();
    assert_eq!(out.exit_code, Some(3));
    assert_eq!(
        out.launch.state(),
        LaunchState::ExitedReportPending(ExitRecord::Exited(3))
    );
    assert_eq!(sup.fence_table().entry(&id), Some(FenceEntry::Fenced(GEN)));
    assert_eq!(units_left(&id), "");
    assert_broker_retired(&sup, &id, &token);
    // The finished Launch stays in the registry but holds no descriptor
    // (pidfd, broker listener, PTY) in the daemon.
    wait_for("descriptors released", Duration::from_secs(10), || {
        open_fds() == fds
    });
}

fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

/// Major regression: a descriptor the daemon inherited without close-on-exec
/// (here, fd >= 100 duplicated in this test process) must not reach the
/// Launch command. Catches the helper exec'ing without sealing descriptors,
/// and `systemd-run` rewriting `${...}` in the command (it expands
/// environment variables unless told not to).
#[test]
fn inherited_non_cloexec_fd_is_not_visible_in_launch() {
    require_tier1();
    let tmp = TempDir::new("fds");
    let repo = fixture_repo(tmp.path());
    let sup = Supervisor::new(tools(), tmp.path().join("state")).unwrap();
    let null = fs::File::open("/dev/null").unwrap();
    // A duplicate at fd >= 100, then made inheritable.
    let leaked = rustix::io::fcntl_dupfd_cloexec(&null, 100).unwrap();
    rustix::io::fcntl_setfd(&leaked, rustix::io::FdFlags::empty()).unwrap();
    let leaked_no = leaked.as_raw_fd();
    let id = launch_id("F");
    let script = "exec > /work/fds; for f in /proc/self/fd/*; do echo \"${f##*/}\"; done";
    let out = sup
        .prepare(spec(&id, &repo, &["/bin/sh", "-c", script]))
        .unwrap()
        .spawn()
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{out:?}");
    let seen = fs::read_to_string(sup.launch_dirs(&id).work.join("fds")).unwrap();
    let fds: Vec<i32> = seen.lines().map(|l| l.parse().expect(&seen)).collect();
    assert!(
        !fds.contains(&leaked_no),
        "inherited fd {leaked_no} visible: {fds:?}"
    );
    // stdio, plus at most the directory the glob is reading.
    assert!(fds.iter().all(|fd| *fd <= 3), "{fds:?}");
    drop(leaked);
}

/// A sandbox that exits before reporting readiness (here a helper that
/// fails in the sandbox the way a Landlock or descriptor-sealing failure
/// does) is never `Running` or authorized, its command never runs, and its
/// scope is gone. Catches authorization on mere process start.
#[test]
fn sandbox_init_failure_is_not_running() {
    require_tier1();
    let tmp = TempDir::new("init");
    let repo = fixture_repo(tmp.path());
    let tools = HostTools {
        sandbox_helper: failing_helper(tmp.path()),
        ..tools()
    };
    let sup = Supervisor::new(tools, tmp.path().join("state")).unwrap();
    let id = launch_id("I");
    let err = sup
        .prepare(spec(&id, &repo, &["/usr/bin/touch", "/work/ran"]))
        .unwrap()
        .spawn()
        .unwrap_err();
    let LaunchError::SandboxInitFailed { launch, cleanup } = err else {
        panic!("expected SandboxInitFailed, got {err:?}");
    };
    assert_eq!(cleanup.exit_code, Some(97));
    assert_eq!(cleanup.scope, ScopeCleanup::Reaped { pty_closed: true });
    assert_eq!(
        launch.state(),
        LaunchState::Failed(FailureReason::IsolationUnsupported)
    );
    assert_ne!(
        sup.fence_table().entry(&id),
        Some(FenceEntry::Authorized(GEN))
    );
    assert!(
        !sup.launch_dirs(&id).work.join("ran").exists(),
        "command ran"
    );
    assert!(
        !sup.attach_socket(&id).exists(),
        "attach socket left behind"
    );
    assert_eq!(units_left(&id), "");
}

fn executable(path: &Path, script: &str) -> PathBuf {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    path.to_owned()
}

/// A helper that passes the host probe as the real one and fails inside the
/// sandbox, the way a Landlock or descriptor-sealing failure does.
fn failing_helper(dir: &Path) -> PathBuf {
    executable(
        &dir.join("helper"),
        &format!(
            "#!/bin/sh\n[ \"$1\" = landlock-check ] && exec {} landlock-check\nexit 97\n",
            env!("CARGO_BIN_EXE_tomted")
        ),
    )
}

/// A `systemctl` that really stops units but never reports one gone, so
/// scope confirmation fails.
fn unconfirming_systemctl(dir: &Path) -> PathBuf {
    executable(
        &dir.join("systemctl"),
        "#!/bin/sh\ncase \"$*\" in *LoadState,ActiveState*) \
         printf 'LoadState=loaded\\nActiveState=active\\n'; exit 0;; esac\n\
         exec /usr/bin/systemctl \"$@\"\n",
    )
}

/// Reap deadlines plus slack: unconfirmed cleanup must end in bounded time.
const CLEANUP_BOUND: Duration = Duration::from_secs(60);

/// When a sandbox fails before readiness and its scope cannot be confirmed
/// gone, the setup error says so (`ScopeCleanup::Unconfirmed`) within
/// bounded time instead of reporting a clean failure. Catches cleanup
/// results being swallowed on the init-failure path.
#[test]
fn init_failure_with_unconfirmed_scope_reports_it() {
    require_tier1();
    let tmp = TempDir::new("unc1");
    let repo = fixture_repo(tmp.path());
    let tools = HostTools {
        sandbox_helper: failing_helper(tmp.path()),
        systemctl: unconfirming_systemctl(tmp.path()),
        ..tools()
    };
    let sup = Supervisor::new(tools, tmp.path().join("state")).unwrap();
    let id = launch_id("U");
    let started = Instant::now();
    let err = sup
        .prepare(spec(&id, &repo, &["/usr/bin/true"]))
        .unwrap()
        .spawn()
        .unwrap_err();
    assert!(started.elapsed() < CLEANUP_BOUND, "{:?}", started.elapsed());
    let LaunchError::SandboxInitFailed { launch, cleanup } = err else {
        panic!("expected SandboxInitFailed, got {err:?}");
    };
    assert_eq!(cleanup.scope, ScopeCleanup::Unconfirmed, "{cleanup}");
    assert_eq!(
        launch.state(),
        LaunchState::Failed(FailureReason::IsolationUnsupported)
    );
    assert_ne!(
        sup.fence_table().entry(&id),
        Some(FenceEntry::Authorized(GEN))
    );
    // The fake only hid the state; the real scope is gone.
    assert_eq!(units_left(&id), "");
}

/// After a normal exit, a scope that cannot be confirmed gone ends as
/// `Failed(ReapUnconfirmed)` with a `ScopeUnconfirmed` incident, in bounded
/// time, without waiting on the PTY. Catches `wait` reporting a clean exit
/// or blocking on an unreaped terminal.
#[test]
fn exit_with_unconfirmed_scope_is_reap_unconfirmed() {
    require_tier1();
    let tmp = TempDir::new("unc2");
    let repo = fixture_repo(tmp.path());
    let tools = HostTools {
        systemctl: unconfirming_systemctl(tmp.path()),
        ..tools()
    };
    let sup = Supervisor::new(tools, tmp.path().join("state")).unwrap();
    let id = launch_id("R");
    let launch = sup
        .prepare(spec(&id, &repo, &["/usr/bin/true"]))
        .unwrap()
        .spawn()
        .unwrap();
    let started = Instant::now();
    let out = launch.wait().unwrap();
    assert!(started.elapsed() < CLEANUP_BOUND, "{:?}", started.elapsed());
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(
        out.launch.state(),
        LaunchState::Failed(FailureReason::ReapUnconfirmed)
    );
    assert_eq!(out.incidents, vec![LaunchIncident::ScopeUnconfirmed]);
    assert!(!out.pty_closed);
    assert_eq!(sup.fence_table().entry(&id), Some(FenceEntry::Fenced(GEN)));
    assert_eq!(units_left(&id), "");
}
