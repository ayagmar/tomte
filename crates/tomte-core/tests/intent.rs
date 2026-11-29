//! Intent lifecycle: acceptance scenarios 2, 3, 4, 7 and 10a, and invariants
//! from `docs/spec/tla/IntentJournal.tla` checked over generated sequences.

// Test helpers sit outside #[test] fns, where clippy's test allowances do not
// reach; AGENTS.md exempts tests from the panic and indexing rules.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod common;

use common::*;
use proptest::prelude::*;
use tomte_core::fence::{Admission, FenceRefusal};
use tomte_core::ids::{
    BranchName, InvalidOid, Oid, OpId, ProbeSeq, Quiescence, Rationale, RefName, RefValue, Remote,
    Repo,
};
use tomte_core::intent::{
    AppliedBasis, Divergence, Intent, IntentEvent, IntentRefusal, IntentState, IntentTarget,
    JournalRefusal, NotAppliedBasis, Observation, OwnerDecision, OwnerEvidence, PROBE_CAP,
    PrLookup, Reconcile, RejectionEvidence, SuccessEvidence, UnknownPhase, check_journal_admission,
};

fn step(i: &Intent, e: IntentEvent) -> Intent {
    i.apply(&e).unwrap()
}

fn executing(target: IntentTarget) -> Intent {
    step(
        &intent("op-1", target),
        IntentEvent::Dispatch(Admission::Admitted),
    )
}

fn ref_obs(value: RefValue, local_child: Quiescence) -> Observation {
    Observation::Ref { value, local_child }
}

fn take(probe: u64, observation: Observation) -> IntentEvent {
    IntentEvent::ObservationTaken {
        probe: ProbeSeq(probe),
        observation,
    }
}

fn rationale() -> Rationale {
    Rationale::new("checked the ref by hand").unwrap()
}

fn resolve(decision: OwnerDecision, evidence: OwnerEvidence) -> IntentEvent {
    IntentEvent::OwnerResolved {
        decision,
        rationale: rationale(),
        local_child: Quiescence::Confirmed,
        evidence,
    }
}

fn phase(i: &Intent) -> &UnknownPhase {
    match i.state() {
        IntentState::OutcomeUnknown(u) => &u.phase,
        other => panic!("expected OutcomeUnknown, got {other:?}"),
    }
}

// Scenario 2: a crash before the CAS with the child still running must not
// settle ObservedNotApplied until the child is gone.
#[test]
fn crash_before_cas_waits_for_quiescence_then_settles_not_applied() {
    let unknown = step(&executing(git_ref_target()), IntentEvent::DaemonRestarted);
    assert_eq!(
        unknown.apply(&take(1, ref_obs(at(OID0), Quiescence::NotConfirmed))),
        Err(IntentRefusal::LocalChildNotQuiescent)
    );
    let settled = observe(&unknown, ref_obs(at(OID0), Quiescence::Confirmed)).unwrap();
    assert_eq!(
        settled.state(),
        &IntentState::ObservedNotApplied(NotAppliedBasis::RefObservedAtOld)
    );
}

// Scenario 3: a crash after the CAS wrote the new value reconciles to applied.
#[test]
fn crash_after_cas_reconciles_applied() {
    let unknown = step(&executing(git_ref_target()), IntentEvent::DaemonRestarted);
    let settled = observe(&unknown, ref_obs(at(OID1), Quiescence::Confirmed)).unwrap();
    assert_eq!(
        settled.state(),
        &IntentState::ObservedApplied(AppliedBasis::RefObservedAtNew)
    );
}

// Scenario 4: an owner edit to a third value parks the intent and is never
// auto-settled, even if the ref later returns to an expected value.
#[test]
fn unexpected_ref_divergence_parks_until_owner_resolves() {
    let parked = observe(
        &executing(git_ref_target()),
        ref_obs(at(OID_EXT), Quiescence::Confirmed),
    )
    .unwrap();
    assert_eq!(
        phase(&parked),
        &UnknownPhase::ParkedDivergence(Divergence::Ref {
            observed: at(OID_EXT)
        })
    );
    for value in [at(OID1), at(OID0)] {
        assert_eq!(
            parked.apply(&take(9, ref_obs(value, Quiescence::Confirmed))),
            Err(IntentRefusal::DivergenceParked)
        );
    }
    let resolved = step(
        &parked,
        resolve(OwnerDecision::NotApplied, OwnerEvidence::None),
    );
    assert!(
        matches!(resolved.state(), IntentState::ResolvedByOwner(r) if r.decision == OwnerDecision::NotApplied)
    );
}

