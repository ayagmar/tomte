//! `Intent`: the external and cross-boundary effect lifecycle
//! (`docs/spec/state-machines.md` §1, `docs/spec/tla/IntentJournal.tla`).
//!
//! Settlement is decided here from typed evidence, never from a caller's
//! claim of the outcome. No evidence type carries agent text, so an agent
//! claim cannot satisfy any settlement guard. `TimedOut` is not `Failed`:
//! timeouts, ambiguous errors and restarts only ever reach `OutcomeUnknown`.
//!
//! Reconciliation is two steps, as in the TLA model: `ObservationTaken`
//! holds an observation (`ObserveRefForReconcile`), `ObservationCommitted`
//! settles from it (`CommitObservedSettlement`). While an observation is
//! held, a dispatch response cannot settle the intent, so a held divergence
//! is never dropped. Probes carry a strictly increasing [`ProbeSeq`], so a
//! redelivered probe is refused and never spends probe budget twice.

use crate::fence::{Admission, FenceRefusal};
use crate::ids::{
    BranchName, Oid, OpId, PrNumber, ProbeSeq, Quiescence, Rationale, RefName, RefValue, Remote,
    Repo,
};

/// Inconclusive probes allowed before an `OutcomeUnknown` intent parks for
/// the owner.
pub const PROBE_CAP: u8 = 3;

/// What an intent mutates, with the values recovery compares against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntentTarget {
    /// A local Git ref CAS (`git update-ref <ref> <new> <old>`).
    GitRef {
        /// The ref being updated.
        ref_name: RefName,
        /// The value the CAS requires before the update.
        expected_old: RefValue,
        /// The value the CAS writes.
        expected_new: Oid,
    },
    /// A remote branch push of an exact candidate object.
    RemotePush {
        /// The remote pushed to.
        remote: Remote,
        /// The forge repository behind `remote`, resolved by `tomted` from
        /// trusted configuration, never from agent output. The Attempt binds
        /// it to the PR's repository.
        repo: Repo,
        /// The remote branch.
        branch: BranchName,
        /// The remote branch value the push expects to replace.
        expected_remote_old: RefValue,
        /// The exact object pushed.
        candidate: Oid,
    },
    /// A forge PR creation, discoverable by its `<!-- tomte:intent=<op_id> -->`
    /// body marker.
    PrCreate {
        /// The forge repository.
        repo: Repo,
        /// The PR head branch.
        head_branch: BranchName,
        /// The PR base branch.
        base_branch: BranchName,
        /// The exact head object the PR must carry.
        candidate: Oid,
    },
}

/// The per-ref serialization key: at most one unresolved intent per key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SerialKey {
    /// A local Git ref.
    LocalRef(RefName),
    /// A remote branch.
    RemoteBranch(Remote, BranchName),
    /// A forge PR identified by repository and head branch.
    PullRequest(Repo, BranchName),
}

impl IntentTarget {
    /// Whether a local subprocess performs the mutation, so ref observations
    /// need its quiescence.
    pub fn has_local_child(&self) -> bool {
        match self {
            Self::GitRef { .. } | Self::RemotePush { .. } => true,
            Self::PrCreate { .. } => false,
        }
    }

    /// The ref (or PR identity) this target serializes on.
    pub fn serial_key(&self) -> SerialKey {
        match self {
            Self::GitRef { ref_name, .. } => SerialKey::LocalRef(ref_name.clone()),
            Self::RemotePush { remote, branch, .. } => {
                SerialKey::RemoteBranch(remote.clone(), branch.clone())
            }
            Self::PrCreate {
                repo, head_branch, ..
            } => SerialKey::PullRequest(repo.clone(), head_branch.clone()),
        }
    }
}

/// Why an intent is `OutcomeUnknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownCause {
    /// The dispatch timed out.
    TimedOut,
    /// The dispatch returned an error that does not prove rejection.
    AmbiguousError,
    /// The daemon restarted while the intent was `Executing`.
    DaemonRestarted,
    /// An observation during dispatch matched neither expected outcome.
    DivergenceObserved,
}

/// What a reconcile observation saw that matches neither expected outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Divergence {
    /// A ref is at neither the expected old nor the expected new value
    /// (`UnexpectedRefDivergence`).
    Ref {
        /// The observed value.
        observed: RefValue,
    },
    /// The PR carrying this intent's marker has a different head object.
    PrHead {
        /// The discovered PR.
        pr: PrNumber,
        /// Its observed head object.
        observed_head: Oid,
    },
}

/// The reconcile step of a non-terminal intent (the TLA model's `observedRef`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconcile {
    /// No observation held.
    Idle,
    /// An observation was taken and awaits `ObservationCommitted`.
    Holding(Observation),
}

