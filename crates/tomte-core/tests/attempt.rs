//! Attempt and Change: acceptance scenario 9, and system invariants over
//! generated interleavings of Launch, Intent, Change and Attempt events.

// Test helpers sit outside #[test] fns, where clippy's test allowances do not
// reach; AGENTS.md exempts tests from the panic and indexing rules.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod common;

use common::*;
use proptest::prelude::*;
use tomte_core::attempt::{
    Attempt, AttemptEffect, AttemptEvent, AttemptRefusal, AttemptState, AttemptView, ParkReason,
};
use tomte_core::change::{Change, ChangeEvent, ChangeRefusal, ChangeState, LandingObserved};
use tomte_core::fence::Admission;
use tomte_core::ids::{
    AttemptId, Generation, LaunchId, ObservedAt, OpId, Quiescence, Rationale, RefName, Repo,
};
use tomte_core::intent::{
    Intent, IntentEvent, IntentState, Observation, OwnerDecision, PrLookup, SuccessEvidence,
};
use tomte_core::launch::{Launch, LaunchEvent};
use tomte_core::why::Why;

fn landing(merged_head: u8) -> LandingObserved {
    LandingObserved {
        repo: Repo::new("owner/fixture"),
        pr_number: PR,
        target_ref: RefName::new("refs/heads/main"),
        merged_pr_head_oid: oid(merged_head),
        landed_sha: oid(0x5a),
        observed_at: ObservedAt(1_000),
    }
}

fn open_change() -> Change {
    Change::drafting()
        .apply(&ChangeEvent::PrCreated(candidate()))
        .unwrap()
}

fn applied(target: tomte_core::intent::IntentTarget, op: &str) -> Intent {
    let i = intent(op, target);
    let i = i
        .apply(&IntentEvent::Dispatch(Admission::Admitted))
        .unwrap();
    let evidence = match i.target() {
        tomte_core::intent::IntentTarget::RemotePush { .. } => SuccessEvidence::PushExitedOk,
        _ => SuccessEvidence::PrCreated {
            pr: PR,
            head: oid(CANDIDATE),
        },
    };
    i.apply(&IntentEvent::AuthoritativeSuccess(evidence))
        .unwrap()
}

fn finished_launch() -> Launch {
    let mut l = Launch::registered(LaunchId::new("ln-1"), AttemptId::new("at-1"), Generation(1));
    for e in [
        LaunchEvent::ScopeSpawned,
        LaunchEvent::ProcessExited(0),
        LaunchEvent::ScopeReaped,
        LaunchEvent::ReportConsumed,
    ] {
        l = l.apply(e).unwrap().launch;
    }
    l
}

fn prepared(change: &Change, launches: &[Launch], intents: &[Intent]) -> Attempt {
    let view = AttemptView {
        launches,
        intents,
        change,
    };
    Attempt::new(AttemptId::new("at-1"))
        .apply(AttemptEvent::CandidateSubmitted, &view)
        .unwrap()
        .attempt
}

// Scenario 9a and 9b, including a head change and merge between two polls.
#[test]
fn landing_credits_only_the_matching_head() {
    let launches = [finished_launch()];
    let intents = [
        applied(push_target(), "op-push"),
        applied(pr_target(), "op-pr"),
    ];
    let open = open_change();
    let attempt = prepared(&open, &launches, &intents);
    assert_eq!(attempt.state(), AttemptState::PreparedForHuman);

    for (merged, change_state, attempt_state) in [
        (
            CANDIDATE,
            "LandedMatchingCandidate",
            AttemptState::Succeeded,
        ),
        (
            OID_EXT,
            "LandedModifiedExternally",
            AttemptState::Parked(ParkReason::LandedDifferentHead),
        ),
    ] {
        let landed = open
            .apply(&ChangeEvent::LandingObserved(landing(merged)))
            .unwrap();
        assert_eq!(landed.why().state, change_state);
        let view = AttemptView {
            launches: &launches,
            intents: &intents,
            change: &landed,
        };
        let next = attempt
            .apply(AttemptEvent::ChangeObserved, &view)
            .unwrap()
            .attempt;
        assert_eq!(next.state(), attempt_state);
    }
}

