//! Launch lifecycle and generation fencing: acceptance scenarios 8, 10 and 11,
//! and invariants over generated event sequences with restarts.

// Test helpers sit outside #[test] fns, where clippy's test allowances do not
// reach; AGENTS.md exempts tests from the panic and indexing rules.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod common;

use common::config;
use proptest::prelude::*;
use tomte_core::fence::{Admission, FenceRefusal, FenceTable};
use tomte_core::ids::{AttemptId, Generation, LaunchId};
use tomte_core::launch::{
    ExitRecord, FailureReason, Launch, LaunchEffect, LaunchEvent, LaunchRefusal, LaunchState,
    UnreachableOrigin,
};

const GEN: Generation = Generation(4);

fn registered() -> Launch {
    Launch::registered(
        LaunchId::new("ln-1").unwrap(),
        AttemptId::new("at-1").unwrap(),
        GEN,
    )
}

fn run(events: &[LaunchEvent]) -> (Launch, Vec<LaunchEffect>) {
    let mut launch = registered();
    let mut effects = Vec::new();
    for event in events {
        let step = launch.apply(*event).unwrap();
        effects.extend(step.effects);
        launch = step.launch;
    }
    (launch, effects)
}

use LaunchEvent as E;

// Scenario 8a: restart between registration and spawn, three distinct outcomes.
#[test]
fn restart_while_preparing_resolves_by_scope_probe_only() {
    let (gone, _) = run(&[E::DaemonRestarted, E::ScopeConfirmedGone]);
    assert_eq!(gone.state(), LaunchState::Failed(FailureReason::Crash));

    // Liveness alone grants nothing; only an explicit reauthorization does.
    let (live, effects) = run(&[E::DaemonRestarted, E::ScopeConfirmedLive]);
    assert_eq!(
        live.state(),
        LaunchState::AwaitingReauthorization(UnreachableOrigin::RestartWhilePreparing)
    );
    assert!(effects.is_empty());
    let (reauthorized, effects) = run(&[
        E::DaemonRestarted,
        E::ScopeConfirmedLive,
        E::OwnerReauthorized,
    ]);
    assert_eq!(reauthorized.state(), LaunchState::Running);
    assert_eq!(effects, vec![LaunchEffect::Authorize(GEN)]);

    let (unidentified, effects) = run(&[E::DaemonRestarted, E::ProbeDeadlineExpired]);
    assert_eq!(
        unidentified.state(),
        LaunchState::Failed(FailureReason::ReapUnconfirmed)
    );
    assert!(effects.contains(&LaunchEffect::Revoke(GEN)));
}

// Scenario 8b: steady-state restart; heartbeat timeouts never declare it dead.
#[test]
fn unreachable_is_never_declared_dead_by_heartbeat() {
    let (mut launch, _) = run(&[E::ScopeSpawned, E::DaemonRestarted]);
    for _ in 0..5 {
        launch = launch.apply(E::HeartbeatTimedOut).unwrap().launch;
        assert_eq!(
            launch.state(),
            LaunchState::Unreachable(UnreachableOrigin::RestartWhileRunning)
        );
    }
    let gone = launch.apply(E::ScopeConfirmedGone).unwrap().launch;
    assert_eq!(
        gone.state(),
        LaunchState::ExitedReportPending(ExitRecord::ScopeGone)
    );
}

// Scenario 10b / normal exit: capability is revoked before the scope is touched.
#[test]
fn stop_and_normal_exit_revoke_before_signal_or_reap() {
    let (stopped, effects) = run(&[E::ScopeSpawned, E::StopRequested, E::ScopeReaped]);
    assert_eq!(stopped.state(), LaunchState::Failed(FailureReason::Stopped));
    assert_eq!(
        effects,
        vec![
            LaunchEffect::Authorize(GEN),
            LaunchEffect::Revoke(GEN),
            LaunchEffect::SignalScope
        ]
    );

    let (done, effects) = run(&[
        E::ScopeSpawned,
        E::ProcessExited(0),
        E::ScopeReaped,
        E::ReportConsumed,
    ]);
    assert_eq!(done.state(), LaunchState::Completed);
    assert_eq!(
        effects,
        vec![
            LaunchEffect::Authorize(GEN),
            LaunchEffect::Revoke(GEN),
            LaunchEffect::ReapDescendants
        ]
    );
}

#[test]
fn missing_isolation_fails_closed_before_spawn() {
    let (failed, effects) = run(&[E::CapabilityProbeFailed]);
    assert_eq!(
        failed.state(),
        LaunchState::Failed(FailureReason::IsolationUnsupported)
    );
    assert!(effects.is_empty());
    assert_eq!(failed.apply(E::ScopeSpawned), Err(LaunchRefusal::Terminal));
}