/// The reconcile phase of an `OutcomeUnknown` intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownPhase {
    /// The reconciler is still probing.
    Probing {
        /// Inconclusive probes committed so far, below [`PROBE_CAP`].
        inconclusive_probes: u8,
        /// The held observation, if any.
        reconcile: Reconcile,
    },
    /// Divergence recorded: automatic settlement is refused for good, and the
    /// owner's value is never overwritten. No observation can be held.
    ParkedDivergence(Divergence),
    /// The probe budget is spent: polling stops until the owner resolves, but
    /// a late conclusive observation still settles.
    ParkedProbeBudget(Reconcile),
}

/// The `OutcomeUnknown` details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unknown {
    /// What made the outcome unknown.
    pub cause: UnknownCause,
    /// Where reconciliation stands.
    pub phase: UnknownPhase,
}

/// The authoritative evidence an `ObservedApplied` settlement rests on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppliedBasis {
    /// The local Git CAS subprocess exited successfully.
    LocalCasExitedOk,
    /// The local ref was observed at `expected_new` after quiescence.
    RefObservedAtNew,
    /// The push subprocess reported the remote branch updated.
    PushReportedOk,
    /// The remote branch was observed at the candidate after quiescence.
    RemoteObservedAtCandidate,
    /// The forge's PR-creation response named this PR with the candidate head.
    PrCreatedResponse(PrNumber),
    /// Exactly one PR matched repo, head, base, marker and candidate head.
    PrDiscovered(PrNumber),
}

/// The evidence an `ObservedNotApplied` settlement rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotAppliedBasis {
    /// The fence refused dispatch at the ordering point; nothing left the daemon.
    FencedBeforeDispatch(FenceRefusal),
    /// The local ref was observed at `expected_old` after quiescence.
    RefObservedAtOld,
    /// The remote explicitly rejected the push.
    RemoteRejectedPush,
    /// The forge answered with an authoritative client-error status.
    ForgeRejected(u16),
}

/// The owner's manual settlement decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerDecision {
    /// The owner confirmed the target state is applied.
    Applied,
    /// The owner confirmed the target state is not applied.
    NotApplied,
}

/// What the owner observed. Resolving a PR creation as applied must name the
/// PR, so the Attempt can bind it to its Change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerEvidence {
    /// No forge object to name (ref targets, or not applied).
    None,
    /// The PR the owner found for a `PrCreate` intent.
    Pr(PrNumber),
}

/// A recorded owner resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerResolution {
    /// The decision.
    pub decision: OwnerDecision,
    /// Why the owner decided so.
    pub rationale: Rationale,
    /// What the owner observed.
    pub evidence: OwnerEvidence,
    /// The unknown state the owner resolved, kept as evidence.
    pub resolved: Unknown,
}

/// The `Intent` lifecycle states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntentState {
    /// Journaled, not dispatched.
    Pending,
    /// Journaled as crossing the ordering point: the gate decision follows
    /// with no durable write in between, and an admitted effect may already
    /// be running. A fence refusal still settles it as not dispatched; a
    /// restart cannot tell, so it makes the outcome unknown.
    Crossing,
    /// Dispatched past the ordering point, awaiting an authoritative response.
    Executing(Reconcile),
    /// Outcome not known; reconcile or owner resolution required.
    OutcomeUnknown(Unknown),
    /// Terminal: the intended target state was authoritatively observed.
    ObservedApplied(AppliedBasis),
    /// Terminal: not applied, with quiescence and authoritative evidence.
    ObservedNotApplied(NotAppliedBasis),
    /// Terminal: the owner settled it with a rationale.
    ResolvedByOwner(OwnerResolution),
}

impl IntentState {
    /// Terminal states are immutable.
    pub fn is_terminal(&self) -> bool {
        match self {
            Self::Pending | Self::Crossing | Self::Executing(_) | Self::OutcomeUnknown(_) => false,
            Self::ObservedApplied(_) | Self::ObservedNotApplied(_) | Self::ResolvedByOwner(_) => {
                true
            }
        }
    }

    /// The settled outcome, if any.
    pub fn outcome(&self) -> Option<OwnerDecision> {
        match self {
            Self::Pending | Self::Crossing | Self::Executing(_) | Self::OutcomeUnknown(_) => None,
            Self::ObservedApplied(_) => Some(OwnerDecision::Applied),
            Self::ObservedNotApplied(_) => Some(OwnerDecision::NotApplied),
            Self::ResolvedByOwner(resolution) => Some(resolution.decision),
        }
    }

