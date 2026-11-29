//! Scenario 10 (supervisor fence): both races at the atomic ordering point,
//! with a real Launch calling its own broker socket from inside the sandbox.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use tomte_core::fence::FenceEntry;
use tomte_core::ids::{LaunchId, OpId};
use tomte_core::launch::{FailureReason, LaunchState};
use tomted::fence::DispatchPhase;
use tomted::supervisor::{ScopeStop, Supervisor};

use crate::common::*;

/// A Launch that makes one broker call with its own token, waits for the
/// reply, then stays alive.
const CALLER: &str = r"import socket, time
s = socket.socket(socket.AF_UNIX)
s.connect('/run/tomte/broker.sock')
s.sendall((open('/run/tomte/token').read().strip() + ' OP push\n').encode())
open('/work/reply', 'w').write(s.makefile().readline())
time.sleep(600)
";

fn caller(op: &str) -> Vec<String> {
    vec![
        "/usr/bin/python3".into(),
        "-I".into(),
        "-c".into(),
        CALLER.replace("OP", op),
    ]
}

const HOLD_WAIT: Duration = Duration::from_secs(30);

/// Scenario 10a, fence wins: the call is queued before the ordering point
/// (held in pre-dispatch work, where the journal write would wait on
/// SQLite) when the stop lands. The stop fences and reaps with no unknown
/// outcome; the released call is refused at the ordering point and nothing
/// is dispatched. Catches a gate checked only on entry, before the wait.
#[test]
fn scenario_10a_fence_wins_queued_call_is_refused() {
    require_tier1();
    let tmp = TempDir::new("s10a");
    let repo = fixture_repo(tmp.path());
    let broker = Arc::new(TestBroker {
        hold_prepare: Hold::armed(),
        ..TestBroker::default()
    });
    let sup = Supervisor::new(tools(), tmp.path().join("state"))
        .unwrap()
        .with_dispatcher(broker.clone());
    let id = launch_id("Fa");
    let command = caller("op-a");
    let argv: Vec<&str> = command.iter().map(String::as_str).collect();
    let launch = sup
        .prepare(spec(&id, &repo, &argv))
        .unwrap()
        .spawn()
        .unwrap();
    broker.hold_prepare.wait_entered(HOLD_WAIT);

    let report = sup.stop(&id).unwrap();
    assert!(report.fenced, "{report:?}");
    assert_eq!(report.scope, ScopeStop::Reaped, "{report:?}");
    assert!(report.outcomes_unknown.is_empty(), "{report:?}");
    assert_eq!(units_left(&id), "");

    broker.hold_prepare.release();
    wait_for("refusal at the ordering point", HOLD_WAIT, || {
        broker.calls().len() == 2
    });
    assert_eq!(
        broker.calls(),
        vec![
            format!("prepare {id} op-a"),
            format!("refused {id} op-a fenced"),
        ]
    );
    let out = launch.wait().unwrap();
    assert_eq!(
        out.launch.state(),
        LaunchState::Failed(FailureReason::Stopped)
    );
}