// Scenario 11: a stop recorded only in memory survives restart, because the
// fresh table denies the old token by default.
#[test]
fn restart_denies_pre_restart_tokens_by_default() {
    let launch = LaunchId::new("ln-1").unwrap();
    let mut table = FenceTable::at_startup();
    table.authorize(&launch, GEN).unwrap();
    assert_eq!(table.admit(&launch, GEN), Admission::Admitted);
    assert_eq!(
        table.admit(&launch, Generation(3)),
        Admission::Refused(FenceRefusal::StaleGeneration)
    );
    table.fence(&launch, GEN);
    assert_eq!(table.authorize(&launch, GEN), Err(FenceRefusal::Fenced));

    let restarted = FenceTable::at_startup();
    assert_eq!(
        restarted.admit(&launch, GEN),
        Admission::Refused(FenceRefusal::NotAuthorized)
    );
}

// ADR-0002 §4 / scenario 11: a stop recorded only in memory (SQLite still
// says Running), then a restart, then a probe that finds the scope still live.
// The pre-stop token stays denied, and without reauthorization the scope is
// fenced and stopped.
#[test]
fn live_scope_after_memory_only_stop_stays_denied() {
    let id = LaunchId::new("ln-1").unwrap();
    let (running, effects) = run(&[E::ScopeSpawned]);
    let mut table = FenceTable::at_startup();
    for effect in effects {
        if let LaunchEffect::Authorize(g) = effect {
            table.authorize(&id, g).unwrap();
        }
    }
    // The in-memory stop fences the token; the durable record is not updated.
    table.fence(&id, GEN);
    assert_eq!(
        table.admit(&id, GEN),
        Admission::Refused(FenceRefusal::Fenced)
    );

    // Restart: the durable Launch is still Running, the table starts empty.
    let table = FenceTable::at_startup();
    let mut launch = running;
    let mut effects = Vec::new();
    for event in [E::DaemonRestarted, E::ScopeConfirmedLive] {
        let step = launch.apply(event).unwrap();
        effects.extend(step.effects);
        launch = step.launch;
    }
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, LaunchEffect::Authorize(_)))
    );
    assert_eq!(
        table.admit(&id, GEN),
        Admission::Refused(FenceRefusal::NotAuthorized)
    );

    let step = launch.apply(E::ReauthorizationDeadlineExpired).unwrap();
    assert_eq!(
        step.effects,
        vec![LaunchEffect::Revoke(GEN), LaunchEffect::SignalScope]
    );
    let stopped = step.launch.apply(E::ScopeReaped).unwrap().launch;
    assert_eq!(
        stopped.state(),
        LaunchState::Failed(FailureReason::NotReauthorized)
    );
}

fn any_event() -> impl Strategy<Value = LaunchEvent> {
    prop_oneof![
        Just(E::CapabilityProbeFailed),
        Just(E::SetupTimeout),
        Just(E::StopRequested),
        Just(E::DaemonRestarted),
        Just(E::ScopeSpawned),
        (-1i32..3).prop_map(E::ProcessExited),
        Just(E::ProgressTimeout),
        Just(E::HeartbeatTimedOut),
        Just(E::ScopeConfirmedLive),
        Just(E::OwnerReauthorized),
        Just(E::ReauthorizationDeadlineExpired),
        Just(E::ScopeConfirmedGone),
        Just(E::ProbeDeadlineExpired),
        Just(E::ScopeReaped),
        Just(E::ReapDeadlineExpired),
        Just(E::ReportConsumed),
        Just(E::ReportMissing),
        Just(E::ReportInvalid),
        Just(E::AckDeadlineExpired),
    ]
}

