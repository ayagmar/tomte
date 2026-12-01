//! `tomte why`: a deterministic, structured explanation of why an entity is in
//! its current state, what blocks it, and what wakes it.
//!
//! Every explanation and its wording is computed here once; the CLI and the
//! daemon render [`Why`] and never re-derive it. The same inputs always give
//! the same tree: children are ordered by entity id, and nothing reads a
//! clock. Non-terminal nodes always name at least one wake condition;
//! terminal nodes name none.

use core::fmt::{self, Write as _};
use core::time::Duration;

use crate::attempt::{Attempt, AttemptState, AttemptView, DrainTarget, ParkReason};
use crate::change::{Change, ChangeState};
use crate::evidence::{DraftCiVerdict, JoinVerdict, ReviewVerdict};
use crate::fence::FenceRefusal;
use crate::ids::{AttemptId, Generation, LaunchId, Oid, OpId, PrNumber};
use crate::intent::{
    AppliedBasis, Divergence, Intent, IntentState, NotAppliedBasis, OwnerDecision, PROBE_CAP,
    Reconcile, UnknownCause, UnknownPhase,
};
use crate::launch::{
    ExitKind, ExitRecord, FailureReason, Launch, LaunchState, REAP_KILL_ESCALATION,
    REAP_TERM_GRACE, REAUTHORIZATION_DEADLINE, REPORT_ACK_DEADLINE, SCOPE_PROBE_DEADLINE,
    SETUP_TIMEOUT, StopCause, UnreachableOrigin,
};
use crate::review::{ReviewRound, ReviewRoundState, RoundKind, RoundParkReason};
use crate::schedule::{BudgetRefusal, PermitRefusal, ScopeId, WorkClass, WorkId};

/// The entity a node explains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entity {
    /// An intent.
    Intent(OpId),
    /// A Launch.
    Launch(LaunchId),
    /// An Attempt.
    Attempt(AttemptId),
    /// A Change, with its PR once created.
    Change(Option<PrNumber>),
}

/// Who acts next (the spec's accountable consumer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consumer {
    /// Dispatches journaled intents.
    OutboxExecutor,
    /// Settles `OutcomeUnknown` intents from authoritative probes.
    AuthoritativeReconciler,
    /// Probes registered Launches after a restart.
    StartupReconciler,
    /// Spawns and watches Launches.
    LaunchSupervisor,
    /// Fences and reaps scopes independently of SQLite.
    StopSupervisor,
    /// The Attempt that owns the entity.
    OwningAttempt,
    /// Schedules Attempts.
    Scheduler,
    /// Waits for owned intents to settle.
    Reconciler,
    /// Polls the forge.
    ForgeObserver,
    /// The task status projection.
    TaskProjection,
    /// The builder Launch working on the change.
    BuilderLaunch,
    /// The human owner.
    Owner,
}

/// A deadline an entity waits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadlineKind {
    /// Launch setup.
    Setup,
    /// The configured progress deadline of a running Launch.
    Progress,
    /// The deterministic scope probe of an unreachable Launch.
    ScopeProbe,
    /// Owner reauthorization of a live scope found after a restart.
    Reauthorization,
    /// SIGTERM grace, then the SIGKILL escalation.
    Reap,
    /// The exit report acknowledgement.
    ReportAck,
}

impl DeadlineKind {
    /// The fixed budget, when the spec fixes one.
    pub fn budget(self) -> Option<Duration> {
        match self {
            Self::Setup => Some(SETUP_TIMEOUT),
            Self::Progress => None,
            Self::ScopeProbe => Some(SCOPE_PROBE_DEADLINE),
            Self::Reauthorization => Some(REAUTHORIZATION_DEADLINE),
            Self::Reap => REAP_TERM_GRACE.checked_add(REAP_KILL_ESCALATION),
            Self::ReportAck => Some(REPORT_ACK_DEADLINE),
        }
    }
}

/// An owner action that wakes an entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerAction {
    /// `OwnerResolved` on this intent, with a rationale.
    ResolveIntent(OpId),
    /// `OwnerResumed`, acknowledging this park reason.
    ResumeAttempt(ParkReason),
    /// Investigate the raised incident.
    InvestigateIncident,
    /// Land or close the prepared PR.
    LandOrClosePr(PrNumber),
    /// `tomte stop`.
    Stop,
    /// The owner parks the Attempt.
    Park,
    /// `OwnerReauthorized` on this Launch, after verifying it should run.
    Reauthorize(LaunchId),
}

/// Something that moves an entity out of its current state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wake {
    ShiftObservation(&'static str),
    /// The dispatch gate at the atomic ordering point.
    DispatchGate,
    /// An authoritative response to the dispatch (or its timeout).
    AuthoritativeResponse,
    /// The mutation subprocess is confirmed exited; until then ref
    /// observations are refused.
    LocalChildExited,
    /// The held observation is committed.
    CommitObservation,
    /// A late conclusive observation (applied, not applied or divergence).
    ConclusiveObservation,
    /// The next reconcile probe; this many inconclusive probes remain.
    ReconcileProbe {
        /// Probes left before the intent parks for the owner.
        remaining: u8,
    },
    /// The scope is spawned after registration.
    ScopeSpawned,
    /// The leader process exits.
    LeaderExit,
    /// The deterministic scope probe answers live or gone.
    ScopeProbe,
    /// The scope is confirmed empty.
    ScopeReaped,
    /// The owning Attempt ingests the report.
    ReportIngested,
    /// The push and PR-creation intents settle.
    PushAndPrSettled,
    /// A forge poll sees a merge, close or head move.
    ForgePoll,
    /// The Attempt reacts to its already decided Change.
    ChangeDecided,
    /// The Change records the PR the broker created.
    ChangeRecordsPr,
    /// Every owned Launch reaches a terminal state.
    LaunchesTerminal,
    /// Every owned intent settles.
    IntentsSettled,
    /// The budget runs out.
    Budget,
    /// A deadline passes.
    Deadline(DeadlineKind),
    /// An owner action.
    Owner(OwnerAction),
}

