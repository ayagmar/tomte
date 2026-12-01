//! Durable `heavy`/`browser` resource permits (ADR-0003 §4) against real
//! `tomted serve` processes and Tier-1 scopes: capacity enforced at
//! registration, a failed spawn releasing its reservation, and a restart
//! keeping the permits of adopted-live and `ReapUnconfirmed` scopes, and
//! refusing all admission while one is unprobed, until each scope is
//! confirmed gone.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use tomte_core::ids::LaunchId;
use tomte_core::schedule::Resource;
use tomted::control;
use tomted::supervisor::{LaunchError, Supervisor};

use crate::common::*;
use crate::restart::{
    Daemon, LONG_RUNNING, SETTLE, Scopes, db_state, hiding_systemctl, scope_active, tool,
};

fn start(home: &Path, id: &LaunchId, resources: &[&str]) -> Value {
    let body = json!({
        "launch": id.as_str(),
        "attempt": format!("att-{id}"),
        "generation": GEN.0,
        "command": ["/bin/sh", "-c", LONG_RUNNING],
        "resources": resources,
    });
    control::request(&control::owner_socket(home), &format!("start {body}")).unwrap()
}

fn started(home: &Path, id: &LaunchId, resources: &[&str]) {
    let answer = start(home, id, resources);
    assert_eq!(answer["started"], id.as_str(), "{answer}");
}

/// A start of a fresh Launch `tag` is refused with `why` in the error, and
/// nothing of it was registered, reserved or spawned. (A refused Launch
/// keeps its prepared workspace, so its id is not reused.)
fn refused(home: &Path, tag: &str, resources: &[&str], why: &str) {
    let id = &launch_id(tag);
    let answer = start(home, id, resources);
    let error = answer["error"].as_str().unwrap_or_default();
    assert!(error.contains(why), "{id}: expected {why:?}, got {answer}");
    assert_eq!(launch_rows(home, id), 0, "{id} registered");
    assert_eq!(permit(home, id), None, "{id} reserved");
    assert!(!scope_active(id), "{id} spawned");
}

fn db(home: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(home.join("tomte.db")).unwrap()
}

fn launch_rows(home: &Path, id: &LaunchId) -> i64 {
    db(home)
        .query_row(
            "SELECT count(*) FROM launches WHERE launch_id = ?1",
            [id.as_str()],
            |r| r.get(0),
        )
        .unwrap()
}

