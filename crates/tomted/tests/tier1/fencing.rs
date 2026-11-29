//! Scenario 10 (supervisor fence): both races at the atomic ordering point,
//! with a real Launch calling its own broker socket from inside the sandbox.

use std::sync::Arc;
use std::time::Duration;

use tomte_core::fence::FenceEntry;
use tomte_core::ids::OpId;
use tomte_core::launch::{FailureReason, LaunchState};
use tomted::broker;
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

/// Scenario 10b, dispatch wins: the call crossed the ordering point and is
/// still in its external call when the stop lands. The stop still fences
/// and reaps the scope, and reports the call separately as an unknown
/// external outcome; once fenced, the same token is refused. Catches a stop
/// that waits on the in-flight call, or reports it as settled.
#[test]
fn scenario_10b_dispatch_wins_stop_reports_outcome_unknown() {
    require_tier1();
    let tmp = TempDir::new("s10b");
    let repo = fixture_repo(tmp.path());
    let broker = Arc::new(TestBroker {
        hold_dispatch: Hold::armed(),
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

    let report = sup.stop(&id).unwrap();
    assert!(report.fenced, "{report:?}");
    assert_eq!(report.scope, ScopeStop::Reaped, "{report:?}");
    assert_eq!(report.outcomes_unknown, vec![OpId::new("op-b")]);
    assert_eq!(units_left(&id), "");
    assert_eq!(
        broker::call(&sup.broker_socket(&id), &token, "op-c", "push").unwrap(),
        "refused fenced"
    );

    broker.hold_dispatch.release();
    wait_for("in-flight call to finish", HOLD_WAIT, || {
        sup.fences().in_flight(&id).is_empty()
    });
    assert_eq!(
        broker.calls(),
        vec![format!("dispatch {id} op-b"), format!("prepare {id} op-b")]
    );
    let out = launch.wait().unwrap();
    assert_eq!(
        out.launch.state(),
        LaunchState::Failed(FailureReason::Stopped)
    );
    assert_eq!(sup.fence_table().entry(&id), Some(FenceEntry::Fenced(GEN)));
}
