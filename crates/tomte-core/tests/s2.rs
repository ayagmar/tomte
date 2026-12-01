//! S2 authorization and admission invariants, exercised through pure interfaces.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use tomte_core::attempt::{
    Attempt, AttemptEvent, AttemptRefusal, AttemptState, AttemptView, ParkReason,
};
use tomte_core::change::{CandidateEpoch, Change, ChangeEvent, ChangeRefusal};
use tomte_core::evidence::*;
use tomte_core::fence::{Admission, FenceTable};
use tomte_core::ids::*;
use tomte_core::intent::{Intent, IntentEvent, IntentTarget, SuccessEvidence};
use tomte_core::launch::Launch;
use tomte_core::review::*;
use tomte_core::schedule::*;
use tomte_core::why::{OwnerAction, Wake, Why};

fn open() -> Change {
    Change::drafting()
        .apply(&ChangeEvent::PrCreated(candidate()))
        .unwrap()
}
fn op(n: u8) -> OpId {
    OpId::new(format!("op-{n}")).unwrap()
}
fn scope(n: u8) -> ScopeId {
    ScopeId {
        launch: LaunchId::new(format!("launch-{n}")).unwrap(),
        generation: Generation(1),
    }
}
fn attempt() -> Attempt {
    Attempt::with_budget(AttemptId::new("a").unwrap(), AttemptBudget::new(8, 2))
}
fn prepared_attempt(change: &Change) -> (Attempt, Vec<Intent>) {
    let intents = vec![
        intent("initial-push", push_target())
            .apply(&IntentEvent::Dispatch(Admission::Admitted))
            .unwrap()
            .apply(&IntentEvent::AuthoritativeSuccess(
                SuccessEvidence::PushExitedOk,
            ))
            .unwrap(),
        intent("initial-pr", pr_target())
            .apply(&IntentEvent::Dispatch(Admission::Admitted))
            .unwrap()
            .apply(&IntentEvent::AuthoritativeSuccess(pr_created(
                PR,
                oid(CANDIDATE),
            )))
            .unwrap(),
    ];
    let a = attempt()
        .apply(
            AttemptEvent::CandidateSubmitted,
            &AttemptView {
                review_round: None,
                launches: &[],
                intents: &intents,
                change,
            },
        )
        .unwrap()
        .attempt;
    (a, intents)
}
fn policy() -> DraftCiPolicy {
    DraftCiPolicy {
        producer: "forge".into(),
        workflow: "ci".into(),
        required_leaves: vec!["test".into(), "lint".into()],
    }
}
fn ci_observation(change: &Change) -> DraftCiObservation {
    let binding = EvidenceBinding::current(change).unwrap();
    DraftCiObservation {
        tested: TestedPair::Direct {
            head: binding.head_oid.clone(),
            base: binding.base_oid.clone(),
        },
        binding,
        producer: "forge".into(),
        workflow: "ci".into(),
        run_number: NonZeroU64::new(1),
        run_attempt: NonZeroU64::new(1),
        trusted_observer: true,
        leaves: BTreeMap::from([
            ("test".into(), LeafVerdict::Passed),
            ("lint".into(), LeafVerdict::Passed),
        ]),
        gate: CiGate::Passed,
    }
}
fn ci_lane(observation: DraftCiObservation) -> CiLane {
    let mut lane = CiLane::new(observation.binding.clone(), policy());
    lane.observe(&observation);
    lane
}
fn sender(assignment: &ReviewAssignment) -> ScopeId {
    ScopeId {
        launch: assignment.launch_id.clone(),
        generation: assignment.generation,
    }
}
fn assignments(change: &Change) -> (ReviewAssignment, ReviewAssignment, FenceTable) {
    let builder = ReviewAssignment {
        binding: EvidenceBinding::current(change).unwrap(),
        launch_id: scope(0).launch,
        generation: Generation(1),
        role: ReviewRole::Builder,
        seat: SeatId(NonZeroU64::MIN),
        isolated_workspace: "build".into(),
    };
    let reviewer = ReviewAssignment {
        launch_id: scope(1).launch,
        role: ReviewRole::Reviewer,
        isolated_workspace: "review".into(),
        ..builder.clone()
    };
    let mut fences = FenceTable::at_startup();
    fences
        .authorize(&reviewer.launch_id, reviewer.generation)
        .unwrap();
    (builder, reviewer, fences)
}
fn review(change: &Change, verdict: ReviewVerdict) -> EvidenceRecord {
    let (builder, reviewer, fences) = assignments(change);
    ReviewObservation {
        assignment: reviewer.clone(),
        verdict,
    }
    .compile(
        &sender(&reviewer),
        std::slice::from_ref(&reviewer),
        &builder,
        &fences,
    )
}
fn replace_event() -> ChangeEvent {
    let mut new_candidate = candidate();
    new_candidate.pr_head_oid = oid(3);
    new_candidate.tree_oid = oid(4);
    ChangeEvent::CandidateReplaced {
        new_candidate,
        expected_old_oid: oid(CANDIDATE),
    }
}
fn pending_push(id: OpId) -> Intent {
    Intent::new(
        id,
        IntentTarget::RemotePush {
            remote: Remote::new("origin").unwrap(),
            repo: candidate().repo,
            branch: BranchName::new("tomte/tm-01").unwrap(),
            expected_remote_old: at(CANDIDATE),
            candidate: oid(3),
        },
        Some(OpId::new("initial-push").unwrap()),
    )
}
fn executing_push(id: OpId) -> Intent {
    pending_push(id)
        .apply(&IntentEvent::CrossingJournaled)
        .unwrap()
        .apply(&IntentEvent::Dispatch(Admission::Admitted))
        .unwrap()
}