// TLA settle-observation-guard: with a divergent observation held, the CAS
// exit status must not settle the intent and drop the divergence.
#[test]
fn held_observation_blocks_dispatch_settlement() {
    let holding = step(
        &executing(git_ref_target()),
        take(1, ref_obs(at(OID_EXT), Quiescence::Confirmed)),
    );
    assert!(matches!(
        holding.state(),
        IntentState::Executing(Reconcile::Holding(_))
    ));
    assert_eq!(
        holding.apply(&IntentEvent::AuthoritativeSuccess(
            SuccessEvidence::LocalCasExitedOk
        )),
        Err(IntentRefusal::ObservationHeld)
    );
    assert_eq!(
        holding.apply(&take(2, ref_obs(at(OID1), Quiescence::Confirmed))),
        Err(IntentRefusal::ObservationHeld)
    );
    let committed = step(&holding, IntentEvent::ObservationCommitted);
    assert!(matches!(
        phase(&committed),
        UnknownPhase::ParkedDivergence(_)
    ));
}

// A timeout or ambiguous error while an observation is held keeps it: the
// commit still settles from it, so a held divergence is never lost.
#[test]
fn timeout_keeps_a_held_observation() {
    for lost in [IntentEvent::TimedOut, IntentEvent::AmbiguousError] {
        let holding = step(
            &executing(git_ref_target()),
            take(1, ref_obs(at(OID_EXT), Quiescence::Confirmed)),
        );
        let unknown = step(&holding, lost);
        assert!(matches!(
            phase(&unknown),
            UnknownPhase::Probing {
                inconclusive_probes: 0,
                reconcile: Reconcile::Holding(_)
            }
        ));
        let committed = step(&unknown, IntentEvent::ObservationCommitted);
        assert!(matches!(
            phase(&committed),
            UnknownPhase::ParkedDivergence(_)
        ));
    }
}

// The owner cannot settle over a held observation; it is committed first.
#[test]
fn owner_cannot_resolve_over_a_held_observation() {
    let parked = (0..PROBE_CAP).fold(
        step(&executing(pr_target()), IntentEvent::TimedOut),
        |i, _| observe(&i, Observation::Pr(PrLookup::NoMatch)).unwrap(),
    );
    let holding = step(&parked, take(9, Observation::Pr(our_pr("op-1", OID_EXT))));
    assert_eq!(
        holding.apply(&resolve(OwnerDecision::Applied, OwnerEvidence::Pr(PR))),
        Err(IntentRefusal::ObservationHeld)
    );
    let diverged = step(&holding, IntentEvent::ObservationCommitted);
    assert!(matches!(
        phase(&diverged),
        UnknownPhase::ParkedDivergence(_)
    ));
    assert!(
        diverged
            .apply(&resolve(OwnerDecision::NotApplied, OwnerEvidence::None))
            .is_ok()
    );
}

#[test]
fn restart_drops_a_held_observation() {
    let holding = step(
        &executing(git_ref_target()),
        take(1, ref_obs(at(OID1), Quiescence::Confirmed)),
    );
    let restarted = step(&holding, IntentEvent::DaemonRestarted);
    assert_eq!(restarted.state().held_observation(), None);
    assert_eq!(
        restarted.apply(&IntentEvent::ObservationCommitted),
        Err(IntentRefusal::NoObservationHeld)
    );
}

// A redelivered inconclusive probe must not spend budget twice.
#[test]
fn redelivered_probe_does_not_spend_budget() {
    let unknown = step(&executing(pr_target()), IntentEvent::TimedOut);
    let probe = take(1, Observation::Pr(PrLookup::NoMatch));
    let once = step(
        &step(&unknown, probe.clone()),
        IntentEvent::ObservationCommitted,
    );
    assert_eq!(once.apply(&probe), Err(IntentRefusal::StaleProbe));
    assert_eq!(
        once.apply(&IntentEvent::ObservationCommitted),
        Err(IntentRefusal::NoObservationHeld)
    );
    assert!(matches!(
        phase(&once),
        UnknownPhase::Probing {
            inconclusive_probes: 1,
            ..
        }
    ));
    // Out of order is refused too.
    let later = step(
        &step(&once, take(5, Observation::ProbeFailed)),
        IntentEvent::ObservationCommitted,
    );
    assert_eq!(
        later.apply(&take(3, Observation::ProbeFailed)),
        Err(IntentRefusal::StaleProbe)
    );
}