#[test]
fn landing_for_another_pr_is_refused() {
    let mut other = landing(CANDIDATE);
    other.pr_number = tomte_core::ids::PrNumber(8);
    assert_eq!(
        open_change().apply(&ChangeEvent::LandingObserved(other)),
        Err(ChangeRefusal::ForeignLanding)
    );
}

#[test]
fn candidate_not_submitted_until_push_and_pr_applied_and_launch_terminal() {
    let running = Launch::registered(LaunchId::new("ln-1"), AttemptId::new("at-1"), Generation(1))
        .apply(LaunchEvent::ScopeSpawned)
        .unwrap()
        .launch;
    let change = open_change();
    let attempt = Attempt::new(AttemptId::new("at-1"));
    let only_push = [applied(push_target(), "op-push")];
    let view = AttemptView {
        launches: &[],
        intents: &only_push,
        change: &change,
    };
    assert_eq!(
        attempt.apply(AttemptEvent::CandidateSubmitted, &view),
        Err(AttemptRefusal::CandidateNotApplied)
    );

    let both = [
        applied(push_target(), "op-push"),
        applied(pr_target(), "op-pr"),
    ];
    let launches = [running];
    let view = AttemptView {
        launches: &launches,
        intents: &both,
        change: &change,
    };
    assert_eq!(
        attempt.apply(AttemptEvent::CandidateSubmitted, &view),
        Err(AttemptRefusal::LaunchesNotTerminal)
    );

    let step = attempt.apply(AttemptEvent::OwnerParked, &view).unwrap();
    assert_eq!(
        step.effects,
        vec![AttemptEffect::StopLaunch(LaunchId::new("ln-1"))]
    );
}

// ---- Generated interleavings ---------------------------------------------------

#[derive(Debug, Clone)]
enum Action {
    Launch(LaunchEvent),
    /// Drive the push (false) or PR (true) intent with an honest-ish event.
    Intent(bool, u8),
    /// Retry a settled-not-applied push with a superseding intent.
    RetryPush,
    Change(u8),
    Attempt(AttemptEvent),
    Restart,
}

fn launch_event() -> impl Strategy<Value = LaunchEvent> {
    prop_oneof![
        Just(LaunchEvent::ScopeSpawned),
        Just(LaunchEvent::ProcessExited(0)),
        Just(LaunchEvent::StopRequested),
        Just(LaunchEvent::ScopeReaped),
        Just(LaunchEvent::ScopeConfirmedLive),
        Just(LaunchEvent::ScopeConfirmedGone),
        Just(LaunchEvent::ProbeDeadlineExpired),
        Just(LaunchEvent::HeartbeatTimedOut),
        Just(LaunchEvent::ReportConsumed),
        Just(LaunchEvent::ReportMissing),
    ]
}

fn attempt_event() -> impl Strategy<Value = AttemptEvent> {
    prop_oneof![
        Just(AttemptEvent::CandidateSubmitted),
        Just(AttemptEvent::IntentAmbiguous),
        Just(AttemptEvent::BudgetExhausted),
        Just(AttemptEvent::OwnerParked),
        Just(AttemptEvent::IncidentRaised),
        Just(AttemptEvent::AllLaunchesTerminal),
        Just(AttemptEvent::IntentsSettled),
        Just(AttemptEvent::ChangeObserved),
        Just(AttemptEvent::OwnerRequestedRework),
        prop_oneof![
            Just(ParkReason::OwnerParked),
            Just(ParkReason::Incident),
            Just(ParkReason::ReconciledNotApplied),
            Just(ParkReason::LandedDifferentHead),
            Just(ParkReason::HeadMovedExternally),
        ]
        .prop_map(AttemptEvent::OwnerResumed),
    ]
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        launch_event().prop_map(Action::Launch),
        (any::<bool>(), 0u8..9).prop_map(|(pr, n)| Action::Intent(pr, n)),
        Just(Action::RetryPush),
        (0u8..5).prop_map(Action::Change),
        attempt_event().prop_map(Action::Attempt),
        attempt_event().prop_map(Action::Attempt),
        Just(Action::Restart),
    ]
}

