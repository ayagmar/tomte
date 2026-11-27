//! Intent lifecycle: acceptance scenarios 2, 3, 4, 7 and 10a, and invariants
//! from `docs/spec/tla/IntentJournal.tla` checked over generated sequences.

// Test helpers sit outside #[test] fns, where clippy's test allowances do not
// reach; AGENTS.md exempts tests from the panic and indexing rules.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod common;

use common::*;
use proptest::prelude::*;
use tomte_core::fence::{Admission, FenceRefusal};
use tomte_core::ids::{BranchName, OpId, Quiescence, Rationale, RefValue, Repo};
use tomte_core::intent::{
    AppliedBasis, Divergence, Intent, IntentEvent, IntentRefusal, IntentState, IntentTarget,
    JournalRefusal, NotAppliedBasis, Observation, OwnerDecision, PROBE_CAP, PrLookup,
    RejectionEvidence, SuccessEvidence, UnknownPhase, check_journal_admission,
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

fn observed(value: RefValue, local_child: Quiescence) -> IntentEvent {
    IntentEvent::Observed(Observation::Ref { value, local_child })
}

fn rationale() -> Rationale {
    Rationale::new("checked the ref by hand").unwrap()
}

// Scenario 2: a crash before the CAS with the child still running must not
// settle ObservedNotApplied until the child is gone.
#[test]
fn crash_before_cas_waits_for_quiescence_then_settles_not_applied() {
    let unknown = step(&executing(git_ref_target()), IntentEvent::DaemonRestarted);
    assert_eq!(
        unknown.apply(&observed(at(OID0), Quiescence::NotConfirmed)),
        Err(IntentRefusal::LocalChildNotQuiescent)
    );
    let settled = step(&unknown, observed(at(OID0), Quiescence::Confirmed));
    assert_eq!(
        settled.state(),
        &IntentState::ObservedNotApplied(NotAppliedBasis::RefObservedAtOld)
    );
}

// Scenario 3: a crash after the CAS wrote the new value reconciles to applied.
#[test]
fn crash_after_cas_reconciles_applied() {
    let unknown = step(&executing(git_ref_target()), IntentEvent::DaemonRestarted);
    let settled = step(&unknown, observed(at(OID1), Quiescence::Confirmed));
    assert_eq!(
        settled.state(),
        &IntentState::ObservedApplied(AppliedBasis::RefObservedAtNew)
    );
}

// Scenario 4: an owner edit to a third value parks the intent and is never
// auto-settled, even if the ref later returns to an expected value.
#[test]
fn unexpected_ref_divergence_parks_until_owner_resolves() {
    let parked = step(
        &executing(git_ref_target()),
        observed(at(OID_EXT), Quiescence::Confirmed),
    );
    assert!(matches!(
        parked.state(),
        IntentState::OutcomeUnknown(u)
            if u.phase == UnknownPhase::ParkedDivergence(Divergence::Ref { observed: at(OID_EXT) })
    ));
    for value in [at(OID1), at(OID0)] {
        assert_eq!(
            parked.apply(&observed(value, Quiescence::Confirmed)),
            Err(IntentRefusal::DivergenceParked)
        );
    }
    let resolved = step(
        &parked,
        IntentEvent::OwnerResolved {
            decision: OwnerDecision::NotApplied,
            rationale: rationale(),
            local_child: Quiescence::Confirmed,
        },
    );
    assert!(
        matches!(resolved.state(), IntentState::ResolvedByOwner(r) if r.decision == OwnerDecision::NotApplied)
    );
}

#[test]
fn blank_rationale_is_unrepresentable() {
    assert!(Rationale::new("  \n").is_err());
}

// Scenario 7a: a lost push response reconciles from the remote branch OID; an
// unchanged remote stays unknown.
#[test]
fn lost_push_response_reconciles_from_remote_oid() {
    let unknown = step(&executing(push_target()), IntentEvent::TimedOut);
    let still = step(&unknown, observed(at(REMOTE_OLD), Quiescence::Confirmed));
    assert!(matches!(still.state(), IntentState::OutcomeUnknown(_)));
    let applied = step(&still, observed(at(CANDIDATE), Quiescence::Confirmed));
    assert_eq!(
        applied.state(),
        &IntentState::ObservedApplied(AppliedBasis::RemoteObservedAtCandidate)
    );
}

fn our_pr(marker: &str, head: u8) -> PrLookup {
    PrLookup::One {
        pr: PR,
        repo: Repo::new("owner/fixture"),
        head_branch: BranchName::new("tomte/tm-01"),
        base_branch: BranchName::new("main"),
        marker: OpId::new(marker),
        head: oid(head),
    }
}

// Scenario 7b: a lost PR-creation response is discovered by an unambiguous
// marker + OID match; absent or ambiguous lookups never settle and park after
// the probe budget.
#[test]
fn lost_pr_response_discovers_unambiguous_match_only() {
    let unknown = step(&executing(pr_target()), IntentEvent::TimedOut);
    let discovered = step(
        &unknown,
        IntentEvent::Observed(Observation::Pr(our_pr("op-1", CANDIDATE))),
    );
    assert_eq!(
        discovered.state(),
        &IntentState::ObservedApplied(AppliedBasis::PrDiscovered(PR))
    );

    let mut probing = unknown;
    for lookup in [
        PrLookup::NoMatch,
        PrLookup::Ambiguous,
        our_pr("someone-else", CANDIDATE),
    ] {
        probing = step(&probing, IntentEvent::Observed(Observation::Pr(lookup)));
    }
    assert!(matches!(
        probing.state(),
        IntentState::OutcomeUnknown(u) if u.phase == UnknownPhase::ParkedProbeBudget
    ));
}

// An early lookup while the request is in flight must not turn the real
// response that follows into a refused late answer.
#[test]
fn inconclusive_probe_during_dispatch_keeps_waiting_for_the_response() {
    let probed = step(
        &executing(pr_target()),
        IntentEvent::Observed(Observation::Pr(PrLookup::NoMatch)),
    );
    assert_eq!(probed.state(), &IntentState::Executing);
    let settled = step(
        &probed,
        IntentEvent::AuthoritativeSuccess(SuccessEvidence::PrCreated {
            pr: PR,
            head: oid(CANDIDATE),
        }),
    );
    assert_eq!(
        settled.state(),
        &IntentState::ObservedApplied(AppliedBasis::PrCreatedResponse(PR))
    );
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

#[test]
fn pr_response_with_other_head_does_not_settle() {
    assert_eq!(
        executing(pr_target()).apply(&IntentEvent::AuthoritativeSuccess(
            SuccessEvidence::PrCreated {
                pr: PR,
                head: oid(OID_EXT),
            }
        )),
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
    let second = Intent::new(OpId::new("op-2"), git_ref_target(), Some(OpId::new("op-1")));
    assert_eq!(
        check_journal_admission(&journal, &second),
        Err(JournalRefusal::RefBusy(OpId::new("op-1")))
    );
    let unrelated = intent("op-3", push_target());
    assert_eq!(check_journal_admission(&journal, &unrelated), Ok(()));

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
    Observe,
    DaemonCrash,
    TimedOut,
    ProbeFailed,
    OwnerResolve(OwnerDecision),
    ExternalOwnerEdit(u8),
    /// Re-deliver the previous event (duplicates, retries).
    Duplicate,
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        any::<bool>().prop_map(|fenced| Action::JournalAndSpawn { fenced }),
        Just(Action::GitCasSucceed),
        Just(Action::GitCasFail),
        Just(Action::SettleOk),
        Just(Action::Observe),
        Just(Action::Observe),
        Just(Action::DaemonCrash),
        Just(Action::TimedOut),
        Just(Action::ProbeFailed),
        prop_oneof![
            Just(OwnerDecision::Applied),
            Just(OwnerDecision::NotApplied)
        ]
        .prop_map(Action::OwnerResolve),
        prop_oneof![Just(OID0), Just(OID1), Just(OID_EXT)].prop_map(Action::ExternalOwnerEdit),
        Just(Action::Duplicate),
    ]
}

struct World {
    git_ref: RefValue,
    proc: Proc,
    ever_applied: bool,
    ever_observed_ext: bool,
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

proptest! {
    #![proptest_config(config())]

    /// The Rust machine, driven by honest evidence from a world that runs the
    /// TLA actions in any order (crashes at any point, owner edits at any
    /// point, duplicates), keeps every `IntentJournal.tla` safety invariant.
    #[test]
    fn git_ref_intent_keeps_tla_invariants(actions in proptest::collection::vec(action(), 0..40)) {
        let mut world = World { git_ref: at(OID0), proc: Proc::Idle, ever_applied: false, ever_observed_ext: false };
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
                // Only the daemon that spawned the child sees its exit status.
                Action::SettleOk => (world.proc == Proc::ExitedOk
                    && machine.state() == &IntentState::Executing)
                    .then_some(IntentEvent::AuthoritativeSuccess(SuccessEvidence::LocalCasExitedOk)),
                Action::Observe => Some(observed(world.git_ref.clone(), world.quiescence())),
                Action::DaemonCrash => Some(IntentEvent::DaemonRestarted),
                Action::TimedOut => Some(IntentEvent::TimedOut),
                Action::ProbeFailed => Some(IntentEvent::Observed(Observation::ProbeFailed)),
                Action::OwnerResolve(decision) => Some(IntentEvent::OwnerResolved {
                    decision,
                    rationale: rationale(),
                    local_child: world.quiescence(),
                }),
                Action::ExternalOwnerEdit(n) => {
                    world.git_ref = at(n);
                    None
                }
                Action::Duplicate => last.clone(),
            };
            let Some(event) = event else { continue };
            last = Some(event.clone());

            let before = machine.clone();
            let Ok(after) = machine.apply(&event) else { continue };

            // Spawning follows only an admitted dispatch.
            if before.state() == &IntentState::Pending && after.state() == &IntentState::Executing {
                world.proc = Proc::Running;
            }
            if let IntentEvent::Observed(Observation::Ref { value, .. }) = &event
                && value != &at(OID0) && value != &at(OID1)
            {
                world.ever_observed_ext = true;
            }

            // Terminal intents are immutable.
            prop_assert!(!before.state().is_terminal());
            // TimedOut is not Failed: these never settle.
            if matches!(event, IntentEvent::TimedOut | IntentEvent::AmbiguousError | IntentEvent::DaemonRestarted) {
                prop_assert!(!after.state().is_terminal());
            }
            // NoSettleNotAppliedWhileRunning.
            if matches!(after.state(), IntentState::ObservedNotApplied(_)) {
                prop_assert_ne!(world.proc, Proc::Running);
            }
            // NoSilentOverwriteOnDivergence.
            if world.ever_observed_ext {
                prop_assert!(matches!(after.state(), IntentState::OutcomeUnknown(_) | IntentState::ResolvedByOwner(_)));
            }
            // AppliedHasBasis.
            if let IntentState::ObservedApplied(basis) = after.state() {
                match basis {
                    AppliedBasis::LocalCasExitedOk => prop_assert!(world.ever_applied),
                    AppliedBasis::RefObservedAtNew => prop_assert_eq!(&world.git_ref, &at(OID1)),
                    other => prop_assert!(false, "basis {:?} is not a Git ref basis", other),
                }
            }
            if let IntentState::ObservedNotApplied(basis) = after.state() {
                prop_assert!(matches!(
                    basis,
                    NotAppliedBasis::RefObservedAtOld | NotAppliedBasis::FencedBeforeDispatch(_)
                ));
            }
            machine = after;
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

/// Any event, including mismatched evidence for the target kind.
fn any_event() -> impl Strategy<Value = IntentEvent> {
    let admission = prop_oneof![
        Just(Admission::Admitted),
        Just(Admission::Refused(FenceRefusal::Fenced)),
        Just(Admission::Refused(FenceRefusal::StaleGeneration)),
    ];
    let success = prop_oneof![
        Just(SuccessEvidence::LocalCasExitedOk),
        Just(SuccessEvidence::PushExitedOk),
        prop_oneof![Just(CANDIDATE), Just(OID_EXT)].prop_map(|h| SuccessEvidence::PrCreated {
            pr: PR,
            head: oid(h)
        }),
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
    prop_oneof![
        admission.prop_map(IntentEvent::Dispatch),
        success.prop_map(IntentEvent::AuthoritativeSuccess),
        rejection.prop_map(IntentEvent::AuthoritativeRejection),
        Just(IntentEvent::TimedOut),
        Just(IntentEvent::AmbiguousError),
        Just(IntentEvent::DaemonRestarted),
        observation.prop_map(IntentEvent::Observed),
        (
            prop_oneof![
                Just(OwnerDecision::Applied),
                Just(OwnerDecision::NotApplied)
            ],
            any_quiescence()
        )
            .prop_map(|(decision, local_child)| IntentEvent::OwnerResolved {
                decision,
                rationale: rationale(),
                local_child
            }),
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
    /// settlement always rests on evidence valid for the target kind.
    #[test]
    fn settlement_rests_on_target_evidence(target in any_target(), events in proptest::collection::vec(any_event(), 0..40)) {
        let mut machine = intent("op-1", target.clone());
        let mut diverged = false;
        for event in events {
            let Ok(after) = machine.apply(&event) else { continue };
            prop_assert!(!machine.state().is_terminal(), "terminal intent accepted {:?}", event);

            if let IntentState::OutcomeUnknown(u) = after.state() {
                if let UnknownPhase::Probing { inconclusive_probes } = u.phase {
                    prop_assert!(inconclusive_probes < PROBE_CAP);
                }
                if matches!(u.phase, UnknownPhase::ParkedDivergence(_)) {
                    diverged = true;
                }
            }
            // Divergence is sticky: only the owner settles it.
            if diverged {
                prop_assert!(matches!(after.state(), IntentState::OutcomeUnknown(_) | IntentState::ResolvedByOwner(_)));
            }
            if after.state().is_terminal() {
                let ok = match (&target, after.state()) {
                    (_, IntentState::ResolvedByOwner(_)) => true,
                    (_, IntentState::ObservedNotApplied(NotAppliedBasis::FencedBeforeDispatch(_))) => true,
                    (IntentTarget::GitRef { .. }, IntentState::ObservedApplied(b)) => {
                        matches!(b, AppliedBasis::LocalCasExitedOk | AppliedBasis::RefObservedAtNew)
                    }
                    (IntentTarget::GitRef { .. }, IntentState::ObservedNotApplied(b)) => {
                        *b == NotAppliedBasis::RefObservedAtOld
                    }
                    (IntentTarget::RemotePush { .. }, IntentState::ObservedApplied(b)) => {
                        matches!(b, AppliedBasis::PushReportedOk | AppliedBasis::RemoteObservedAtCandidate)
                    }
                    (IntentTarget::RemotePush { .. }, IntentState::ObservedNotApplied(b)) => {
                        *b == NotAppliedBasis::RemoteRejectedPush
                    }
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
            let candidate = Intent::new(OpId::new(format!("op-{n}")), target, supersedes);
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