#[test]
fn blank_or_raw_rationale_is_unrepresentable() {
    use tomte_core::ids::InvalidRationale;
    use tomte_core::record::RawContent;
    assert_eq!(Rationale::new("  \n"), Err(InvalidRationale::Blank));
    // The rationale is journaled: an owner pasting a token or a diff into it
    // must not put that into the structured record.
    assert_eq!(
        Rationale::new("used ghp_0123456789abcdefghij0123456789 to check"),
        Err(InvalidRationale::Raw(RawContent::Secret))
    );
    assert_eq!(
        Rationale::new("diff --git a/x b/x\n@@ -1 +1 @@"),
        Err(InvalidRationale::Raw(RawContent::Diff))
    );
    assert!(Rationale::new("checked the ref by hand\nit was moved back").is_ok());
}

// ADR-0001 §2: deletion is a Tombstone, never the all-zero sentinel.
#[test]
fn all_zero_oid_is_refused() {
    assert_eq!(Oid::parse(&"0".repeat(40)), Err(InvalidOid::ZeroSentinel));
    assert_eq!(Oid::parse(&"0".repeat(64)), Err(InvalidOid::ZeroSentinel));
    assert_eq!(Oid::parse("0123"), Err(InvalidOid::Malformed));
}

#[test]
fn no_op_targets_are_refused_at_admission() {
    let local = IntentTarget::GitRef {
        ref_name: RefName::new("refs/tomte/tasks/tm-01").unwrap(),
        expected_old: at(OID1),
        expected_new: oid(OID1),
    };
    let remote = IntentTarget::RemotePush {
        remote: Remote::new("origin").unwrap(),
        repo: Repo::new("owner/fixture").unwrap(),
        branch: BranchName::new("tomte/tm-01").unwrap(),
        expected_remote_old: at(CANDIDATE),
        candidate: oid(CANDIDATE),
    };
    for target in [local, remote] {
        assert_eq!(
            check_journal_admission(&[], &intent("op-1", target)),
            Err(JournalRefusal::NoOpTarget)
        );
    }
}

// Scenario 7a: a lost push response reconciles from the remote branch OID; an
// unchanged remote stays unknown.
#[test]
fn lost_push_response_reconciles_from_remote_oid() {
    let unknown = step(&executing(push_target()), IntentEvent::TimedOut);
    let still = observe(&unknown, ref_obs(at(REMOTE_OLD), Quiescence::Confirmed)).unwrap();
    assert!(matches!(still.state(), IntentState::OutcomeUnknown(_)));
    let applied = observe(&still, ref_obs(at(CANDIDATE), Quiescence::Confirmed)).unwrap();
    assert_eq!(
        applied.state(),
        &IntentState::ObservedApplied(AppliedBasis::RemoteObservedAtCandidate)
    );
}

fn our_pr(marker: &str, head: u8) -> PrLookup {
    PrLookup::One {
        pr: PR,
        repo: Repo::new("owner/fixture").unwrap(),
        head_branch: BranchName::new("tomte/tm-01").unwrap(),
        base_branch: BranchName::new("main").unwrap(),
        marker: OpId::new(marker).unwrap(),
        head: oid(head),
    }
}

// Scenario 7b: a lost PR-creation response is discovered by an unambiguous
// marker + OID match; absent or ambiguous lookups never settle and park after
// the probe budget, where a late conclusive lookup still settles.
#[test]
fn lost_pr_response_discovers_unambiguous_match_only() {
    let unknown = step(&executing(pr_target()), IntentEvent::TimedOut);
    let discovered = observe(&unknown, Observation::Pr(our_pr("op-1", CANDIDATE))).unwrap();
    assert_eq!(
        discovered.state(),
        &IntentState::ObservedApplied(AppliedBasis::PrDiscovered(PR))
    );
    assert_eq!(discovered.applied_pr(), Some(PR));

    let mut probing = unknown;
    for lookup in [
        PrLookup::NoMatch,
        PrLookup::Ambiguous,
        our_pr("someone-else", CANDIDATE),
    ] {
        probing = observe(&probing, Observation::Pr(lookup)).unwrap();
    }
    assert_eq!(
        phase(&probing),
        &UnknownPhase::ParkedProbeBudget(Reconcile::Idle)
    );
    let late = observe(&probing, Observation::Pr(our_pr("op-1", CANDIDATE))).unwrap();
    assert_eq!(
        late.state(),
        &IntentState::ObservedApplied(AppliedBasis::PrDiscovered(PR))
    );
}