#[test]
fn ci_requires_complete_authoritative_binding_and_distinguishes_draft_refusal() {
    let change = open();
    let good = ci_observation(&change);
    let policy = policy();
    assert_eq!(
        good.compile(&policy).verdict(),
        EvidenceVerdict::DraftCi(DraftCiVerdict::Pass)
    );
    let mut obs = good.clone();
    obs.gate = CiGate::DraftPolicyRefused;
    assert_eq!(
        obs.compile(&policy).verdict(),
        EvidenceVerdict::DraftCi(DraftCiVerdict::DraftPolicyRefused)
    );
    obs.leaves.insert("test".into(), LeafVerdict::Failed);
    assert_eq!(
        obs.compile(&policy).verdict(),
        EvidenceVerdict::DraftCi(DraftCiVerdict::LeafFailure)
    );
    let mut cases = Vec::new();
    let mut obs = good.clone();
    obs.trusted_observer = false;
    cases.push(obs);
    let mut obs = good.clone();
    obs.workflow = "other".into();
    cases.push(obs);
    let mut obs = good.clone();
    obs.producer = "other".into();
    cases.push(obs);
    let mut obs = good.clone();
    obs.run_attempt = None;
    cases.push(obs);
    let mut obs = good.clone();
    obs.tested = TestedPair::Unverified;
    cases.push(obs);
    let mut obs = good.clone();
    obs.tested = TestedPair::Direct {
        head: oid(CANDIDATE),
        base: oid(99),
    };
    cases.push(obs);
    let mut obs = good.clone();
    obs.leaves.remove("test");
    cases.push(obs);
    let mut obs = good.clone();
    obs.leaves.insert("lint".into(), LeafVerdict::Pending);
    cases.push(obs);
    for obs in cases {
        assert_eq!(
            obs.compile(&policy).verdict(),
            EvidenceVerdict::DraftCi(DraftCiVerdict::Unknown)
        );
    }
    let mut merge = good.clone();
    merge.tested = TestedPair::VerifiedMerge {
        merge: oid(99),
        head: good.binding.head_oid,
        base: good.binding.base_oid,
    };
    assert_eq!(
        merge.compile(&policy).verdict(),
        EvidenceVerdict::DraftCi(DraftCiVerdict::Pass)
    );
}

#[test]
fn obsolete_ci_attempt_cannot_restore_a_pass() {
    let change = open();
    let round = ReviewRound::first(&change, RiskPolicy::Standard).unwrap();
    let pass = ci_observation(&change);
    let mut lane = ci_lane(pass.clone());
    let review = review(&change, ReviewVerdict::Pass);
    let permits = ResourcePermitTable::new(1, 1);
    assert_eq!(
        compile_join(&change, &round, Some(&lane), Some(&review), &[], &permits),
        JoinVerdict::Ready
    );
    let mut failure = pass.clone();
    failure.run_attempt = NonZeroU64::new(2);
    failure.leaves.insert("test".into(), LeafVerdict::Failed);
    lane.observe(&failure);
    lane.observe(&pass);
    assert_eq!(
        compile_join(&change, &round, Some(&lane), Some(&review), &[], &permits),
        JoinVerdict::CiBlocked(DraftCiVerdict::LeafFailure)
    );
    let mut new_run = pass.clone();
    new_run.run_number = NonZeroU64::new(2);
    lane.observe(&new_run);
    lane.observe(&failure);
    assert_eq!(
        compile_join(&change, &round, Some(&lane), Some(&review), &[], &permits),
        JoinVerdict::Ready
    );
}

#[test]
fn missing_ci_ordering_proof_blocks_readiness_without_forgetting_watermark() {
    let change = open();
    let round = ReviewRound::first(&change, RiskPolicy::Standard).unwrap();
    let older = ci_observation(&change);
    let mut pass = older.clone();
    pass.run_attempt = NonZeroU64::new(2);
    let mut lane = ci_lane(pass.clone());
    let review = review(&change, ReviewVerdict::Pass);
    let permits = ResourcePermitTable::new(1, 1);
    assert_eq!(
        compile_join(&change, &round, Some(&lane), Some(&review), &[], &permits),
        JoinVerdict::Ready
    );
    for missing_run in [true, false] {
        let mut unordered = pass.clone();
        if missing_run {
            unordered.run_number = None;
        } else {
            unordered.run_attempt = None;
        }
        lane.observe(&unordered);
        for late in [&older, &pass] {
            lane.observe(late);
            assert_eq!(
                compile_join(&change, &round, Some(&lane), Some(&review), &[], &permits),
                JoinVerdict::CiBlocked(DraftCiVerdict::Unknown)
            );
        }
        pass.run_attempt = NonZeroU64::new(pass.run_attempt.unwrap().get() + 1);
        lane.observe(&pass);
        assert_eq!(
            compile_join(&change, &round, Some(&lane), Some(&review), &[], &permits),
            JoinVerdict::Ready
        );
    }
}