    /// The observation held for commit, if any.
    pub fn held_observation(&self) -> Option<&Observation> {
        match self {
            Self::Executing(Reconcile::Holding(observation))
            | Self::OutcomeUnknown(Unknown {
                phase:
                    UnknownPhase::Probing {
                        reconcile: Reconcile::Holding(observation),
                        ..
                    }
                    | UnknownPhase::ParkedProbeBudget(Reconcile::Holding(observation)),
                ..
            }) => Some(observation),
            Self::Pending
            | Self::Crossing
            | Self::Executing(Reconcile::Idle)
            | Self::OutcomeUnknown(_)
            | Self::ObservedApplied(_)
            | Self::ObservedNotApplied(_)
            | Self::ResolvedByOwner(_) => None,
        }
    }
}

/// A dispatch's immediate authoritative success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuccessEvidence {
    /// The local Git CAS subprocess exited 0 (`IntentJournal.tla` `SettleOk`).
    LocalCasExitedOk,
    /// The push subprocess exited 0 and reported the branch updated.
    PushExitedOk,
    /// The forge returned the created PR with its identity and head object.
    PrCreated {
        /// The created PR.
        pr: PrNumber,
        /// Its base repository as returned by the forge.
        repo: Repo,
        /// Its head branch as returned by the forge.
        head_branch: BranchName,
        /// Its base branch as returned by the forge.
        base_branch: BranchName,
        /// Its head object as returned by the forge.
        head: Oid,
    },
}

/// A dispatch's immediate authoritative rejection. A response received means
/// the request is quiescent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionEvidence {
    /// The remote reported the push rejected and the subprocess exited.
    RemotePushRejected,
    /// The forge answered with this HTTP status.
    ForgeStatus(u16),
}

/// A PR lookup by repo, head branch, base branch and intent marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrLookup {
    /// No PR matched.
    NoMatch,
    /// Exactly one PR matched; its identity is re-checked here.
    One {
        /// The PR.
        pr: PrNumber,
        /// Its repository.
        repo: Repo,
        /// Its head branch.
        head_branch: BranchName,
        /// Its base branch.
        base_branch: BranchName,
        /// The intent marker found in its body.
        marker: OpId,
        /// Its head object.
        head: Oid,
    },
    /// Several PRs matched: never settled automatically.
    Ambiguous,
}

/// A reconcile probe result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    /// A ref read: the local ref for `GitRef`, the remote branch for
    /// `RemotePush`, with the local subprocess's quiescence at read time.
    Ref {
        /// The value read.
        value: RefValue,
        /// Whether the mutation subprocess had exited when the ref was read.
        local_child: Quiescence,
    },
    /// A PR lookup, for `PrCreate`.
    Pr(PrLookup),
    /// The probe itself failed (network error, timeout).
    ProbeFailed,
}

/// Events the `Intent` machine accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntentEvent {
    /// The dispatch gate's decision at the atomic ordering point
    /// (`DispatchAdmitted` when admitted).
    Dispatch(Admission),
    /// The dispatcher is about to cross the ordering point. Journaled before
    /// the gate, so that no durable write separates the gate from the effect.
    CrossingJournaled,
    /// `AuthoritativeSuccess`.
    AuthoritativeSuccess(SuccessEvidence),
    /// `AuthoritativeRejection`.
    AuthoritativeRejection(RejectionEvidence),
    /// The dispatch timed out.
    TimedOut,
    /// The dispatch failed ambiguously (connection reset, HTTP 5xx, ...).
    AmbiguousError,
    /// The daemon restarted. Drops any held observation.
    DaemonRestarted,
    /// A reconcile probe result is held (TLA `ObserveRefForReconcile`).
    ObservationTaken {
        /// Strictly increasing per intent; a stale or repeated probe is refused.
        probe: ProbeSeq,
        /// What the probe saw.
        observation: Observation,
    },
    /// The held observation is committed (TLA `CommitObservedSettlement`):
    /// `ReconciledApplied`, `ReconciledNotApplied`, `UnexpectedDivergence` or
    /// an inconclusive probe, decided here.
    ObservationCommitted,
    /// `OwnerResolved`: the only manual settlement path.
    OwnerResolved {
        /// The decision.
        decision: OwnerDecision,
        /// The non-blank rationale.
        rationale: Rationale,
        /// The local subprocess must be quiescent.
        local_child: Quiescence,
        /// What the owner observed; required for an applied PR creation.
        evidence: OwnerEvidence,
    },
}