/// Why the entity is in its state. One code per explanation; [`fmt::Display`]
/// holds the wording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    Shift(ShiftReason),
    /// Intent journaled, not yet dispatched.
    AwaitingDispatch,
    /// Intent journaled at the ordering point; the effect may be under way.
    CrossingGate,
    /// Intent dispatched, response outstanding.
    AwaitingResponse,
    /// A reconcile observation is held for commit.
    ObservationHeld,
    /// Outcome unknown; reconcile probing.
    OutcomeUnknown {
        /// What made it unknown.
        cause: UnknownCause,
        /// Inconclusive probes so far.
        probes_used: u8,
    },
    /// Divergence recorded; automatic settlement refused.
    UnexpectedDivergence(Divergence),
    /// The probe budget is spent.
    ProbeBudgetExhausted(UnknownCause),
    /// Settled applied.
    Applied(AppliedBasis),
    /// Settled not applied.
    NotApplied(NotAppliedBasis),
    /// Settled by the owner.
    ResolvedByOwner(OwnerDecision),
    /// Launch setup in progress.
    LaunchPreparing,
    /// Launch running at its generation.
    LaunchRunning(Generation),
    /// Launch scope status unconfirmed.
    LaunchUnreachable(UnreachableOrigin),
    /// Launch scope live after a restart, not reauthorized.
    LaunchAwaitingReauthorization(UnreachableOrigin),
    /// Launch scope being reaped.
    LaunchReaping(ExitKind),
    /// Launch exit report not yet consumed.
    LaunchReportPending(ExitRecord),
    /// Launch completed.
    LaunchCompleted,
    /// Launch failed.
    LaunchFailed(FailureReason),
    /// PR not created yet.
    ChangeDrafting,
    /// PR open at the evaluated head.
    ChangeOpen(Oid),
    /// PR head moved away from the evaluated head.
    ChangeStale {
        /// The evaluated head.
        candidate_head: Oid,
        /// The latest observed head.
        observed_head: Oid,
    },
    /// The evaluated head landed.
    ChangeLandedMatching(Oid),
    /// A different head landed.
    ChangeLandedModified {
        /// The evaluated head.
        candidate_head: Oid,
        /// The head that was merged.
        merged_head: Oid,
    },
    /// PR closed unmerged.
    ChangeClosed,
    /// Attempt working.
    AttemptActive,
    /// Attempt stopping Launches before its target.
    AttemptDraining(DrainTarget),
    /// Attempt waiting for intents to settle.
    AttemptAwaitingReconciliation,
    /// Attempt waiting for a human to land the PR.
    AttemptPrepared,
    /// Attempt parked.
    AttemptParked(ParkReason),
    /// Attempt succeeded.
    AttemptSucceeded,
    /// Attempt exhausted.
    AttemptExhausted,
    /// Compiled readiness or its blocker.
    EvidenceJoin(JoinVerdict),
    /// Current review round and its admission state.
    ReviewRound(RoundKind, ReviewRoundState),
    /// An acceptance would exceed the durable budget.
    BudgetBlocked(BudgetRefusal),
    /// A resource reservation or occupancy transition was refused.
    PermitBlocked(PermitRefusal),
    /// Eligible work, ordered by Finish-First.
    FinishFirst(WorkClass),
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum ShiftReason {
    Dag(crate::task_graph::DagBlock),
    Path(crate::task_graph::PathBlock),
    Host(crate::shift::HostBlock),
    DecisionOpen(crate::shift::BootInstant),
    DecisionExpired,
    DecisionAnswered,
    DecisionCancelled,
    IncidentOpen,
    IncidentAcknowledged,
    IncidentResolved,
    Unresolved(crate::shift::IncidentKind),
    Review(crate::seat_review::RoundStatus),
}

/// One node of the explanation tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Why {
    /// The entity explained.
    pub entity: Entity,
    /// Its state name, as in `docs/spec/state-machines.md`.
    pub state: &'static str,
    /// Why it is in that state.
    pub reason: Reason,
    /// Who acts next.
    pub consumer: Consumer,
    /// What moves it on; empty exactly when the state is terminal.
    pub wake: Vec<Wake>,
    /// Entities blocking it, ordered by id.
    pub blocked_by: Vec<Why>,
}

impl Intent {
    /// Why this intent is in its current state.
    pub fn why(&self) -> Why {
        let op = self.op_id().clone();
        let (state, reason, consumer, wake) = match self.state() {
            IntentState::Pending => (
                "Pending",
                Reason::AwaitingDispatch,
                Consumer::OutboxExecutor,
                vec![Wake::DispatchGate],
            ),
            IntentState::Crossing => (
                "Crossing",
                Reason::CrossingGate,
                Consumer::OutboxExecutor,
                vec![Wake::DispatchGate, Wake::AuthoritativeResponse],
            ),
            IntentState::Executing(Reconcile::Holding(_)) => (
                "Executing",
                Reason::ObservationHeld,
                Consumer::AuthoritativeReconciler,
                vec![Wake::CommitObservation],
            ),
            IntentState::Executing(Reconcile::Idle) => (
                "Executing",
                Reason::AwaitingResponse,
                Consumer::OutboxExecutor,
                vec![Wake::AuthoritativeResponse],
            ),
            IntentState::OutcomeUnknown(unknown) => match &unknown.phase {
                UnknownPhase::Probing {
                    reconcile: Reconcile::Holding(_),
                    ..
                }
                | UnknownPhase::ParkedProbeBudget(Reconcile::Holding(_)) => (
                    "OutcomeUnknown",
                    Reason::ObservationHeld,
                    Consumer::AuthoritativeReconciler,
                    vec![Wake::CommitObservation],
                ),
                UnknownPhase::Probing {
                    inconclusive_probes,
                    reconcile: Reconcile::Idle,
                } => {
                    let remaining = PROBE_CAP.saturating_sub(*inconclusive_probes);
                    // A ref observation counts only once the mutation
                    // subprocess has exited (scenario 2).
                    let wake = if self.target().has_local_child() {
                        vec![Wake::LocalChildExited, Wake::ReconcileProbe { remaining }]
                    } else {
                        vec![Wake::ReconcileProbe { remaining }]
                    };
                    (
                        "OutcomeUnknown",
                        Reason::OutcomeUnknown {
                            cause: unknown.cause,
                            probes_used: *inconclusive_probes,
                        },
                        Consumer::AuthoritativeReconciler,
                        wake,
                    )
                }
                UnknownPhase::ParkedDivergence(divergence) => (
                    "OutcomeUnknown",
                    Reason::UnexpectedDivergence(divergence.clone()),
                    Consumer::Owner,
                    vec![Wake::Owner(OwnerAction::ResolveIntent(op.clone()))],
                ),
                UnknownPhase::ParkedProbeBudget(Reconcile::Idle) => (
                    "OutcomeUnknown",
                    Reason::ProbeBudgetExhausted(unknown.cause),
                    Consumer::Owner,
                    vec![
                        Wake::Owner(OwnerAction::ResolveIntent(op.clone())),
                        Wake::ConclusiveObservation,
                    ],
                ),
            },
            IntentState::ObservedApplied(basis) => (
                "ObservedApplied",
                Reason::Applied(basis.clone()),
                Consumer::OwningAttempt,
                vec![],
            ),
            IntentState::ObservedNotApplied(basis) => (
                "ObservedNotApplied",
                Reason::NotApplied(*basis),
                Consumer::OwningAttempt,
                vec![],
            ),
            IntentState::ResolvedByOwner(resolution) => (
                "ResolvedByOwner",
                Reason::ResolvedByOwner(resolution.decision),
                Consumer::OwningAttempt,
                vec![],
            ),
        };
        leaf(Entity::Intent(op), state, reason, consumer, wake)
    }
}