#[test]
fn independent_review_checks_registered_seat_workspace_and_generation() {
    let change = open();
    let (builder, reviewer, mut fences) = assignments(&change);
    let mut obs = ReviewObservation {
        assignment: reviewer.clone(),
        verdict: ReviewVerdict::Pass,
    };
    assert_eq!(
        obs.compile(
            &sender(&reviewer),
            std::slice::from_ref(&reviewer),
            &builder,
            &fences
        )
        .verdict(),
        EvidenceVerdict::Review(ReviewVerdict::Pass)
    );
    obs.assignment.seat = SeatId(NonZeroU64::new(2).unwrap());
    assert_eq!(
        obs.compile(
            &sender(&reviewer),
            std::slice::from_ref(&reviewer),
            &builder,
            &fences
        )
        .verdict(),
        EvidenceVerdict::Review(ReviewVerdict::Unknown)
    );
    obs.assignment = reviewer.clone();
    assert_eq!(
        obs.compile(
            &sender(&builder),
            &[builder.clone(), reviewer.clone()],
            &builder,
            &fences
        )
        .verdict(),
        EvidenceVerdict::Review(ReviewVerdict::BuilderClaim)
    );
    let mut foreign_builder = builder.clone();
    foreign_builder.binding.epoch = CandidateEpoch(99);
    assert_eq!(
        obs.compile(
            &sender(&reviewer),
            std::slice::from_ref(&reviewer),
            &foreign_builder,
            &fences
        )
        .verdict(),
        EvidenceVerdict::Review(ReviewVerdict::Unknown)
    );
    obs.assignment = reviewer.clone();
    obs.assignment.generation = Generation(2);
    assert_eq!(
        obs.compile(
            &sender(&obs.assignment),
            std::slice::from_ref(&obs.assignment),
            &builder,
            &fences
        )
        .verdict(),
        EvidenceVerdict::Review(ReviewVerdict::Unknown)
    );
    obs.assignment = reviewer.clone();
    obs.assignment.isolated_workspace = builder.isolated_workspace.clone();
    assert_eq!(
        obs.compile(
            &sender(&obs.assignment),
            std::slice::from_ref(&obs.assignment),
            &builder,
            &fences
        )
        .verdict(),
        EvidenceVerdict::Review(ReviewVerdict::Unknown)
    );
    obs.assignment = reviewer.clone();
    fences.fence(&reviewer.launch_id, reviewer.generation);
    assert_eq!(
        obs.compile(
            &sender(&reviewer),
            std::slice::from_ref(&reviewer),
            &builder,
            &fences
        )
        .verdict(),
        EvidenceVerdict::Review(ReviewVerdict::Unknown)
    );
}

#[test]
fn stale_and_unknown_join_exclusion_including_base_aba() {
    let change = open();
    let mut ci = ci_lane(ci_observation(&change));
    let rev = review(&change, ReviewVerdict::Pass);
    let round = ReviewRound::first(&change, RiskPolicy::Standard).unwrap();
    let permits = ResourcePermitTable::new(2, 1);
    assert_eq!(
        compile_join(&change, &round, Some(&ci), Some(&rev), &[], &permits),
        JoinVerdict::Ready
    );
    let unknown = executing_push(op(1)).apply(&IntentEvent::TimedOut).unwrap();
    assert_eq!(
        compile_join(&change, &round, Some(&ci), Some(&rev), &[unknown], &permits),
        JoinVerdict::UnknownOutcomeExclusion
    );
    let builder_claim = EvidenceRecord::builder_claim(ci.current().unwrap().binding().clone());
    assert_ne!(
        compile_join(
            &change,
            &round,
            Some(&ci),
            Some(&builder_claim),
            &[],
            &permits
        ),
        JoinVerdict::Ready
    );
    let moved = change
        .apply(&ChangeEvent::ForgeObservedBaseMoved {
            new_base_oid: oid(7),
        })
        .unwrap();
    let returned = moved
        .apply(&ChangeEvent::ForgeObservedBaseMoved {
            new_base_oid: candidate().target_base_oid,
        })
        .unwrap();
    assert_eq!(returned.epoch(), CandidateEpoch(3));
    let refreshed = round
        .apply(&RoundEvent::BaseMoved, &returned, &[], &permits)
        .unwrap();
    assert_eq!(
        compile_join(&returned, &refreshed, Some(&ci), Some(&rev), &[], &permits),
        JoinVerdict::StaleEvidenceExclusion
    );
    ci.invalidate(&moved);
    ci.invalidate(&change);
    assert_eq!(ci.current().unwrap().status(), EvidenceStatus::Superseded);
    let human = change
        .apply(&ChangeEvent::ForgeObservedHeadMoved(oid(42)))
        .unwrap();
    assert_eq!(
        human.apply(&replace_event()),
        Err(ChangeRefusal::ExpectedOldMismatch)
    );
    assert_eq!(
        compile_join(&human, &round, Some(&ci), Some(&rev), &[], &permits),
        JoinVerdict::StaleEvidenceExclusion
    );
}

