//! `tomte why`: the explanation tree names the blocking entities in a stable
//! order, and each blocker's wake condition or owner action.

// Test helpers sit outside #[test] fns, where clippy's test allowances do not
// reach; AGENTS.md exempts tests from the panic and indexing rules.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod common;

use common::*;
use tomte_core::attempt::{
    Attempt, AttemptEffect, AttemptEvent, AttemptState, AttemptView, ParkReason,
};
use tomte_core::change::Change;
use tomte_core::fence::{Admission, FenceRefusal, FenceTable};
use tomte_core::ids::{AttemptId, Generation, LaunchId, Quiescence};
use tomte_core::intent::{Intent, IntentEvent, IntentRefusal, IntentTarget, Observation, PrLookup};
use tomte_core::launch::{FailureReason, Launch, LaunchEffect, LaunchEvent, LaunchState};
use tomte_core::why::{Entity, OwnerAction, Wake};

fn timed_out(op: &str, target: IntentTarget) -> Intent {
    intent(op, target)
        .apply(&IntentEvent::Dispatch(Admission::Admitted))
        .unwrap()
        .apply(&IntentEvent::TimedOut)
        .unwrap()
}

fn view<'a>(launches: &'a [Launch], intents: &'a [Intent], change: &'a Change) -> AttemptView<'a> {
    AttemptView {
        review_round: None,
        launches,
        intents,
        change,
    }
}

fn awaiting_reconciliation() -> (Attempt, Vec<Launch>, Vec<Intent>, Change) {
    let launch = Launch::registered(
        LaunchId::new("ln-1").unwrap(),
        AttemptId::new("at-1").unwrap(),
        Generation(2),
    )
    .apply(LaunchEvent::ScopeSpawned)
    .unwrap()
    .launch
    .apply(LaunchEvent::DaemonRestarted)
    .unwrap()
    .launch;
    // Insertion order is the reverse of op-id order on purpose.
    let diverged = observe(
        &timed_out("op-b-push", push_target()),
        Observation::Ref {
            value: at(OID_EXT),
            local_child: Quiescence::Confirmed,
        },
    )
    .unwrap();
    let intents = vec![diverged, timed_out("op-a-pr", pr_target())];
    let change = Change::drafting();
    let launches = vec![launch];
    let attempt = Attempt::new(AttemptId::new("at-1").unwrap())
        .apply(
            AttemptEvent::IntentAmbiguous,
            &view(&launches, &intents, &change),
        )
        .unwrap()
        .attempt;
    (attempt, launches, intents, change)
}

// Scenario 4 and 8 explanations, and a stable rendering for the CLI.
#[test]
fn why_tree_is_ordered_and_names_every_wake() {
    let (attempt, launches, intents, change) = awaiting_reconciliation();
    let why = attempt.why(&view(&launches, &intents, &change));

    let order: Vec<&Entity> = why.blocked_by.iter().map(|w| &w.entity).collect();
    assert!(
        matches!(order.as_slice(), [Entity::Intent(a), Entity::Intent(b), Entity::Launch(_)]
        if a.as_str() == "op-a-pr" && b.as_str() == "op-b-push")
    );
    assert_eq!(
        why.blocked_by[1].wake,
        vec![Wake::Owner(OwnerAction::ResolveIntent(
            intents[0].op_id().clone()
        ))]
    );

    let ext = oid(OID_EXT);
    let expected = format!(
        "\
attempt at-1 is AwaitingReconciliation
  because: an owned intent's outcome is unknown; blind retry is blocked
  next: reconciler
  wakes on: every owned intent is settled
  wakes on: every owned launch is terminal
  wakes on: the change records the created PR
  blocked by:
    intent op-a-pr is OutcomeUnknown
      because: outcome unknown because the dispatch timed out; 0 of 3 inconclusive probes used; timed out is not failed
      next: authoritative reconciler
      wakes on: next authoritative probe (3 inconclusive probes left)
    intent op-b-push is OutcomeUnknown
      because: UnexpectedRefDivergence: ref observed at {ext}, neither the expected old nor new value; Tomte refuses to overwrite it
      next: owner
      wakes on: owner resolves intent op-b-push as applied or not applied, with a rationale
    launch ln-1 is Unreachable
      because: scope status unconfirmed because the daemon restarted while it was running; capability denied; a heartbeat timeout alone never declares it dead
      next: startup reconciler
      wakes on: deterministic scope probe answers live or gone
      wakes on: scope probe deadline, then Failed(ReapUnconfirmed) with an incident for the owner (30s)
      wakes on: owner stops it
"
    );
    assert_eq!(why.render(), expected);
}