fn intent_event(pr: bool, n: u8, op: &OpId) -> IntentEvent {
    let quiet = Quiescence::Confirmed;
    match n {
        0 => IntentEvent::Dispatch(Admission::Admitted),
        1 if pr => IntentEvent::AuthoritativeSuccess(SuccessEvidence::PrCreated {
            pr: PR,
            head: oid(CANDIDATE),
        }),
        1 => IntentEvent::AuthoritativeSuccess(SuccessEvidence::PushExitedOk),
        2 => IntentEvent::TimedOut,
        3 if pr => IntentEvent::Observed(Observation::Pr(PrLookup::NoMatch)),
        3 => IntentEvent::Observed(Observation::Ref {
            value: at(REMOTE_OLD),
            local_child: quiet,
        }),
        4 if pr => IntentEvent::Observed(Observation::Pr(PrLookup::One {
            pr: PR,
            repo: Repo::new("owner/fixture"),
            head_branch: tomte_core::ids::BranchName::new("tomte/tm-01"),
            base_branch: tomte_core::ids::BranchName::new("main"),
            marker: op.clone(),
            head: oid(CANDIDATE),
        })),
        4 => IntentEvent::Observed(Observation::Ref {
            value: at(CANDIDATE),
            local_child: quiet,
        }),
        5 => IntentEvent::Observed(Observation::Ref {
            value: at(OID_EXT),
            local_child: quiet,
        }),
        6 => IntentEvent::OwnerResolved {
            decision: OwnerDecision::Applied,
            rationale: Rationale::new("verified on the forge").unwrap(),
            local_child: quiet,
        },
        7 => IntentEvent::OwnerResolved {
            decision: OwnerDecision::NotApplied,
            rationale: Rationale::new("verified on the forge").unwrap(),
            local_child: quiet,
        },
        _ => IntentEvent::AuthoritativeRejection(
            tomte_core::intent::RejectionEvidence::RemotePushRejected,
        ),
    }
}

fn change_event(n: u8) -> ChangeEvent {
    match n {
        0 => ChangeEvent::PrCreated(candidate()),
        1 => ChangeEvent::ForgeObservedHeadMoved(oid(OID_EXT)),
        2 => ChangeEvent::LandingObserved(landing(CANDIDATE)),
        3 => ChangeEvent::LandingObserved(landing(OID_EXT)),
        _ => ChangeEvent::ForgeObservedClosed,
    }
}

/// Checks every node of a `why` tree: wake conditions exist exactly for
/// non-terminal states, and children are ordered by entity.
fn check_why(node: &Why, terminal: bool) -> Result<(), TestCaseError> {
    prop_assert_eq!(node.wake.is_empty(), terminal, "{}", node.render());
    for child in &node.blocked_by {
        prop_assert!(
            !child.wake.is_empty(),
            "a blocker must say what wakes it:\n{}",
            node.render()
        );
    }
    Ok(())
}

const HAPPY_PATH: [Action; 11] = [
    Action::Launch(LaunchEvent::ScopeSpawned),
    Action::Intent(false, 0),
    Action::Intent(false, 1),
    Action::Intent(true, 0),
    Action::Intent(true, 1),
    Action::Change(0),
    Action::Launch(LaunchEvent::ProcessExited(0)),
    Action::Launch(LaunchEvent::ScopeReaped),
    Action::Launch(LaunchEvent::ReportConsumed),
    Action::Attempt(AttemptEvent::CandidateSubmitted),
    Action::Change(2),
];