impl Launch {
    /// Why this Launch is in its current state.
    pub fn why(&self) -> Why {
        let (state, reason, consumer, wake) = match self.state() {
            LaunchState::Preparing => (
                "Preparing",
                Reason::LaunchPreparing,
                Consumer::LaunchSupervisor,
                vec![Wake::ScopeSpawned, Wake::Deadline(DeadlineKind::Setup)],
            ),
            LaunchState::Running => (
                "Running",
                Reason::LaunchRunning(self.generation()),
                Consumer::LaunchSupervisor,
                vec![
                    Wake::LeaderExit,
                    Wake::Deadline(DeadlineKind::Progress),
                    Wake::Owner(OwnerAction::Stop),
                ],
            ),
            LaunchState::Unreachable(origin) => (
                "Unreachable",
                Reason::LaunchUnreachable(origin),
                Consumer::StartupReconciler,
                vec![
                    Wake::ScopeProbe,
                    Wake::Deadline(DeadlineKind::ScopeProbe),
                    Wake::Owner(OwnerAction::Stop),
                ],
            ),
            LaunchState::AwaitingReauthorization(origin) => (
                "AwaitingReauthorization",
                Reason::LaunchAwaitingReauthorization(origin),
                Consumer::Owner,
                vec![
                    Wake::Owner(OwnerAction::Reauthorize(self.id().clone())),
                    Wake::Deadline(DeadlineKind::Reauthorization),
                    Wake::Owner(OwnerAction::Stop),
                ],
            ),
            LaunchState::Reaping(exit) => (
                "Reaping",
                Reason::LaunchReaping(exit),
                Consumer::StopSupervisor,
                vec![Wake::ScopeReaped, Wake::Deadline(DeadlineKind::Reap)],
            ),
            LaunchState::ExitedReportPending(record) => (
                "ExitedReportPending",
                Reason::LaunchReportPending(record),
                Consumer::OwningAttempt,
                vec![
                    Wake::ReportIngested,
                    Wake::Deadline(DeadlineKind::ReportAck),
                ],
            ),
            LaunchState::Completed => (
                "Completed",
                Reason::LaunchCompleted,
                Consumer::OwningAttempt,
                vec![],
            ),
            LaunchState::Failed(reason) => (
                "Failed",
                Reason::LaunchFailed(reason),
                Consumer::OwningAttempt,
                vec![],
            ),
        };
        leaf(
            Entity::Launch(self.id().clone()),
            state,
            reason,
            consumer,
            wake,
        )
    }
}

impl Change {
    /// Why this Change is in its current state.
    pub fn why(&self) -> Why {
        let pr = self.state().candidate().map(|c| c.pr_number);
        let (state, reason, consumer, wake) = match self.state() {
            ChangeState::Drafting => (
                "Drafting",
                Reason::ChangeDrafting,
                Consumer::BuilderLaunch,
                vec![Wake::PushAndPrSettled],
            ),
            ChangeState::OpenPrepared(candidate) => (
                "OpenPrepared",
                Reason::ChangeOpen(candidate.pr_head_oid.clone()),
                Consumer::ForgeObserver,
                vec![
                    Wake::ForgePoll,
                    Wake::Owner(OwnerAction::LandOrClosePr(candidate.pr_number)),
                ],
            ),
            ChangeState::StaleSuperseded {
                candidate,
                observed_head,
            } => (
                "StaleSuperseded",
                Reason::ChangeStale {
                    candidate_head: candidate.pr_head_oid.clone(),
                    observed_head: observed_head.clone(),
                },
                Consumer::OwningAttempt,
                vec![
                    Wake::ForgePoll,
                    Wake::Owner(OwnerAction::LandOrClosePr(candidate.pr_number)),
                ],
            ),
            ChangeState::LandedMatchingCandidate { landing, .. } => (
                "LandedMatchingCandidate",
                Reason::ChangeLandedMatching(landing.landed_sha.clone()),
                Consumer::OwningAttempt,
                vec![],
            ),
            ChangeState::LandedModifiedExternally { candidate, landing } => (
                "LandedModifiedExternally",
                Reason::ChangeLandedModified {
                    candidate_head: candidate.pr_head_oid.clone(),
                    merged_head: landing.merged_pr_head_oid.clone(),
                },
                Consumer::OwningAttempt,
                vec![],
            ),
            ChangeState::ClosedUnmerged(_) => (
                "ClosedUnmerged",
                Reason::ChangeClosed,
                Consumer::OwningAttempt,
                vec![],
            ),
        };
        leaf(Entity::Change(pr), state, reason, consumer, wake)
    }
}