#[test]
fn competing_failure_admission_is_unique_and_drain_precedes_replacement() {
    let change = open();
    let round = ReviewRound::first(&change, RiskPolicy::Standard).unwrap();
    let (attempt, mut intents) = prepared_attempt(&change);
    let mut permits = ResourcePermitTable::new(2, 1);
    let old = scope(1);
    let launches = [Launch::registered(
        old.launch.clone(),
        attempt.id().clone(),
        old.generation,
    )];
    permits
        .reserve(old.clone(), BTreeSet::from([Resource::Heavy]))
        .unwrap();
    permits.spawn(&old).unwrap();
    let mut ci_obs = ci_observation(&change);
    ci_obs.leaves.insert("test".into(), LeafVerdict::Failed);
    let ci = ci_lane(ci_obs);
    let rev = review(&change, ReviewVerdict::Findings);
    let first = ReworkView {
        change: &change,
        attempt: &attempt,
        intents: &intents,
        permits: &permits,
        launches: &launches,
        ci: Some(&ci),
        review: None,
    };
    let (_, reviewer, mut fences) = assignments(&change);
    let (admitted, charged) = round.admit_rework(first, op(1), &mut fences).unwrap();
    let second = ReworkView {
        change: &change,
        attempt: &charged,
        intents: &intents,
        permits: &permits,
        launches: &launches,
        ci: None,
        review: Some(&rev),
    };
    assert_eq!(
        admitted.admit_rework(second, op(2), &mut fences),
        Err(RoundRefusal::Closed)
    );
    assert_eq!(charged.budget().reworks_used(), 1);
    assert_eq!(
        round.admit_rework(second, op(2), &mut fences),
        Err(RoundRefusal::Budget(BudgetRefusal::ReworkAlreadyAdmitted))
    );
    let ReviewRoundState::ReplacementAdmitted(a) = admitted.state() else {
        panic!("no admission")
    };
    assert_eq!(a.expected_remote_old, oid(CANDIDATE));
    assert!(!a.can_dispatch(&change, &pending_push(op(1)), &permits, &[]));
    assert_ne!(
        fences.admit(&reviewer.launch_id, reviewer.generation),
        Admission::Admitted
    );
    permits.stop(&old).unwrap();
    assert!(!a.can_dispatch(&change, &pending_push(op(1)), &permits, &[]));
    permits.confirm_gone(&old).unwrap();
    assert!(a.can_dispatch(&change, &pending_push(op(1)), &permits, &[]));
    let wrong = Intent::new(
        op(1),
        IntentTarget::RemotePush {
            remote: Remote::new("origin").unwrap(),
            repo: candidate().repo,
            branch: BranchName::new("tomte/tm-01").unwrap(),
            expected_remote_old: at(42),
            candidate: oid(3),
        },
        None,
    );
    assert!(!a.can_dispatch(&change, &wrong, &permits, &[]));
    let push = executing_push(op(1));
    let unknown = push.apply(&IntentEvent::TimedOut).unwrap();
    assert_eq!(
        admitted.replaced(
            &change,
            &unknown,
            &replace_event(),
            ScopeAssessment::WithinScope,
            &permits
        ),
        Err(RoundRefusal::ReplacementNotConfirmed)
    );
    let applied = push
        .apply(&IntentEvent::AuthoritativeSuccess(
            SuccessEvidence::PushExitedOk,
        ))
        .unwrap();
    assert!(!a.can_dispatch(
        &change,
        &pending_push(op(1)),
        &permits,
        std::slice::from_ref(&applied)
    ));
    let moved = change
        .apply(&ChangeEvent::ForgeObservedBaseMoved {
            new_base_oid: oid(42),
        })
        .unwrap();
    assert!(!a.can_dispatch(&moved, &pending_push(op(1)), &permits, &[]));
    assert_eq!(
        admitted.apply(&RoundEvent::BaseMoved, &moved, &[unknown], &permits),
        Err(RoundRefusal::UnresolvedIntent)
    );
    for settled in [&[][..], std::slice::from_ref(&applied)] {
        let parked = admitted
            .apply(&RoundEvent::BaseMoved, &moved, settled, &permits)
            .unwrap();
        assert_eq!(parked.binding(), admitted.binding());
        assert_eq!(
            parked.state(),
            &ReviewRoundState::Parked(RoundParkReason::StaleAdmission)
        );
    }
    let (next, replaced) = admitted
        .replaced(
            &change,
            &applied,
            &replace_event(),
            ScopeAssessment::WithinScope,
            &permits,
        )
        .unwrap();
    assert_eq!(replaced.epoch(), CandidateEpoch(2));
    let poll_first = change
        .apply(&ChangeEvent::ForgeObservedHeadMoved(oid(3)))
        .unwrap();
    assert_eq!(
        admitted.replaced(
            &poll_first,
            &applied,
            &replace_event(),
            ScopeAssessment::WithinScope,
            &permits
        ),
        Ok((next.clone(), replaced.clone()))
    );
    let base_aba = poll_first
        .apply(&ChangeEvent::ForgeObservedBaseMoved {
            new_base_oid: oid(42),
        })
        .unwrap()
        .apply(&ChangeEvent::ForgeObservedBaseMoved {
            new_base_oid: candidate().target_base_oid,
        })
        .unwrap();
    assert_eq!(
        admitted.replaced(
            &base_aba,
            &applied,
            &replace_event(),
            ScopeAssessment::WithinScope,
            &permits
        ),
        Err(RoundRefusal::StaleCandidate)
    );
    let unknown = push.apply(&IntentEvent::TimedOut).unwrap();
    assert_eq!(
        admitted.apply(&RoundEvent::BaseMoved, &base_aba, &[unknown], &permits),
        Err(RoundRefusal::UnresolvedIntent)
    );
    let parked = admitted
        .apply(
            &RoundEvent::BaseMoved,
            &base_aba,
            std::slice::from_ref(&applied),
            &permits,
        )
        .unwrap();
    assert_eq!(parked.binding(), admitted.binding());
    assert_eq!(
        parked.state(),
        &ReviewRoundState::Parked(RoundParkReason::StaleAdmission)
    );
    assert_eq!(
        charged
            .apply(
                AttemptEvent::ReviewRoundParked(RoundParkReason::StaleAdmission),
                &AttemptView {
                    review_round: Some(&parked),
                    launches: &[],
                    intents: std::slice::from_ref(&applied),
                    change: &base_aba
                }
            )
            .unwrap()
            .attempt
            .state(),
        &AttemptState::Parked(ParkReason::ReviewRound(RoundParkReason::StaleAdmission))
    );
    let human = change
        .apply(&ChangeEvent::ForgeObservedHeadMoved(oid(42)))
        .unwrap();
    assert_eq!(
        admitted.replaced(
            &human,
            &applied,
            &replace_event(),
            ScopeAssessment::WithinScope,
            &permits
        ),
        Err(RoundRefusal::StaleCandidate)
    );
    assert_eq!(
        replaced
            .apply(&ChangeEvent::ForgeObservedHeadMoved(oid(3)))
            .unwrap(),
        replaced
    );
    assert_eq!(next.kind(), RoundKind::ScopedRecheck);
    assert_eq!(
        compile_join(&replaced, &next, Some(&ci), Some(&rev), &[], &permits),
        JoinVerdict::StaleEvidenceExclusion
    );
    for (scope, reason) in [
        (
            ScopeAssessment::ScopeExpanded,
            RoundParkReason::ScopeExpanded,
        ),
        (
            ScopeAssessment::VetoedPathTouched,
            RoundParkReason::VetoedPathTouched,
        ),
    ] {
        let (parked, new_change) = admitted
            .replaced(&change, &applied, &replace_event(), scope, &permits)
            .unwrap();
        assert_eq!(parked.state(), &ReviewRoundState::Parked(reason));
        let step = charged
            .apply(
                AttemptEvent::ReviewRoundParked(reason),
                &AttemptView {
                    review_round: Some(&parked),
                    launches: &[],
                    intents: &[],
                    change: &new_change,
                },
            )
            .unwrap();
        assert_eq!(
            step.attempt.state(),
            &AttemptState::Parked(ParkReason::ReviewRound(reason))
        );
        assert_eq!(step.attempt.budget(), charged.budget());
    }
    intents.push(applied);
    let rebound = charged
        .apply(
            AttemptEvent::CandidateReplaced,
            &AttemptView {
                review_round: None,
                launches: &[],
                intents: &intents,
                change: &replaced,
            },
        )
        .unwrap()
        .attempt;
    assert_eq!(rebound.budget(), charged.budget());
    let failed = review(&replaced, ReviewVerdict::Findings);
    let (parked, _) = next
        .admit_rework(
            ReworkView {
                change: &replaced,
                attempt: &rebound,
                intents: &intents,
                permits: &permits,
                launches: &[],
                ci: None,
                review: Some(&failed),
            },
            op(3),
            &mut fences,
        )
        .unwrap();
    assert_eq!(
        parked.state(),
        &ReviewRoundState::Parked(RoundParkReason::RoundBudgetExhausted)
    );
}