// The Attempt binds the PR intent to its Change by PR number, so an owner
// resolving a PR creation as applied must name the PR.
#[test]
fn owner_resolving_a_pr_as_applied_must_name_it() {
    let parked = (0..PROBE_CAP).fold(
        step(&executing(pr_target()), IntentEvent::TimedOut),
        |i, _| observe(&i, Observation::Pr(PrLookup::NoMatch)).unwrap(),
    );
    assert_eq!(
        parked.apply(&resolve(OwnerDecision::Applied, OwnerEvidence::None)),
        Err(IntentRefusal::OwnerEvidenceMismatch)
    );
    assert_eq!(
        parked.apply(&resolve(OwnerDecision::NotApplied, OwnerEvidence::Pr(PR))),
        Err(IntentRefusal::OwnerEvidenceMismatch)
    );
    let resolved = step(
        &parked,
        resolve(OwnerDecision::Applied, OwnerEvidence::Pr(PR)),
    );
    assert_eq!(resolved.applied_pr(), Some(PR));
}

#[test]
fn http_500_is_not_a_rejection() {
    let executing = executing(pr_target());
    assert_eq!(
        executing.apply(&IntentEvent::AuthoritativeRejection(
            RejectionEvidence::ForgeStatus(500)
        )),
        Err(IntentRefusal::NotAuthoritativeRejection)
    );
    let rejected = step(
        &executing,
        IntentEvent::AuthoritativeRejection(RejectionEvidence::ForgeStatus(422)),
    );
    assert_eq!(
        rejected.state(),
        &IntentState::ObservedNotApplied(NotAppliedBasis::ForgeRejected(422))
    );
}

// An early lookup while the request is in flight must not turn the real
// response that follows into a refused late answer.
#[test]
fn inconclusive_probe_during_dispatch_keeps_waiting_for_the_response() {
    let probed = observe(&executing(pr_target()), Observation::Pr(PrLookup::NoMatch)).unwrap();
    assert_eq!(probed.state(), &IntentState::Executing(Reconcile::Idle));
    let settled = step(
        &probed,
        IntentEvent::AuthoritativeSuccess(pr_created(PR, oid(CANDIDATE))),
    );
    assert_eq!(
        settled.state(),
        &IntentState::ObservedApplied(AppliedBasis::PrCreatedResponse(PR))
    );
}

// Review finding: the gate must be the last step before the effect, so the
// durable write comes first. `Crossing` refused settles as never dispatched;
// admitted, it executes; a restart before either cannot know, so the
// outcome is unknown, never "not applied".
#[test]
fn crossing_settles_by_the_gate_and_restart_makes_it_unknown() {
    let crossing = step(
        &intent("op-1", push_target()),
        IntentEvent::CrossingJournaled,
    );
    assert_eq!(crossing.state(), &IntentState::Crossing);
    assert_eq!(
        step(
            &crossing,
            IntentEvent::Dispatch(Admission::Refused(FenceRefusal::Fenced))
        )
        .state(),
        &IntentState::ObservedNotApplied(NotAppliedBasis::FencedBeforeDispatch(
            FenceRefusal::Fenced
        ))
    );
    assert_eq!(
        step(&crossing, IntentEvent::Dispatch(Admission::Admitted)).state(),
        &IntentState::Executing(Reconcile::Idle)
    );
    let restarted = step(&crossing, IntentEvent::DaemonRestarted);
    assert!(
        matches!(
            restarted.state(),
            IntentState::OutcomeUnknown(tomte_core::intent::Unknown {
                cause: tomte_core::intent::UnknownCause::DaemonRestarted,
                ..
            })
        ),
        "{:?}",
        restarted.state()
    );
    assert_eq!(
        crossing.apply(&IntentEvent::AuthoritativeSuccess(
            SuccessEvidence::PushExitedOk
        )),
        Err(IntentRefusal::NotValidInState)
    );
}

// Review finding: a created PR is credited only with this intent's repo,
// head branch and base branch, as discovery is.
#[test]
fn pr_response_for_another_base_does_not_settle() {
    let other_base = SuccessEvidence::PrCreated {
        pr: PR,
        repo: Repo::new("owner/fixture").unwrap(),
        head_branch: BranchName::new("tomte/tm-01").unwrap(),
        base_branch: BranchName::new("release").unwrap(),
        head: oid(CANDIDATE),
    };
    assert_eq!(
        executing(pr_target()).apply(&IntentEvent::AuthoritativeSuccess(other_base)),
        Err(IntentRefusal::EvidenceMismatch)
    );
}

#[test]
fn pr_response_with_other_head_does_not_settle() {
    assert_eq!(
        executing(pr_target()).apply(&IntentEvent::AuthoritativeSuccess(pr_created(
            PR,
            oid(OID_EXT)
        ))),
        Err(IntentRefusal::EvidenceMismatch)
    );
}