impl Attempt {
    /// Why this Attempt is in its current state, with the owned entities that
    /// block it as children.
    pub fn why(&self, view: &AttemptView<'_>) -> Why {
        let launches = || view.live_launches().into_iter().map(Launch::why);
        let intents = || view.unresolved_intents().into_iter().map(Intent::why);
        let unknown_intents = || {
            view.unresolved_intents()
                .into_iter()
                .filter(|i| matches!(i.state(), IntentState::OutcomeUnknown(_)))
                .map(Intent::why)
        };
        let (state, reason, consumer, wake, blocked_by): (_, _, _, _, Vec<Why>) = match self.state()
        {
            AttemptState::Active => (
                "Active",
                Reason::AttemptActive,
                Consumer::Scheduler,
                vec![
                    Wake::PushAndPrSettled,
                    Wake::Budget,
                    Wake::Owner(OwnerAction::Park),
                ],
                vec![],
            ),
            AttemptState::DrainingLaunch(target) => {
                let target = *target;
                let mut wake = vec![Wake::LaunchesTerminal];
                let mut blocked: Vec<Why> = launches().collect();
                if target == DrainTarget::Exhausted {
                    wake.push(Wake::IntentsSettled);
                    blocked.extend(intents());
                }
                (
                    "DrainingLaunch",
                    Reason::AttemptDraining(target),
                    Consumer::LaunchSupervisor,
                    wake,
                    blocked,
                )
            }
            AttemptState::AwaitingReconciliation => {
                // All are required; any may arrive last.
                let mut wake = vec![Wake::IntentsSettled, Wake::LaunchesTerminal];
                if view.change.state() == &ChangeState::Drafting {
                    wake.push(Wake::ChangeRecordsPr);
                }
                (
                    "AwaitingReconciliation",
                    Reason::AttemptAwaitingReconciliation,
                    Consumer::Reconciler,
                    wake,
                    intents().chain(launches()).collect(),
                )
            }
            AttemptState::PreparedForHuman(_) => match view.change.state() {
                // The change is decided; only this Attempt's reaction is left.
                ChangeState::LandedMatchingCandidate { .. }
                | ChangeState::LandedModifiedExternally { .. }
                | ChangeState::ClosedUnmerged(_)
                | ChangeState::StaleSuperseded { .. } => (
                    "PreparedForHuman",
                    Reason::AttemptPrepared,
                    Consumer::OwningAttempt,
                    vec![Wake::ChangeDecided],
                    vec![],
                ),
                ChangeState::Drafting | ChangeState::OpenPrepared(_) => (
                    "PreparedForHuman",
                    Reason::AttemptPrepared,
                    Consumer::ForgeObserver,
                    vec![Wake::ForgePoll],
                    vec![view.change.why()],
                ),
            },
            AttemptState::Parked(reason) => {
                let reason = *reason;
                let mut wake = vec![Wake::Owner(OwnerAction::ResumeAttempt(reason))];
                if reason == ParkReason::Incident {
                    wake.insert(0, Wake::Owner(OwnerAction::InvestigateIncident));
                }
                (
                    "Parked",
                    Reason::AttemptParked(reason),
                    Consumer::Owner,
                    wake,
                    unknown_intents().chain(launches()).collect(),
                )
            }
            AttemptState::Succeeded => (
                "Succeeded",
                Reason::AttemptSucceeded,
                Consumer::TaskProjection,
                vec![],
                vec![],
            ),
            AttemptState::Exhausted => (
                "Exhausted",
                Reason::AttemptExhausted,
                Consumer::TaskProjection,
                vec![],
                vec![],
            ),
        };
        Why {
            entity: Entity::Attempt(self.id().clone()),
            state,
            reason,
            consumer,
            wake,
            blocked_by,
        }
    }
}

fn leaf(
    entity: Entity,
    state: &'static str,
    reason: Reason,
    consumer: Consumer,
    wake: Vec<Wake>,
) -> Why {
    Why {
        entity,
        state,
        reason,
        consumer,
        wake,
        blocked_by: vec![],
    }
}

impl Why {
    /// Explain the compiled join without reinterpreting its evidence.
    pub fn evidence_join(pr: PrNumber, verdict: JoinVerdict) -> Self {
        let (state, consumer, wake) = match verdict {
            JoinVerdict::Ready => (
                "EvidenceReady",
                Consumer::ForgeObserver,
                vec![Wake::ForgePoll],
            ),
            JoinVerdict::UnknownOutcomeExclusion | JoinVerdict::ReplacementPending => (
                "EvidenceBlocked",
                Consumer::AuthoritativeReconciler,
                vec![Wake::IntentsSettled],
            ),
            JoinVerdict::OccupancyUnknown => (
                "EvidenceBlocked",
                Consumer::StartupReconciler,
                vec![Wake::ScopeProbe],
            ),
            JoinVerdict::RoundParked => (
                "EvidenceBlocked",
                Consumer::Owner,
                vec![Wake::Owner(OwnerAction::InvestigateIncident)],
            ),
            JoinVerdict::StaleEvidenceExclusion
            | JoinVerdict::MissingEvidence
            | JoinVerdict::CiBlocked(_)
            | JoinVerdict::ReviewBlocked(_) => (
                "EvidenceBlocked",
                Consumer::OwningAttempt,
                vec![Wake::ForgePoll, Wake::ReportIngested],
            ),
        };
        leaf(
            Entity::Change(Some(pr)),
            state,
            Reason::EvidenceJoin(verdict),
            consumer,
            wake,
        )
    }

    pub fn review_round(round: &ReviewRound) -> Self {
        let (state, consumer, wake) = match round.state() {
            ReviewRoundState::Open => (
                "Open",
                Consumer::OwningAttempt,
                vec![Wake::ForgePoll, Wake::ReportIngested],
            ),
            ReviewRoundState::Passed => ("Passed", Consumer::ForgeObserver, vec![Wake::ForgePoll]),
            ReviewRoundState::ReplacementAdmitted(_) => (
                "ReplacementAdmitted",
                Consumer::Scheduler,
                vec![Wake::ScopeReaped, Wake::IntentsSettled],
            ),
            ReviewRoundState::Parked(reason) => (
                "Parked",
                Consumer::Owner,
                vec![Wake::Owner(OwnerAction::ResumeAttempt(
                    ParkReason::ReviewRound(*reason),
                ))],
            ),
        };
        leaf(
            Entity::Change(Some(round.binding().pr_number)),
            state,
            Reason::ReviewRound(round.kind(), round.state().clone()),
            consumer,
            wake,
        )
    }