#[test]
fn low_risk_round_and_budget_do_not_reset_on_resume() {
    let change = open();
    assert_eq!(RiskPolicy::classify(true, 1), RiskPolicy::Standard);
    assert_eq!(RiskPolicy::classify(false, 0), RiskPolicy::Standard);
    let round = ReviewRound::first(&change, RiskPolicy::classify(true, 0)).unwrap();
    let (attempt, intents) = prepared_attempt(&change);
    let attempt = attempt
        .accept_budget(&BudgetEvent::LaunchAccepted(scope(0).launch))
        .unwrap();
    let rev = review(&change, ReviewVerdict::Findings);
    let permits = ResourcePermitTable::new(2, 1);
    let (parked, charged) = round
        .admit_rework(
            ReworkView {
                change: &change,
                attempt: &attempt,
                intents: &intents,
                permits: &permits,
                launches: &[],
                ci: None,
                review: Some(&rev),
            },
            op(1),
            &mut FenceTable::at_startup(),
        )
        .unwrap();
    let reason = RoundParkReason::RoundBudgetExhausted;
    assert_eq!(parked.state(), &ReviewRoundState::Parked(reason));
    let view = AttemptView {
        review_round: Some(&parked),
        launches: &[],
        intents: &intents,
        change: &change,
    };
    let moved = change
        .apply(&ChangeEvent::ForgeObservedBaseMoved {
            new_base_oid: oid(42),
        })
        .unwrap();
    let returned = moved
        .apply(&ChangeEvent::ForgeObservedBaseMoved {
            new_base_oid: candidate().target_base_oid,
        })
        .unwrap();
    for current in [&moved, &returned] {
        assert_eq!(
            charged
                .apply(
                    AttemptEvent::ReviewRoundParked(reason),
                    &AttemptView {
                        change: current,
                        ..view
                    }
                )
                .unwrap_err(),
            AttemptRefusal::ReviewRoundNotParked
        );
    }
    for invalid in [None, Some(&round)] {
        assert_eq!(
            charged
                .apply(
                    AttemptEvent::ReviewRoundParked(reason),
                    &AttemptView {
                        review_round: invalid,
                        ..view
                    }
                )
                .unwrap_err(),
            AttemptRefusal::ReviewRoundNotParked
        );
    }
    assert_eq!(
        charged
            .apply(
                AttemptEvent::ReviewRoundParked(RoundParkReason::ScopeExpanded),
                &view
            )
            .unwrap_err(),
        AttemptRefusal::ReviewRoundNotParked
    );
    let pending = pending_push(op(3));
    assert_eq!(
        compile_join(&change, &parked, None, None, &[pending], &permits),
        JoinVerdict::ReplacementPending
    );
    assert_eq!(
        compile_join(&change, &parked, None, None, &[], &permits),
        JoinVerdict::RoundParked
    );
    assert_eq!(
        Why::evidence_join(candidate().pr_number, JoinVerdict::RoundParked).wake,
        vec![Wake::Owner(OwnerAction::InvestigateIncident)]
    );
    let attempt = charged
        .apply(AttemptEvent::ReviewRoundParked(reason), &view)
        .unwrap()
        .attempt;
    let attempt = attempt
        .apply(
            AttemptEvent::OwnerResumed(ParkReason::ReviewRound(reason)),
            &view,
        )
        .unwrap()
        .attempt;
    let replayed = attempt
        .accept_budget(&BudgetEvent::LaunchAccepted(scope(0).launch))
        .unwrap();
    assert_eq!(replayed.budget().launches_used(), 1);
    assert_eq!(replayed.budget().reworks_used(), 0);
}