/// Scenario 10b, dispatch wins, and the call then ends ambiguously during
/// teardown: it crossed the ordering point and is still in its external call
/// when the stop lands, and times out while the scope is being reaped. The
/// stop fences and reaps the scope, and reports the call separately as an
/// unknown external outcome; it stays unknown (also to a second stop) until
/// an authoritative settle. Catches a stop that waits on the in-flight call,
/// takes its snapshot after the scope I/O, or treats a timed-out dispatch as
/// settled.
#[test]
fn scenario_10b_dispatch_wins_ambiguous_outcome_stays_unknown() {
    require_tier1();
    let tmp = TempDir::new("s10b");
    let repo = fixture_repo(tmp.path());
    let broker = Arc::new(TestBroker {
        hold_dispatch: Hold::armed(),
        ambiguous: true,
        ..TestBroker::default()
    });
    let sup = Supervisor::new(tools(), tmp.path().join("state"))
        .unwrap()
        .with_dispatcher(broker.clone());
    let id = launch_id("Fb");
    let command = caller("op-b");
    let argv: Vec<&str> = command.iter().map(String::as_str).collect();
    let launch = sup
        .prepare(spec(&id, &repo, &argv))
        .unwrap()
        .spawn()
        .unwrap();
    let token = token(&sup, &id);
    broker.hold_dispatch.wait_entered(HOLD_WAIT);

    // Time the call out while the stop is reaping: once the scope is
    // being stopped, before the report is built.
    let releaser = {
        let (broker, id) = (Arc::clone(&broker), id.clone());
        thread::spawn(move || {
            wait_for("scope stopping", HOLD_WAIT, || !scope_active(&id));
            broker.hold_dispatch.release();
        })
    };
    let report = sup.stop(&id).unwrap();
    releaser.join().unwrap();
    assert!(report.fenced, "{report:?}");
    assert_eq!(report.scope, ScopeStop::Reaped, "{report:?}");
    assert_eq!(report.outcomes_unknown, vec![OpId::new("op-b").unwrap()]);
    assert_eq!(units_left(&id), "");
    assert_broker_retired(&sup, &id, &token);

    wait_for("dispatch to time out", HOLD_WAIT, || {
        broker.calls().contains(&format!("timed-out {id} op-b"))
    });
    let unknown = sup.fences().in_flight(&id);
    assert_eq!(unknown.len(), 1, "{unknown:?}");
    assert_eq!(unknown[0].phase, DispatchPhase::OutcomeUnknown);
    assert_eq!(
        sup.stop(&id).unwrap().outcomes_unknown,
        vec![OpId::new("op-b").unwrap()]
    );
    assert!(sup.fences().settle(&id, &OpId::new("op-b").unwrap()));
    assert!(sup.stop(&id).unwrap().outcomes_unknown.is_empty());

    let out = launch.wait().unwrap();
    assert_eq!(
        out.launch.state(),
        LaunchState::Failed(FailureReason::Stopped)
    );
    assert_eq!(sup.fence_table().entry(&id), Some(FenceEntry::Fenced(GEN)));
}

fn scope_active(id: &LaunchId) -> bool {
    std::process::Command::new("/usr/bin/systemctl")
        .args(["--user", "is-active", "--quiet"])
        .arg(format!("tomte-launch-{id}-*.scope"))
        .status()
        .is_ok_and(|s| s.success())
}

/// Major regression: a stop that lands while the spawn is between durable
/// registration and scope creation (the launcher is running, no unit exists
/// yet) waits for the launcher instead of reporting `already-gone`, and no
/// scope can appear after the report. Catches a stop that trusts "unit
/// absent" while a pending spawn is still creating the scope.
#[test]
fn stop_during_pending_spawn_waits_for_the_launcher() {
    require_tier1();
    let tmp = TempDir::new("spawn");
    let repo = fixture_repo(tmp.path());
    let ctl = tmp.path().join("ctl");
    let mut tools = tools();
    tools.setsid = crate::restart::pausing_setsid(&ctl);
    let sup = Supervisor::new(tools, tmp.path().join("state")).unwrap();
    let id = launch_id("Ps");
    let prepared = sup
        .prepare(spec(&id, &repo, &["/bin/sh", "-c", "exec sleep 600"]))
        .unwrap();
    let spawner = thread::spawn(move || prepared.spawn().map(|_| ()));
    wait_for("paused launcher", HOLD_WAIT, || {
        crate::restart::paused_pids(&ctl).len() == 1
    });
    let pid = crate::restart::paused_pids(&ctl).remove(0);

    let report = sup.stop(&id).unwrap();
    assert!(report.fenced, "{report:?}");
    assert_eq!(report.scope, ScopeStop::Reaped, "{report:?}");
    // The launcher is dead (a zombie at most) when the stop returns.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    assert!(
        stat.is_empty() || stat.contains(") Z "),
        "launcher still running: {stat}"
    );
    // A launcher that survived the stop would create the scope now.
    std::fs::write(ctl.join("go"), "").unwrap();
    assert!(spawner.join().unwrap().is_err());
    thread::sleep(Duration::from_secs(1));
    assert_eq!(units_left(&id), "");
}