/// Why the `Intent` machine refused an event. A refused event changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntentRefusal {
    /// The intent is settled; settled intents are immutable. Retry with a new
    /// intent that supersedes this one.
    Terminal,
    /// The event has no transition from the current state.
    NotValidInState,
    /// The evidence is for a different kind of target, or names a different
    /// object than the target expects.
    EvidenceMismatch,
    /// The forge status does not prove the request was rejected (5xx,
    /// timeouts, rate limits). Report it as `AmbiguousError`.
    NotAuthoritativeRejection,
    /// A local CAS failure is not a rejection: observe the ref after the
    /// subprocess exits.
    RejectionNeedsRefObservation,
    /// The local subprocess may still be running; wait for quiescence.
    LocalChildNotQuiescent,
    /// Divergence is recorded; only the owner can settle this intent.
    DivergenceParked,
    /// The intent is still being probed; the owner resolves only parked intents.
    NotParkedForOwner,
    /// An observation is held: commit it before anything else settles the intent.
    ObservationHeld,
    /// No observation is held to commit.
    NoObservationHeld,
    /// The probe sequence is not above the last one taken: a redelivery or an
    /// out-of-order probe.
    StaleProbe,
    /// Resolving a PR creation as applied must name the PR; other resolutions
    /// must not name one.
    OwnerEvidenceMismatch,
}

/// Forge statuses that prove a request was not applied.
const AUTHORITATIVE_REJECTIONS: [u16; 5] = [400, 401, 403, 404, 422];

/// What one observation proves about the target.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Classification {
    Applied(AppliedBasis),
    NotApplied(NotAppliedBasis),
    Diverged(Divergence),
    Inconclusive,
}

/// Why a new intent may not be journaled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalRefusal {
    /// A new intent must start `Pending`.
    NotPending,
    /// The expected old value already equals the intended value (local CAS or
    /// remote push): recovery could not tell applied from not applied.
    NoOpTarget,
    /// The op id is already journaled.
    DuplicateOpId,
    /// Another intent for the same ref is unresolved.
    RefBusy(OpId),
    /// The superseded intent does not exist.
    SupersededUnknown,
    /// The superseded intent is not settled yet.
    SupersededNotTerminal,
    /// The superseded intent is for a different ref.
    SupersededOtherRef,
}

/// One journaled external intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Intent {
    op_id: OpId,
    target: IntentTarget,
    supersedes: Option<OpId>,
    last_probe: ProbeSeq,
    state: IntentState,
}

impl Intent {
    /// A new `Pending` intent. Check it with [`check_journal_admission`]
    /// before journaling.
    pub fn new(op_id: OpId, target: IntentTarget, supersedes: Option<OpId>) -> Self {
        Self {
            op_id,
            target,
            supersedes,
            last_probe: ProbeSeq(0),
            state: IntentState::Pending,
        }
    }

    /// The op id.
    pub fn op_id(&self) -> &OpId {
        &self.op_id
    }

    /// The target.
    pub fn target(&self) -> &IntentTarget {
        &self.target
    }

    /// The intent this one retries, if any.
    pub fn supersedes(&self) -> Option<&OpId> {
        self.supersedes.as_ref()
    }

    /// The current state.
    pub fn state(&self) -> &IntentState {
        &self.state
    }

    /// The last probe taken; the next must be greater.
    pub fn last_probe(&self) -> ProbeSeq {
        self.last_probe
    }

    /// The PR a settled-applied `PrCreate` intent created, from its evidence.
    pub fn applied_pr(&self) -> Option<PrNumber> {
        match &self.state {
            IntentState::ObservedApplied(
                AppliedBasis::PrCreatedResponse(pr) | AppliedBasis::PrDiscovered(pr),
            ) => Some(*pr),
            IntentState::ResolvedByOwner(OwnerResolution {
                decision: OwnerDecision::Applied,
                evidence: OwnerEvidence::Pr(pr),
                ..
            }) => Some(*pr),
            IntentState::Pending
            | IntentState::Crossing
            | IntentState::Executing(_)
            | IntentState::OutcomeUnknown(_)
            | IntentState::ObservedApplied(_)
            | IntentState::ObservedNotApplied(_)
            | IntentState::ResolvedByOwner(_) => None,
        }
    }

    /// Applies `event`, returning the next intent or the refusal. The
    /// transition table is `docs/spec/state-machines.md` §1.
    pub fn apply(&self, event: &IntentEvent) -> Result<Self, IntentRefusal> {
        let next = self.next_state(event)?;
        let last_probe = match event {
            IntentEvent::ObservationTaken { probe, .. } => *probe,
            IntentEvent::Dispatch(_)
            | IntentEvent::CrossingJournaled
            | IntentEvent::AuthoritativeSuccess(_)
            | IntentEvent::AuthoritativeRejection(_)
            | IntentEvent::TimedOut
            | IntentEvent::AmbiguousError
            | IntentEvent::DaemonRestarted
            | IntentEvent::ObservationCommitted
            | IntentEvent::OwnerResolved { .. } => self.last_probe,
        };
        Ok(Self {
            state: next,
            last_probe,
            ..self.clone()
        })
    }

