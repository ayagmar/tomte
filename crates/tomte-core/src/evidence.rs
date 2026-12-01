//! Compilation of claim-specific evidence against an exact candidate binding.

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use crate::change::{CandidateEpoch, Change, ChangeState};
use crate::fence::{Admission, FenceTable};
use crate::ids::{Generation, LaunchId, Oid, PrNumber, Repo};
use crate::intent::{Intent, IntentState};
use crate::review::{ReviewRound, ReviewRoundState};
use crate::schedule::ResourcePermitTable;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EvidenceBinding {
    pub repo: Repo,
    pub pr_number: PrNumber,
    pub head_oid: Oid,
    pub base_oid: Oid,
    pub epoch: CandidateEpoch,
}

impl EvidenceBinding {
    /// Only an open, non-superseded candidate can authorize evidence.
    pub fn current(change: &Change) -> Option<Self> {
        match change.state() {
            ChangeState::OpenPrepared(c) => Some(Self {
                repo: c.repo.clone(),
                pr_number: c.pr_number,
                head_oid: c.pr_head_oid.clone(),
                base_oid: c.target_base_oid.clone(),
                epoch: change.epoch(),
            }),
            ChangeState::Drafting
            | ChangeState::StaleSuperseded { .. }
            | ChangeState::LandedMatchingCandidate { .. }
            | ChangeState::LandedModifiedExternally { .. }
            | ChangeState::ClosedUnmerged(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeafVerdict {
    Passed,
    Failed,
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestedPair {
    Direct {
        head: Oid,
        base: Oid,
    },
    /// The trusted observer verified the merge commit's tested parents.
    VerifiedMerge {
        merge: Oid,
        head: Oid,
        base: Oid,
    },
    Unverified,
}

impl TestedPair {
    fn matches(&self, binding: &EvidenceBinding) -> bool {
        match self {
            Self::Direct { head, base } | Self::VerifiedMerge { head, base, .. } => {
                head == &binding.head_oid && base == &binding.base_oid
            }
            Self::Unverified => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiGate {
    Passed,
    DraftPolicyRefused,
    Failed,
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftCiPolicy {
    pub producer: String,
    pub workflow: String,
    pub required_leaves: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftCiObservation {
    pub binding: EvidenceBinding,
    pub tested: TestedPair,
    pub producer: String,
    pub workflow: String,
    pub run_number: Option<NonZeroU64>,
    pub run_attempt: Option<NonZeroU64>,
    pub trusted_observer: bool,
    pub leaves: BTreeMap<String, LeafVerdict>,
    pub gate: CiGate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DraftCiVerdict {
    Unknown,
    Pass,
    DraftPolicyRefused,
    LeafFailure,
    GateFailure,
}

impl DraftCiObservation {
    pub fn compile(&self, policy: &DraftCiPolicy) -> EvidenceRecord {
        let verdict = if !self.trusted_observer
            || !self.tested.matches(&self.binding)
            || self.producer != policy.producer
            || self.workflow != policy.workflow
            || self.run_number.is_none()
            || self.run_attempt.is_none()
            || policy.producer.is_empty()
            || policy.workflow.is_empty()
            || policy.required_leaves.is_empty()
            || policy.required_leaves.iter().any(|leaf| {
                !matches!(
                    self.leaves.get(leaf),
                    Some(LeafVerdict::Passed | LeafVerdict::Failed)
                )
            }) {
            DraftCiVerdict::Unknown
        } else if policy
            .required_leaves
            .iter()
            .any(|leaf| self.leaves.get(leaf) == Some(&LeafVerdict::Failed))
        {
            DraftCiVerdict::LeafFailure
        } else {
            match self.gate {
                CiGate::Passed => DraftCiVerdict::Pass,
                CiGate::DraftPolicyRefused => DraftCiVerdict::DraftPolicyRefused,
                CiGate::Failed => DraftCiVerdict::GateFailure,
                CiGate::Pending => DraftCiVerdict::Unknown,
            }
        };
        EvidenceRecord::new(
            self.binding.clone(),
            EvidenceVerdict::DraftCi(verdict),
            EvidenceSource::DraftCi {
                producer: self.producer.clone(),
                workflow: self.workflow.clone(),
                run_number: self.run_number,
                run_attempt: self.run_attempt,
            },
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct SeatId(pub NonZeroU64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewRole {
    Builder,
    Reviewer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ReviewVerdict {
    Unknown,
    Pass,
    Findings,
    BuilderClaim,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewAssignment {
    pub binding: EvidenceBinding,
    pub launch_id: LaunchId,
    pub generation: Generation,
    pub role: ReviewRole,
    pub seat: SeatId,
    pub isolated_workspace: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewObservation {
    pub assignment: ReviewAssignment,
    pub verdict: ReviewVerdict,
}

impl ReviewObservation {
    /// The assignments are registered by the supervisor, not taken from the report.
    pub fn compile(
        &self,
        sender: &crate::schedule::ScopeId,
        assignments: &[ReviewAssignment],
        builder: &ReviewAssignment,
        fences: &FenceTable,
    ) -> EvidenceRecord {
        let r = &self.assignment;
        let mut registered = assignments
            .iter()
            .filter(|a| a.launch_id == sender.launch && a.generation == sender.generation);
        let assignment = registered.next().filter(|_| registered.next().is_none());
        let verdict = if sender.launch == builder.launch_id {
            ReviewVerdict::BuilderClaim
        } else if assignment != Some(r)
            || builder.binding != r.binding
            || r.role != ReviewRole::Reviewer
            || builder.role != ReviewRole::Builder
            || builder.isolated_workspace.is_empty()
            || r.isolated_workspace.is_empty()
            || r.isolated_workspace == builder.isolated_workspace
            || fences.admit(&r.launch_id, r.generation) != Admission::Admitted
        {
            ReviewVerdict::Unknown
        } else {
            self.verdict
        };
        EvidenceRecord::new(
            r.binding.clone(),
            EvidenceVerdict::Review(verdict),
            EvidenceSource::Review {
                launch_id: sender.launch.clone(),
                generation: sender.generation,
                seat: r.seat.clone(),
                isolated_workspace: assignment.map(|a| a.isolated_workspace.clone()),
            },
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EvidenceVerdict {
    DraftCi(DraftCiVerdict),
    Review(ReviewVerdict),
    BuilderClaim,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceStatus {
    Current,
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EvidenceSource {
    DraftCi {
        producer: String,
        workflow: String,
        run_number: Option<NonZeroU64>,
        run_attempt: Option<NonZeroU64>,
    },
    Review {
        launch_id: LaunchId,
        generation: Generation,
        seat: SeatId,
        /// From the unique supervisor assignment, never the report's path.
        isolated_workspace: Option<String>,
    },
    BuilderClaim,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceRecord {
    binding: EvidenceBinding,
    verdict: EvidenceVerdict,
    source: EvidenceSource,
    status: EvidenceStatus,
}

impl EvidenceRecord {
    fn new(binding: EvidenceBinding, verdict: EvidenceVerdict, source: EvidenceSource) -> Self {
        Self {
            binding,
            verdict,
            source,
            status: EvidenceStatus::Current,
        }
    }
    pub fn builder_claim(binding: EvidenceBinding) -> Self {
        Self::new(
            binding,
            EvidenceVerdict::BuilderClaim,
            EvidenceSource::BuilderClaim,
        )
    }
    pub fn binding(&self) -> &EvidenceBinding {
        &self.binding
    }
    pub fn source(&self) -> &EvidenceSource {
        &self.source
    }
    pub fn verdict(&self) -> EvidenceVerdict {
        self.verdict
    }
    pub fn status(&self) -> EvidenceStatus {
        self.status
    }
    pub fn invalidate(&mut self, change: &Change) {
        if EvidenceBinding::current(change).as_ref() != Some(&self.binding) {
            self.status = EvidenceStatus::Superseded;
        }
    }
    fn fresh(&self, binding: &EvidenceBinding) -> bool {
        self.status == EvidenceStatus::Current && &self.binding == binding
    }
}

/// Current CI lane for one binding and policy. Persist the projection, not a
/// caller-selected historical pass. Run numbers are authoritative workflow run
/// sequence numbers; attempts order reruns of the same run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiLane {
    binding: EvidenceBinding,
    policy: DraftCiPolicy,
    current: Option<EvidenceRecord>,
    last_ordered: Option<(NonZeroU64, NonZeroU64)>,
}

impl CiLane {
    pub fn new(binding: EvidenceBinding, policy: DraftCiPolicy) -> Self {
        Self {
            binding,
            policy,
            current: None,
            last_ordered: None,
        }
    }
    pub fn observe(&mut self, observation: &DraftCiObservation) {
        let policy = &self.policy;
        if observation.binding != self.binding
            || self
                .current
                .as_ref()
                .is_some_and(|record| record.status() == EvidenceStatus::Superseded)
            || !observation.trusted_observer
            || observation.producer != policy.producer
            || observation.workflow != policy.workflow
        {
            return;
        }
        let Some(key) = observation.run_number.zip(observation.run_attempt) else {
            // Missing ordering proof invalidates readiness, but must not erase
            // the high-water mark that protects against obsolete observations.
            self.current = Some(observation.compile(policy));
            return;
        };
        if let Some(old) = self.last_ordered
            && (key < old
                || (key == old
                    && self.current.as_ref().is_some_and(|current| {
                        matches!(
                            current.source(),
                            EvidenceSource::DraftCi {
                                run_number: None,
                                ..
                            } | EvidenceSource::DraftCi {
                                run_attempt: None,
                                ..
                            }
                        ) || matches!(
                            current.verdict(),
                            EvidenceVerdict::DraftCi(
                                DraftCiVerdict::LeafFailure | DraftCiVerdict::GateFailure
                            )
                        )
                    })))
        {
            return;
        }
        self.last_ordered = Some(key);
        self.current = Some(observation.compile(policy));
    }
    pub fn current(&self) -> Option<&EvidenceRecord> {
        self.current.as_ref()
    }
    pub fn invalidate(&mut self, change: &Change) {
        if let Some(record) = &mut self.current {
            record.invalidate(change);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinVerdict {
    Ready,
    UnknownOutcomeExclusion,
    ReplacementPending,
    OccupancyUnknown,
    RoundParked,
    StaleEvidenceExclusion,
    MissingEvidence,
    CiBlocked(DraftCiVerdict),
    ReviewBlocked(ReviewVerdict),
}

/// Only these authoritative failures may route work to another builder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReworkCause {
    RequiredLeaf,
    WorkflowGate,
    ReviewFindings,
}
impl JoinVerdict {
    pub fn rework(self) -> Option<ReworkCause> {
        match self {
            Self::CiBlocked(DraftCiVerdict::LeafFailure) => Some(ReworkCause::RequiredLeaf),
            Self::CiBlocked(DraftCiVerdict::GateFailure) => Some(ReworkCause::WorkflowGate),
            Self::ReviewBlocked(ReviewVerdict::Findings) => Some(ReworkCause::ReviewFindings),
            Self::Ready
            | Self::UnknownOutcomeExclusion
            | Self::ReplacementPending
            | Self::OccupancyUnknown
            | Self::RoundParked
            | Self::StaleEvidenceExclusion
            | Self::MissingEvidence
            | Self::CiBlocked(
                DraftCiVerdict::Unknown | DraftCiVerdict::Pass | DraftCiVerdict::DraftPolicyRefused,
            )
            | Self::ReviewBlocked(
                ReviewVerdict::Unknown | ReviewVerdict::BuilderClaim | ReviewVerdict::Pass,
            ) => None,
        }
    }
}

/// No positive join while a replacement is admitted or its effect unresolved.
/// All owned mutation intents must be supplied, including obsolete ones.
pub fn compile_join(
    change: &Change,
    round: &ReviewRound,
    ci: Option<&CiLane>,
    review: Option<&EvidenceRecord>,
    intents: &[Intent],
    permits: &ResourcePermitTable,
) -> JoinVerdict {
    if intents
        .iter()
        .any(|i| matches!(i.state(), IntentState::OutcomeUnknown(_)))
    {
        return JoinVerdict::UnknownOutcomeExclusion;
    }
    if !permits.occupancy_known() {
        return JoinVerdict::OccupancyUnknown;
    }
    match round.state() {
        ReviewRoundState::ReplacementAdmitted(_) => return JoinVerdict::ReplacementPending,
        ReviewRoundState::Open | ReviewRoundState::Passed | ReviewRoundState::Parked(_) => {}
    }
    if intents.iter().any(|i| !i.state().is_terminal()) {
        return JoinVerdict::ReplacementPending;
    }
    if matches!(round.state(), ReviewRoundState::Parked(_)) {
        return JoinVerdict::RoundParked;
    }
    let ci = ci.and_then(CiLane::current);
    let Some(binding) = EvidenceBinding::current(change) else {
        return JoinVerdict::StaleEvidenceExclusion;
    };
    if round.binding() != &binding
        || ci.is_some_and(|r| !r.fresh(&binding))
        || review.is_some_and(|r| !r.fresh(&binding))
    {
        return JoinVerdict::StaleEvidenceExclusion;
    }
    let ci = match ci.map(EvidenceRecord::verdict) {
        Some(EvidenceVerdict::DraftCi(v)) => Some(v),
        None | Some(EvidenceVerdict::Review(_) | EvidenceVerdict::BuilderClaim) => None,
    };
    let review = match review.map(EvidenceRecord::verdict) {
        Some(EvidenceVerdict::Review(v)) => Some(v),
        None | Some(EvidenceVerdict::DraftCi(_) | EvidenceVerdict::BuilderClaim) => None,
    };
    // Either verified failure lane can request rework before the other finishes.
    if let Some(v @ (DraftCiVerdict::LeafFailure | DraftCiVerdict::GateFailure)) = ci {
        return JoinVerdict::CiBlocked(v);
    }
    if review == Some(ReviewVerdict::Findings) {
        return JoinVerdict::ReviewBlocked(ReviewVerdict::Findings);
    }
    match (ci, review) {
        (
            Some(DraftCiVerdict::Pass | DraftCiVerdict::DraftPolicyRefused),
            Some(ReviewVerdict::Pass),
        ) => JoinVerdict::Ready,
        (None, _) | (_, None) => JoinVerdict::MissingEvidence,
        (
            Some(
                v @ (DraftCiVerdict::Unknown
                | DraftCiVerdict::LeafFailure
                | DraftCiVerdict::GateFailure),
            ),
            Some(_),
        ) => JoinVerdict::CiBlocked(v),
        (Some(DraftCiVerdict::Pass | DraftCiVerdict::DraftPolicyRefused), Some(v)) => {
            JoinVerdict::ReviewBlocked(v)
        }
    }
}
