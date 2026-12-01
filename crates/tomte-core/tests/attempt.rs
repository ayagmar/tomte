//! Attempt and Change: acceptance scenario 9, candidate binding, and system
//! invariants over generated interleavings of Launch, Intent, Change and
//! Attempt events.

// Test helpers sit outside #[test] fns, where clippy's test allowances do not
// reach; AGENTS.md exempts tests from the panic and indexing rules.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod common;

use common::*;
use proptest::prelude::*;
use tomte_core::attempt::{
    Attempt, AttemptEffect, AttemptEvent, AttemptRefusal, AttemptState, AttemptView, BindingError,
    CandidateIntent, DrainTarget, ParkReason,
};
use tomte_core::change::{
    CandidateEvaluated, Change, ChangeEvent, ChangeRefusal, ChangeState, LandingObserved,
};
use tomte_core::fence::Admission;
use tomte_core::ids::{
    AttemptId, BranchName, Generation, LaunchId, ObservedAt, OpId, PrNumber, Quiescence, Rationale,
    RefName, Remote, Repo,
};
use tomte_core::intent::{
    AppliedBasis, Intent, IntentEvent, IntentState, IntentTarget, Observation, OwnerDecision,
    OwnerEvidence, PrLookup, RejectionEvidence, SuccessEvidence, check_journal_admission,
};
use tomte_core::launch::{Launch, LaunchEvent};
use tomte_core::why::{Wake, Why};

const OTHER_PR: PrNumber = PrNumber(8);

fn landing(merged_head: u8) -> LandingObserved {
    LandingObserved {
        repo: Repo::new("owner/fixture").unwrap(),
        pr_number: PR,
        target_ref: RefName::new("refs/heads/main").unwrap(),
        merged_pr_head_oid: oid(merged_head),
        landed_sha: oid(0x5a),
        human_merger: true,
        observed_at: ObservedAt(1_000),
    }
}

fn change_with(candidate: CandidateEvaluated) -> Change {
    Change::drafting()
        .apply(&ChangeEvent::PrCreated(candidate))
        .unwrap()
}

fn open_change() -> Change {
    change_with(candidate())
}

fn push_with(head: u8, repo: &str) -> IntentTarget {
    IntentTarget::RemotePush {
        remote: Remote::new("origin").unwrap(),
        repo: Repo::new(repo).unwrap(),
        branch: BranchName::new("tomte/tm-01").unwrap(),
        expected_remote_old: at(REMOTE_OLD),
        candidate: oid(head),
    }
}

fn push_for(head: u8) -> IntentTarget {
    push_with(head, "owner/fixture")
}

fn dispatched(op: &str, target: IntentTarget) -> Intent {
    intent(op, target)
        .apply(&IntentEvent::Dispatch(Admission::Admitted))
        .unwrap()
}

fn applied(target: IntentTarget, op: &str) -> Intent {
    let i = dispatched(op, target);
    let evidence = match i.target() {
        IntentTarget::RemotePush { .. } => SuccessEvidence::PushExitedOk,
        _ => pr_created(PR, oid(CANDIDATE)),
    };
    i.apply(&IntentEvent::AuthoritativeSuccess(evidence))
        .unwrap()
}

fn launch() -> Launch {
    Launch::registered(
        LaunchId::new("ln-1").unwrap(),
        AttemptId::new("at-1").unwrap(),
        Generation(1),
    )
}

fn finished_launch() -> Launch {
    [
        LaunchEvent::ScopeSpawned,
        LaunchEvent::ProcessExited(0),
        LaunchEvent::ScopeReaped,
        LaunchEvent::ReportConsumed,
    ]
    .into_iter()
    .fold(launch(), |l, e| l.apply(e).unwrap().launch)
}

fn view<'a>(launches: &'a [Launch], intents: &'a [Intent], change: &'a Change) -> AttemptView<'a> {
    AttemptView {
        review_round: None,
        launches,
        intents,
        change,
    }
}

fn submit(intents: &[Intent], change: &Change) -> Result<AttemptState, AttemptRefusal> {
    let launches = [finished_launch()];
    Attempt::new(AttemptId::new("at-1").unwrap())
        .apply(
            AttemptEvent::CandidateSubmitted,
            &view(&launches, intents, change),
        )
        .map(|s| s.attempt.state().clone())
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
    let attempt = Attempt::new(AttemptId::new("at-1").unwrap())
        .apply(
            AttemptEvent::CandidateSubmitted,
            &view(&launches, &intents, &open),
        )
        .unwrap()
        .attempt;
    assert_eq!(*attempt.state(), AttemptState::PreparedForHuman(prepared()));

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
        let next = attempt
            .apply(
                AttemptEvent::ChangeObserved,
                &view(&launches, &intents, &landed),
            )
            .unwrap()
            .attempt;
        assert_eq!(*next.state(), attempt_state);
    }
}