// Scenario 10a: the fence wins at the ordering point; nothing is dispatched.
#[test]
fn fenced_dispatch_settles_not_applied_without_dispatch() {
    let refused = step(
        &intent("op-1", push_target()),
        IntentEvent::Dispatch(Admission::Refused(FenceRefusal::Fenced)),
    );
    assert_eq!(
        refused.state(),
        &IntentState::ObservedNotApplied(NotAppliedBasis::FencedBeforeDispatch(
            FenceRefusal::Fenced
        ))
    );
}

#[test]
fn one_unresolved_intent_per_ref_and_retries_supersede_settled_intents() {
    let first = intent("op-1", git_ref_target());
    assert_eq!(check_journal_admission(&[], &first), Ok(()));
    let journal = vec![first.clone()];
    let second = Intent::new(
        OpId::new("op-2").unwrap(),
        git_ref_target(),
        Some(OpId::new("op-1").unwrap()),
    );
    assert_eq!(
        check_journal_admission(&journal, &second),
        Err(JournalRefusal::RefBusy(OpId::new("op-1").unwrap()))
    );
    assert_eq!(
        check_journal_admission(&journal, &intent("op-3", push_target())),
        Ok(())
    );

    let settled = step(
        &first,
        IntentEvent::Dispatch(Admission::Refused(FenceRefusal::NotAuthorized)),
    );
    assert_eq!(check_journal_admission(&[settled], &second), Ok(()));
}

// ---- Generated sequences ----------------------------------------------------

/// The local Git CAS subprocess, as in the TLA model's `inFlightProc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Proc {
    Idle,
    Running,
    ExitedOk,
    ExitedFail,
}

/// One TLA action, or a test-only perturbation.
#[derive(Debug, Clone)]
enum Action {
    JournalAndSpawn {
        fenced: bool,
    },
    GitCasSucceed,
    GitCasFail,
    SettleOk,
    /// `ObserveRefForReconcile`.
    Observe,
    /// `CommitObservedSettlement`.
    Commit,
    DaemonCrash,
    TimedOut,
    ProbeFailed,
    OwnerResolve(OwnerDecision),
    ExternalOwnerEdit(u8),
    /// Re-deliver the previous event verbatim (duplicates, retries).
    Duplicate,
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        any::<bool>().prop_map(|fenced| Action::JournalAndSpawn { fenced }),
        Just(Action::GitCasSucceed),
        Just(Action::GitCasFail),
        Just(Action::SettleOk),
        Just(Action::SettleOk),
        Just(Action::Observe),
        Just(Action::Observe),
        Just(Action::Commit),
        Just(Action::Commit),
        Just(Action::DaemonCrash),
        Just(Action::TimedOut),
        Just(Action::ProbeFailed),
        prop_oneof![
            Just(OwnerDecision::Applied),
            Just(OwnerDecision::NotApplied)
        ]
        .prop_map(Action::OwnerResolve),
        prop_oneof![Just(OID0), Just(OID1), Just(OID_EXT)].prop_map(Action::ExternalOwnerEdit),
        Just(Action::ExternalOwnerEdit(OID0)),
        Just(Action::Duplicate),
    ]
}

/// The world and the TLA ghost variables, maintained by the test from the
/// world's own facts rather than from the machine's claims.
struct World {
    git_ref: RefValue,
    proc: Proc,
    next_probe: u64,
    /// `everApplied`: the CAS wrote Oid1.
    ever_applied: bool,
    /// `everObservedExt`: a commit settled from a held observation of neither
    /// expected value.
    ever_observed_ext: bool,
    /// `settleBasis` for the applied settlement, judged at the settling step.
    applied_basis_ok: bool,
    accepted_commits: u8,
}

impl World {
    fn quiescence(&self) -> Quiescence {
        if self.proc == Proc::Running {
            Quiescence::NotConfirmed
        } else {
            Quiescence::Confirmed
        }
    }
}

fn is_expected(value: &RefValue) -> bool {
    value == &at(OID0) || value == &at(OID1)
}