    pub fn budget_blocked(attempt: &Attempt, reason: BudgetRefusal) -> Self {
        leaf(
            Entity::Attempt(attempt.id().clone()),
            "BudgetBlocked",
            Reason::BudgetBlocked(reason),
            Consumer::OwningAttempt,
            vec![Wake::Budget],
        )
    }

    pub fn permit_blocked(scope: &ScopeId, reason: PermitRefusal) -> Self {
        let (consumer, wake) = match reason {
            PermitRefusal::OccupancyUnknown => (Consumer::StartupReconciler, Wake::ScopeProbe),
            PermitRefusal::Capacity => (Consumer::StopSupervisor, Wake::ScopeReaped),
            PermitRefusal::AlreadyReserved
            | PermitRefusal::NoReservation
            | PermitRefusal::NotSpawnable => (
                Consumer::Owner,
                Wake::Owner(OwnerAction::InvestigateIncident),
            ),
        };
        leaf(
            Entity::Launch(scope.launch.clone()),
            "PermitBlocked",
            Reason::PermitBlocked(reason),
            consumer,
            vec![wake],
        )
    }

    pub fn decision(entity: Entity, decision: &crate::shift::Decision) -> Self {
        use crate::shift::Decision;
        Self::shift(
            entity,
            match decision {
                Decision::Open { deadline, .. } => ShiftReason::DecisionOpen(deadline.clone()),
                Decision::Answered { .. } => ShiftReason::DecisionAnswered,
                Decision::Cancelled => ShiftReason::DecisionCancelled,
                Decision::ExpiredDefaulted(_) => ShiftReason::DecisionExpired,
            },
        )
    }

    pub fn incident(entity: Entity, incident: &crate::shift::Incident) -> Self {
        use crate::shift::Incident;
        let reason = match incident {
            Incident::Open { .. } => ShiftReason::IncidentOpen,
            Incident::Acknowledged { .. } => ShiftReason::IncidentAcknowledged,
            Incident::Resolved { .. } => ShiftReason::IncidentResolved,
        };
        let mut node = Self::shift(entity.clone(), reason);
        if let Some(hazard) = incident.unresolved_hazard() {
            node.blocked_by
                .push(Self::shift(entity, ShiftReason::Unresolved(hazard.clone())));
        }
        node
    }

    /// A shift guard can be a child of any affected Attempt's explanation.
    pub fn shift(entity: Entity, reason: ShiftReason) -> Self {
        use crate::{
            seat_review::RoundStatus,
            shift::{HostBlock, IncidentKind},
            task_graph::{DagBlock, PathBlock},
        };
        use Consumer::{
            AuthoritativeReconciler, ForgeObserver, Owner, OwningAttempt, Scheduler, StopSupervisor,
        };
        let (state, consumer, wake) = match &reason {
            ShiftReason::Dag(
                DagBlock::Cycle
                | DagBlock::Stale(_)
                | DagBlock::Missing(_)
                | DagBlock::Unindexed(_),
            ) => (
                "InvalidGraph",
                Scheduler,
                Some("task ref or reconciled index changes"),
            ),
            ShiftReason::Dag(DagBlock::AliasedRoot(_)) => (
                "AliasedRoot",
                Owner,
                Some("declare the canonical Git tree path"),
            ),
            ShiftReason::Dag(DagBlock::Dependency(_)) => (
                "DependencyBlocked",
                ForgeObserver,
                Some("matching landing and builder base ancestry"),
            ),
            ShiftReason::Path(PathBlock::EarlierTicket(_) | PathBlock::Ineligible) => {
                ("TicketBlocked", Scheduler, Some("eligible queue changes"))
            }
            ShiftReason::Path(PathBlock::Reserved(_)) => (
                "PathConflict",
                StopSupervisor,
                Some("confirmed release of the conflicting grant"),
            ),
            ShiftReason::Host(HostBlock::Active(..)) => {
                ("Cordoned", Scheduler, Some("the named cause clears"))
            }
            ShiftReason::Host(HostBlock::Unknown) => {
                ("Unknown", Scheduler, Some("fresh healthy telemetry"))
            }
            ShiftReason::Host(HostBlock::Hazard(h)) | ShiftReason::Unresolved(h) => match h {
                IncidentKind::ReapUnconfirmed(_) => (
                    "UnresolvedHazard",
                    StopSupervisor,
                    Some("scope confirmed gone"),
                ),
                IncidentKind::OutcomeUnknown(_) => (
                    "UnresolvedHazard",
                    AuthoritativeReconciler,
                    Some("observer settlement"),
                ),
                IncidentKind::Other(_) => ("Incident", Owner, Some("operator resolution")),
            },
            ShiftReason::DecisionOpen(_) => (
                "Open",
                Owner,
                Some("owner answer, cancellation, deadline or continuity loss"),
            ),
            ShiftReason::DecisionAnswered => ("Answered", OwningAttempt, None),
            ShiftReason::DecisionCancelled => ("Cancelled", OwningAttempt, None),
            ShiftReason::IncidentOpen => ("Open", Owner, Some("operator acknowledgement")),
            ShiftReason::IncidentAcknowledged => {
                ("Acknowledged", Owner, Some("guarded resolution"))
            }
            ShiftReason::IncidentResolved => ("Resolved", Owner, None),
            ShiftReason::DecisionExpired => ("ExpiredDefaulted", OwningAttempt, None),
            ShiftReason::Review(RoundStatus::Disagreement | RoundStatus::Changes(_)) => (
                "ChangesRequested",
                OwningAttempt,
                Some("guarded rework or park"),
            ),
            ShiftReason::Review(RoundStatus::InfraFault(_)) => {
                ("InfraFault", Owner, Some("investigate reviewer launch"))
            }
            ShiftReason::Review(RoundStatus::Waiting(_)) => {
                ("WaitingForSeat", OwningAttempt, Some("frozen seat reports"))
            }
            ShiftReason::Review(RoundStatus::CiWaiting | RoundStatus::CiBlocked(_)) => (
                "WaitingForCi",
                ForgeObserver,
                Some("current Draft CI observation"),
            ),
            ShiftReason::Review(RoundStatus::Stale) => {
                ("Stale", Scheduler, Some("admit current candidate"))
            }
            ShiftReason::Review(RoundStatus::Passed) => (
                "Passed",
                ForgeObserver,
                Some("candidate or evidence changes"),
            ),
        };
        leaf(
            entity,
            state,
            Reason::Shift(reason),
            consumer,
            wake.into_iter().map(Wake::ShiftObservation).collect(),
        )
    }

