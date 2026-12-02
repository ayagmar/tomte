//! Scenarios 8 and 11 against `tomted serve` processes: SIGKILL the daemon,
//! restart it on the same state home, and check what restart
//! reconciliation and the independent stop path did.
//!
//! Crash points are reached without failpoints in the product: a `setsid`
//! wrapper pauses a spawn after durable registration, and a `systemctl`
//! wrapper makes one scope unidentifiable to the restarted daemon.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tomte_core::ids::LaunchId;
use tomted::broker::{self, BROKER_SOCKET, TOKEN_FILE};
use tomted::control;
use tomted::supervisor::state_home_tag;

use crate::common::*;

/// A Launch that survives its daemon: the PTY hangs up when `tomted`
/// dies, so it ignores SIGHUP and never touches the terminal.
pub(crate) const LONG_RUNNING: &str = "trap '' HUP; touch /work/up; exec sleep 600";

pub(crate) const SETTLE: Duration = Duration::from_secs(40);

/// One `tomted serve`; SIGKILLed on drop.
pub(crate) struct Daemon {
    child: Child,
    home: PathBuf,
}

impl Daemon {
    pub(crate) fn start(home: &Path, repo: &Path, extra: &[String]) -> Self {
        Self::start_with_stderr(home, repo, extra, Stdio::inherit())
    }
    pub(crate) fn start_with_stderr(
        home: &Path,
        repo: &Path,
        extra: &[String],
        stderr: Stdio,
    ) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_tomted"))
            .arg("serve")
            .arg("--home")
            .arg(home)
            .arg("--repo")
            .arg(repo)
            .args(extra)
            .stderr(stderr)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self {
            child,
            home: home.to_owned(),
        };
        // Stop is deliberately available during recovery, before owner RPCs can run.
        wait_for("tomted owner and stop sockets", SETTLE, || {
            control::request(&control::stop_socket(home), "status").is_ok()
                && std::os::unix::net::UnixStream::connect(control::owner_socket(home)).is_ok()
        });
        daemon
    }

    pub(crate) fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    fn status(&self) -> Vec<Value> {
        let answer = control::request(&control::stop_socket(&self.home), "status").unwrap();
        answer["launches"].as_array().unwrap().clone()
    }

    pub(crate) fn launch(&self, id: &LaunchId) -> Value {
        self.status()
            .into_iter()
            .find(|l| l["launch"] == id.as_str())
            .unwrap_or_else(|| panic!("{id} not known to tomted"))
    }

    pub(crate) fn state(&self, id: &LaunchId) -> String {
        self.launch(id)["state"].as_str().unwrap().to_owned()
    }

    pub(crate) fn wait_state(&self, id: &LaunchId, want: &str) {
        let deadline = Instant::now() + SETTLE;
        loop {
            let state = self.state(id);
            if state == want {
                return;
            }
            assert!(Instant::now() < deadline, "{id}: {state}, expected {want}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Starts a Launch; blocks until it is `Running` (or the start fails).
    fn start_launch(&self, id: &LaunchId, script: &str) -> Value {
        start_request(&self.home, id, script)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_request(home: &Path, id: &LaunchId, script: &str) -> Value {
    let body = json!({
        "launch": id.as_str(),
        "attempt": format!("att-{id}"),
        "generation": GEN.0,
        "command": ["/bin/sh", "-c", script],
    });
    control::request(&control::owner_socket(home), &format!("start {body}")).unwrap()
}

/// Stops the test's scopes however the test ended.
pub(crate) struct Scopes(pub(crate) Vec<LaunchId>);

impl Drop for Scopes {
    fn drop(&mut self) {
        for id in &self.0 {
            let _ = Command::new("/usr/bin/systemctl")
                .args(["--user", "stop"])
                .arg(format!("tomte-launch-{id}-*.scope"))
                .status();
        }
    }
}

/// The scope unit `id` gets under the state home `home`.
fn unit(home: &Path, id: &LaunchId) -> String {
    format!("tomte-launch-{id}-{}.scope", state_home_tag(home).unwrap())
}

pub(crate) fn scope_active(id: &LaunchId) -> bool {
    Command::new("/usr/bin/systemctl")
        .args(["--user", "is-active", "--quiet"])
        .arg(format!("tomte-launch-{id}-*.scope"))
        .status()
        .unwrap()
        .success()
}

fn sock_dir(home: &Path, id: &LaunchId) -> PathBuf {
    home.join("launches").join(id.as_str()).join("sock")
}

fn read_token(home: &Path, id: &LaunchId) -> String {
    fs::read_to_string(sock_dir(home, id).join(TOKEN_FILE)).unwrap()
}

/// The broker's answer, or `unbound` once its socket was retired.
fn broker_call(home: &Path, id: &LaunchId, token: &str) -> String {
    broker::call(
        &sock_dir(home, id).join(BROKER_SOCKET),
        token,
        "op-after",
        "push",
    )
    .unwrap_or_else(|_| "unbound".into())
}

fn events(home: &Path, id: &LaunchId) -> Vec<String> {
    let db = rusqlite::Connection::open(home.join("tomte.db")).unwrap();
    let mut stmt = db
        .prepare("SELECT event FROM launch_events WHERE launch_id = ?1 ORDER BY seq")
        .unwrap();
    stmt.query_map([id.as_str()], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

pub(crate) fn db_state(home: &Path, id: &LaunchId) -> String {
    let db = rusqlite::Connection::open(home.join("tomte.db")).unwrap();
    db.query_row(
        "SELECT state FROM launches WHERE launch_id = ?1",
        [id.as_str()],
        |r| r.get(0),
    )
    .unwrap()
}

/// A `systemctl` that reports `unit` as `activating` forever, so the
/// restarted daemon can neither verify it live nor gone.
pub(crate) fn hiding_systemctl(dir: &Path, home: &Path, hidden: &LaunchId) -> PathBuf {
    let path = dir.join("systemctl-hiding");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\ncase \"$*\" in *show*{unit}*) \
             printf 'LoadState=loaded\\nActiveState=activating\\n'; exit 0;; esac\n\
             exec /usr/bin/systemctl \"$@\"\n",
            unit = unit(home, hidden)
        ),
    )
    .unwrap();
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    path
}

/// A `setsid` that records its pid in `ctl` and waits for `ctl/go`, so the
/// daemon has registered the Launch in SQLite but no scope exists yet.
pub(crate) fn pausing_setsid(ctl: &Path) -> PathBuf {
    fs::create_dir_all(ctl).unwrap();
    let path = ctl.join("setsid");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && exec /usr/bin/setsid \"$@\"\n\
             echo $$ > {ctl}/pid.$$\n\
             while [ ! -e {ctl}/go ]; do sleep 0.05; done\n\
             exec /usr/bin/setsid \"$@\"\n",
            ctl = ctl.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    path
}

/// The paused launcher spawning `id` (its argv names the Launch's unit).
fn launcher_of(ctl: &Path, id: &LaunchId) -> String {
    paused_pids(ctl)
        .into_iter()
        .find(|pid| {
            fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|argv| String::from_utf8_lossy(&argv).contains(id.as_str()))
        })
        .unwrap_or_else(|| panic!("no paused launcher for {id}"))
}

pub(crate) fn paused_pids(ctl: &Path) -> Vec<String> {
    fs::read_dir(ctl)
        .unwrap()
        .filter_map(|e| {
            let name = e.unwrap().file_name().into_string().unwrap();
            name.strip_prefix("pid.").map(str::to_owned)
        })
        .collect()
}

pub(crate) fn tool(name: &str, path: &Path) -> String {
    format!("{name}={}", path.display())
}

/// Scenario 8a: `tomted` is killed after the Launch registration committed
/// and before its scope exists. On restart the restart outcomes stay
/// distinct: a scope that never appeared is verified gone (`Failed(Crash)`),
/// but only once its launcher is gone too (one survives the daemon here and
/// keeps its Launch `Unreachable` until it exits);
/// a scope that did appear under the deterministic name (the window between
/// the helper's readiness and `ScopeSpawned`) is verified live but awaits
/// reauthorization with its token denied; an unidentifiable one stays
/// `Unreachable`, untouched, until the probe deadline fails it with an
/// incident. Catches a restart that treats registered-but-unspawned
/// Launches as running, authorizes a live scope, or declares an
/// unidentified one dead early.
#[test]
fn scenario_8a_restart_between_registration_and_spawn() {
    require_tier1();
    let tmp = TempDir::new("s8a");
    let repo = fixture_repo(tmp.path());
    let home = tmp.path().join("home");
    let ctl = tmp.path().join("ctl");
    let (gone, live, hidden, pending) = (
        launch_id("Ag"),
        launch_id("Al"),
        launch_id("Au"),
        launch_id("Ap"),
    );
    let _scopes = Scopes(vec![
        gone.clone(),
        live.clone(),
        hidden.clone(),
        pending.clone(),
    ]);

    let daemon = Daemon::start(
        &home,
        &repo,
        &["--tool".into(), tool("setsid", &pausing_setsid(&ctl))],
    );
    for id in [&gone, &live, &hidden, &pending] {
        let (home, id) = (home.clone(), id.clone());
        // Blocks in the paused spawn; dies with the daemon.
        thread::spawn(move || start_request(&home, &id, LONG_RUNNING));
    }
    wait_for("four paused spawns", SETTLE, || {
        paused_pids(&ctl).len() == 4
    });
    for id in [&gone, &live, &hidden, &pending] {
        assert_eq!(db_state(&home, id), "Preparing");
        assert!(events(&home, id).is_empty());
    }
    let live_token = read_token(&home, &live);
    daemon.kill();
    // The pending Launch's launcher outlives the daemon; the others die.
    let survivor = launcher_of(&ctl, &pending);
    for pid in paused_pids(&ctl) {
        if pid != survivor {
            let _ = Command::new("kill").args(["-9", &pid]).status();
        }
    }
    // The scope came up under its deterministic name while tomted was down.
    let mut stand_in = Command::new("/usr/bin/systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect", "--unit"])
        .arg(unit(&home, &live))
        .args(["--", "/usr/bin/sleep", "600"])
        .spawn()
        .unwrap();
    wait_for("stand-in scope", SETTLE, || scope_active(&live));

    let daemon = Daemon::start(
        &home,
        &repo,
        &[
            "--tool".into(),
            tool("systemctl", &hiding_systemctl(tmp.path(), &home, &hidden)),
            "--scope-probe-deadline-ms".into(),
            "6000".into(),
            "--reauthorization-deadline-ms".into(),
            "600000".into(),
        ],
    );
    daemon.wait_state(&gone, "Failed(Crash)");
    daemon.wait_state(&live, "AwaitingReauthorization(RestartWhilePreparing)");
    assert_eq!(daemon.state(&hidden), "Unreachable(RestartWhilePreparing)");
    // No unit, but its launcher could still create one: not gone.
    thread::sleep(Duration::from_secs(1));
    assert_eq!(daemon.state(&pending), "Unreachable(RestartWhilePreparing)");
    let _ = Command::new("kill").args(["-9", &survivor]).status();
    daemon.wait_state(&pending, "Failed(Crash)");
    assert_eq!(units_left(&pending), "");
    // Never authorized by this daemon, and restart rebinds no broker socket.
    assert_eq!(daemon.launch(&live)["fence"], "none");
    assert_eq!(broker_call(&home, &live, &live_token), "unbound");
    assert!(
        scope_active(&live),
        "a live scope was signalled before any stop"
    );

    daemon.wait_state(&hidden, "Failed(ReapUnconfirmed)");
    assert_eq!(
        daemon.launch(&hidden)["incidents"],
        json!(["ScopeUnconfirmed"])
    );
    assert_eq!(
        events(&home, &gone),
        ["DaemonRestarted", "ScopeConfirmedGone"]
    );
    assert_eq!(
        events(&home, &hidden),
        ["DaemonRestarted", "ProbeDeadlineExpired"]
    );

    // The owner stops the live one; it was never re-authorized.
    let out = Command::new(tomte_bin())
        .arg("--home")
        .arg(&home)
        .args(["stop", live.as_str()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    daemon.wait_state(&live, "Failed(Stopped)");
    assert!(!scope_active(&live));
    let _ = stand_in.wait();
    assert_eq!(
        events(&home, &live),
        [
            "DaemonRestarted",
            "ScopeConfirmedLive",
            "StopRequested",
            "ScopeReaped"
        ]
    );
}

/// Scenario 8b: `tomted` is killed while three Launches run. Before the
/// restart one scope is stopped by hand and one is made unidentifiable.
/// The restarted daemon gives distinct outcomes: verified gone is
/// `ExitedReportPending(ScopeGone)`; verified live is
/// `AwaitingReauthorization` with its old token denied, then fenced and
/// stopped at the reauthorization deadline; unidentifiable stays
/// `Unreachable` past several probes and ends `Failed(ReapUnconfirmed)`
/// with its real scope never signalled (no PID is adopted). Catches a
/// restart that re-admits old tokens, kills an unidentified process, or
/// settles on a timeout alone.
#[test]
fn scenario_8b_restart_during_steady_state() {
    require_tier1();
    let tmp = TempDir::new("s8b");
    let repo = fixture_repo(tmp.path());
    let home = tmp.path().join("home");
    let (gone, live, hidden) = (launch_id("Bg"), launch_id("Bl"), launch_id("Bu"));
    let _scopes = Scopes(vec![gone.clone(), live.clone(), hidden.clone()]);

    let daemon = Daemon::start(&home, &repo, &[]);
    let mut tokens = Vec::new();
    for id in [&gone, &live, &hidden] {
        let started = daemon.start_launch(id, LONG_RUNNING);
        assert_eq!(started["started"], id.as_str(), "{started}");
        assert_eq!(daemon.launch(id)["fence"], format!("authorized:{}", GEN.0));
        tokens.push(read_token(&home, id));
    }
    for id in [&gone, &live, &hidden] {
        let up = home.join("launches").join(id.as_str()).join("work/up");
        wait_for("launch up", SETTLE, || up.exists());
        assert_eq!(db_state(&home, id), "Running");
    }
    daemon.kill();
    for id in [&live, &hidden] {
        assert!(scope_active(id), "{id} died with the daemon");
    }
    let stopped = Command::new("/usr/bin/systemctl")
        .args(["--user", "stop"])
        .arg(unit(&home, &gone))
        .status()
        .unwrap();
    assert!(stopped.success());

    let started = Instant::now();
    let daemon = Daemon::start(
        &home,
        &repo,
        &[
            "--tool".into(),
            tool("systemctl", &hiding_systemctl(tmp.path(), &home, &hidden)),
            "--scope-probe-deadline-ms".into(),
            "8000".into(),
            "--reauthorization-deadline-ms".into(),
            "12000".into(),
        ],
    );
    daemon.wait_state(&gone, "ExitedReportPending(ScopeGone)");
    daemon.wait_state(&live, "AwaitingReauthorization(RestartWhileRunning)");
    // Several probes in, well before its deadline, the unidentifiable
    // Launch is neither live nor dead.
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "restart too slow to observe the probe window: {:?}",
        started.elapsed()
    );
    assert_eq!(daemon.state(&hidden), "Unreachable(RestartWhileRunning)");
    // Every pre-restart token is denied: restart rebinds no broker socket,
    // and no Launch is authorized by this daemon.
    for (id, token) in [&gone, &live, &hidden].into_iter().zip(&tokens) {
        assert_eq!(broker_call(&home, id, token), "unbound", "{id}");
        assert_ne!(daemon.launch(id)["fence"], format!("authorized:{}", GEN.0));
    }

    daemon.wait_state(&hidden, "Failed(ReapUnconfirmed)");
    assert_eq!(
        daemon.launch(&hidden)["incidents"],
        json!(["ScopeUnconfirmed"])
    );
    assert!(
        scope_active(&hidden),
        "the unidentified scope was signalled"
    );

    daemon.wait_state(&live, "Failed(NotReauthorized)");
    assert!(!scope_active(&live));
    assert_eq!(units_left(&live), "");
    assert_eq!(daemon.launch(&live)["fence"], format!("fenced:{}", GEN.0));
    assert_eq!(
        events(&home, &live),
        [
            "ScopeSpawned",
            "DaemonRestarted",
            "ScopeConfirmedLive",
            "ReauthorizationDeadlineExpired",
            "ScopeReaped"
        ]
    );
    assert_eq!(
        events(&home, &gone),
        ["ScopeSpawned", "DaemonRestarted", "ScopeConfirmedGone"]
    );
}

/// Scenario 11: with the SQLite writer locked (`BEGIN EXCLUSIVE` held
/// open), `tomte stop` still fences the token and reaps the scope, and
/// reports fenced, stopped and unknown outcomes; nothing is appended to
/// SQLite. Then `tomted` is killed with the stop recorded only in memory
/// and restarted: SQLite still says `Running`, the scope is verified gone,
/// and the pre-stop token stays denied. Catches a stop path that waits on
/// the writer, and a restart that trusts the stale `Running` row.
#[test]
fn scenario_11_stop_with_wedged_sqlite_then_restart() {
    require_tier1();
    let tmp = TempDir::new("s11");
    let repo = fixture_repo(tmp.path());
    let home = tmp.path().join("home");
    let id = launch_id("W");
    let _scopes = Scopes(vec![id.clone()]);

    let daemon = Daemon::start(&home, &repo, &[]);
    daemon.start_launch(&id, LONG_RUNNING);
    let up = home.join("launches").join(id.as_str()).join("work/up");
    wait_for("launch up", SETTLE, || up.exists());
    let token = read_token(&home, &id);
    assert_eq!(events(&home, &id), ["ScopeSpawned"]);

    let mut lock = rusqlite::Connection::open(home.join("tomte.db")).unwrap();
    let wedge = lock
        .transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)
        .unwrap();
    let started = Instant::now();
    let out = Command::new(tomte_bin())
        .arg("--home")
        .arg(&home)
        .args(["stop", id.as_str(), "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    let report = &answer["reports"][0];
    assert_eq!(report["fenced"], true, "{answer}");
    assert_eq!(report["scope"], "reaped", "{answer}");
    assert_eq!(report["outcomes_unknown"], json!([]), "{answer}");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    assert!(!scope_active(&id));
    assert_eq!(broker_call(&home, &id, &token), "unbound");
    assert_eq!(daemon.launch(&id)["fence"], format!("fenced:{}", GEN.0));
    // Give the writer time to try; it cannot get past the lock.
    thread::sleep(Duration::from_secs(1));
    let recorded: Vec<String> = wedge
        .prepare("SELECT event FROM launch_events WHERE launch_id = ?1 ORDER BY seq")
        .unwrap()
        .query_map([id.as_str()], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(recorded, ["ScopeSpawned"]);

    daemon.kill();
    drop(wedge);
    drop(lock);
    assert_eq!(db_state(&home, &id), "Running");

    let daemon = Daemon::start(&home, &repo, &[]);
    daemon.wait_state(&id, "ExitedReportPending(ScopeGone)");
    assert_eq!(daemon.launch(&id)["fence"], format!("fenced:{}", GEN.0));
    assert_eq!(broker_call(&home, &id, &token), "unbound");
    assert_eq!(
        events(&home, &id),
        ["ScopeSpawned", "DaemonRestarted", "ScopeConfirmedGone"]
    );
}

/// Major regression: `tomted` is killed while a stop is reaping a scope that
/// ignores SIGTERM. The restart replays `Reaping` + `DaemonRestarted` as the
/// terminal `Failed(ReapUnconfirmed)`; the Launch must stay known to the
/// stop path, its unit recorded, and `tomte stop` must still confirm the
/// scope gone. Catches a restart that drops terminal Launches whose scope
/// was never confirmed gone, leaving `tomte stop` to answer "unknown launch".
#[test]
fn reap_unconfirmed_launch_is_stoppable_after_restart() {
    require_tier1();
    let tmp = TempDir::new("s5r");
    let repo = fixture_repo(tmp.path());
    let home = tmp.path().join("home");
    let id = launch_id("R");
    let _scopes = Scopes(vec![id.clone()]);

    let daemon = Daemon::start(&home, &repo, &[]);
    daemon.start_launch(
        &id,
        "trap '' HUP TERM; touch /work/up; while :; do sleep 1; done",
    );
    let up = home.join("launches").join(id.as_str()).join("work/up");
    wait_for("launch up", SETTLE, || up.exists());
    let unit = daemon.launch(&id)["scope_unit"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(unit, self::unit(&home, &id));
    // The stop blocks in the SIGTERM grace; tomted dies under it.
    let mut stop = Command::new(tomte_bin())
        .arg("--home")
        .arg(&home)
        .args(["stop", id.as_str()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("StopRequested durable", SETTLE, || {
        events(&home, &id).iter().any(|e| e == "StopRequested")
    });
    daemon.kill();
    let _ = stop.wait();

    let daemon = Daemon::start(&home, &repo, &[]);
    assert_eq!(daemon.state(&id), "Failed(ReapUnconfirmed)");
    assert_eq!(daemon.launch(&id)["scope_unit"], unit.as_str());
    let out = Command::new(tomte_bin())
        .arg("--home")
        .arg(&home)
        .args(["stop", id.as_str(), "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    let report = &answer["reports"][0];
    assert_eq!(report["launch"], id.as_str(), "{answer}");
    assert_eq!(report["fenced"], true, "{answer}");
    assert!(
        report["scope"] == "reaped" || report["scope"] == "already-gone",
        "{answer}"
    );
    assert!(!scope_active(&id));
    assert_eq!(units_left(&id), "");
}