proptest! {
    #![proptest_config(config())]

    /// The Rust machine, driven by honest evidence from a world that runs the
    /// TLA actions in any order (crashes, owner edits and duplicates at any
    /// point, observe and commit as separate steps), keeps every
    /// `IntentJournal.tla` safety invariant after every action, including
    /// world-only actions and refused events.
    #[test]
    fn git_ref_intent_keeps_tla_invariants(actions in proptest::collection::vec(action(), 0..50)) {
        let mut world = World {
            git_ref: at(OID0), proc: Proc::Idle, next_probe: 1, ever_applied: false,
            ever_observed_ext: false, applied_basis_ok: true, accepted_commits: 0,
        };
        let mut machine = intent("op-1", git_ref_target());
        let mut last: Option<IntentEvent> = None;

        for action in actions {
            let event = match action {
                Action::JournalAndSpawn { fenced } => Some(IntentEvent::Dispatch(if fenced {
                    Admission::Refused(FenceRefusal::Fenced)
                } else {
                    Admission::Admitted
                })),
                Action::GitCasSucceed => {
                    if world.proc == Proc::Running && world.git_ref == at(OID0) {
                        world.git_ref = at(OID1);
                        world.proc = Proc::ExitedOk;
                        world.ever_applied = true;
                    }
                    None
                }
                Action::GitCasFail => {
                    if world.proc == Proc::Running {
                        world.proc = Proc::ExitedFail;
                    }
                    None
                }
                // The daemon that spawned the child reports its exit status
                // whenever it sees one, held observation or not.
                Action::SettleOk => (world.proc == Proc::ExitedOk
                    && matches!(machine.state(), IntentState::Executing(_)))
                    .then_some(IntentEvent::AuthoritativeSuccess(SuccessEvidence::LocalCasExitedOk)),
                Action::Observe => {
                    world.next_probe += 1;
                    Some(take(world.next_probe, ref_obs(world.git_ref.clone(), world.quiescence())))
                }
                Action::Commit => Some(IntentEvent::ObservationCommitted),
                Action::DaemonCrash => Some(IntentEvent::DaemonRestarted),
                Action::TimedOut => Some(IntentEvent::TimedOut),
                Action::ProbeFailed => {
                    world.next_probe += 1;
                    Some(take(world.next_probe, Observation::ProbeFailed))
                }
                Action::OwnerResolve(decision) => Some(IntentEvent::OwnerResolved {
                    decision,
                    rationale: rationale(),
                    local_child: world.quiescence(),
                    evidence: OwnerEvidence::None,
                }),
                Action::ExternalOwnerEdit(n) => {
                    world.git_ref = at(n);
                    None
                }
                Action::Duplicate => last.clone(),
            };

            if let Some(event) = event {
                last = Some(event.clone());
                let before = machine.clone();
                if let Ok(after) = machine.apply(&event) {
                    // Terminal intents are immutable.
                    prop_assert!(!before.state().is_terminal(), "terminal accepted {:?}", event);
                    // TimedOut is not Failed.
                    if matches!(event, IntentEvent::TimedOut | IntentEvent::AmbiguousError | IntentEvent::DaemonRestarted) {
                        prop_assert!(!after.state().is_terminal());
                    }
                    // NoSettlementIgnoresObservation: a dispatch response
                    // never settles over a held observation.
                    if matches!(event, IntentEvent::AuthoritativeSuccess(_) | IntentEvent::AuthoritativeRejection(_)) {
                        prop_assert_eq!(before.state().held_observation(), None);
                    }
                    if before.state() == &IntentState::Pending && matches!(after.state(), IntentState::Executing(_)) {
                        world.proc = Proc::Running;
                    }
                    if event == IntentEvent::ObservationCommitted {
                        world.accepted_commits = world.accepted_commits.saturating_add(1);
                        if let Some(Observation::Ref { value, .. }) = before.state().held_observation()
                            && !is_expected(value)
                        {
                            world.ever_observed_ext = true;
                        }
                    }
                    // AppliedHasBasis, judged from the world at the settling step.
                    if let IntentState::ObservedApplied(basis) = after.state() {
                        world.applied_basis_ok = match basis {
                            AppliedBasis::LocalCasExitedOk => world.ever_applied && world.proc == Proc::ExitedOk,
                            AppliedBasis::RefObservedAtNew => matches!(
                                before.state().held_observation(),
                                Some(Observation::Ref { value, local_child: Quiescence::Confirmed }) if value == &at(OID1)
                            ),
                            _ => false,
                        };
                    }
                    machine = after;
                }
            }

            // Invariants over the current state, after every action.
            let state = machine.state();
            // NoSettleNotAppliedWhileRunning.
            if matches!(state, IntentState::ObservedNotApplied(_)) {
                prop_assert_ne!(world.proc, Proc::Running);
            }
            // NoSilentOverwriteOnDivergence.
            if world.ever_observed_ext {
                prop_assert!(matches!(state, IntentState::OutcomeUnknown(_) | IntentState::ResolvedByOwner(_)));
            }
            if matches!(state, IntentState::ObservedApplied(_)) {
                prop_assert!(world.applied_basis_ok);
            }
            if let IntentState::ObservedNotApplied(basis) = state {
                prop_assert!(matches!(basis, NotAppliedBasis::RefObservedAtOld | NotAppliedBasis::FencedBeforeDispatch(_)));
            }
            if state.is_terminal() {
                prop_assert_eq!(state.held_observation(), None);
            }
            // The probe budget counts committed probes only.
            if let IntentState::OutcomeUnknown(u) = state
                && let UnknownPhase::Probing { inconclusive_probes, .. } = u.phase
            {
                prop_assert!(inconclusive_probes <= world.accepted_commits);
                prop_assert!(inconclusive_probes < PROBE_CAP);
            }
        }
    }
}