    pub fn finish_first(work: &WorkId) -> Self {
        leaf(
            Entity::Attempt(work.attempt.clone()),
            "Eligible",
            Reason::FinishFirst(work.class),
            Consumer::Scheduler,
            vec![Wake::DispatchGate],
        )
    }

    /// Renders the tree as indented plain text, two spaces per level.
    pub fn render(&self) -> String {
        let mut out = String::new();
        self.render_into(&mut out, 0);
        out
    }

    fn render_into(&self, out: &mut String, depth: usize) {
        let pad = "  ".repeat(depth);
        // Writing to a String cannot fail.
        let _ = writeln!(out, "{pad}{} is {}", self.entity, self.state);
        let _ = writeln!(out, "{pad}  because: {}", self.reason);
        let _ = writeln!(out, "{pad}  next: {}", self.consumer);
        if self.wake.is_empty() {
            let _ = writeln!(out, "{pad}  settled: nothing further wakes it");
        }
        for wake in &self.wake {
            let _ = writeln!(out, "{pad}  wakes on: {wake}");
        }
        if !self.blocked_by.is_empty() {
            let _ = writeln!(out, "{pad}  blocked by:");
            for child in &self.blocked_by {
                child.render_into(out, depth.saturating_add(2));
            }
        }
    }
}

impl fmt::Display for Entity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Intent(op) => write!(f, "intent {op}"),
            Self::Launch(id) => write!(f, "launch {id}"),
            Self::Attempt(id) => write!(f, "attempt {id}"),
            Self::Change(Some(pr)) => write!(f, "change {pr}"),
            Self::Change(None) => f.write_str("change (no PR yet)"),
        }
    }
}

impl fmt::Display for Consumer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OutboxExecutor => "outbox executor",
            Self::AuthoritativeReconciler => "authoritative reconciler",
            Self::StartupReconciler => "startup reconciler",
            Self::LaunchSupervisor => "launch supervisor",
            Self::StopSupervisor => "stop supervisor",
            Self::OwningAttempt => "owning attempt",
            Self::Scheduler => "scheduler",
            Self::Reconciler => "reconciler",
            Self::ForgeObserver => "forge observer",
            Self::TaskProjection => "task projection",
            Self::BuilderLaunch => "builder launch",
            Self::Owner => "owner",
        })
    }
}

impl fmt::Display for DeadlineKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Setup => "setup deadline",
            Self::Progress => "progress deadline",
            Self::ScopeProbe => {
                "scope probe deadline, then Failed(ReapUnconfirmed) with an incident for the owner"
            }
            Self::Reauthorization => "reauthorization deadline, then fence and stop the scope",
            Self::Reap => "reap deadline (SIGTERM, grace, SIGKILL), then incident",
            Self::ReportAck => "report acknowledgement deadline",
        };
        match self.budget() {
            Some(budget) => write!(f, "{name} ({}s)", budget.as_secs()),
            None => f.write_str(name),
        }
    }
}

impl fmt::Display for OwnerAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ResolveIntent(op) => {
                write!(
                    f,
                    "owner resolves intent {op} as applied or not applied, with a rationale"
                )
            }
            Self::ResumeAttempt(reason) => {
                write!(f, "owner resumes the attempt, acknowledging: {reason}")
            }
            Self::InvestigateIncident => f.write_str("owner investigates the incident"),
            Self::LandOrClosePr(pr) => write!(f, "owner lands or closes PR {pr}"),
            Self::Stop => f.write_str("owner stops it"),
            Self::Park => f.write_str("owner parks it"),
            Self::Reauthorize(id) => write!(
                f,
                "owner reauthorizes launch {id}; a live scope alone is not authorization"
            ),
        }
    }
}

impl fmt::Display for Wake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ShiftObservation(text) => f.write_str(text),
            Self::DispatchGate => f.write_str("dispatch gate (refused if the launch is fenced)"),
            Self::AuthoritativeResponse => {
                f.write_str("authoritative response; a timeout makes the outcome unknown")
            }
            Self::LocalChildExited => f.write_str(
                "the local mutation subprocess exits; ref observations are refused until then",
            ),
            Self::CommitObservation => f.write_str("the held observation is committed"),
            Self::ConclusiveObservation => {
                f.write_str("a late conclusive observation: a match settles it, a divergence parks it for the owner")
            }
            Self::ReconcileProbe { remaining } => {
                write!(
                    f,
                    "next authoritative probe ({remaining} inconclusive probes left)"
                )
            }
            Self::ScopeSpawned => f.write_str("scope spawned after durable registration"),
            Self::LeaderExit => f.write_str("leader process exit"),
            Self::ScopeProbe => f.write_str("deterministic scope probe answers live or gone"),
            Self::ScopeReaped => f.write_str("scope confirmed empty"),
            Self::ReportIngested => f.write_str("owning attempt ingests the exit report"),
            Self::PushAndPrSettled => f.write_str("push and PR-creation intents settle"),
            Self::ForgePoll => f.write_str("forge poll sees a merge, close or head move"),
            Self::ChangeDecided => f.write_str("the attempt records the decided change"),
            Self::ChangeRecordsPr => f.write_str("the change records the created PR"),
            Self::LaunchesTerminal => f.write_str("every owned launch is terminal"),
            Self::IntentsSettled => f.write_str("every owned intent is settled"),
            Self::Budget => f.write_str("budget exhausted"),
            Self::Deadline(kind) => kind.fmt(f),
            Self::Owner(action) => action.fmt(f),
        }
    }
}

impl fmt::Display for ParkReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OwnerParked => "parked by the owner",
            Self::Incident => "an incident was raised",
            Self::ReconciledNotApplied => "reconciliation found the candidate not fully applied",
            Self::LandedDifferentHead => "a different head than the evaluated candidate landed",
            Self::PrClosedUnmerged => "the PR was closed without merge",
            Self::HeadMovedExternally => "the PR head moved away from the evaluated candidate",
            Self::OwnerRequestedRework => "the owner requested rework",
            Self::ReviewRound(reason) => round_park_reason(*reason),
            Self::CandidateUnbound => {
                "push, PR and change do not name one candidate; nothing is credited"
            }
        })
    }
}