    fn next_state(&self, event: &IntentEvent) -> Result<IntentState, IntentRefusal> {
        match &self.state {
            IntentState::Pending => match event {
                IntentEvent::Dispatch(Admission::Admitted) => {
                    Ok(IntentState::Executing(Reconcile::Idle))
                }
                IntentEvent::Dispatch(Admission::Refused(why)) => Ok(
                    IntentState::ObservedNotApplied(NotAppliedBasis::FencedBeforeDispatch(*why)),
                ),
                // Nothing crossed the ordering point; restart leaves it pending.
                IntentEvent::DaemonRestarted => Ok(IntentState::Pending),
                IntentEvent::CrossingJournaled => Ok(IntentState::Crossing),
                IntentEvent::AuthoritativeSuccess(_)
                | IntentEvent::AuthoritativeRejection(_)
                | IntentEvent::TimedOut
                | IntentEvent::AmbiguousError
                | IntentEvent::ObservationTaken { .. }
                | IntentEvent::ObservationCommitted
                | IntentEvent::OwnerResolved { .. } => Err(IntentRefusal::NotValidInState),
            },
            IntentState::Crossing => match event {
                IntentEvent::Dispatch(Admission::Admitted) => {
                    Ok(IntentState::Executing(Reconcile::Idle))
                }
                IntentEvent::Dispatch(Admission::Refused(why)) => Ok(
                    IntentState::ObservedNotApplied(NotAppliedBasis::FencedBeforeDispatch(*why)),
                ),
                // The gate may have admitted an effect that is still running.
                IntentEvent::DaemonRestarted => {
                    Ok(unknown(UnknownCause::DaemonRestarted, Reconcile::Idle))
                }
                IntentEvent::CrossingJournaled
                | IntentEvent::AuthoritativeSuccess(_)
                | IntentEvent::AuthoritativeRejection(_)
                | IntentEvent::TimedOut
                | IntentEvent::AmbiguousError
                | IntentEvent::ObservationTaken { .. }
                | IntentEvent::ObservationCommitted
                | IntentEvent::OwnerResolved { .. } => Err(IntentRefusal::NotValidInState),
            },
            IntentState::Executing(reconcile) => match event {
                // TLA `SettleOk` requires `observedRef = "none"`.
                IntentEvent::AuthoritativeSuccess(_) | IntentEvent::AuthoritativeRejection(_)
                    if matches!(reconcile, Reconcile::Holding(_)) =>
                {
                    Err(IntentRefusal::ObservationHeld)
                }
                IntentEvent::AuthoritativeSuccess(evidence) => self
                    .success_basis(evidence)
                    .map(IntentState::ObservedApplied),
                IntentEvent::AuthoritativeRejection(evidence) => self
                    .rejection_basis(*evidence)
                    .map(IntentState::ObservedNotApplied),
                // A held observation survives a timeout or ambiguous error
                // and is committed from OutcomeUnknown; only a restart loses
                // it (TLA `DaemonCrash`), after which the reconciler observes
                // again.
                IntentEvent::TimedOut => Ok(unknown(UnknownCause::TimedOut, reconcile.clone())),
                IntentEvent::AmbiguousError => {
                    Ok(unknown(UnknownCause::AmbiguousError, reconcile.clone()))
                }
                IntentEvent::DaemonRestarted => {
                    Ok(unknown(UnknownCause::DaemonRestarted, Reconcile::Idle))
                }
                IntentEvent::ObservationTaken { probe, observation } => {
                    self.take(reconcile, *probe, observation)?;
                    Ok(IntentState::Executing(Reconcile::Holding(
                        observation.clone(),
                    )))
                }
                IntentEvent::ObservationCommitted => match reconcile {
                    Reconcile::Idle => Err(IntentRefusal::NoObservationHeld),
                    Reconcile::Holding(observation) => match self.classify(observation)? {
                        // The dispatch is still answerable; an inconclusive
                        // probe must not shadow the response that follows.
                        Classification::Inconclusive => Ok(IntentState::Executing(Reconcile::Idle)),
                        decided @ (Classification::Applied(_)
                        | Classification::NotApplied(_)
                        | Classification::Diverged(_)) => Ok(settle(
                            decided,
                            UnknownCause::DivergenceObserved,
                            UnknownPhase::Probing {
                                inconclusive_probes: 0,
                                reconcile: Reconcile::Idle,
                            },
                        )),
                    },
                },
                IntentEvent::Dispatch(_)
                | IntentEvent::CrossingJournaled
                | IntentEvent::OwnerResolved { .. } => Err(IntentRefusal::NotValidInState),
            },
            IntentState::OutcomeUnknown(current) => match event {
                // TLA `DaemonCrash`: the held observation is lost.
                IntentEvent::DaemonRestarted => Ok(IntentState::OutcomeUnknown(Unknown {
                    cause: current.cause,
                    phase: with_reconcile(&current.phase, Reconcile::Idle),
                })),
                IntentEvent::ObservationTaken { probe, observation } => match &current.phase {
                    UnknownPhase::ParkedDivergence(_) => Err(IntentRefusal::DivergenceParked),
                    UnknownPhase::Probing { reconcile, .. }
                    | UnknownPhase::ParkedProbeBudget(reconcile) => {
                        self.take(reconcile, *probe, observation)?;
                        Ok(IntentState::OutcomeUnknown(Unknown {
                            cause: current.cause,
                            phase: with_reconcile(
                                &current.phase,
                                Reconcile::Holding(observation.clone()),
                            ),
                        }))
                    }
                },
                IntentEvent::ObservationCommitted => match &current.phase {
                    UnknownPhase::ParkedDivergence(_) => Err(IntentRefusal::DivergenceParked),
                    UnknownPhase::Probing {
                        reconcile: Reconcile::Idle,
                        ..
                    }
                    | UnknownPhase::ParkedProbeBudget(Reconcile::Idle) => {
                        Err(IntentRefusal::NoObservationHeld)
                    }
                    UnknownPhase::Probing {
                        reconcile: Reconcile::Holding(observation),
                        ..
                    }
                    | UnknownPhase::ParkedProbeBudget(Reconcile::Holding(observation)) => {
                        let classification = self.classify(observation)?;
                        Ok(settle(
                            classification,
                            current.cause,
                            with_reconcile(&current.phase, Reconcile::Idle),
                        ))
                    }
                },
                IntentEvent::OwnerResolved {
                    decision,
                    rationale,
                    local_child,
                    evidence,
                } => {
                    if *local_child == Quiescence::NotConfirmed {
                        return Err(IntentRefusal::LocalChildNotQuiescent);
                    }
                    match &current.phase {
                        UnknownPhase::Probing { .. } => {
                            return Err(IntentRefusal::NotParkedForOwner);
                        }
                        // The held observation is committed first; it may
                        // settle the intent or park it on a divergence.
                        UnknownPhase::ParkedProbeBudget(Reconcile::Holding(_)) => {
                            return Err(IntentRefusal::ObservationHeld);
                        }
                        UnknownPhase::ParkedProbeBudget(Reconcile::Idle)
                        | UnknownPhase::ParkedDivergence(_) => {}
                    }
                    let evidence_ok = match (&self.target, decision, evidence) {
                        (
                            IntentTarget::PrCreate { .. },
                            OwnerDecision::Applied,
                            OwnerEvidence::Pr(_),
                        ) => true,
                        (
                            IntentTarget::PrCreate { .. },
                            OwnerDecision::Applied,
                            OwnerEvidence::None,
                        ) => false,
                        (_, OwnerDecision::NotApplied, OwnerEvidence::None) => true,
                        (
                            IntentTarget::GitRef { .. } | IntentTarget::RemotePush { .. },
                            OwnerDecision::Applied,
                            OwnerEvidence::None,
                        ) => true,
                        (_, OwnerDecision::NotApplied, OwnerEvidence::Pr(_)) => false,
                        (
                            IntentTarget::GitRef { .. } | IntentTarget::RemotePush { .. },
                            OwnerDecision::Applied,
                            OwnerEvidence::Pr(_),
                        ) => false,
                    };
                    if !evidence_ok {
                        return Err(IntentRefusal::OwnerEvidenceMismatch);
                    }
                    Ok(IntentState::ResolvedByOwner(OwnerResolution {
                        decision: *decision,
                        rationale: rationale.clone(),
                        evidence: *evidence,
                        resolved: current.clone(),
                    }))
                }
                // A late response after a timeout or restart is not trusted:
                // reconcile through an observation instead.
                IntentEvent::Dispatch(_)
                | IntentEvent::CrossingJournaled
                | IntentEvent::AuthoritativeSuccess(_)
                | IntentEvent::AuthoritativeRejection(_)
                | IntentEvent::TimedOut
                | IntentEvent::AmbiguousError => Err(IntentRefusal::NotValidInState),
            },
            IntentState::ObservedApplied(_)
            | IntentState::ObservedNotApplied(_)
            | IntentState::ResolvedByOwner(_) => Err(IntentRefusal::Terminal),
        }
    }