// Review finding: a PR retargeted to another base and merged there at the
// prepared head is not the evaluated landing.
#[test]
fn landing_on_another_ref_is_not_credited() {
    let mut retargeted = landing(CANDIDATE);
    retargeted.target_ref = RefName::new("refs/heads/release").unwrap();
    let landed = open_change()
        .apply(&ChangeEvent::LandingObserved(retargeted))
        .unwrap();
    assert_eq!(landed.why().state, "LandedModifiedExternally");
}

#[test]
fn landing_for_another_pr_is_refused() {
    let mut other = landing(CANDIDATE);
    other.pr_number = OTHER_PR;
    assert_eq!(
        open_change().apply(&ChangeEvent::LandingObserved(other)),
        Err(ChangeRefusal::ForeignLanding)
    );
}

// Review finding: the Attempt must not prepare a candidate its broker never
// submitted. One candidate OID, branch, repo and PR binds push, PR and Change.
#[test]
fn candidate_must_bind_push_pr_and_change() {
    let push = applied(push_target(), "op-push");
    let pr = applied(pr_target(), "op-pr");
    let bound = [push.clone(), pr.clone()];
    assert_eq!(
        submit(&bound, &open_change()),
        Ok(AttemptState::PreparedForHuman(prepared()))
    );

    let refused = |intents: &[Intent], change: &Change| match submit(intents, change) {
        Err(AttemptRefusal::CandidateNotBound(e)) => e,
        other => panic!("expected a binding refusal, got {other:?}"),
    };
    assert_eq!(
        refused(&bound, &Change::drafting()),
        BindingError::ChangeDrafting
    );
    assert_eq!(
        refused(std::slice::from_ref(&push), &open_change()),
        BindingError::Missing(CandidateIntent::Pr)
    );
    assert_eq!(
        refused(
            &[applied(push_for(OID_EXT), "op-push"), pr.clone()],
            &open_change()
        ),
        BindingError::IntentsDisagree
    );
    let mut other_pr = candidate();
    other_pr.pr_number = OTHER_PR;
    assert_eq!(
        refused(&bound, &change_with(other_pr)),
        BindingError::ChangeDisagrees
    );
    let mut other_head = candidate();
    other_head.pr_head_oid = oid(OID_EXT);
    assert_eq!(
        refused(&bound, &change_with(other_head)),
        BindingError::ChangeDisagrees
    );
    // The push went to a remote that is not the PR's repository.
    assert_eq!(
        refused(
            &[
                applied(push_with(CANDIDATE, "someone/fork"), "op-push"),
                pr.clone()
            ],
            &open_change()
        ),
        BindingError::IntentsDisagree
    );
    // Two push chains, neither superseding the other.
    let second_push = applied(push_target(), "op-push-2");
    assert_eq!(
        refused(&[push, second_push, pr], &open_change()),
        BindingError::Ambiguous(CandidateIntent::Push)
    );
}

#[test]
fn launch_must_be_terminal_and_parking_stops_it() {
    let running = launch().apply(LaunchEvent::ScopeSpawned).unwrap().launch;
    let change = open_change();
    let both = [
        applied(push_target(), "op-push"),
        applied(pr_target(), "op-pr"),
    ];
    let launches = [running];
    let attempt = Attempt::new(AttemptId::new("at-1").unwrap());
    let v = view(&launches, &both, &change);
    assert_eq!(
        attempt.apply(AttemptEvent::CandidateSubmitted, &v),
        Err(AttemptRefusal::LaunchesNotTerminal)
    );
    let step = attempt.apply(AttemptEvent::OwnerParked, &v).unwrap();
    assert_eq!(
        step.effects,
        vec![AttemptEffect::StopLaunch(LaunchId::new("ln-1").unwrap())]
    );
}

fn timed_out_push() -> Intent {
    dispatched("op-push", push_target())
        .apply(&IntentEvent::TimedOut)
        .unwrap()
}

fn ambiguous(launches: &[Launch], intents: &[Intent], change: &Change) -> Attempt {
    Attempt::new(AttemptId::new("at-1").unwrap())
        .apply(
            AttemptEvent::IntentAmbiguous,
            &view(launches, intents, change),
        )
        .unwrap()
        .attempt
}