proptest! {
    #![proptest_config(config())]

    /// Over arbitrary event streams with restarts: the generation never
    /// changes, capability is held only while `Running`, revocation precedes
    /// any signal or reap, `Unreachable` fails only on its probe deadline, and
    /// `Completed` requires a consumed report.
    #[test]
    fn launch_keeps_fencing_invariants(events in proptest::collection::vec(any_event(), 0..40)) {
        let mut launch = registered();
        let mut table = FenceTable::at_startup();
        let id = launch.id().clone();
        for event in events {
            if event == E::DaemonRestarted {
                table = FenceTable::at_startup();
            }
            let Ok(step) = launch.apply(event) else { continue };
            prop_assert!(!launch.state().is_terminal());
            prop_assert_eq!(step.launch.generation(), GEN);

            let mut revoked = false;
            for effect in &step.effects {
                match effect {
                    LaunchEffect::Authorize(g) => {
                        prop_assert_eq!(*g, GEN);
                        // Only a fresh spawn or an explicit reauthorization grants.
                        prop_assert!(matches!(event, E::ScopeSpawned | E::OwnerReauthorized));
                        // The machine never reauthorizes a generation the
                        // table fenced in this daemon lifetime.
                        prop_assert!(table.authorize(&id, *g).is_ok());
                    }
                    LaunchEffect::Revoke(g) => {
                        revoked = true;
                        table.fence(&id, *g);
                    }
                    LaunchEffect::SignalScope | LaunchEffect::ReapDescendants => prop_assert!(revoked),
                    LaunchEffect::RaiseIncident(_) => {}
                }
            }

            if table.admit(&id, GEN) == Admission::Admitted {
                prop_assert_eq!(step.launch.state(), LaunchState::Running);
            }
            if matches!(launch.state(), LaunchState::Unreachable(_)) && step.launch.state().is_terminal() {
                prop_assert!(matches!(event, E::ProbeDeadlineExpired | E::ScopeConfirmedGone));
            }
            // A heartbeat timeout alone never changes the lifecycle.
            if event == E::HeartbeatTimedOut {
                prop_assert_eq!(step.launch.state(), launch.state());
            }
            if step.launch.state() == LaunchState::Running && launch.state() != LaunchState::Running {
                prop_assert!(matches!(event, E::ScopeSpawned | E::OwnerReauthorized));
            }
            if step.launch.state() == LaunchState::Completed {
                prop_assert!(matches!(launch.state(), LaunchState::ExitedReportPending(_)));
                prop_assert_eq!(event, E::ReportConsumed);
            }
            launch = step.launch;
        }
    }

    /// Admission implies an authorization at that exact generation since the
    /// last restart and no fence since.
    #[test]
    fn fence_admits_only_authorized_unfenced_generation(
        ops in proptest::collection::vec((0u8..4, 0u8..2, 1u64..3), 0..40)
    ) {
        let launches = [LaunchId::new("a").unwrap(), LaunchId::new("b").unwrap()];
        let mut table = FenceTable::at_startup();
        let mut authorized: Vec<(LaunchId, Generation)> = Vec::new();
        let mut fenced: Vec<LaunchId> = Vec::new();
        for (op, which, g) in ops {
            let launch = &launches[usize::from(which)];
            let generation = Generation(g);
            match op {
                0 => {
                    table = FenceTable::at_startup();
                    authorized.clear();
                    fenced.clear();
                }
                1 => {
                    if table.authorize(launch, generation).is_ok() {
                        authorized.push((launch.clone(), generation));
                    }
                }
                2 => {
                    table.fence(launch, generation);
                    fenced.push(launch.clone());
                }
                _ => {
                    if table.admit(launch, generation) == Admission::Admitted {
                        prop_assert!(authorized.contains(&(launch.clone(), generation)));
                        prop_assert!(!fenced.contains(launch));
                    }
                }
            }
        }
    }
}

/// Catches Launch ids that would break the scope unit name or hostname,
/// traverse out of the attach directory, or be read as a `bwrap` or
/// `systemd-run` flag.
#[test]
fn launch_ids_must_be_unit_safe() {
    let longest = "x".repeat(tomte_core::launch::MAX_LAUNCH_ID_LEN);
    for good in ["a", "L-1_b", longest.as_str()] {
        assert!(
            tomte_core::launch::launch_id_is_unit_safe(&LaunchId::new(good).unwrap()),
            "{good:?}"
        );
    }
    let too_long = format!("{longest}x");
    for bad in [
        "",
        "-a",
        "a b",
        "a/b",
        "..",
        "a.scope",
        "--unit",
        "é",
        too_long.as_str(),
    ] {
        // Refused as an identifier already, or as a unit name.
        assert!(
            LaunchId::new(bad).is_err_and(|_| matches!(bad, "" | "a b"))
                || !tomte_core::launch::launch_id_is_unit_safe(&LaunchId::new(bad).unwrap()),
            "{bad:?}"
        );
    }
}

/// Two state homes on one host using the same Launch id get different
/// scope units, so one daemon can never probe or stop the other's Launch;
/// the same home always derives the same unit.
#[test]
fn scope_units_are_unique_per_state_home() {
    use tomte_core::launch::{home_tag, scope_unit};
    let id = LaunchId::new("L1").unwrap();
    let (a, b) = (
        home_tag(b"/home/o/.local/state/tomte"),
        home_tag(b"/srv/tomte"),
    );
    assert_ne!(scope_unit(&id, &a), scope_unit(&id, &b));
    assert_eq!(
        scope_unit(&id, &a),
        scope_unit(&id, &home_tag(b"/home/o/.local/state/tomte"))
    );
    assert_eq!(a.len(), 16);
}