fn work(n: u8, class: WorkClass) -> WorkId {
    WorkId {
        attempt: AttemptId::new(format!("a-{n}")).unwrap(),
        class,
    }
}

#[test]
fn finish_first_yields_to_other_work_even_if_reconciliation_is_always_due() {
    let mut ledger = WaitLedger::default();
    let reconcile = work(0, WorkClass::Reconcile);
    let rework = work(1, WorkClass::Rework);
    let recheck = work(2, WorkClass::ScopedRecheck);
    let review = work(3, WorkClass::RoundOneReview);
    let ready = work(4, WorkClass::Ready);
    for (id, tick) in [
        (&ready, 1),
        (&review, 2),
        (&recheck, 3),
        (&rework, 4),
        (&reconcile, 5),
    ] {
        ledger.eligible(id.clone(), ObservedAt(tick));
    }
    ledger.eligible(recheck.clone(), ObservedAt(100));
    ledger.eligible(rework.clone(), ObservedAt(0));
    assert_eq!(ledger.wait_since(&recheck), Some(ObservedAt(3)));
    let cadence = NonZeroU64::new(10).unwrap();
    assert_eq!(
        rank_finish_first(&mut ledger, ObservedAt(100), cadence),
        vec![
            reconcile.clone(),
            recheck.clone(),
            rework.clone(),
            review.clone(),
            ready.clone()
        ]
    );
    ledger.dispatched(&reconcile, ObservedAt(100));
    assert_eq!(
        rank_finish_first(&mut ledger, ObservedAt(999), cadence),
        vec![
            recheck.clone(),
            rework.clone(),
            review.clone(),
            ready.clone()
        ]
    );
    ledger.dispatched(&recheck, ObservedAt(999));
    assert_eq!(
        rank_finish_first(&mut ledger, ObservedAt(10), cadence),
        vec![reconcile, rework, review, ready]
    );
}

#[test]
fn reconciliation_cooldown_survives_eligibility_churn_and_clock_rollback() {
    let mut ledger = WaitLedger::default();
    let id = work(0, WorkClass::Reconcile);
    let cadence = NonZeroU64::new(10).unwrap();
    ledger.eligible(id.clone(), ObservedAt(u64::MAX));
    ledger.reconciled(&id, ObservedAt(u64::MAX));
    ledger.ineligible(&id);
    ledger.eligible(id.clone(), ObservedAt(0));
    assert!(rank_finish_first(&mut ledger, ObservedAt(1), cadence).is_empty());
    assert_eq!(
        rank_finish_first(&mut ledger, ObservedAt(10), cadence),
        vec![id]
    );
}