impl fmt::Display for UnknownCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TimedOut => "the dispatch timed out",
            Self::AmbiguousError => "the dispatch failed ambiguously",
            Self::DaemonRestarted => "the daemon restarted mid-dispatch",
            Self::DivergenceObserved => "an observation matched neither expected outcome",
        })
    }
}

impl fmt::Display for FenceRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAuthorized => "not authorized since daemon start",
            Self::Fenced => "the launch was fenced",
            Self::StaleGeneration => "stale generation",
        })
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AwaitingDispatch => f.write_str("journaled, not dispatched yet"),
            Self::CrossingGate => f.write_str(
                "journaled at the ordering point; the effect may be under way (a restart makes it unknown)",
            ),
            Self::ObservationHeld => f.write_str(
                "an observation is held; nothing else settles it until the observation is committed",
            ),
            Self::AwaitingResponse => f.write_str("dispatched, waiting for an authoritative response"),
            Self::OutcomeUnknown { cause, probes_used } => write!(
                f,
                "outcome unknown because {cause}; {probes_used} of {PROBE_CAP} inconclusive probes used; timed out is not failed"
            ),
            Self::UnexpectedDivergence(Divergence::Ref { observed }) => write!(
                f,
                "UnexpectedRefDivergence: ref observed at {observed}, neither the expected old nor new value; Tomte refuses to overwrite it"
            ),
            Self::UnexpectedDivergence(Divergence::PrHead { pr, observed_head }) => write!(
                f,
                "PR {pr} carries this intent's marker but its head is {observed_head}, not the candidate"
            ),
            Self::ProbeBudgetExhausted(cause) => write!(
                f,
                "outcome unknown because {cause}; all {PROBE_CAP} probes were inconclusive, polling stopped"
            ),
            Self::Applied(basis) => match basis {
                AppliedBasis::LocalCasExitedOk => f.write_str("applied: the local Git CAS exited successfully"),
                AppliedBasis::RefObservedAtNew => {
                    f.write_str("applied: the ref was observed at the expected new value after the subprocess exited")
                }
                AppliedBasis::PushReportedOk => f.write_str("applied: the push reported the remote branch updated"),
                AppliedBasis::RemoteObservedAtCandidate => {
                    f.write_str("applied: the remote branch was observed at the candidate")
                }
                AppliedBasis::PrCreatedResponse(pr) => {
                    write!(f, "applied: the forge created PR {pr} at the candidate head")
                }
                AppliedBasis::PrDiscovered(pr) => write!(
                    f,
                    "applied: PR {pr} found by repo, head, base, marker and candidate head"
                ),
            },
            Self::NotApplied(basis) => match basis {
                NotAppliedBasis::FencedBeforeDispatch(why) => {
                    write!(f, "not applied: dispatch refused at the fence ({why})")
                }
                NotAppliedBasis::RefObservedAtOld => f.write_str(
                    "not applied: the subprocess exited and the ref still matches the expected old value",
                ),
                NotAppliedBasis::RemoteRejectedPush => f.write_str("not applied: the remote rejected the push"),
                NotAppliedBasis::ForgeRejected(status) => {
                    write!(f, "not applied: the forge rejected the request (HTTP {status})")
                }
            },
            Self::ResolvedByOwner(OwnerDecision::Applied) => f.write_str("resolved by the owner as applied"),
            Self::ResolvedByOwner(OwnerDecision::NotApplied) => {
                f.write_str("resolved by the owner as not applied")
            }
            Self::LaunchPreparing => f.write_str("registered; probing host isolation and building the workspace"),
            Self::LaunchRunning(generation) => write!(f, "running and authorized at generation {generation}"),
            Self::LaunchUnreachable(origin) => {
                let why = match origin {
                    UnreachableOrigin::RestartWhilePreparing => "the daemon restarted before the spawn was confirmed",
                    UnreachableOrigin::RestartWhileRunning => "the daemon restarted while it was running",
                };
                write!(
                    f,
                    "scope status unconfirmed because {why}; capability denied; a heartbeat timeout alone never declares it dead"
                )
            }
            Self::LaunchAwaitingReauthorization(origin) => {
                let why = match origin {
                    UnreachableOrigin::RestartWhilePreparing => "after a restart before the spawn was confirmed",
                    UnreachableOrigin::RestartWhileRunning => "after a restart",
                };
                write!(
                    f,
                    "scope verified live {why}, but liveness is not authorization: capability stays denied"
                )
            }
            Self::LaunchReaping(ExitKind::Normal(code)) => write!(
                f,
                "leader exited with code {code}; capability revoked, reaping descendants"
            ),
            Self::LaunchReaping(ExitKind::Forced(cause)) => {
                let why = match cause {
                    StopCause::StopRequested => "a stop was requested",
                    StopCause::ProgressTimeout => "the progress deadline passed",
                    StopCause::NotReauthorized => "it was found live after a restart and not reauthorized",
                };
                write!(f, "stopping because {why}; capability revoked before signaling the scope")
            }
            Self::LaunchReportPending(ExitRecord::Exited(code)) => {
                write!(f, "exited with code {code} and reaped; report not consumed yet")
            }
            Self::LaunchReportPending(ExitRecord::ScopeGone) => {
                f.write_str("scope confirmed gone after a restart; report not consumed yet")
            }
            Self::LaunchCompleted => f.write_str("fenced, reaped, and its report consumed"),
            Self::LaunchFailed(reason) => {
                let why = match reason {
                    FailureReason::IsolationUnsupported => "a required isolation capability is missing; nothing was spawned",
                    FailureReason::SetupTimeout => "setup timed out",
                    FailureReason::Stopped => {
                        "stopped by request; capability revoked or never granted, and the scope is empty"
                    }
                    FailureReason::ReapUnconfirmed => {
                        "the scope could not be confirmed empty; incident raised, no automatic successor"
                    }
                    FailureReason::ReportMissing => "the exit report never arrived",
                    FailureReason::ReportInvalid => "the exit report was invalid",
                    FailureReason::ProgressTimeout => {
                        "stopped after missing the progress deadline; capability revoked and the scope reaped"
                    }
                    FailureReason::Crash => "the daemon restarted before the spawn and the scope is gone",
                    FailureReason::NotReauthorized => {
                        "found live after a restart and not reauthorized; capability revoked and the scope reaped"
                    }
                };
                write!(f, "failed: {why}")
            }
            Self::ChangeDrafting => f.write_str("no PR yet"),
            Self::ChangeOpen(head) => write!(f, "PR open at the evaluated head {head}"),
            Self::ChangeStale {
                candidate_head,
                observed_head,
            } => write!(
                f,
                "PR head moved to {observed_head}; the evaluated head was {candidate_head}"
            ),
            Self::ChangeLandedMatching(sha) => write!(f, "the evaluated head landed as {sha}"),
            Self::ChangeLandedModified {
                candidate_head,
                merged_head,
            } => write!(
                f,
                "head {merged_head} landed, not the evaluated {candidate_head}; the candidate is not credited"
            ),
            Self::ChangeClosed => f.write_str("PR closed without merge"),
            Self::AttemptActive => f.write_str("working"),
            Self::AttemptDraining(DrainTarget::Exhausted) => {
                f.write_str("budget exhausted; stopping owned launches and waiting for owned intents first")
            }
            Self::AttemptDraining(DrainTarget::Parked(reason)) => {
                write!(f, "parking ({reason}); stopping owned launches first")
            }
            Self::AttemptAwaitingReconciliation => {
                f.write_str("an owned intent's outcome is unknown; blind retry is blocked")
            }
            Self::AttemptPrepared => f.write_str("candidate PR prepared for a human to land"),
            Self::AttemptParked(reason) => write!(f, "parked: {reason}"),
            Self::AttemptSucceeded => f.write_str("the evaluated candidate landed"),
            Self::AttemptExhausted => f.write_str("budget exhausted"),
            Self::EvidenceJoin(verdict) => f.write_str(match verdict {
                JoinVerdict::Ready => "independent review and trusted draft CI agree on the current candidate",
                JoinVerdict::UnknownOutcomeExclusion => "a mutation outcome is unknown; reconcile before readiness",
                JoinVerdict::ReplacementPending => "replacement or another mutation is pending",
                JoinVerdict::OccupancyUnknown => "scope occupancy is unknown after restart",
                JoinVerdict::RoundParked => "review round parked for the owner",
                JoinVerdict::StaleEvidenceExclusion => "evidence does not bind the current head, base and epoch",
                JoinVerdict::MissingEvidence => "waiting for both evidence lanes",
                JoinVerdict::CiBlocked(DraftCiVerdict::Unknown) => "draft CI binding or required leaves are unverified",
                JoinVerdict::CiBlocked(DraftCiVerdict::LeafFailure) => "required CI leaf failed",
                JoinVerdict::CiBlocked(DraftCiVerdict::GateFailure) => "CI gate failed",
                JoinVerdict::CiBlocked(DraftCiVerdict::Pass | DraftCiVerdict::DraftPolicyRefused) => "CI leaves passed; the join is not ready",
                JoinVerdict::ReviewBlocked(ReviewVerdict::Unknown) => "independent review binding is unverified",
                JoinVerdict::ReviewBlocked(ReviewVerdict::Findings) => "independent review has findings",
                JoinVerdict::ReviewBlocked(ReviewVerdict::BuilderClaim) => "builder claims cannot satisfy independent review",
                JoinVerdict::ReviewBlocked(ReviewVerdict::Pass) => "review passed; the join is not ready",
            }),
            Self::ReviewRound(kind, state) => {
                f.write_str(match kind { RoundKind::First => "first review: ", RoundKind::ScopedRecheck => "scoped recheck: " })?;
                f.write_str(match state {
                    ReviewRoundState::Open => "waiting for current evidence",
                    ReviewRoundState::Passed => "both lanes passed",
                    ReviewRoundState::ReplacementAdmitted(_) => "replacement admitted; drain obsolete scopes and settle push",
                    ReviewRoundState::Parked(reason) => round_park_reason(*reason),
                })
            }
            Self::BudgetBlocked(reason) => f.write_str(match reason {
                BudgetRefusal::LaunchBudgetExhausted => "durable launch budget exhausted",
                BudgetRefusal::ReworkBudgetExhausted => "durable rework budget exhausted",
                BudgetRefusal::ReworkAlreadyAdmitted => "rework already admitted for epoch or operation",
            }),
            Self::PermitBlocked(reason) => f.write_str(match reason {
                PermitRefusal::OccupancyUnknown => "restart occupancy must be reconciled before admission",
                PermitRefusal::Capacity => "resource permit capacity exhausted",
                PermitRefusal::AlreadyReserved => "scope reservation differs from existing reservation",
                PermitRefusal::NoReservation => "scope has no durable reservation",
                PermitRefusal::NotSpawnable => "scope is not eligible to spawn",
            }),
            Self::Shift(reason) => write!(f,"{reason:?}"),
            Self::FinishFirst(class) => f.write_str(match class {
                WorkClass::Reconcile => "reconciliation due before new work",
                WorkClass::Rework => "older eligible rework before first review",
                WorkClass::ScopedRecheck => "older eligible scoped recheck before first review",
                WorkClass::RoundOneReview => "first review before fresh tasks",
                WorkClass::Ready => "fresh ready task after eligible open changes",
            }),
        }
    }
}

fn round_park_reason(reason: RoundParkReason) -> &'static str {
    match reason {
        RoundParkReason::RoundBudgetExhausted => "review round limit reached",
        RoundParkReason::ScopeExpanded => "rework expanded beyond the recheck scope",
        RoundParkReason::VetoedPathTouched => "rework touched a vetoed path",
        RoundParkReason::BuilderWithoutPush => "rework builder ended without a push",
        RoundParkReason::ReviewerWithoutVerdict => "reviewer ended without usable evidence",
        RoundParkReason::ReplacementSuperseded => "replacement push superseded on the remote",
        RoundParkReason::ReplacementRejected => "replacement push rejected",
        RoundParkReason::StaleAdmission => "replacement admission binding is stale",
        RoundParkReason::ReplacementOwnerResolved => {
            "owner resolved replacement; no authoritative replacement proof"
        }
    }
}
