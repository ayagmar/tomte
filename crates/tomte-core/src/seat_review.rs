//! A seat is a frozen supervisor assignment, not a label supplied by a review report.
use crate::{
    change::Change,
    evidence::{
        CiLane, DraftCiVerdict, EvidenceBinding, EvidenceRecord, EvidenceSource, EvidenceStatus,
        EvidenceVerdict, ReviewAssignment, ReviewRole, ReviewVerdict,
    },
    ids::OpId,
    schedule::{AttemptBudget, BudgetEvent, BudgetRefusal, ScopeId},
};
use std::collections::BTreeMap;
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub enum SeatId {
    Primary,
    Secondary,
}
#[derive(Default, Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewSeatPolicy {
    #[default]
    Single,
    Dual,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeatResult {
    Pass,
    Changes,
    InfraFault,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RoundStatus {
    Stale,
    Waiting(SeatId),
    CiWaiting,
    CiBlocked(DraftCiVerdict),
    Changes(SeatId),
    Disagreement,
    InfraFault(SeatId),
    Passed,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SeatRefusal {
    Assignment,
    Stale,
    Untrusted,
    ConflictingResult,
    NoCausalChanges,
    Budget(BudgetRefusal),
}
#[derive(Clone, Debug)]
struct Seat {
    assignment: ReviewAssignment,
    report: Option<(OpId, SeatResult)>,
}
#[derive(Clone, Debug)]
pub struct DualSeatReview {
    binding: EvidenceBinding,
    seats: BTreeMap<SeatId, Seat>,
}
impl DualSeatReview {
    pub fn admit(
        change: &Change,
        policy: ReviewSeatPolicy,
        primary: ReviewAssignment,
        secondary: Option<ReviewAssignment>,
    ) -> Result<Self, SeatRefusal> {
        let binding = EvidenceBinding::current(change).ok_or(SeatRefusal::Stale)?;
        let valid = |a: &ReviewAssignment| {
            a.binding == binding
                && a.role == ReviewRole::Reviewer
                && !a.isolated_workspace.is_empty()
        };
        if !valid(&primary) {
            return Err(SeatRefusal::Assignment);
        }
        let mut seats = BTreeMap::new();
        match (policy, secondary) {
            (ReviewSeatPolicy::Single, None) => (),
            (ReviewSeatPolicy::Dual, Some(a))
                if valid(&a)
                    && a.launch_id != primary.launch_id
                    && a.seat != primary.seat
                    && a.isolated_workspace != primary.isolated_workspace =>
            {
                seats.insert(
                    SeatId::Secondary,
                    Seat {
                        assignment: a,
                        report: None,
                    },
                );
            }
            (ReviewSeatPolicy::Dual, None | Some(_)) | (ReviewSeatPolicy::Single, Some(_)) => {
                return Err(SeatRefusal::Assignment);
            }
        }
        seats.insert(
            SeatId::Primary,
            Seat {
                assignment: primary,
                report: None,
            },
        );
        Ok(Self { binding, seats })
    }
    pub fn report(
        &mut self,
        id: SeatId,
        op: OpId,
        record: &EvidenceRecord,
    ) -> Result<crate::shift::ReceiptEvidence, SeatRefusal> {
        let a = &self
            .seats
            .get(&id)
            .ok_or(SeatRefusal::Assignment)?
            .assignment;
        if record.binding() != &self.binding || record.status() != EvidenceStatus::Current {
            return Err(SeatRefusal::Stale);
        }
        if !matches!(record.source(), EvidenceSource::Review{launch_id,generation,seat,isolated_workspace:Some(workspace)} if launch_id==&a.launch_id && generation==&a.generation && seat==&a.seat && workspace==&a.isolated_workspace)
        {
            return Err(SeatRefusal::Untrusted);
        }
        let result = match record.verdict() {
            EvidenceVerdict::Review(ReviewVerdict::Pass) => SeatResult::Pass,
            EvidenceVerdict::Review(ReviewVerdict::Findings) => SeatResult::Changes,
            EvidenceVerdict::Review(ReviewVerdict::Unknown | ReviewVerdict::BuilderClaim)
            | EvidenceVerdict::DraftCi(_)
            | EvidenceVerdict::BuilderClaim => return Err(SeatRefusal::Untrusted),
        };
        self.record(id, op, result)?;
        Ok(crate::shift::ReceiptEvidence {
            round_seat: Some(id),
            ..record.into()
        })
    }
    /// Supervisor reported a failed launch, not a code verdict.
    pub fn infra_fault(
        &mut self,
        id: SeatId,
        op: OpId,
        scope: &ScopeId,
    ) -> Result<(), SeatRefusal> {
        let a = &self
            .seats
            .get(&id)
            .ok_or(SeatRefusal::Assignment)?
            .assignment;
        if scope.launch != a.launch_id || scope.generation != a.generation {
            return Err(SeatRefusal::Assignment);
        }
        self.record(id, op, SeatResult::InfraFault)
    }
    fn record(&mut self, id: SeatId, op: OpId, result: SeatResult) -> Result<(), SeatRefusal> {
        if self
            .seats
            .iter()
            .any(|(seat, s)| *seat != id && s.report.as_ref().is_some_and(|(o, _)| o == &op))
        {
            return Err(SeatRefusal::ConflictingResult);
        }
        let seat = self.seats.get_mut(&id).ok_or(SeatRefusal::Assignment)?;
        let value = (op, result);
        match &seat.report {
            Some(prior) if prior == &value => Ok(()),
            Some(_) => Err(SeatRefusal::ConflictingResult),
            None => {
                seat.report = Some(value);
                Ok(())
            }
        }
    }
    fn with_result(&self, result: Option<SeatResult>) -> Option<SeatId> {
        self.seats
            .iter()
            .find(|(_, s)| s.report.as_ref().map(|(_, r)| *r) == result)
            .map(|(id, _)| *id)
    }
    pub fn compile_join(&self, change: &Change, ci: &CiLane) -> RoundStatus {
        if EvidenceBinding::current(change).as_ref() != Some(&self.binding) {
            return RoundStatus::Stale;
        }
        if let Some(id) = self.with_result(Some(SeatResult::Changes)) {
            return if self.with_result(Some(SeatResult::Pass)).is_some() {
                RoundStatus::Disagreement
            } else {
                RoundStatus::Changes(id)
            };
        }
        if let Some(id) = self.with_result(Some(SeatResult::InfraFault)) {
            return RoundStatus::InfraFault(id);
        }
        let Some(record) = ci.current() else {
            return self
                .with_result(None)
                .map_or(RoundStatus::CiWaiting, RoundStatus::Waiting);
        };
        if record.binding() != &self.binding || record.status() != EvidenceStatus::Current {
            return RoundStatus::Stale;
        }
        match record.verdict() {
            EvidenceVerdict::DraftCi(DraftCiVerdict::Pass) => self
                .with_result(None)
                .map_or(RoundStatus::Passed, RoundStatus::Waiting),
            EvidenceVerdict::DraftCi(
                v @ (DraftCiVerdict::LeafFailure
                | DraftCiVerdict::GateFailure
                | DraftCiVerdict::Unknown
                | DraftCiVerdict::DraftPolicyRefused),
            ) => RoundStatus::CiBlocked(v),
            EvidenceVerdict::Review(_) | EvidenceVerdict::BuilderClaim => RoundStatus::CiWaiting,
        }
    }
    /// Use the causal findings operation itself as the debit key. The attempt budget enforces one op per epoch.
    pub fn debit(
        &self,
        change: &Change,
        seat: SeatId,
        op: &OpId,
        budget: &AttemptBudget,
    ) -> Result<AttemptBudget, SeatRefusal> {
        if EvidenceBinding::current(change).as_ref() != Some(&self.binding) {
            return Err(SeatRefusal::Stale);
        }
        if !self
            .seats
            .get(&seat)
            .and_then(|s| s.report.as_ref())
            .is_some_and(|(o, r)| o == op && *r == SeatResult::Changes)
        {
            return Err(SeatRefusal::NoCausalChanges);
        }
        budget
            .apply(&BudgetEvent::ReworkAccepted(self.binding.epoch, op.clone()))
            .map_err(SeatRefusal::Budget)
    }
}