proptest! {
    #![proptest_config(config())]
    #[test]
    fn budget_replay_never_double_charges(actions in prop::collection::vec((any::<bool>(), 0u8..10), 0..100)) {
        let mut budget = AttemptBudget::new(3, 2);
        let mut launches = BTreeSet::new(); let mut reworks = BTreeSet::new();
        for (launch, n) in actions {
            let event = if launch { BudgetEvent::LaunchAccepted(scope(n).launch) } else { BudgetEvent::ReworkAccepted(CandidateEpoch(u64::from(n)), op(n)) };
            let expected = if launch { launches.contains(&n) || launches.len() < 3 } else { reworks.contains(&n) || reworks.len() < 2 };
            let next = budget.apply(&event);
            prop_assert_eq!(next.is_ok(), expected);
            if let Ok(next) = next { budget = next; if launch { launches.insert(n); } else { reworks.insert(n); } }
            prop_assert_eq!(budget.launches_used(), launches.len()); prop_assert_eq!(budget.reworks_used(), reworks.len());
        }
    }

    #[test]
    fn resource_safety_restart_and_reap(actions in prop::collection::vec((0u8..7, 0u8..5), 0..100)) {
        let mut table = ResourcePermitTable::new(2, 1); let mut fences = FenceTable::at_startup();
        for (action, n) in actions {
            let key = scope(n);
            let known = table.occupancy_known();
            let before = table.clone();
            match action {
                0 => { let result = table.reserve(key.clone(), BTreeSet::from([Resource::Heavy, Resource::Browser])); if !known { prop_assert_eq!(result, Err(PermitRefusal::OccupancyUnknown)); prop_assert_eq!(&table, &before); } }
                1 => { if table.spawn(&key).is_ok() { prop_assert!(known); fences.authorize(&key.launch, key.generation).unwrap(); } }
                2 => { if table.stop(&key).is_ok() { fences.fence(&key.launch, key.generation); prop_assert_eq!(table.reserved(Resource::Heavy), before.reserved(Resource::Heavy)); } }
                3 => { table.restart(&mut fences); prop_assert_ne!(fences.admit(&key.launch, key.generation), Admission::Admitted); }
                4 => { let _ = table.confirm_live(&key); }
                5 => { if table.confirm_gone(&key).is_ok() { fences.fence(&key.launch, key.generation); } }
                _ => { let _ = table.reserve(key, BTreeSet::from([Resource::Heavy])); }
            }
            let occupied = (0..5).filter(|n| matches!(table.occupancy(&scope(*n)), Some(Occupancy::Live | Occupancy::Adopted | Occupancy::ReapUnconfirmed))).count();
            prop_assert!(occupied <= table.reserved(Resource::Heavy)); prop_assert!(table.reserved(Resource::Heavy) <= 2); prop_assert!(table.reserved(Resource::Browser) <= 1);
        }
    }

    #[test]
    fn one_replacement_per_epoch_even_on_replay_restart_and_unknown_outcome(actions in prop::collection::vec((0u8..7, 0u8..6), 1..60)) {
        let change = open();
        let (mut attempt, initial_intents) = prepared_attempt(&change);
        let mut round = ReviewRound::first(&change, RiskPolicy::Standard).unwrap();
        let rev = review(&change, ReviewVerdict::Findings);
        let ci = ci_lane(ci_observation(&change));
        let pass = review(&change, ReviewVerdict::Pass);
        let mut intents = initial_intents;
        let mut permits = ResourcePermitTable::new(2, 1);
        let mut fences = FenceTable::at_startup();
        let old = scope(1);
        permits.reserve(old.clone(), BTreeSet::from([Resource::Heavy])).unwrap();
        permits.spawn(&old).unwrap();
        fences.authorize(&old.launch, old.generation).unwrap();
        let launches = [Launch::registered(old.launch.clone(), attempt.id().clone(), old.generation)];
        let mut admitted: Option<OpId> = None;
        for (action, n) in actions {
            match action {
                0 | 1 => {
                    let id = op(n);
                    let result = round.admit_rework(ReworkView { change: &change, attempt: &attempt, intents: &intents, permits: &permits, launches: &launches, ci: None, review: Some(&rev) }, id.clone(), &mut fences);
                    if let Ok((next, charged)) = result {
                        if let Some(prior) = &admitted { prop_assert_eq!(&id, prior); }
                        prop_assert_ne!(fences.admit(&old.launch, old.generation), Admission::Admitted);
                        admitted = Some(id); round = next; attempt = charged;
                    }
                }
                2 => { permits.restart(&mut fences); }
                3 => { let _ = permits.confirm_live(&old); }
                4 => { permits.confirm_gone(&old).unwrap(); }
                5 => {
                    if let ReviewRoundState::ReplacementAdmitted(a) = round.state() && a.can_dispatch(&change, &pending_push(a.op_id.clone()), &permits, &intents) {
                        prop_assert_eq!(permits.occupancy(&old), Some(Occupancy::Gone));
                        intents.push(executing_push(a.op_id.clone()).apply(&IntentEvent::TimedOut).unwrap());
                    }
                }
                _ => {
                    let human = change.apply(&ChangeEvent::ForgeObservedHeadMoved(oid(42))).unwrap();
                    prop_assert_eq!(human.apply(&replace_event()), Err(ChangeRefusal::ExpectedOldMismatch));
                }
            }
            prop_assert!(attempt.budget().reworks_used() <= 1);
            if admitted.is_some() {
                prop_assert_ne!(compile_join(&change, &round, Some(&ci), Some(&pass), &intents, &permits), JoinVerdict::Ready);
            }
            if intents.iter().any(|i| matches!(i.state(), tomte_core::intent::IntentState::OutcomeUnknown(_))) {
                prop_assert_eq!(compile_join(&change, &round, Some(&ci), Some(&pass), &intents, &permits), JoinVerdict::UnknownOutcomeExclusion);
            }
        }
    }

    #[test]
    fn immutable_wait_start_under_duplicate_and_backward_ticks(ticks in prop::collection::vec(any::<u64>(), 0..80)) {
        let mut ledger = WaitLedger::default();
        let older = work(1, WorkClass::Rework); let younger = work(0, WorkClass::ScopedRecheck);
        ledger.eligible(older.clone(), ObservedAt(100)); ledger.eligible(younger.clone(), ObservedAt(200));
        for tick in ticks {
            ledger.eligible(younger.clone(), ObservedAt(tick)); ledger.eligible(older.clone(), ObservedAt(tick));
            prop_assert_eq!(ledger.wait_since(&older), Some(ObservedAt(100)));
            prop_assert_eq!(ledger.wait_since(&younger), Some(ObservedAt(200)));
            prop_assert_eq!(rank_finish_first(&mut ledger, ObservedAt(tick), NonZeroU64::MIN), vec![older.clone(), younger.clone()]);
        }
    }

    #[test]
    fn stale_evidence_never_reanimates_after_ref_motion(moves in prop::collection::vec((any::<bool>(), any::<u8>()), 1..50)) {
        let initial = open(); let ci = ci_lane(ci_observation(&initial)); let rev = review(&initial, ReviewVerdict::Pass);
        let round = ReviewRound::first(&initial, RiskPolicy::Standard).unwrap(); let permits = ResourcePermitTable::new(2, 1);
        let mut current = initial.clone();
        for (base, n) in moves {
            let event = if base { ChangeEvent::ForgeObservedBaseMoved { new_base_oid: oid(n) } } else { ChangeEvent::ForgeObservedHeadMoved(oid(n)) };
            current = current.apply(&event).unwrap();
            if current.epoch() != initial.epoch() { prop_assert_ne!(compile_join(&current, &round, Some(&ci), Some(&rev), &[], &permits), JoinVerdict::Ready); }
        }
    }
}