    /// Guards for taking an observation: none held, a fresh probe, and
    /// evidence valid for the target (quiescence included).
    fn take(
        &self,
        reconcile: &Reconcile,
        probe: ProbeSeq,
        observation: &Observation,
    ) -> Result<(), IntentRefusal> {
        if let Reconcile::Holding(_) = reconcile {
            return Err(IntentRefusal::ObservationHeld);
        }
        if probe <= self.last_probe {
            return Err(IntentRefusal::StaleProbe);
        }
        self.classify(observation).map(|_| ())
    }

    fn success_basis(&self, evidence: &SuccessEvidence) -> Result<AppliedBasis, IntentRefusal> {
        match (&self.target, evidence) {
            (IntentTarget::GitRef { .. }, SuccessEvidence::LocalCasExitedOk) => {
                Ok(AppliedBasis::LocalCasExitedOk)
            }
            (IntentTarget::RemotePush { .. }, SuccessEvidence::PushExitedOk) => {
                Ok(AppliedBasis::PushReportedOk)
            }
            (
                IntentTarget::PrCreate {
                    repo,
                    head_branch,
                    base_branch,
                    candidate,
                },
                SuccessEvidence::PrCreated {
                    pr,
                    repo: found_repo,
                    head_branch: found_head,
                    base_branch: found_base,
                    head,
                },
            ) if head == candidate
                && found_repo == repo
                && found_head == head_branch
                && found_base == base_branch =>
            {
                Ok(AppliedBasis::PrCreatedResponse(*pr))
            }
            (
                IntentTarget::GitRef { .. },
                SuccessEvidence::PushExitedOk | SuccessEvidence::PrCreated { .. },
            )
            | (
                IntentTarget::RemotePush { .. },
                SuccessEvidence::LocalCasExitedOk | SuccessEvidence::PrCreated { .. },
            )
            | (
                IntentTarget::PrCreate { .. },
                SuccessEvidence::LocalCasExitedOk
                | SuccessEvidence::PushExitedOk
                | SuccessEvidence::PrCreated { .. },
            ) => Err(IntentRefusal::EvidenceMismatch),
        }
    }