// Review finding: intents settling before the last Launch ends must not strand
// the Attempt; either dependency arriving last re-evaluates the joint guard.
#[test]
fn reconciliation_exits_in_either_arrival_order() {
    let running = [launch().apply(LaunchEvent::ScopeSpawned).unwrap().launch];
    let finished = [finished_launch()];
    let change = open_change();
    let unknown = [timed_out_push(), applied(pr_target(), "op-pr")];
    let attempt = ambiguous(&running, &unknown, &change);
    let settled = [
        observe(
            &unknown[0],
            Observation::Ref {
                value: at(CANDIDATE),
                local_child: Quiescence::Confirmed,
            },
        )
        .unwrap(),
        unknown[1].clone(),
    ];

    // Intents first, launch last.
    assert_eq!(
        attempt.apply(
            AttemptEvent::IntentsSettled,
            &view(&running, &settled, &change)
        ),
        Err(AttemptRefusal::LaunchesNotTerminal)
    );
    let a = attempt
        .apply(
            AttemptEvent::AllLaunchesTerminal,
            &view(&finished, &settled, &change),
        )
        .unwrap();
    assert_eq!(
        *a.attempt.state(),
        AttemptState::PreparedForHuman(prepared())
    );

    // Launch first, intents last.
    assert_eq!(
        attempt.apply(
            AttemptEvent::AllLaunchesTerminal,
            &view(&finished, &unknown, &change)
        ),
        Err(AttemptRefusal::IntentsUnresolved)
    );
    let b = attempt
        .apply(
            AttemptEvent::IntentsSettled,
            &view(&finished, &settled, &change),
        )
        .unwrap();
    assert_eq!(
        *b.attempt.state(),
        AttemptState::PreparedForHuman(prepared())
    );
}

#[test]
fn draining_for_exhaustion_exits_in_either_arrival_order() {
    let running = [launch().apply(LaunchEvent::ScopeSpawned).unwrap().launch];
    let finished = [finished_launch()];
    let change = Change::drafting();
    let unknown = [timed_out_push()];
    let draining = Attempt::new(AttemptId::new("at-1").unwrap())
        .apply(
            AttemptEvent::BudgetExhausted,
            &view(&running, &unknown, &change),
        )
        .unwrap()
        .attempt;
    assert_eq!(
        *draining.state(),
        AttemptState::DrainingLaunch(DrainTarget::Exhausted)
    );
    assert_eq!(
        draining.apply(
            AttemptEvent::AllLaunchesTerminal,
            &view(&finished, &unknown, &change)
        ),
        Err(AttemptRefusal::IntentsUnresolved)
    );
    let settled = [dispatched("op-push", push_target())
        .apply(&IntentEvent::AuthoritativeRejection(
            RejectionEvidence::RemotePushRejected,
        ))
        .unwrap()];
    for event in [
        AttemptEvent::AllLaunchesTerminal,
        AttemptEvent::IntentsSettled,
    ] {
        let done = draining
            .apply(event, &view(&finished, &settled, &change))
            .unwrap();
        assert_eq!(*done.attempt.state(), AttemptState::Exhausted);
    }
}

// The reconciliation exit to Parked: the push never settles as applied, the
// owner resolves it as not applied, and no PR intent was ever journaled.
#[test]
fn reconciliation_parks_when_the_candidate_was_not_applied() {
    let finished = [finished_launch()];
    let change = Change::drafting();
    let mut push = timed_out_push();
    for _ in 0..3 {
        push = observe(
            &push,
            Observation::Ref {
                value: at(REMOTE_OLD),
                local_child: Quiescence::Confirmed,
            },
        )
        .unwrap();
    }
    let attempt = ambiguous(&finished, std::slice::from_ref(&push), &change);
    let push = push
        .apply(&IntentEvent::OwnerResolved {
            decision: OwnerDecision::NotApplied,
            rationale: Rationale::new("remote branch never moved").unwrap(),
            local_child: Quiescence::Confirmed,
            evidence: OwnerEvidence::None,
        })
        .unwrap();
    let parked = attempt
        .apply(
            AttemptEvent::IntentsSettled,
            &view(&finished, &[push], &change),
        )
        .unwrap();
    assert_eq!(
        *parked.attempt.state(),
        AttemptState::Parked(ParkReason::ReconciledNotApplied)
    );
}

// A rejected push is retried by a superseding intent; the retry is the one
// bound into the prepared candidate.
#[test]
fn superseding_retry_becomes_the_bound_push() {
    let rejected = dispatched("op-push", push_target())
        .apply(&IntentEvent::AuthoritativeRejection(
            RejectionEvidence::RemotePushRejected,
        ))
        .unwrap();
    let retry = Intent::new(
        OpId::new("op-push-r1").unwrap(),
        push_target(),
        Some(OpId::new("op-push").unwrap()),
    );
    assert_eq!(
        check_journal_admission(std::slice::from_ref(&rejected), &retry),
        Ok(())
    );
    let retry = retry
        .apply(&IntentEvent::Dispatch(Admission::Admitted))
        .unwrap()
        .apply(&IntentEvent::AuthoritativeSuccess(
            SuccessEvidence::PushExitedOk,
        ))
        .unwrap();
    let intents = [rejected, retry, applied(pr_target(), "op-pr")];
    assert_eq!(
        submit(&intents, &open_change()),
        Ok(AttemptState::PreparedForHuman(prepared()))
    );
}