/// Bug caught: the durable-replay constructor rebuilding a round no
/// transition produces (an admission off the round's binding or head, or
/// admitted without a remaining round, or a low-risk recheck).
#[test]
fn restore_rebuilds_reachable_rounds_only() {
    let change = open();
    let round = ReviewRound::first(&change, RiskPolicy::Standard).unwrap();
    let (attempt, intents) = prepared_attempt(&change);
    let mut ci_obs = ci_observation(&change);
    ci_obs.leaves.insert("test".into(), LeafVerdict::Failed);
    let ci = ci_lane(ci_obs);
    let permits = ResourcePermitTable::new(1, 1);
    let (admitted, _) = round
        .admit_rework(
            ReworkView {
                change: &change,
                attempt: &attempt,
                intents: &intents,
                permits: &permits,
                launches: &[],
                ci: Some(&ci),
                review: None,
            },
            op(1),
            &mut FenceTable::at_startup(),
        )
        .unwrap();
    let ReviewRoundState::ReplacementAdmitted(a) = admitted.state() else {
        panic!("not admitted")
    };
    let rebuilt = |binding: EvidenceBinding, policy, kind, admission: &ReplacementAdmission| {
        ReviewRound::restore(
            binding,
            policy,
            kind,
            ReviewRoundState::ReplacementAdmitted(ReplacementAdmission::restore(
                admission.op_id.clone(),
                admission.expected_remote_old.clone(),
                admission.branch.clone(),
                admission.binding.clone(),
                admission.obsolete().to_vec(),
            )),
        )
    };
    let binding = admitted.binding().clone();
    assert_eq!(
        rebuilt(binding.clone(), RiskPolicy::Standard, RoundKind::First, a),
        Some(admitted.clone())
    );
    let mut other = binding.clone();
    other.base_oid = oid(0x99);
    assert_eq!(
        rebuilt(other, RiskPolicy::Standard, RoundKind::First, a),
        None
    );
    assert_eq!(
        rebuilt(
            binding.clone(),
            RiskPolicy::LowRiskPolicyMatched,
            RoundKind::First,
            a
        ),
        None
    );
    assert_eq!(
        rebuilt(
            binding.clone(),
            RiskPolicy::Standard,
            RoundKind::ScopedRecheck,
            a
        ),
        None
    );
    assert_eq!(
        ReviewRound::restore(
            binding,
            RiskPolicy::LowRiskPolicyMatched,
            RoundKind::ScopedRecheck,
            ReviewRoundState::Open
        ),
        None
    );
}