    fn rejection_basis(
        &self,
        evidence: RejectionEvidence,
    ) -> Result<NotAppliedBasis, IntentRefusal> {
        match (&self.target, evidence) {
            (
                IntentTarget::GitRef { .. },
                RejectionEvidence::RemotePushRejected | RejectionEvidence::ForgeStatus(_),
            ) => Err(IntentRefusal::RejectionNeedsRefObservation),
            (IntentTarget::RemotePush { .. }, RejectionEvidence::RemotePushRejected) => {
                Ok(NotAppliedBasis::RemoteRejectedPush)
            }
            (IntentTarget::PrCreate { .. }, RejectionEvidence::ForgeStatus(status)) => {
                if AUTHORITATIVE_REJECTIONS.contains(&status) {
                    Ok(NotAppliedBasis::ForgeRejected(status))
                } else {
                    Err(IntentRefusal::NotAuthoritativeRejection)
                }
            }
            (IntentTarget::RemotePush { .. }, RejectionEvidence::ForgeStatus(_))
            | (IntentTarget::PrCreate { .. }, RejectionEvidence::RemotePushRejected) => {
                Err(IntentRefusal::EvidenceMismatch)
            }
        }
    }

    /// The three-way observation rule of ADR-0001 §4.
    fn classify(&self, observation: &Observation) -> Result<Classification, IntentRefusal> {
        match (&self.target, observation) {
            (_, Observation::ProbeFailed) => Ok(Classification::Inconclusive),
            (
                _,
                Observation::Ref {
                    local_child: Quiescence::NotConfirmed,
                    ..
                },
            ) => match &self.target {
                IntentTarget::GitRef { .. } | IntentTarget::RemotePush { .. } => {
                    Err(IntentRefusal::LocalChildNotQuiescent)
                }
                IntentTarget::PrCreate { .. } => Err(IntentRefusal::EvidenceMismatch),
            },
            (
                IntentTarget::GitRef {
                    expected_old,
                    expected_new,
                    ..
                },
                Observation::Ref {
                    value,
                    local_child: Quiescence::Confirmed,
                },
            ) => Ok(if value == &RefValue::At(expected_new.clone()) {
                Classification::Applied(AppliedBasis::RefObservedAtNew)
            } else if value == expected_old {
                Classification::NotApplied(NotAppliedBasis::RefObservedAtOld)
            } else {
                Classification::Diverged(Divergence::Ref {
                    observed: value.clone(),
                })
            }),
            (
                IntentTarget::RemotePush {
                    expected_remote_old,
                    candidate,
                    ..
                },
                Observation::Ref {
                    value,
                    local_child: Quiescence::Confirmed,
                },
            ) => Ok(if value == &RefValue::At(candidate.clone()) {
                Classification::Applied(AppliedBasis::RemoteObservedAtCandidate)
            } else if value == expected_remote_old {
                // An unchanged remote after a timeout is inconclusive (ADR-0001 §4).
                Classification::Inconclusive
            } else {
                Classification::Diverged(Divergence::Ref {
                    observed: value.clone(),
                })
            }),
            (
                IntentTarget::PrCreate {
                    repo,
                    head_branch,
                    base_branch,
                    candidate,
                },
                Observation::Pr(lookup),
            ) => Ok(match lookup {
                PrLookup::NoMatch | PrLookup::Ambiguous => Classification::Inconclusive,
                PrLookup::One {
                    pr,
                    repo: found_repo,
                    head_branch: found_head,
                    base_branch: found_base,
                    marker,
                    head,
                } => {
                    let ours = found_repo == repo
                        && found_head == head_branch
                        && found_base == base_branch
                        && marker == &self.op_id;
                    if !ours {
                        Classification::Inconclusive
                    } else if head == candidate {
                        Classification::Applied(AppliedBasis::PrDiscovered(*pr))
                    } else {
                        Classification::Diverged(Divergence::PrHead {
                            pr: *pr,
                            observed_head: head.clone(),
                        })
                    }
                }
            }),
            (IntentTarget::GitRef { .. } | IntentTarget::RemotePush { .. }, Observation::Pr(_))
            | (IntentTarget::PrCreate { .. }, Observation::Ref { .. }) => {
                Err(IntentRefusal::EvidenceMismatch)
            }
        }
    }
}

