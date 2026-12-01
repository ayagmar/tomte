//! Control-room transitions. Observations, including clock continuity, come from the daemon.
use crate::{
    evidence::EvidenceVerdict,
    ids::{BootId, CauseKey, HostId, Oid, OpId, Rationale, TaskId},
    intent::{Intent, IntentState},
    schedule::{ResourcePermitTable, ScopeId},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BootInstant {
    pub boot_id: BootId,
    pub elapsed_ms: u64,
}
impl BootInstant {
    fn since(&self, earlier: &Self) -> Option<u64> {
        (self.boot_id == earlier.boot_id)
            .then(|| self.elapsed_ms.checked_sub(earlier.elapsed_ms))
            .flatten()
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SafeDefault {
    ParkAttempt,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Decision {
    Open {
        deadline: BootInstant,
        default: SafeDefault,
    },
    Answered {
        choice: Rationale,
        rationale: Rationale,
    },
    ExpiredDefaulted(SafeDefault),
    Cancelled,
}
pub enum DecisionEvent {
    Answer {
        choice: Rationale,
        rationale: Rationale,
    },
    Tick,
    Cancel,
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum DecisionRefusal {
    Terminal,
    NotDue,
}
impl Decision {
    /// None means continuity cannot be established. Persist the transition and returned effect together.
    pub fn apply(
        &mut self,
        now: Option<&BootInstant>,
        event: DecisionEvent,
    ) -> Result<Option<SafeDefault>, DecisionRefusal> {
        match self {
            Self::Answered { .. } | Self::ExpiredDefaulted(_) | Self::Cancelled => {
                Err(DecisionRefusal::Terminal)
            }
            Self::Open { deadline, default } => {
                if !now.is_some_and(|t| {
                    t.boot_id == deadline.boot_id && t.elapsed_ms < deadline.elapsed_ms
                }) {
                    let effect = *default;
                    *self = Self::ExpiredDefaulted(effect);
                    return Ok(Some(effect));
                }
                *self = match event {
                    DecisionEvent::Answer { choice, rationale } => {
                        Self::Answered { choice, rationale }
                    }
                    DecisionEvent::Cancel => Self::Cancelled,
                    DecisionEvent::Tick => return Err(DecisionRefusal::NotDue),
                };
                Ok(None)
            }
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Severity {
    Warning,
    Critical,
}
/// Hazard variants name the exact entity whose authoritative proof is needed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IncidentKind {
    ReapUnconfirmed(ScopeId),
    OutcomeUnknown(OpId),
    Other(TaskId),
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Incident {
    Open {
        severity: Severity,
        kind: IncidentKind,
    },
    Acknowledged {
        severity: Severity,
        kind: IncidentKind,
        note: Rationale,
    },
    Resolved {
        kind: IncidentKind,
        resolution: Rationale,
    },
}
pub enum IncidentEvent<'a> {
    Acknowledge(Rationale),
    Resolve {
        resolution: Rationale,
        permits: &'a ResourcePermitTable,
        intents: &'a [Intent],
    },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IncidentRefusal {
    NotOpen,
    NotAcknowledged,
    MissingProof,
    Terminal,
}
impl Incident {
    pub fn unresolved_hazard(&self) -> Option<&IncidentKind> {
        match self {
            Self::Open { kind, .. } | Self::Acknowledged { kind, .. } => match kind {
                IncidentKind::Other(_) => None,
                IncidentKind::OutcomeUnknown(_) | IncidentKind::ReapUnconfirmed(_) => Some(kind),
            },
            Self::Resolved { .. } => None,
        }
    }
    pub fn apply(&mut self, event: IncidentEvent<'_>) -> Result<(), IncidentRefusal> {
        *self = match self {
            Self::Resolved { .. } => return Err(IncidentRefusal::Terminal),
            Self::Open { kind, severity } => match event {
                IncidentEvent::Acknowledge(note) => Self::Acknowledged {
                    severity: *severity,
                    kind: kind.clone(),
                    note,
                },
                IncidentEvent::Resolve { .. } => return Err(IncidentRefusal::NotAcknowledged),
            },
            Self::Acknowledged { kind, .. } => match event {
                IncidentEvent::Acknowledge(_) => return Err(IncidentRefusal::NotOpen),
                IncidentEvent::Resolve {
                    resolution,
                    permits,
                    intents,
                } => {
                    let settled = match kind {
                        IncidentKind::Other(_) => true,
                        IncidentKind::ReapUnconfirmed(scope) => {
                            permits.drained(std::slice::from_ref(scope))
                        }
                        IncidentKind::OutcomeUnknown(op) => intents.iter().any(|i| {
                            i.op_id() == op
                                && matches!(
                                    i.state(),
                                    IntentState::ObservedApplied(_)
                                        | IntentState::ObservedNotApplied(_)
                                )
                        }),
                    };
                    if !settled {
                        return Err(IncidentRefusal::MissingProof);
                    }
                    Self::Resolved {
                        kind: kind.clone(),
                        resolution,
                    }
                }
            },
        };
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Capability {
    Heavy,
    Browser,
    Forge,
    RuntimeClaude,
    RuntimePi,
    All,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthySample {
    pub at: BootInstant,
    pub seq: u64,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Cause {
    Manual,
    Cooldown { not_before: BootInstant },
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostBlock {
    Unknown,
    Active(Capability, CauseKey),
    Hazard(IncidentKind),
}
#[derive(Debug, Clone)]
enum Telemetry {
    Unknown(Option<HealthySample>),
    Observed(HealthySample),
}
impl Telemetry {
    fn last(&self) -> Option<&HealthySample> {
        match self {
            Self::Unknown(last) => last.as_ref(),
            Self::Observed(s) => Some(s),
        }
    }
}
#[derive(Debug, Clone)]
pub struct HostCordon {
    host: HostId,
    causes: BTreeMap<(Capability, CauseKey), (Cause, Option<HealthySample>)>,
    telemetry: Telemetry,
}
impl HostCordon {
    pub fn new(host: HostId) -> Self {
        Self {
            host,
            causes: BTreeMap::new(),
            telemetry: Telemetry::Unknown(None),
        }
    }
    pub fn host(&self) -> &HostId {
        &self.host
    }
    pub fn assert(&mut self, cap: Capability, key: CauseKey, cause: Cause) {
        self.causes
            .insert((cap, key), (cause, self.telemetry.last().cloned()));
    }
    /// Call on restart, missing telemetry or clock discontinuity. Keep all causes.
    pub fn invalidate(&mut self) {
        self.telemetry = Telemetry::Unknown(self.telemetry.last().cloned());
    }
    pub fn observe(&mut self, sample: HealthySample, now: &BootInstant) -> bool {
        if now.since(&sample.at).is_none() {
            self.invalidate();
            return false;
        }
        if self.telemetry.last().is_some_and(|s| {
            s.at.boot_id == sample.at.boot_id
                && (s.seq >= sample.seq || s.at.elapsed_ms > sample.at.elapsed_ms)
        }) {
            return false;
        }
        self.telemetry = Telemetry::Observed(sample);
        true
    }
    fn fresh(&self, now: &BootInstant, max_age_ms: u64) -> Option<&HealthySample> {
        match &self.telemetry {
            Telemetry::Observed(s) if now.since(&s.at).is_some_and(|age| age <= max_age_ms) => {
                Some(s)
            }
            Telemetry::Observed(_) | Telemetry::Unknown(_) => None,
        }
    }
    pub fn clear(
        &mut self,
        cap: Capability,
        key: &CauseKey,
        now: &BootInstant,
        max_age_ms: u64,
    ) -> bool {
        let k = (cap, key.clone());
        match self.causes.get(&k) {
            None => false,
            Some((Cause::Manual, _)) => self.causes.remove(&k).is_some(),
            Some((Cause::Cooldown { not_before }, prior))
                if self.fresh(now, max_age_ms).is_some_and(|s| {
                    Some(s) != prior.as_ref() && s.at.since(not_before).is_some()
                }) =>
            {
                self.causes.remove(&k).is_some()
            }
            Some((Cause::Cooldown { .. }, _)) => false,
        }
    }
    /// `hazards` is the set of incidents affecting this admission, including acknowledged ones.
    pub fn check(
        &mut self,
        required: &BTreeSet<Capability>,
        now: &BootInstant,
        max_age_ms: u64,
        hazards: &[Incident],
    ) -> Result<(), HostBlock> {
        if self.fresh(now, max_age_ms).is_none() {
            self.invalidate();
            return Err(HostBlock::Unknown);
        }
        if let Some(h) = hazards.iter().find_map(Incident::unresolved_hazard) {
            return Err(HostBlock::Hazard(h.clone()));
        }
        if let Some((cap, key)) = self
            .causes
            .keys()
            .find(|(cap, _)| *cap == Capability::All || required.contains(cap))
        {
            return Err(HostBlock::Active(*cap, key.clone()));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReceiptState {
    Parked,
    Succeeded,
    Exhausted,
}
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutcomeReceipt {
    pub task_id: TaskId,
    pub spec_oid: Oid,
    pub final_state: ReceiptState,
    pub pr_number: Option<u64>,
    pub head_oid: Option<Oid>,
    pub landed_oid: Option<Oid>,
    pub evidence: Vec<EvidenceVerdict>,
    pub launches_spent: usize,
    pub reworks_spent: usize,
    pub open_decisions: Vec<String>,
    pub open_incidents: Vec<String>,
    pub why_summary: String,
}