/// The permit row: its state and whether it awaits a post-restart probe.
fn permit(home: &Path, id: &LaunchId) -> Option<(String, bool)> {
    use rusqlite::OptionalExtension as _;
    db(home)
        .query_row(
            "SELECT state, awaiting_probe FROM resource_permits WHERE launch_id = ?1",
            [id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .unwrap()
}

fn wait_permit(home: &Path, id: &LaunchId, state: &str, awaiting: bool) {
    wait_for(&format!("{id} permit {state}/{awaiting}"), SETTLE, || {
        permit(home, id) == Some((state.to_owned(), awaiting))
    });
}

fn stop(home: &Path, id: &LaunchId) {
    let out = Command::new(tomte_bin())
        .arg("--home")
        .arg(home)
        .args(["stop", id.as_str()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{id}: {out:?}");
}

/// A `setsid` whose launch always fails before the scope exists, as a
/// `bwrap` that cannot set up its namespaces would.
fn failing_setsid(dir: &Path) -> PathBuf {
    let path = dir.join("setsid-failing");
    fs::write(
        &path,
        "#!/bin/sh\n[ \"$1\" = --version ] && exec /usr/bin/setsid \"$@\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    path
}

/// Catches a second `heavy` or `browser` Launch admitted while the first
/// holds the permit, a refused start that still registered or spawned, a
/// class blocking the other, and a permit not released by a confirmed reap.
#[test]
fn capacity_one_refuses_a_second_launch_until_the_first_is_reaped() {
    require_tier1();
    let tmp = TempDir::new("pcap");
    let repo = fixture_repo(tmp.path());
    let home = tmp.path().join("home");
    let (h1, h2, b1, b2) = (
        launch_id("Ph1"),
        launch_id("Ph2"),
        launch_id("Pb1"),
        launch_id("Pb2"),
    );
    let _scopes = Scopes(vec![h1.clone(), h2.clone(), b1.clone(), b2.clone()]);
    let daemon = Daemon::start(
        &home,
        &repo,
        &[
            "--heavy-permits".into(),
            "1".into(),
            "--browser-permits".into(),
            "1".into(),
        ],
    );

    started(&home, &h1, &["heavy"]);
    // `ScopeSpawned` reaches SQLite after the start answers.
    wait_permit(&home, &h1, "live", false);
    refused(&home, "h2", &["heavy"], "capacity");
    started(&home, &b1, &["browser"]);
    refused(&home, "b2", &["browser"], "capacity");
    refused(&home, "b2", &["heavy", "browser"], "capacity");

    stop(&home, &h1);
    daemon.wait_state(&h1, "Failed(Stopped)");
    wait_permit(&home, &h1, "gone", false);
    started(&home, &h2, &["heavy"]);
    // The browser permit is still held.
    refused(&home, "b2", &["browser"], "capacity");
    stop(&home, &b1);
    wait_permit(&home, &b1, "gone", false);
    started(&home, &b2, &["browser"]);
    for id in [&h2, &b2] {
        stop(&home, id);
        wait_permit(&home, id, "gone", false);
    }
}

/// Catches a spawn failure after durable registration that leaks its
/// reservation: the sandbox never comes up, the scope is confirmed absent,
/// and the permit is released at once, so the next `heavy` Launch fails for
/// its own reason, not for capacity, and a healthy daemon admits one.
#[test]
fn spawn_failure_before_the_scope_releases_the_reservation() {
    require_tier1();
    let tmp = TempDir::new("pfail");
    let repo = fixture_repo(tmp.path());
    let home = tmp.path().join("home");
    let (a, b, c) = (launch_id("Pfa"), launch_id("Pfb"), launch_id("Pfc"));
    let _scopes = Scopes(vec![a.clone(), b.clone(), c.clone()]);

    let daemon = Daemon::start(
        &home,
        &repo,
        &[
            "--heavy-permits".into(),
            "1".into(),
            "--tool".into(),
            tool("setsid", &failing_setsid(tmp.path())),
        ],
    );
    for id in [&a, &b] {
        let answer = start(&home, id, &["heavy"]);
        let error = answer["error"].as_str().unwrap_or_default();
        assert!(error.contains("before readiness"), "{answer}");
        assert!(!error.contains("capacity"), "{answer}");
        // The journal commits after the start answers.
        wait_for("setup failure journaled", SETTLE, || {
            db_state(&home, id) == "Failed(IsolationUnsupported)"
        });
        wait_permit(&home, id, "gone", false);
    }
    daemon.kill();
    let _daemon = Daemon::start(&home, &repo, &["--heavy-permits".into(), "1".into()]);
    started(&home, &c, &["heavy"]);
    stop(&home, &c);
    wait_permit(&home, &c, "gone", false);
}

/// A crash with a `heavy` scope running and a `browser` scope that the
/// restarted daemon cannot identify. Catches a restart that rebuilds
/// permits from memory (forgetting the live scopes), admits any Launch
/// while a scope's occupancy is unknown, releases a permit on the probe
/// deadline or a reap timeout (`ReapUnconfirmed`), or never releases the
/// permit of a terminal scope once a stop confirms it gone.
#[test]
fn restart_preserves_occupancy_until_each_scope_is_confirmed_gone() {
    require_tier1();
    let tmp = TempDir::new("prst");
    let repo = fixture_repo(tmp.path());
    let home = tmp.path().join("home");
    let (live, hidden, heavy, browser, plain) = (
        launch_id("Prl"),
        launch_id("Pru"),
        launch_id("Prh"),
        launch_id("Prb"),
        launch_id("Prp"),
    );
    let _scopes = Scopes(vec![
        live.clone(),
        hidden.clone(),
        heavy.clone(),
        browser.clone(),
        plain.clone(),
    ]);
    let capacity = [
        "--heavy-permits".to_owned(),
        "1".into(),
        "--browser-permits".into(),
        "1".into(),
        "--reauthorization-deadline-ms".into(),
        "600000".into(),
    ];

    let daemon = Daemon::start(&home, &repo, &capacity);
    started(&home, &live, &["heavy"]);
    started(&home, &hidden, &["browser"]);
    for id in [&live, &hidden] {
        let up = home.join("launches").join(id.as_str()).join("work/up");
        wait_for("launch up", SETTLE, || up.exists());
    }
    daemon.kill();
    assert!(scope_active(&live) && scope_active(&hidden));

    // The hidden scope is unidentifiable to this daemon: it fails
    // `ReapUnconfirmed` and keeps its permit, unprobed.
    let mut args = capacity.to_vec();
    args.extend([
        "--tool".into(),
        tool("systemctl", &hiding_systemctl(tmp.path(), &home, &hidden)),
        "--scope-probe-deadline-ms".into(),
        "3000".into(),
    ]);
    let daemon = Daemon::start(&home, &repo, &args);
    daemon.wait_state(&live, "AwaitingReauthorization(RestartWhileRunning)");
    wait_permit(&home, &live, "adopted", false);
    refused(&home, "plain", &[], "occupancy is unknown");
    daemon.wait_state(&hidden, "Failed(ReapUnconfirmed)");
    // The probe deadline released nothing: still held, still unprobed.
    assert_eq!(permit(&home, &hidden), Some(("adopted".into(), true)));
    refused(&home, "plain", &[], "occupancy is unknown");
    daemon.kill();

    // A daemon that can see the hidden scope confirms it live: occupancy
    // is known again, but both permits are still held.
    let daemon = Daemon::start(&home, &repo, &capacity);
    daemon.wait_state(&live, "AwaitingReauthorization(RestartWhileRunning)");
    wait_permit(&home, &live, "adopted", false);
    wait_permit(&home, &hidden, "adopted", false);
    assert_eq!(daemon.state(&hidden), "Failed(ReapUnconfirmed)");
    refused(&home, "heavy", &["heavy"], "capacity");
    refused(&home, "browser", &["browser"], "capacity");
    started(&home, &plain, &[]);
    assert_eq!(permit(&home, &plain), None);

    // Only the stop's confirmed reap releases each permit.
    stop(&home, &hidden);
    assert!(!scope_active(&hidden));
    wait_permit(&home, &hidden, "gone", false);
    started(&home, &browser, &["browser"]);
    refused(&home, "heavy", &["heavy"], "capacity");
    stop(&home, &live);
    daemon.wait_state(&live, "Failed(Stopped)");
    wait_permit(&home, &live, "gone", false);
    started(&home, &heavy, &["heavy"]);
    for id in [&heavy, &browser, &plain] {
        stop(&home, id);
    }
}

/// Catches a supervisor without a journal running a Launch that asked for
/// a permit nothing could record: the spawn is refused and the command
/// never runs.
#[test]
fn unjournaled_supervisor_refuses_resource_permits() {
    require_tier1();
    let tmp = TempDir::new("pnoj");
    let repo = fixture_repo(tmp.path());
    let sup = Supervisor::new(tools(), tmp.path().join("state")).unwrap();
    let id = launch_id("Pnj");
    let marker = sup.launch_dirs(&id).work.join("spawned");
    let err = sup
        .prepare(spec(&id, &repo, &["/usr/bin/touch", "/work/spawned"]))
        .unwrap()
        .with_resources([Resource::Heavy])
        .spawn()
        .unwrap_err();
    assert!(matches!(err, LaunchError::Unregistered(_)), "{err}");
    assert!(!marker.exists(), "command ran");
    assert_eq!(units_left(&id), "");
    assert_eq!(sup.fence_table().entry(&id), None, "authorized");
}

/// Catches a dropped `RunningLaunch` whose cleanup releases the permit but
/// leaves the durable Launch `Running`, so the permit and the Launch
/// disagree and a successor's publication stays blocked: the drop settles
/// the Launch through stop and reap (`Failed(Stopped)`), the permit is
/// released by that reap, and the next heavy Launch is admitted at
/// capacity 1.
#[test]
fn dropped_running_launch_settles_before_its_permit_is_released() {
    require_tier1();
    let tmp = TempDir::new("pdrop");
    let repo = fixture_repo(tmp.path());
    let home = tmp.path().join("home");
    let (dropped, next) = (launch_id("Pdd"), launch_id("Pdn"));
    let _scopes = Scopes(vec![dropped.clone(), next.clone()]);
    let daemon = tomted::daemon::Daemon::start(tomted::daemon::DaemonConfig {
        dashboard: None,
        home: home.clone(),
        repo: repo.clone(),
        tools: tools(),
        deadlines: tomted::reconcile::Deadlines::default(),
        forge: None,
        runtime: None,
        raw_recording: tomte_core::record::RawRecording::Disabled,
        observe_interval: std::time::Duration::from_secs(60),
        permits: tomted::store::PermitCapacity::DEFAULT,
    })
    .unwrap();
    let sup = daemon.supervisor();
    let running = sup
        .prepare(spec(&dropped, &repo, &["/bin/sh", "-c", LONG_RUNNING]))
        .unwrap()
        .with_resources([Resource::Heavy])
        .spawn()
        .unwrap();
    wait_permit(&home, &dropped, "live", false);
    drop(running);
    assert!(!scope_active(&dropped));

    let id = dropped.clone();
    let settled = daemon
        .ask(move |engine| Ok(engine.launch(&id)?.map(|l| l.state())))
        .unwrap();
    assert_eq!(
        settled,
        Some(tomte_core::launch::LaunchState::Failed(
            tomte_core::launch::FailureReason::Stopped
        ))
    );
    assert_eq!(db_state(&home, &dropped), "Failed(Stopped)");
    assert_eq!(permit(&home, &dropped), Some(("gone".into(), false)));

    let next_launch = sup
        .prepare(spec(&next, &repo, &["/bin/sh", "-c", LONG_RUNNING]))
        .unwrap()
        .with_resources([Resource::Heavy])
        .spawn()
        .unwrap();
    let outcome = next_launch.stop().unwrap();
    assert_eq!(
        outcome.launch.state(),
        tomte_core::launch::LaunchState::Failed(tomte_core::launch::FailureReason::Stopped)
    );
    let id = next.clone();
    daemon
        .ask(move |engine| Ok(engine.launch(&id)?.map(|l| l.state())))
        .unwrap();
    assert_eq!(permit(&home, &next), Some(("gone".into(), false)));
}
