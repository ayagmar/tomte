//! `tomte why`: the explanation tree names the blocking entities in a stable
//! order, and each blocker's wake condition or owner action.

// Test helpers sit outside #[test] fns, where clippy's test allowances do not
// reach; AGENTS.md exempts tests from the panic and indexing rules.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod common;

use common::*;
use tomte_core::attempt::{Attempt, AttemptEvent, AttemptView};
use tomte_core::change::Change;
use tomte_core::fence::Admission;
use tomte_core::ids::{AttemptId, Generation, LaunchId, Quiescence};
use tomte_core::intent::{Intent, IntentEvent, Observation};
use tomte_core::launch::{Launch, LaunchEvent};
use tomte_core::why::{Entity, OwnerAction, Wake};

fn timed_out(op: &str, target: tomte_core::intent::IntentTarget) -> Intent {
    intent(op, target)
        .apply(&IntentEvent::Dispatch(Admission::Admitted))
        .unwrap()
        .apply(&IntentEvent::TimedOut)
        .unwrap()
}

fn awaiting_reconciliation() -> (Attempt, Vec<Launch>, Vec<Intent>, Change) {
    let launch = Launch::registered(LaunchId::new("ln-1"), AttemptId::new("at-1"), Generation(2))
        .apply(LaunchEvent::ScopeSpawned)
        .unwrap()
        .launch
        .apply(LaunchEvent::DaemonRestarted)
        .unwrap()
        .launch;
    // Insertion order is the reverse of op-id order on purpose.
    let diverged = timed_out("op-b-push", push_target())
        .apply(&IntentEvent::Observed(Observation::Ref {
            value: at(OID_EXT),
            local_child: Quiescence::Confirmed,
        }))
        .unwrap();
    let intents = vec![diverged, timed_out("op-a-pr", pr_target())];
    let change = Change::drafting();
    let launches = vec![launch];
    let view = AttemptView {
        launches: &launches,
        intents: &intents,
        change: &change,
    };
    let attempt = Attempt::new(AttemptId::new("at-1"))
        .apply(AttemptEvent::IntentAmbiguous, &view)
        .unwrap()
        .attempt;
    (attempt, launches, intents, change)
}

// Scenario 4 and 8 explanations, and a stable rendering for the CLI.
#[test]
fn why_tree_is_ordered_and_names_every_wake() {
    let (attempt, launches, intents, change) = awaiting_reconciliation();
    let view = AttemptView {
        launches: &launches,
        intents: &intents,
        change: &change,
    };
    let why = attempt.why(&view);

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
      wakes on: scope probe deadline, then park for owner (30s)
      wakes on: owner stops it
"
    );
    assert_eq!(why.render(), expected);
}

#[test]
fn settled_entities_name_no_wake() {
    let applied = intent("op-1", git_ref_target())
        .apply(&IntentEvent::Dispatch(Admission::Admitted))
        .unwrap()
        .apply(&IntentEvent::Observed(Observation::Ref {
            value: at(OID1),
            local_child: Quiescence::Confirmed,
        }))
        .unwrap();
    let why = applied.why();
    assert!(why.wake.is_empty());
    assert!(why.render().contains("settled: nothing further wakes it"));
}