// ---- Generated interleavings ---------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Push,
    Pr,
}

#[derive(Debug, Clone)]
enum Action {
    Launch(LaunchEvent),
    /// Drive the latest intent of that kind.
    Intent(Kind, u8),
    /// Journal the PR intent (the broker does after the push settles).
    JournalPr,
    /// Retry a settled push with a superseding intent.
    RetryPush,
    /// Journal a second push chain that supersedes nothing (ambiguity).
    RoguePush,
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
        Just(LaunchEvent::OwnerReauthorized),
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
            Just(ParkReason::CandidateUnbound),
        ]
        .prop_map(AttemptEvent::OwnerResumed),
    ]
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        launch_event().prop_map(Action::Launch),
        (prop_oneof![Just(Kind::Push), Just(Kind::Pr)], 0u8..10)
            .prop_map(|(k, n)| Action::Intent(k, n)),
        Just(Action::JournalPr),
        Just(Action::RetryPush),
        Just(Action::RoguePush),
        (0u8..7).prop_map(Action::Change),
        attempt_event().prop_map(Action::Attempt),
        attempt_event().prop_map(Action::Attempt),
        Just(Action::Restart),
    ]
}

fn lookup(op: &OpId, head: u8) -> PrLookup {
    PrLookup::One {
        pr: PR,
        repo: Repo::new("owner/fixture").unwrap(),
        head_branch: BranchName::new("tomte/tm-01").unwrap(),
        base_branch: BranchName::new("main").unwrap(),
        marker: op.clone(),
        head: oid(head),
    }
}

/// Applies a broker-ish event to an intent. Observations are taken and
/// committed with the next probe number.
fn drive_intent(i: &Intent, kind: Kind, n: u8) -> Option<Intent> {
    let quiet = Quiescence::Confirmed;
    let resolve = |decision, evidence| IntentEvent::OwnerResolved {
        decision,
        rationale: Rationale::new("verified on the forge").unwrap(),
        local_child: quiet,
        evidence,
    };
    let event = match (n, kind) {
        (0, _) => IntentEvent::Dispatch(Admission::Admitted),
        (1, Kind::Pr) => IntentEvent::AuthoritativeSuccess(pr_created(PR, oid(CANDIDATE))),
        (1, Kind::Push) => IntentEvent::AuthoritativeSuccess(SuccessEvidence::PushExitedOk),
        (2, _) => IntentEvent::TimedOut,
        (3, Kind::Pr) => return observe(i, Observation::Pr(PrLookup::NoMatch)).ok(),
        (3, Kind::Push) => {
            return observe(
                i,
                Observation::Ref {
                    value: at(REMOTE_OLD),
                    local_child: quiet,
                },
            )
            .ok();
        }
        (4, Kind::Pr) => return observe(i, Observation::Pr(lookup(i.op_id(), CANDIDATE))).ok(),
        (4, Kind::Push) => {
            return observe(
                i,
                Observation::Ref {
                    value: at(CANDIDATE),
                    local_child: quiet,
                },
            )
            .ok();
        }
        (5, Kind::Pr) => return observe(i, Observation::Pr(lookup(i.op_id(), OID_EXT))).ok(),
        (5, Kind::Push) => {
            return observe(
                i,
                Observation::Ref {
                    value: at(OID_EXT),
                    local_child: quiet,
                },
            )
            .ok();
        }
        (6, Kind::Pr) => resolve(OwnerDecision::Applied, OwnerEvidence::Pr(PR)),
        (6, Kind::Push) => resolve(OwnerDecision::Applied, OwnerEvidence::None),
        (7, _) => resolve(OwnerDecision::NotApplied, OwnerEvidence::None),
        (_, Kind::Pr) => IntentEvent::AuthoritativeRejection(RejectionEvidence::ForgeStatus(422)),
        (_, Kind::Push) => {
            IntentEvent::AuthoritativeRejection(RejectionEvidence::RemotePushRejected)
        }
    };
    i.apply(&event).ok()
}