fn unknown(cause: UnknownCause, reconcile: Reconcile) -> IntentState {
    IntentState::OutcomeUnknown(Unknown {
        cause,
        phase: UnknownPhase::Probing {
            inconclusive_probes: 0,
            reconcile,
        },
    })
}

/// `phase` with its held observation replaced.
fn with_reconcile(phase: &UnknownPhase, reconcile: Reconcile) -> UnknownPhase {
    match phase {
        UnknownPhase::Probing {
            inconclusive_probes,
            ..
        } => UnknownPhase::Probing {
            inconclusive_probes: *inconclusive_probes,
            reconcile,
        },
        UnknownPhase::ParkedProbeBudget(_) => UnknownPhase::ParkedProbeBudget(reconcile),
        UnknownPhase::ParkedDivergence(divergence) => {
            UnknownPhase::ParkedDivergence(divergence.clone())
        }
    }
}

/// The next state after a committed observation. `phase` has no held
/// observation.
fn settle(classification: Classification, cause: UnknownCause, phase: UnknownPhase) -> IntentState {
    match classification {
        Classification::Applied(basis) => IntentState::ObservedApplied(basis),
        Classification::NotApplied(basis) => IntentState::ObservedNotApplied(basis),
        Classification::Diverged(divergence) => IntentState::OutcomeUnknown(Unknown {
            cause,
            phase: UnknownPhase::ParkedDivergence(divergence),
        }),
        Classification::Inconclusive => {
            let phase = match phase {
                UnknownPhase::Probing {
                    inconclusive_probes,
                    reconcile,
                } => {
                    let used = inconclusive_probes.saturating_add(1);
                    if used >= PROBE_CAP {
                        UnknownPhase::ParkedProbeBudget(reconcile)
                    } else {
                        UnknownPhase::Probing {
                            inconclusive_probes: used,
                            reconcile,
                        }
                    }
                }
                parked @ (UnknownPhase::ParkedProbeBudget(_)
                | UnknownPhase::ParkedDivergence(_)) => parked,
            };
            IntentState::OutcomeUnknown(Unknown { cause, phase })
        }
    }
}

/// Checks the per-ref journal rule before `candidate` is journaled: at most
/// one unresolved intent per ref, and a retry supersedes only a settled intent
/// for the same ref (ADR-0001 §2, §4).
pub fn check_journal_admission(
    journal: &[Intent],
    candidate: &Intent,
) -> Result<(), JournalRefusal> {
    if candidate.state != IntentState::Pending {
        return Err(JournalRefusal::NotPending);
    }
    // A target whose expected old value already equals the intended value
    // could never be told apart from applied.
    let no_op = match &candidate.target {
        IntentTarget::GitRef {
            expected_old,
            expected_new,
            ..
        } => expected_old == &RefValue::At(expected_new.clone()),
        IntentTarget::RemotePush {
            expected_remote_old,
            candidate,
            ..
        } => expected_remote_old == &RefValue::At(candidate.clone()),
        IntentTarget::PrCreate { .. } => false,
    };
    if no_op {
        return Err(JournalRefusal::NoOpTarget);
    }
    if journal.iter().any(|i| i.op_id == candidate.op_id) {
        return Err(JournalRefusal::DuplicateOpId);
    }
    let key = candidate.target.serial_key();
    if let Some(busy) = journal
        .iter()
        .find(|i| !i.state.is_terminal() && i.target.serial_key() == key)
    {
        return Err(JournalRefusal::RefBusy(busy.op_id.clone()));
    }
    if let Some(superseded) = &candidate.supersedes {
        let prior = journal
            .iter()
            .find(|i| &i.op_id == superseded)
            .ok_or(JournalRefusal::SupersededUnknown)?;
        if !prior.state.is_terminal() {
            return Err(JournalRefusal::SupersededNotTerminal);
        }
        if prior.target.serial_key() != key {
            return Err(JournalRefusal::SupersededOtherRef);
        }
    }
    Ok(())
}