fn any_quiescence() -> impl Strategy<Value = Quiescence> {
    prop_oneof![Just(Quiescence::Confirmed), Just(Quiescence::NotConfirmed)]
}

fn any_ref_value() -> impl Strategy<Value = RefValue> {
    prop_oneof![
        Just(RefValue::Absent),
        prop_oneof![
            Just(OID0),
            Just(OID1),
            Just(OID_EXT),
            Just(CANDIDATE),
            Just(REMOTE_OLD)
        ]
        .prop_map(at),
    ]
}

/// Any event, including mismatched evidence, stale probe numbers and
/// duplicated commits.
fn any_event() -> impl Strategy<Value = IntentEvent> {
    let admission = prop_oneof![
        Just(Admission::Admitted),
        Just(Admission::Refused(FenceRefusal::Fenced)),
        Just(Admission::Refused(FenceRefusal::StaleGeneration)),
    ];
    let success = prop_oneof![
        Just(SuccessEvidence::LocalCasExitedOk),
        Just(SuccessEvidence::PushExitedOk),
        prop_oneof![Just(CANDIDATE), Just(OID_EXT)].prop_map(|h| pr_created(PR, oid(h))),
    ];
    let rejection = prop_oneof![
        Just(RejectionEvidence::RemotePushRejected),
        prop_oneof![
            Just(400u16),
            Just(422),
            Just(408),
            Just(429),
            Just(500),
            Just(502)
        ]
        .prop_map(RejectionEvidence::ForgeStatus),
    ];
    let lookup = prop_oneof![
        Just(PrLookup::NoMatch),
        Just(PrLookup::Ambiguous),
        Just(our_pr("op-1", CANDIDATE)),
        Just(our_pr("op-1", OID_EXT)),
        Just(our_pr("op-9", CANDIDATE)),
    ];
    let observation = prop_oneof![
        (any_ref_value(), any_quiescence())
            .prop_map(|(value, local_child)| Observation::Ref { value, local_child }),
        lookup.prop_map(Observation::Pr),
        Just(Observation::ProbeFailed),
    ];
    let evidence = prop_oneof![Just(OwnerEvidence::None), Just(OwnerEvidence::Pr(PR))];
    prop_oneof![
        admission.prop_map(IntentEvent::Dispatch),
        Just(IntentEvent::CrossingJournaled),
        success.prop_map(IntentEvent::AuthoritativeSuccess),
        rejection.prop_map(IntentEvent::AuthoritativeRejection),
        Just(IntentEvent::TimedOut),
        Just(IntentEvent::AmbiguousError),
        Just(IntentEvent::DaemonRestarted),
        (1u64..12, observation).prop_map(|(probe, observation)| take(probe, observation)),
        Just(IntentEvent::ObservationCommitted),
        Just(IntentEvent::ObservationCommitted),
        (
            prop_oneof![
                Just(OwnerDecision::Applied),
                Just(OwnerDecision::NotApplied)
            ],
            any_quiescence(),
            evidence
        )
            .prop_map(
                |(decision, local_child, evidence)| IntentEvent::OwnerResolved {
                    decision,
                    rationale: rationale(),
                    local_child,
                    evidence
                }
            ),
    ]
}

fn any_target() -> impl Strategy<Value = IntentTarget> {
    prop_oneof![
        Just(git_ref_target()),
        Just(push_target()),
        Just(pr_target())
    ]
}