fn change_event(n: u8) -> ChangeEvent {
    match n {
        0 => ChangeEvent::PrCreated(candidate()),
        1 => ChangeEvent::ForgeObservedHeadMoved(oid(OID_EXT)),
        2 => ChangeEvent::LandingObserved(landing(CANDIDATE)),
        3 => ChangeEvent::LandingObserved(landing(OID_EXT)),
        4 => {
            // A PR the broker did not create.
            let mut other = candidate();
            other.pr_number = OTHER_PR;
            ChangeEvent::PrCreated(other)
        }
        5 => {
            let mut other = candidate();
            other.pr_head_oid = oid(OID_EXT);
            ChangeEvent::PrCreated(other)
        }
        _ => ChangeEvent::ForgeObservedClosed,
    }
}

fn is_push(i: &Intent) -> bool {
    matches!(i.target(), IntentTarget::RemotePush { .. })
}

/// An independent derivation of "the broker prepared exactly this candidate",
/// from raw intent and change states. It does not call the binding code under
/// test.
fn independently_bound(intents: &[Intent], change: &Change) -> bool {
    let heads = |push: bool| -> Vec<&Intent> {
        intents
            .iter()
            .filter(|i| is_push(i) == push)
            .filter(|i| !intents.iter().any(|o| o.supersedes() == Some(i.op_id())))
            .collect()
    };
    let (pushes, prs) = (heads(true), heads(false));
    let ([push], [pr]) = (pushes.as_slice(), prs.as_slice()) else {
        return false;
    };
    let push_ok = matches!(push.state(), IntentState::ObservedApplied(_))
        || matches!(push.state(), IntentState::ResolvedByOwner(r) if r.decision == OwnerDecision::Applied);
    let pr_number = match pr.state() {
        IntentState::ObservedApplied(
            AppliedBasis::PrCreatedResponse(p) | AppliedBasis::PrDiscovered(p),
        ) => Some(*p),
        IntentState::ResolvedByOwner(r) if r.decision == OwnerDecision::Applied => match r.evidence
        {
            OwnerEvidence::Pr(p) => Some(p),
            OwnerEvidence::None => None,
        },
        _ => None,
    };
    let evaluated = match change.state() {
        ChangeState::Drafting => None,
        ChangeState::OpenPrepared(c)
        | ChangeState::ClosedUnmerged(c)
        | ChangeState::StaleSuperseded { candidate: c, .. }
        | ChangeState::LandedMatchingCandidate { candidate: c, .. }
        | ChangeState::LandedModifiedExternally { candidate: c, .. } => Some(c),
    };
    // All fixtures share the pushed branch, repo and candidate OID, so the
    // bound candidate is the fixture candidate on PR #7.
    push_ok
        && pr_number == Some(PR)
        && evaluated.is_some_and(|c| c.pr_number == PR && c.pr_head_oid == oid(CANDIDATE))
        && matches!(push.target(), IntentTarget::RemotePush { candidate, .. } if *candidate == oid(CANDIDATE))
}

use Action as A;
use AttemptEvent as AE;
use LaunchEvent as LE;

/// Scripted openings, so the later states are reached and then perturbed.
fn scripts() -> Vec<Vec<Action>> {
    let finish = vec![
        A::Launch(LE::ProcessExited(0)),
        A::Launch(LE::ScopeReaped),
        A::Launch(LE::ReportConsumed),
    ];
    let happy: Vec<Action> = [
        vec![
            A::Launch(LE::ScopeSpawned),
            A::Intent(Kind::Push, 0),
            A::Intent(Kind::Push, 1),
            A::JournalPr,
            A::Intent(Kind::Pr, 0),
            A::Intent(Kind::Pr, 1),
            A::Change(0),
        ],
        finish.clone(),
        vec![
            A::Attempt(AE::CandidateSubmitted),
            A::Change(2),
            A::Attempt(AE::ChangeObserved),
        ],
    ]
    .concat();
    // Push response lost; intents settle before the launch ends.
    let reconcile_prepared: Vec<Action> = [
        vec![
            A::Launch(LE::ScopeSpawned),
            A::Intent(Kind::Push, 0),
            A::Intent(Kind::Push, 2),
            A::Attempt(AE::IntentAmbiguous),
            A::Intent(Kind::Push, 4),
            A::JournalPr,
            A::Intent(Kind::Pr, 0),
            A::Intent(Kind::Pr, 1),
            A::Change(0),
            A::Attempt(AE::IntentsSettled),
        ],
        finish.clone(),
        vec![
            A::Attempt(AE::AllLaunchesTerminal),
            A::Change(2),
            A::Attempt(AE::ChangeObserved),
        ],
    ]
    .concat();
    // Push response lost, probes exhausted, owner says not applied.
    let reconcile_parked: Vec<Action> = [
        vec![
            A::Launch(LE::ScopeSpawned),
            A::Intent(Kind::Push, 0),
            A::Intent(Kind::Push, 2),
            A::Attempt(AE::IntentAmbiguous),
            A::Intent(Kind::Push, 3),
            A::Intent(Kind::Push, 3),
            A::Intent(Kind::Push, 3),
            A::Intent(Kind::Push, 7),
        ],
        finish.clone(),
        vec![
            A::Attempt(AE::IntentsSettled),
            A::Attempt(AE::OwnerResumed(ParkReason::ReconciledNotApplied)),
        ],
    ]
    .concat();
    // Push rejected, retried, then the happy path.
    let retry: Vec<Action> = [
        vec![
            A::Launch(LE::ScopeSpawned),
            A::Intent(Kind::Push, 0),
            A::Intent(Kind::Push, 9),
            A::RetryPush,
            A::Intent(Kind::Push, 0),
            A::Intent(Kind::Push, 1),
            A::JournalPr,
            A::Intent(Kind::Pr, 0),
            A::Intent(Kind::Pr, 1),
            A::Change(0),
        ],
        finish,
        vec![A::Attempt(AE::CandidateSubmitted)],
    ]
    .concat();
    vec![happy, reconcile_prepared, reconcile_parked, retry]
}

