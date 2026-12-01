//! Review rounds and single-admission barrier for a candidate epoch.

use crate::attempt::{Attempt, AttemptState};
use crate::change::{Change, ChangeEvent, ChangeRefusal, ChangeState};
use crate::evidence::{CiLane, EvidenceBinding, EvidenceRecord, JoinVerdict, compile_join};
use crate::fence::FenceTable;
use crate::ids::{BranchName, Oid, OpId, RefValue};
use crate::intent::{AppliedBasis, Intent, IntentState, IntentTarget};
use crate::launch::Launch;
use crate::schedule::{BudgetEvent, BudgetRefusal, ResourcePermitTable, ScopeId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskPolicy {
    LowRiskPolicyMatched,
    Standard,
}

impl RiskPolicy {
    pub fn classify(policy_matched: bool, vetoed_paths: usize) -> Self {
        if policy_matched && vetoed_paths == 0 {
            Self::LowRiskPolicyMatched
        } else {
            Self::Standard
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundKind {
    First,
    ScopedRecheck,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeAssessment {
    WithinScope,
    ScopeExpanded,
    VetoedPathTouched,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplacementAdmission {
    pub op_id: OpId,
    pub expected_remote_old: Oid,
    pub branch: BranchName,
    pub binding: EvidenceBinding,
    obsolete: Vec<ScopeId>,
}

impl ReplacementAdmission {
    /// Rebuilds an admission the store persisted. Only
    /// [`ReviewRound::restore`] accepts it, after checking it against the
    /// round; every live admission comes from [`ReviewRound::admit_rework`].
    pub fn restore(
        op_id: OpId,
        expected_remote_old: Oid,
        branch: BranchName,
        binding: EvidenceBinding,
        obsolete: Vec<ScopeId>,
    ) -> Self {
        Self {
            op_id,
            expected_remote_old,
            branch,
            binding,
            obsolete,
        }
    }
    /// Every owned Launch scope fenced at admission, which must be confirmed
    /// gone before a successor dispatches.
    pub fn obsolete(&self) -> &[ScopeId] {
        &self.obsolete
    }
    /// A successor cannot spawn until every obsolete scope is confirmed gone
    /// and all prior mutation intents are terminal.
    pub fn can_dispatch(
        &self,
        change: &Change,
        proposed: &Intent,
        permits: &ResourcePermitTable,
        intents: &[Intent],
    ) -> bool {
        matches!(proposed.state(), IntentState::Pending)
            && proposed.op_id() == &self.op_id
            && matches!(proposed.target(), IntentTarget::RemotePush { repo, branch, expected_remote_old: RefValue::At(old), .. }
                if repo == &self.binding.repo && branch == &self.branch && old == &self.expected_remote_old)
            && EvidenceBinding::current(change).as_ref() == Some(&self.binding)
            && permits.drained(&self.obsolete)
            && intents
                .iter()
                .all(|i| i.state().is_terminal() && i.op_id() != &self.op_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundParkReason {
    RoundBudgetExhausted,
    ScopeExpanded,
    VetoedPathTouched,
    ReplacementRejected,
    ReplacementOwnerResolved,
    BuilderWithoutPush,
    ReviewerWithoutVerdict,
    ReplacementSuperseded,
    StaleAdmission,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewRoundState {
    Open,
    ReplacementAdmitted(ReplacementAdmission),
    Passed,
    Parked(RoundParkReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRound {
    binding: EvidenceBinding,
    policy: RiskPolicy,
    kind: RoundKind,
    state: ReviewRoundState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundRefusal {
    Closed,
    StaleCandidate,
    NotFailed,
    NotReady,
    UnresolvedIntent,
    OccupancyUnknown,
    Budget(BudgetRefusal),
    Replacement(ChangeRefusal),
    WrongOperation,
    ReplacementNotConfirmed,
    ObsoleteNotDrained,
    AttemptNotActive,
    ForeignLaunch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundEvent<'a> {
    JoinPassed {
        ci: &'a CiLane,
        review: &'a EvidenceRecord,
    },
    ReplacementRejected {
        push: &'a Intent,
    },
    ReplacementOwnerResolved {
        push: &'a Intent,
    },
    BaseMoved,
    LaneEndedWithoutOutput(crate::evidence::ReviewRole),
    ReplacementSuperseded {
        push: &'a Intent,
        tip: &'a RefValue,
    },
}

impl ReviewRound {
    pub fn first(change: &Change, policy: RiskPolicy) -> Option<Self> {
        Some(Self {
            binding: EvidenceBinding::current(change)?,
            policy,
            kind: RoundKind::First,
            state: ReviewRoundState::Open,
        })
    }
    /// Rebuilds a round the store persisted from its durable parts. The
    /// caller replays the stored round instead of constructing another
    /// `First`. Refuses (`None`) parts no transition produces: a
    /// `ScopedRecheck` under the low-risk policy, or an admission that is not
    /// on this round's binding and head, or that was admitted without a
    /// remaining round.
    pub fn restore(
        binding: EvidenceBinding,
        policy: RiskPolicy,
        kind: RoundKind,
        state: ReviewRoundState,
    ) -> Option<Self> {
        let round = Self {
            binding,
            policy,
            kind,
            state,
        };
        let reachable = match &round.state {
            ReviewRoundState::ReplacementAdmitted(a) => {
                round.remaining_round()
                    && a.binding == round.binding
                    && a.expected_remote_old == round.binding.head_oid
            }
            ReviewRoundState::Open | ReviewRoundState::Passed | ReviewRoundState::Parked(_) => {
                round.kind == RoundKind::First || round.policy == RiskPolicy::Standard
            }
        };
        reachable.then_some(round)
    }
    pub fn binding(&self) -> &EvidenceBinding {
        &self.binding
    }
    pub fn policy(&self) -> RiskPolicy {
        self.policy
    }
    pub fn kind(&self) -> RoundKind {
        self.kind
    }
    pub fn state(&self) -> &ReviewRoundState {
        &self.state
    }
    pub fn replacement_pending(&self) -> bool {
        matches!(self.state, ReviewRoundState::ReplacementAdmitted(_))
    }
    fn current(&self, change: &Change) -> bool {
        EvidenceBinding::current(change).as_ref() == Some(&self.binding)
    }
    fn remaining_round(&self) -> bool {
        self.kind == RoundKind::First && self.policy == RiskPolicy::Standard
    }
    /// Both failure lanes use the same admission, and commit the returned round
    /// and charged Attempt together. A closed round never admits another op.
    pub fn admit_rework(
        &self,
        view: ReworkView<'_>,
        op_id: OpId,
        fences: &mut FenceTable,
    ) -> Result<(Self, Attempt), RoundRefusal> {
        match &self.state {
            ReviewRoundState::Open => {}
            ReviewRoundState::ReplacementAdmitted(a) if a.op_id == op_id => {
                if !view
                    .attempt
                    .budget()
                    .accepted(&BudgetEvent::ReworkAccepted(self.binding.epoch, op_id))
                {
                    return Err(RoundRefusal::WrongOperation);
                }
                self.fence_obsolete(fences);
                return Ok((self.clone(), view.attempt.clone()));
            }
            ReviewRoundState::ReplacementAdmitted(_)
            | ReviewRoundState::Passed
            | ReviewRoundState::Parked(_) => return Err(RoundRefusal::Closed),
        }
        if !self.current(view.change) {
            return Err(RoundRefusal::StaleCandidate);
        }
        if view.intents.iter().any(|i| !i.state().is_terminal()) {
            return Err(RoundRefusal::UnresolvedIntent);
        }
        if !view.permits.occupancy_known() {
            return Err(RoundRefusal::OccupancyUnknown);
        }
        if compile_join(
            view.change,
            self,
            view.ci,
            view.review,
            view.intents,
            view.permits,
        )
        .rework()
        .is_none()
        {
            return Err(RoundRefusal::NotFailed);
        }
        let AttemptState::PreparedForHuman(bound) = view.attempt.state() else {
            return Err(RoundRefusal::AttemptNotActive);
        };
        if bound.repo != self.binding.repo
            || bound.pr != self.binding.pr_number
            || bound.candidate != self.binding.head_oid
        {
            return Err(RoundRefusal::StaleCandidate);
        }
        if view
            .launches
            .iter()
            .any(|l| l.attempt() != view.attempt.id())
        {
            return Err(RoundRefusal::ForeignLaunch);
        }
        let mut next = self.clone();
        if !self.remaining_round() {
            next.state = ReviewRoundState::Parked(RoundParkReason::RoundBudgetExhausted);
            return Ok((next, view.attempt.clone()));
        }
        if view.attempt.budget().accepted(&BudgetEvent::ReworkAccepted(
            self.binding.epoch,
            op_id.clone(),
        )) || view.intents.iter().any(|i| i.op_id() == &op_id)
        {
            return Err(RoundRefusal::WrongOperation);
        }
        let attempt = view
            .attempt
            .accept_budget(&BudgetEvent::ReworkAccepted(
                self.binding.epoch,
                op_id.clone(),
            ))
            .map_err(|e| match e {
                crate::attempt::BudgetAcceptanceRefusal::Budget(b) => RoundRefusal::Budget(b),
                crate::attempt::BudgetAcceptanceRefusal::Inactive => RoundRefusal::AttemptNotActive,
            })?;
        next.state = ReviewRoundState::ReplacementAdmitted(ReplacementAdmission {
            op_id,
            expected_remote_old: self.binding.head_oid.clone(),
            binding: self.binding.clone(),
            branch: bound.branch.clone(),
            obsolete: view
                .launches
                .iter()
                .map(|l| ScopeId {
                    launch: l.id().clone(),
                    generation: l.generation(),
                })
                .collect(),
        });
        next.fence_obsolete(fences);
        Ok((next, attempt))
    }
    /// Fence obsolete reports at the same ordering point as durable admission.
    fn fence_obsolete(&self, fences: &mut FenceTable) {
        match &self.state {
            ReviewRoundState::ReplacementAdmitted(admission) => {
                for scope in &admission.obsolete {
                    fences.fence(&scope.launch, scope.generation);
                }
            }
            ReviewRoundState::Open | ReviewRoundState::Passed | ReviewRoundState::Parked(_) => {}
        }
    }
    /// A pass is a projection, not a latch. New evidence on the same epoch
    /// can make the join pending or failed without changing the PR.
    pub fn refresh_pass(&self, join: JoinVerdict) -> Self {
        if self.state == ReviewRoundState::Passed && join != JoinVerdict::Ready {
            Self {
                state: ReviewRoundState::Open,
                ..self.clone()
            }
        } else {
            self.clone()
        }
    }
    pub fn apply(
        &self,
        event: &RoundEvent<'_>,
        change: &Change,
        intents: &[Intent],
        permits: &ResourcePermitTable,
    ) -> Result<Self, RoundRefusal> {
        let state = match (&self.state, event) {
            (state, RoundEvent::LaneEndedWithoutOutput(role)) => {
                if !self.current(change) || intents.iter().any(|i| !i.state().is_terminal()) {
                    return Err(RoundRefusal::StaleCandidate);
                }
                let reason = match (state, role) {
                    (ReviewRoundState::Open, crate::evidence::ReviewRole::Reviewer) => {
                        RoundParkReason::ReviewerWithoutVerdict
                    }
                    (
                        ReviewRoundState::ReplacementAdmitted(_),
                        crate::evidence::ReviewRole::Builder,
                    ) => RoundParkReason::BuilderWithoutPush,
                    _ => return Err(RoundRefusal::WrongOperation),
                };
                ReviewRoundState::Parked(reason)
            }
            (state, RoundEvent::ReplacementSuperseded { push, tip }) => {
                let ReviewRoundState::ReplacementAdmitted(a) = state else {
                    return Err(RoundRefusal::Closed);
                };
                if push.op_id() != &a.op_id
                    || !matches!(push.state(), IntentState::ObservedApplied(_))
                    || !matches!(push.target(),IntentTarget::RemotePush{candidate,..} if *tip != &RefValue::At(candidate.clone()))
                {
                    return Err(RoundRefusal::ReplacementNotConfirmed);
                }
                ReviewRoundState::Parked(RoundParkReason::ReplacementSuperseded)
            }
            (ReviewRoundState::Open, RoundEvent::JoinPassed { ci, review }) => {
                if compile_join(change, self, Some(ci), Some(review), intents, permits)
                    != JoinVerdict::Ready
                {
                    return Err(RoundRefusal::NotReady);
                }
                ReviewRoundState::Passed
            }
            (
                ReviewRoundState::ReplacementAdmitted(a),
                RoundEvent::ReplacementRejected { push },
            ) => {
                if &a.op_id != push.op_id() {
                    return Err(RoundRefusal::WrongOperation);
                }
                if !matches!(push.state(), IntentState::ObservedNotApplied(_)) {
                    return Err(RoundRefusal::ReplacementNotConfirmed);
                }
                ReviewRoundState::Parked(RoundParkReason::ReplacementRejected)
            }
            (
                ReviewRoundState::ReplacementAdmitted(a),
                RoundEvent::ReplacementOwnerResolved { push },
            ) => {
                if &a.op_id != push.op_id() {
                    return Err(RoundRefusal::WrongOperation);
                }
                if !matches!(push.state(), IntentState::ResolvedByOwner(_)) {
                    return Err(RoundRefusal::ReplacementNotConfirmed);
                }
                ReviewRoundState::Parked(RoundParkReason::ReplacementOwnerResolved)
            }
            (ReviewRoundState::Open | ReviewRoundState::Passed, RoundEvent::BaseMoved) => {
                let binding =
                    EvidenceBinding::current(change).ok_or(RoundRefusal::StaleCandidate)?;
                if binding.repo != self.binding.repo
                    || binding.pr_number != self.binding.pr_number
                    || binding.head_oid != self.binding.head_oid
                    || binding.epoch <= self.binding.epoch
                {
                    return Err(RoundRefusal::StaleCandidate);
                }
                return Ok(Self {
                    binding,
                    state: ReviewRoundState::Open,
                    ..self.clone()
                });
            }
            (
                ReviewRoundState::Open,
                RoundEvent::ReplacementRejected { .. }
                | RoundEvent::ReplacementOwnerResolved { .. },
            ) => {
                return Err(RoundRefusal::WrongOperation);
            }
            (ReviewRoundState::ReplacementAdmitted(a), RoundEvent::BaseMoved) => {
                // A head poll can arrive before the base poll and the settled push.
                // In either case the original candidate is retained until the
                // replacement proof is consumed.
                let candidate = match change.state() {
                    ChangeState::OpenPrepared(candidate) => candidate,
                    ChangeState::StaleSuperseded { candidate, .. }
                        if candidate.target_base_oid != a.binding.base_oid
                            || change.epoch().0.saturating_sub(a.binding.epoch.0) > 1 =>
                    {
                        candidate
                    }
                    ChangeState::Drafting
                    | ChangeState::StaleSuperseded { .. }
                    | ChangeState::LandedMatchingCandidate { .. }
                    | ChangeState::LandedModifiedExternally { .. }
                    | ChangeState::ClosedUnmerged(_) => return Err(RoundRefusal::StaleCandidate),
                };
                if candidate.repo != a.binding.repo
                    || candidate.pr_number != a.binding.pr_number
                    || candidate.pr_head_oid != a.binding.head_oid
                    || change.epoch() <= a.binding.epoch
                {
                    return Err(RoundRefusal::StaleCandidate);
                }
                if intents.iter().any(|i| !i.state().is_terminal()) {
                    return Err(RoundRefusal::UnresolvedIntent);
                }
                ReviewRoundState::Parked(RoundParkReason::StaleAdmission)
            }
            (ReviewRoundState::ReplacementAdmitted(_), RoundEvent::JoinPassed { .. })
            | (
                ReviewRoundState::Passed,
                RoundEvent::JoinPassed { .. }
                | RoundEvent::ReplacementRejected { .. }
                | RoundEvent::ReplacementOwnerResolved { .. },
            )
            | (
                ReviewRoundState::Parked(_),
                RoundEvent::JoinPassed { .. }
                | RoundEvent::ReplacementRejected { .. }
                | RoundEvent::ReplacementOwnerResolved { .. }
                | RoundEvent::BaseMoved,
            ) => return Err(RoundRefusal::Closed),
        };
        Ok(Self {
            state,
            ..self.clone()
        })
    }
    /// Only an authoritatively settled replacement event advances to round two.
    /// Expansion cannot inherit a pass; this bounded policy parks for full review.
    pub fn replaced(
        &self,
        change: &Change,
        push: &Intent,
        event: &ChangeEvent,
        scope: ScopeAssessment,
        permits: &ResourcePermitTable,
    ) -> Result<(Self, Change), RoundRefusal> {
        let admission = match &self.state {
            ReviewRoundState::ReplacementAdmitted(a) => a,
            ReviewRoundState::Open | ReviewRoundState::Passed | ReviewRoundState::Parked(_) => {
                return Err(RoundRefusal::Closed);
            }
        };
        if &admission.op_id != push.op_id() {
            return Err(RoundRefusal::WrongOperation);
        }
        let already_observed = matches!(change.state(), ChangeState::StaleSuperseded { candidate, observed_head }
            if candidate.repo == self.binding.repo && candidate.pr_number == self.binding.pr_number
                && candidate.pr_head_oid == self.binding.head_oid && candidate.target_base_oid == self.binding.base_oid
                && self.binding.epoch.0.checked_add(1) == Some(change.epoch().0)
                && matches!(push.target(), IntentTarget::RemotePush { candidate, .. } if candidate == observed_head));
        if !self.current(change) && !already_observed {
            return Err(RoundRefusal::StaleCandidate);
        }
        if !permits.drained(&admission.obsolete) {
            return Err(RoundRefusal::ObsoleteNotDrained);
        }
        if !matches!(
            push.state(),
            IntentState::ObservedApplied(
                AppliedBasis::PushReportedOk | AppliedBasis::RemoteObservedAtCandidate
            )
        ) {
            return Err(RoundRefusal::ReplacementNotConfirmed);
        }
        match event {
            ChangeEvent::CandidateReplaced {
                expected_old_oid,
                new_candidate,
            } if expected_old_oid == &admission.expected_remote_old => {
                if !matches!(push.target(), IntentTarget::RemotePush { repo, branch, expected_remote_old: RefValue::At(old), candidate, .. }
                    if repo == &new_candidate.repo && branch == &admission.branch && old == expected_old_oid && candidate == &new_candidate.pr_head_oid)
                {
                    return Err(RoundRefusal::ReplacementNotConfirmed);
                }
            }
            ChangeEvent::CandidateReplaced { .. } => {
                return Err(RoundRefusal::Replacement(
                    ChangeRefusal::ExpectedOldMismatch,
                ));
            }
            ChangeEvent::PrCreated(_)
            | ChangeEvent::ForgeObservedHeadMoved(_)
            | ChangeEvent::ForgeObservedRetarget { .. }
            | ChangeEvent::ForgeObservedBaseMoved { .. }
            | ChangeEvent::LandingObserved(_)
            | ChangeEvent::ForgeObservedClosed => return Err(RoundRefusal::WrongOperation),
        }
        let change = change.apply(event).map_err(RoundRefusal::Replacement)?;
        let binding = EvidenceBinding::current(&change).ok_or(RoundRefusal::StaleCandidate)?;
        let state = match scope {
            ScopeAssessment::WithinScope => ReviewRoundState::Open,
            ScopeAssessment::ScopeExpanded => {
                ReviewRoundState::Parked(RoundParkReason::ScopeExpanded)
            }
            ScopeAssessment::VetoedPathTouched => {
                ReviewRoundState::Parked(RoundParkReason::VetoedPathTouched)
            }
        };
        Ok((
            Self {
                binding,
                kind: RoundKind::ScopedRecheck,
                state,
                ..self.clone()
            },
            change,
        ))
    }
}

#[derive(Clone, Copy)]
pub struct ReworkView<'a> {
    pub change: &'a Change,
    pub attempt: &'a Attempt,
    pub intents: &'a [Intent],
    pub permits: &'a ResourcePermitTable,
    /// Every owned registered Launch, including terminal but unconfirmed reaps.
    pub launches: &'a [Launch],
    pub ci: Option<&'a CiLane>,
    pub review: Option<&'a EvidenceRecord>,
}