proptest! {
    #![proptest_config(config())]

    /// Over arbitrary event streams (out of order, duplicated, mismatched),
    /// settlement always rests on evidence valid for the target kind, probes
    /// are taken in strictly increasing order, and divergence is sticky.
    #[test]
    fn settlement_rests_on_target_evidence(target in any_target(), events in proptest::collection::vec(any_event(), 0..50)) {
        let mut machine = intent("op-1", target.clone());
        let mut diverged = false;
        let mut taken: Vec<u64> = Vec::new();
        for event in events {
            let Ok(after) = machine.apply(&event) else { continue };
            prop_assert!(!machine.state().is_terminal(), "terminal intent accepted {:?}", event);
            if let IntentEvent::ObservationTaken { probe, .. } = &event {
                prop_assert!(taken.iter().all(|t| *t < probe.0), "probe {:?} reused or out of order", probe);
                taken.push(probe.0);
            }
            if let IntentState::OutcomeUnknown(u) = after.state() {
                if let UnknownPhase::Probing { inconclusive_probes, .. } = u.phase {
                    prop_assert!(inconclusive_probes < PROBE_CAP);
                    prop_assert!(usize::from(inconclusive_probes) <= taken.len());
                }
                if matches!(u.phase, UnknownPhase::ParkedDivergence(_)) {
                    diverged = true;
                }
            }
            if diverged {
                prop_assert!(matches!(after.state(), IntentState::OutcomeUnknown(_) | IntentState::ResolvedByOwner(_)));
            }
            if after.state().is_terminal() {
                let ok = match (&target, after.state()) {
                    (IntentTarget::PrCreate { .. }, IntentState::ResolvedByOwner(r)) => {
                        (r.decision == OwnerDecision::Applied) == matches!(r.evidence, OwnerEvidence::Pr(_))
                    }
                    (_, IntentState::ResolvedByOwner(r)) => r.evidence == OwnerEvidence::None,
                    (_, IntentState::ObservedNotApplied(NotAppliedBasis::FencedBeforeDispatch(_))) => true,
                    (IntentTarget::GitRef { .. }, IntentState::ObservedApplied(b)) => {
                        matches!(b, AppliedBasis::LocalCasExitedOk | AppliedBasis::RefObservedAtNew)
                    }
                    (IntentTarget::GitRef { .. }, IntentState::ObservedNotApplied(b)) => *b == NotAppliedBasis::RefObservedAtOld,
                    (IntentTarget::RemotePush { .. }, IntentState::ObservedApplied(b)) => {
                        matches!(b, AppliedBasis::PushReportedOk | AppliedBasis::RemoteObservedAtCandidate)
                    }
                    (IntentTarget::RemotePush { .. }, IntentState::ObservedNotApplied(b)) => *b == NotAppliedBasis::RemoteRejectedPush,
                    (IntentTarget::PrCreate { .. }, IntentState::ObservedApplied(b)) => {
                        matches!(b, AppliedBasis::PrCreatedResponse(_) | AppliedBasis::PrDiscovered(_))
                    }
                    (IntentTarget::PrCreate { .. }, IntentState::ObservedNotApplied(b)) => {
                        matches!(b, NotAppliedBasis::ForgeRejected(400 | 401 | 403 | 404 | 422))
                    }
                    (_, _) => false,
                };
                prop_assert!(ok, "{:?} settled {:?} after {:?}", target, after.state(), event);
            }
            machine = after;
        }
    }

    /// The journal never holds two unresolved intents for one ref, whatever
    /// order intents are proposed and settled in.
    #[test]
    fn journal_holds_one_unresolved_intent_per_ref(
        ops in proptest::collection::vec((0u8..3, any::<bool>(), 0usize..8, any::<bool>()), 0..30)
    ) {
        let targets = [git_ref_target(), push_target(), pr_target()];
        let mut journal: Vec<Intent> = Vec::new();
        for (n, (which, settle, pick, supersede)) in ops.into_iter().enumerate() {
            if settle {
                if let Some(slot) = journal.get_mut(pick)
                    && let Ok(next) = slot.apply(&IntentEvent::Dispatch(Admission::Refused(FenceRefusal::Fenced)))
                {
                    *slot = next;
                }
                continue;
            }
            let target = targets[usize::from(which)].clone();
            let supersedes = if supersede { journal.get(pick).map(|i| i.op_id().clone()) } else { None };
            let candidate = Intent::new(OpId::new(format!("op-{n}")).unwrap(), target, supersedes);
            if check_journal_admission(&journal, &candidate).is_ok() {
                journal.push(candidate);
            }
            for key_owner in &journal {
                let open = journal
                    .iter()
                    .filter(|i| !i.state().is_terminal() && i.target().serial_key() == key_owner.target().serial_key())
                    .count();
                prop_assert!(open <= 1);
            }
        }
    }
}