/// Checks a `why` node: wake conditions exist exactly for non-terminal states,
/// and every blocker says what wakes it.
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

struct Sim {
    launches: Vec<Launch>,
    intents: Vec<Intent>,
    change: Change,
    attempt: Attempt,
    ops: u32,
}

impl Sim {
    fn new() -> Self {
        Self {
            launches: vec![launch()],
            intents: vec![intent("op-0", push_target())],
            change: Change::drafting(),
            attempt: Attempt::new(AttemptId::new("at-1").unwrap()),
            ops: 0,
        }
    }

    fn latest(&self, kind: Kind) -> Option<usize> {
        self.intents
            .iter()
            .rposition(|i| is_push(i) == (kind == Kind::Push))
    }

    /// Proposes a new intent through the journal rule, as tomted would.
    fn journal(
        &mut self,
        target: IntentTarget,
        supersedes: Option<OpId>,
    ) -> Result<(), TestCaseError> {
        self.ops += 1;
        let candidate = Intent::new(
            OpId::new(format!("op-{}", self.ops)).unwrap(),
            target,
            supersedes.clone(),
        );
        let admitted = check_journal_admission(&self.intents, &candidate).is_ok();
        // The rule, checked independently: no unresolved intent on that ref,
        // and a superseded intent exists and is settled.
        let key = candidate.target().serial_key();
        let busy = self
            .intents
            .iter()
            .any(|i| !i.state().is_terminal() && i.target().serial_key() == key);
        let supersedes_ok = supersedes.as_ref().is_none_or(|op| {
            self.intents.iter().any(|i| {
                i.op_id() == op && i.state().is_terminal() && i.target().serial_key() == key
            })
        });
        prop_assert_eq!(admitted, !busy && supersedes_ok);
        if admitted {
            self.intents.push(candidate);
        }
        Ok(())
    }