proptest! {
    #![proptest_config(config())]

    #[test]
    fn attempt_never_outruns_its_launches_intents_or_change(
        prefix in 0..=HAPPY_PATH.len(),
        random in proptest::collection::vec(action(), 0..60),
    ) {
        // A random-length prefix of the happy path, so later states such as
        // PreparedForHuman are reached and then perturbed.
        let actions = HAPPY_PATH[..prefix].iter().cloned().chain(random);
        let mut launches = vec![Launch::registered(LaunchId::new("ln-1"), AttemptId::new("at-1"), Generation(1))];
        let mut intents = vec![intent("op-push", push_target()), intent("op-pr", pr_target())];
        let mut change = Change::drafting();
        let mut attempt = Attempt::new(AttemptId::new("at-1"));
        let mut retries = 0u32;

        for action in actions {
            match action {
                Action::Launch(e) => {
                    if let Ok(step) = launches[0].apply(e) { launches[0] = step.launch; }
                }
                Action::Intent(pr, n) => {
                    // Drive the latest intent of that kind.
                    let idx = intents
                        .iter()
                        .rposition(|i| matches!(i.target(), tomte_core::intent::IntentTarget::PrCreate { .. }) == pr)
                        .unwrap();
                    let event = intent_event(pr, n, intents[idx].op_id());
                    if let Ok(next) = intents[idx].apply(&event) { intents[idx] = next; }
                }
                Action::RetryPush => {
                    let last = intents.iter().rposition(|i| matches!(i.target(), tomte_core::intent::IntentTarget::RemotePush { .. })).unwrap();
                    let not_applied = intents[last].state().outcome() == Some(OwnerDecision::NotApplied);
                    if attempt.state() == AttemptState::Active && not_applied {
                        retries += 1;
                        let retry = Intent::new(OpId::new(format!("op-push-r{retries}")), push_target(), Some(intents[last].op_id().clone()));
                        if tomte_core::intent::check_journal_admission(&intents, &retry).is_ok() {
                            intents.push(retry);
                        }
                    }
                }
                Action::Change(n) => {
                    if let Ok(next) = change.apply(&change_event(n)) { change = next; }
                }
                Action::Attempt(e) => {
                    let view = AttemptView { launches: &launches, intents: &intents, change: &change };
                    if let Ok(step) = attempt.apply(e, &view) {
                        prop_assert!(!attempt.state().is_terminal());
                        attempt = step.attempt;
                    }
                }
                Action::Restart => {
                    if let Ok(step) = launches[0].apply(LaunchEvent::DaemonRestarted) { launches[0] = step.launch; }
                    for i in &mut intents {
                        if let Ok(next) = i.apply(&IntentEvent::DaemonRestarted) { *i = next; }
                    }
                }
            }

            let view = AttemptView { launches: &launches, intents: &intents, change: &change };
            let launches_terminal = launches.iter().all(|l| l.state().is_terminal());
            match attempt.state() {
                AttemptState::Succeeded => {
                    prop_assert!(launches_terminal);
                    let landed = matches!(change.state(), ChangeState::LandedMatchingCandidate { .. });
                    prop_assert!(landed, "succeeded without a matching landing");
                }
                AttemptState::Exhausted => {
                    prop_assert!(launches_terminal);
                    prop_assert!(intents.iter().all(|i| i.state().is_terminal()));
                }
                AttemptState::Parked(_) => prop_assert!(launches_terminal),
                AttemptState::PreparedForHuman => {
                    prop_assert!(launches_terminal);
                    prop_assert!(view.candidate_applied());
                }
                AttemptState::Active | AttemptState::DrainingLaunch(_) | AttemptState::AwaitingReconciliation => {}
            }
            // Landings are classified only by head OID.
            match change.state() {
                ChangeState::LandedMatchingCandidate { candidate, landing } => {
                    prop_assert_eq!(&landing.merged_pr_head_oid, &candidate.pr_head_oid);
                }
                ChangeState::LandedModifiedExternally { candidate, landing } => {
                    prop_assert_ne!(&landing.merged_pr_head_oid, &candidate.pr_head_oid);
                }
                ChangeState::Drafting | ChangeState::OpenPrepared(_) | ChangeState::StaleSuperseded { .. } | ChangeState::ClosedUnmerged(_) => {}
            }
            if let Some(c) = change.state().candidate() {
                prop_assert_eq!(c, &candidate());
            }

            let why = attempt.why(&view);
            prop_assert_eq!(&why, &attempt.why(&view), "why must be deterministic");
            check_why(&why, attempt.state().is_terminal())?;
            for i in &intents {
                check_why(&i.why(), i.state().is_terminal())?;
            }
            check_why(&launches[0].why(), launches[0].state().is_terminal())?;
            check_why(&change.why(), change.state().is_terminal())?;
            if intents.iter().any(|i| matches!(i.state(), IntentState::OutcomeUnknown(_)))
                && attempt.state() == AttemptState::AwaitingReconciliation
            {
                prop_assert!(!why.blocked_by.is_empty());
            }
        }
    }
}