// Scenario 2: while the CAS child may still run, the ref observation is
// refused, and why says the child's exit is what unblocks it.
#[test]
fn unknown_local_mutation_waits_for_its_child() {
    let unknown = timed_out("op-1", git_ref_target());
    let early = IntentEvent::ObservationTaken {
        probe: tomte_core::ids::ProbeSeq(1),
        observation: Observation::Ref {
            value: at(OID0),
            local_child: Quiescence::NotConfirmed,
        },
    };
    assert_eq!(
        unknown.apply(&early),
        Err(IntentRefusal::LocalChildNotQuiescent)
    );
    let wake = unknown.why().wake;
    assert_eq!(wake.first(), Some(&Wake::LocalChildExited));
    assert!(wake.contains(&Wake::ReconcileProbe { remaining: 3 }));
    // A PR creation has no local child to wait for.
    assert!(
        !timed_out("op-2", pr_target())
            .why()
            .wake
            .contains(&Wake::LocalChildExited)
    );
}

// A budget-parked intent is woken by the owner or by a late conclusive lookup.
#[test]
fn budget_parked_intent_also_wakes_on_a_conclusive_observation() {
    let parked = (0..3).fold(timed_out("op-1", pr_target()), |i, _| {
        observe(&i, Observation::Pr(PrLookup::NoMatch)).unwrap()
    });
    assert_eq!(
        parked.why().wake,
        vec![
            Wake::Owner(OwnerAction::ResolveIntent(parked.op_id().clone())),
            Wake::ConclusiveObservation,
        ]
    );
}

// Scenario 10: the stop wins against a dispatch already in flight. The scope is
// revoked and reaped, the external push is OutcomeUnknown, a new dispatch by
// the fenced generation is refused, and why names the unknown intent.
#[test]
fn stop_during_dispatch_explains_the_unknown_push() {
    let id = LaunchId::new("ln-1").unwrap();
    let generation = Generation(2);
    let mut table = FenceTable::at_startup();
    let spawned = Launch::registered(id.clone(), AttemptId::new("at-1").unwrap(), generation)
        .apply(LaunchEvent::ScopeSpawned)
        .unwrap();
    assert_eq!(spawned.effects, vec![LaunchEffect::Authorize(generation)]);
    table.authorize(&id, generation).unwrap();

    // The push was admitted before the stop.
    assert_eq!(table.admit(&id, generation), Admission::Admitted);
    let push = intent("op-push", push_target())
        .apply(&IntentEvent::Dispatch(Admission::Admitted))
        .unwrap();

    // The owner parks the Attempt while its Launch runs; parking stops it.
    let change = Change::drafting();
    let running = [spawned.launch.clone()];
    let parking = Attempt::new(AttemptId::new("at-1").unwrap())
        .apply(
            AttemptEvent::OwnerParked,
            &view(&running, std::slice::from_ref(&push), &change),
        )
        .unwrap();
    assert_eq!(parking.effects, vec![AttemptEffect::StopLaunch(id.clone())]);

    let stopping = spawned.launch.apply(LaunchEvent::StopRequested).unwrap();
    assert_eq!(
        stopping.effects,
        vec![LaunchEffect::Revoke(generation), LaunchEffect::SignalScope]
    );
    table.fence(&id, generation);
    let stopped = stopping
        .launch
        .apply(LaunchEvent::ScopeReaped)
        .unwrap()
        .launch;
    assert_eq!(stopped.state(), LaunchState::Failed(FailureReason::Stopped));

    let push = push.apply(&IntentEvent::TimedOut).unwrap();
    assert_eq!(
        table.admit(&id, generation),
        Admission::Refused(FenceRefusal::Fenced)
    );

    let launches = [stopped];
    let intents = [push];
    let attempt = parking
        .attempt
        .apply(
            AttemptEvent::AllLaunchesTerminal,
            &view(&launches, &intents, &change),
        )
        .unwrap()
        .attempt;
    assert_eq!(
        *attempt.state(),
        AttemptState::Parked(ParkReason::OwnerParked)
    );

    let why = attempt.why(&view(&launches, &intents, &change));
    let blockers: Vec<&Entity> = why.blocked_by.iter().map(|w| &w.entity).collect();
    assert!(matches!(blockers.as_slice(), [Entity::Intent(op)] if op.as_str() == "op-push"));
    assert_eq!(why.blocked_by[0].state, "OutcomeUnknown");
    let launch_why = launches[0].why().render();
    assert!(
        launch_why.contains("failed: stopped by request; capability revoked or never granted, and the scope is empty"),
        "{launch_why}"
    );
}

#[test]
fn settled_entities_name_no_wake() {
    let applied = observe(
        &intent("op-1", git_ref_target())
            .apply(&IntentEvent::Dispatch(Admission::Admitted))
            .unwrap(),
        Observation::Ref {
            value: at(OID1),
            local_child: Quiescence::Confirmed,
        },
    )
    .unwrap();
    let why = applied.why();
    assert!(why.wake.is_empty());
    assert!(why.render().contains("settled: nothing further wakes it"));
}