    fn act(&mut self, action: Action) -> Result<(), TestCaseError> {
        match action {
            A::Launch(e) => {
                if let Ok(step) = self.launches[0].apply(e) {
                    self.launches[0] = step.launch;
                }
            }
            A::Intent(kind, n) => {
                if let Some(idx) = self.latest(kind)
                    && let Some(next) = drive_intent(&self.intents[idx], kind, n)
                {
                    self.intents[idx] = next;
                }
            }
            A::JournalPr => self.journal(pr_target(), None)?,
            A::RetryPush => {
                let prior = self
                    .latest(Kind::Push)
                    .map(|i| self.intents[i].op_id().clone());
                self.journal(push_target(), prior)?;
            }
            A::RoguePush => self.journal(push_target(), None)?,
            A::Change(n) => {
                if let Ok(next) = self.change.apply(&change_event(n)) {
                    self.change = next;
                }
            }
            A::Attempt(e) => {
                let v = view(&self.launches, &self.intents, &self.change);
                if let Ok(step) = self.attempt.apply(e, &v) {
                    prop_assert!(!self.attempt.state().is_terminal());
                    // Entering a prepared or succeeded state needs the bound
                    // candidate at that step; later journal entries do not
                    // retract a decision already made.
                    match step.attempt.state() {
                        AttemptState::PreparedForHuman(c) => {
                            prop_assert!(
                                independently_bound(&self.intents, &self.change),
                                "prepared an unbound candidate"
                            );
                            prop_assert_eq!(c, &prepared());
                        }
                        // Success credits the candidate fixed at preparation.
                        AttemptState::Succeeded => {
                            let AttemptState::PreparedForHuman(c) = self.attempt.state() else {
                                return Err(TestCaseError::fail(
                                    "succeeded without being prepared",
                                ));
                            };
                            let landed = matches!(self.change.state(),
                                ChangeState::LandedMatchingCandidate { landing, .. }
                                    if landing.merged_pr_head_oid == c.candidate && landing.pr_number == c.pr);
                            prop_assert!(landed, "succeeded without the prepared head landing");
                        }
                        AttemptState::Active
                        | AttemptState::DrainingLaunch(_)
                        | AttemptState::AwaitingReconciliation
                        | AttemptState::Parked(_) => {}
                        AttemptState::Exhausted => prop_assert!(
                            self.intents.iter().all(|i| i.state().is_terminal()),
                            "exhausted with an unsettled intent"
                        ),
                    }
                    self.attempt = step.attempt;
                }
            }
            A::Restart => {
                if let Ok(step) = self.launches[0].apply(LE::DaemonRestarted) {
                    self.launches[0] = step.launch;
                }
                for i in &mut self.intents {
                    if let Ok(next) = i.apply(&IntentEvent::DaemonRestarted) {
                        *i = next;
                    }
                }
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<(), TestCaseError> {
        let launches_terminal = self.launches.iter().all(|l| l.state().is_terminal());
        let intents_terminal = self.intents.iter().all(|i| i.state().is_terminal());
        match self.attempt.state() {
            AttemptState::Succeeded
            | AttemptState::Parked(_)
            | AttemptState::PreparedForHuman(_)
            | AttemptState::Exhausted => {
                prop_assert!(launches_terminal);
            }

            AttemptState::Active
            | AttemptState::DrainingLaunch(_)
            | AttemptState::AwaitingReconciliation => {}
        }
        // Landings are classified only by head OID.
        match self.change.state() {
            ChangeState::LandedMatchingCandidate { candidate, landing } => {
                prop_assert_eq!(&landing.merged_pr_head_oid, &candidate.pr_head_oid);
            }
            ChangeState::LandedModifiedExternally { candidate, landing } => {
                prop_assert_ne!(&landing.merged_pr_head_oid, &candidate.pr_head_oid);
            }
            ChangeState::Drafting
            | ChangeState::OpenPrepared(_)
            | ChangeState::StaleSuperseded { .. }
            | ChangeState::ClosedUnmerged(_) => {}
        }
        // Once both dependencies hold, reconciliation always has an exit.
        if self.attempt.state() == &AttemptState::AwaitingReconciliation
            && launches_terminal
            && intents_terminal
        {
            let v = view(&self.launches, &self.intents, &self.change);
            for event in [
                AE::IntentsSettled,
                AE::AllLaunchesTerminal,
                AE::ChangeObserved,
            ] {
                let exit = self.attempt.apply(event, &v);
                let ok = match &exit {
                    Ok(_) => true,
                    Err(AttemptRefusal::CandidateNotBound(BindingError::ChangeDrafting)) => {
                        self.change.state() == &ChangeState::Drafting
                    }
                    Err(_) => false,
                };
                prop_assert!(ok, "reconciliation stranded: {:?}", exit);
            }
        }

        let v = view(&self.launches, &self.intents, &self.change);
        let why = self.attempt.why(&v);
        prop_assert_eq!(&why, &self.attempt.why(&v), "why must be deterministic");
        check_why(&why, self.attempt.state().is_terminal())?;
        for i in &self.intents {
            check_why(&i.why(), i.state().is_terminal())?;
        }
        check_why(
            &self.launches[0].why(),
            self.launches[0].state().is_terminal(),
        )?;
        check_why(&self.change.why(), self.change.state().is_terminal())?;
        Ok(())
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn attempt_never_outruns_its_launches_intents_or_change(
        script in 0usize..4,
        prefix in 0usize..=24,
        random in proptest::collection::vec(action(), 0..60),
    ) {
        let opening = &scripts()[script];
        let cut = prefix.min(opening.len());
        let mut sim = Sim::new();
        for action in opening[..cut].iter().cloned().chain(random) {
            sim.act(action)?;
            sim.check()?;
        }
    }
}

// Each scripted opening, run to the end, reaches its intended state, so the
// property above starts from every reconciliation exit and the retry path.
#[test]
fn scripted_openings_reach_their_targets() {
    let expected = [
        AttemptState::Succeeded,
        AttemptState::Succeeded,
        AttemptState::Active,
        AttemptState::PreparedForHuman(prepared()),
    ];
    for (script, want) in scripts().into_iter().zip(expected) {
        let mut sim = Sim::new();
        for action in script {
            sim.act(action).unwrap();
            sim.check().unwrap();
        }
        assert_eq!(*sim.attempt.state(), want);
    }
}

// Reconciliation that settles every intent as applied, but for a PR the Change
// does not track, parks rather than preparing an unbound candidate.
#[test]
fn reconciliation_parks_an_unbound_candidate() {
    let finished = [finished_launch()];
    let mut other_pr = candidate();
    other_pr.pr_number = OTHER_PR;
    let change = change_with(other_pr);
    let unknown = [timed_out_push(), applied(pr_target(), "op-pr")];
    let attempt = ambiguous(&finished, &unknown, &change);
    let settled = [
        observe(
            &unknown[0],
            Observation::Ref {
                value: at(CANDIDATE),
                local_child: Quiescence::Confirmed,
            },
        )
        .unwrap(),
        unknown[1].clone(),
    ];
    let parked = attempt
        .apply(
            AttemptEvent::IntentsSettled,
            &view(&finished, &settled, &change),
        )
        .unwrap();
    assert_eq!(
        *parked.attempt.state(),
        AttemptState::Parked(ParkReason::CandidateUnbound)
    );
}

// Review finding: the landing is judged against the candidate fixed when the
// Attempt was prepared. A later view whose push, PR and Change all name
// candidate B, landed as "matching", is not credited to candidate A.
#[test]
fn swapping_in_another_candidate_after_preparing_is_not_credited() {
    let launches = [finished_launch()];
    let intents_a = [
        applied(push_target(), "op-push"),
        applied(pr_target(), "op-pr"),
    ];
    let prepared_a = Attempt::new(AttemptId::new("at-1").unwrap())
        .apply(
            AttemptEvent::CandidateSubmitted,
            &view(&launches, &intents_a, &open_change()),
        )
        .unwrap()
        .attempt;
    assert_eq!(
        *prepared_a.state(),
        AttemptState::PreparedForHuman(prepared())
    );

    let b = IntentTarget::PrCreate {
        repo: Repo::new("owner/fixture").unwrap(),
        head_branch: BranchName::new("tomte/tm-01").unwrap(),
        base_branch: BranchName::new("main").unwrap(),
        candidate: oid(OID_EXT),
    };
    let pr_b = dispatched("op-pr-b", b)
        .apply(&IntentEvent::AuthoritativeSuccess(pr_created(
            OTHER_PR,
            oid(OID_EXT),
        )))
        .unwrap();
    let intents_b = [applied(push_for(OID_EXT), "op-push-b"), pr_b];
    let mut candidate_b = candidate();
    candidate_b.pr_number = OTHER_PR;
    candidate_b.pr_head_oid = oid(OID_EXT);
    let mut landing_b = landing(OID_EXT);
    landing_b.pr_number = OTHER_PR;
    let landed_b = change_with(candidate_b)
        .apply(&ChangeEvent::LandingObserved(landing_b))
        .unwrap();
    assert_eq!(landed_b.why().state, "LandedMatchingCandidate");
    let view_b = view(&launches, &intents_b, &landed_b);
    // The swapped view binds on its own terms; only the stored candidate stops it.
    assert!(view_b.prepared_candidate().is_ok());

    let next = prepared_a
        .apply(AttemptEvent::ChangeObserved, &view_b)
        .unwrap()
        .attempt;
    assert_eq!(
        *next.state(),
        AttemptState::Parked(ParkReason::CandidateUnbound)
    );
}

// Review finding: intents settled and Launches ended while the Change was
// still Drafting; the PR record arriving last must wake reconciliation.
#[test]
fn reconciliation_exits_when_the_pr_record_arrives_last() {
    let finished = [finished_launch()];
    let unknown = [timed_out_push(), applied(pr_target(), "op-pr")];
    let drafting = Change::drafting();
    let attempt = ambiguous(&finished, &unknown, &drafting);
    let settled = [
        observe(
            &unknown[0],
            Observation::Ref {
                value: at(CANDIDATE),
                local_child: Quiescence::Confirmed,
            },
        )
        .unwrap(),
        unknown[1].clone(),
    ];
    for event in [
        AttemptEvent::IntentsSettled,
        AttemptEvent::AllLaunchesTerminal,
    ] {
        assert_eq!(
            attempt.apply(event, &view(&finished, &settled, &drafting)),
            Err(AttemptRefusal::CandidateNotBound(
                BindingError::ChangeDrafting
            ))
        );
    }
    let why = attempt.why(&view(&finished, &settled, &drafting));
    assert!(
        why.wake.contains(&Wake::ChangeRecordsPr),
        "{}",
        why.render()
    );

    let recorded = open_change();
    let next = attempt
        .apply(
            AttemptEvent::ChangeObserved,
            &view(&finished, &settled, &recorded),
        )
        .unwrap();
    assert_eq!(
        *next.attempt.state(),
        AttemptState::PreparedForHuman(prepared())
    );
}
