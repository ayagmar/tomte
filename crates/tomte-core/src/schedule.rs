//! Durable admission values. The caller journals accepted changes atomically.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;

use crate::change::CandidateEpoch;
use crate::fence::FenceTable;
use crate::ids::{AttemptId, Generation, LaunchId, ObservedAt, OpId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptBudget {
    max_launches: usize,
    max_rework_rounds: usize,
    launches: BTreeSet<LaunchId>,
    reworks: BTreeMap<CandidateEpoch, OpId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetEvent {
    LaunchAccepted(LaunchId),
    ReworkAccepted(CandidateEpoch, OpId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetRefusal {
    LaunchBudgetExhausted,
    ReworkBudgetExhausted,
    ReworkAlreadyAdmitted,
}

impl AttemptBudget {
    pub fn new(max_launches: usize, max_rework_rounds: usize) -> Self {
        Self {
            max_launches,
            max_rework_rounds,
            launches: BTreeSet::new(),
            reworks: BTreeMap::new(),
        }
    }
    pub fn launches_used(&self) -> usize {
        self.launches.len()
    }
    pub fn reworks_used(&self) -> usize {
        self.reworks.len()
    }
    pub fn remaining_launches(&self) -> usize {
        self.max_launches.saturating_sub(self.launches.len())
    }
    pub fn remaining_reworks(&self) -> usize {
        self.max_rework_rounds.saturating_sub(self.reworks.len())
    }
    pub fn accepted(&self, event: &BudgetEvent) -> bool {
        match event {
            BudgetEvent::LaunchAccepted(id) => self.launches.contains(id),
            BudgetEvent::ReworkAccepted(epoch, id) => self.reworks.get(epoch) == Some(id),
        }
    }
    pub fn rework_accepted(&self, id: &OpId) -> bool {
        self.reworks.values().any(|op| op == id)
    }
    pub fn apply(&self, event: &BudgetEvent) -> Result<Self, BudgetRefusal> {
        if self.accepted(event) {
            return Ok(self.clone());
        }
        let mut next = self.clone();
        match event {
            BudgetEvent::LaunchAccepted(id) => {
                if self.remaining_launches() == 0 {
                    return Err(BudgetRefusal::LaunchBudgetExhausted);
                }
                next.launches.insert(id.clone());
            }
            BudgetEvent::ReworkAccepted(epoch, id) => {
                if self.reworks.contains_key(epoch) || self.rework_accepted(id) {
                    return Err(BudgetRefusal::ReworkAlreadyAdmitted);
                }
                if self.remaining_reworks() == 0 {
                    return Err(BudgetRefusal::ReworkBudgetExhausted);
                }
                next.reworks.insert(*epoch, id.clone());
            }
        }
        Ok(next)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Resource {
    Heavy,
    Browser,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ScopeId {
    pub launch: LaunchId,
    pub generation: Generation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Occupancy {
    Live,
    Adopted,
    ReapUnconfirmed,
    Gone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermitRefusal {
    OccupancyUnknown,
    Capacity,
    AlreadyReserved,
    NoReservation,
    NotSpawnable,
}

/// One durable reservation: `occupancy` is `None` while reserved but not
/// spawned. A `Gone` record's resources are history and are not reserved.
/// `awaiting_probe` is set by a restart until the scope is confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermitRecord {
    pub scope: ScopeId,
    pub resources: BTreeSet<Resource>,
    pub occupancy: Option<Occupancy>,
    pub awaiting_probe: bool,
}

/// Reservations and physical occupancy are separate facts. Absence of a scope
/// observation is not proof of absence, particularly after restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourcePermitTable {
    heavy_capacity: usize,
    browser_capacity: usize,
    reservations: BTreeMap<ScopeId, BTreeSet<Resource>>,
    occupancy: BTreeMap<ScopeId, Occupancy>,
    unknown: BTreeSet<ScopeId>,
}

impl ResourcePermitTable {
    pub fn new(heavy_capacity: usize, browser_capacity: usize) -> Self {
        Self {
            heavy_capacity,
            browser_capacity,
            reservations: BTreeMap::new(),
            occupancy: BTreeMap::new(),
            unknown: BTreeSet::new(),
        }
    }
    /// Rebuilds the table from its durable records. Every non-`Gone` record
    /// keeps its reservation even above the current capacity, which only
    /// refuses new reservations until confirmed releases bring the count
    /// back under it. A record awaiting its post-restart probe must be
    /// `Adopted` or `ReapUnconfirmed`, as [`Self::restart`] leaves it.
    pub fn restore(
        heavy_capacity: usize,
        browser_capacity: usize,
        records: impl IntoIterator<Item = PermitRecord>,
    ) -> Result<Self, PermitRefusal> {
        let mut table = Self::new(heavy_capacity, browser_capacity);
        let mut launches = BTreeSet::new();
        for record in records {
            if table.occupancy.contains_key(&record.scope)
                || table.reservations.contains_key(&record.scope)
            {
                return Err(PermitRefusal::AlreadyReserved);
            }
            if !launches.insert(record.scope.launch.clone()) {
                return Err(PermitRefusal::NotSpawnable);
            }
            match (record.occupancy, record.awaiting_probe) {
                (Some(Occupancy::Adopted | Occupancy::ReapUnconfirmed), true) => {
                    table.unknown.insert(record.scope.clone());
                }
                (None | Some(Occupancy::Live | Occupancy::Gone), true) => {
                    return Err(PermitRefusal::OccupancyUnknown);
                }
                (_, false) => {}
            }
            match record.occupancy {
                Some(Occupancy::Gone) => {}
                None | Some(Occupancy::Live | Occupancy::Adopted | Occupancy::ReapUnconfirmed) => {
                    table
                        .reservations
                        .insert(record.scope.clone(), record.resources);
                }
            }
            if let Some(occupancy) = record.occupancy {
                table.occupancy.insert(record.scope, occupancy);
            }
        }
        Ok(table)
    }
    /// Whether `scope` still awaits its authoritative post-restart probe.
    pub fn awaiting_probe(&self, scope: &ScopeId) -> bool {
        self.unknown.contains(scope)
    }
    /// The resource classes reserved for `scope`, until its confirmed release.
    pub fn reservation(&self, scope: &ScopeId) -> Option<&BTreeSet<Resource>> {
        self.reservations.get(scope)
    }
    pub fn occupancy_known(&self) -> bool {
        self.unknown.is_empty()
    }
    pub fn occupancy(&self, scope: &ScopeId) -> Option<Occupancy> {
        self.occupancy.get(scope).copied()
    }
    pub fn reserved(&self, resource: Resource) -> usize {
        self.reservations
            .values()
            .filter(|r| r.contains(&resource))
            .count()
    }
    pub fn reserve(
        &mut self,
        scope: ScopeId,
        resources: BTreeSet<Resource>,
    ) -> Result<(), PermitRefusal> {
        if !self.occupancy_known() {
            return Err(PermitRefusal::OccupancyUnknown);
        }
        if let Some(existing) = self.reservations.get(&scope) {
            return if existing == &resources {
                Ok(())
            } else {
                Err(PermitRefusal::AlreadyReserved)
            };
        }
        if self
            .occupancy
            .keys()
            .chain(self.reservations.keys())
            .any(|s| s.launch == scope.launch)
        {
            return Err(PermitRefusal::NotSpawnable);
        }
        for resource in &resources {
            let capacity = match resource {
                Resource::Heavy => self.heavy_capacity,
                Resource::Browser => self.browser_capacity,
            };
            if self.reserved(*resource) >= capacity {
                return Err(PermitRefusal::Capacity);
            }
        }
        self.reservations.insert(scope, resources);
        Ok(())
    }
    pub fn spawn(&mut self, scope: &ScopeId) -> Result<(), PermitRefusal> {
        if !self.occupancy_known() {
            return Err(PermitRefusal::OccupancyUnknown);
        }
        if !self.reservations.contains_key(scope) {
            return Err(PermitRefusal::NoReservation);
        }
        if self.occupancy.contains_key(scope) {
            return Err(PermitRefusal::NotSpawnable);
        }
        self.occupancy.insert(scope.clone(), Occupancy::Live);
        Ok(())
    }
    pub fn stop(&mut self, scope: &ScopeId) -> Result<(), PermitRefusal> {
        if !self.reservations.contains_key(scope) {
            return Err(PermitRefusal::NoReservation);
        }
        match self.occupancy.get(scope) {
            Some(Occupancy::Gone) => return Err(PermitRefusal::NotSpawnable),
            None | Some(Occupancy::Live | Occupancy::Adopted | Occupancy::ReapUnconfirmed) => {}
        }
        self.occupancy
            .insert(scope.clone(), Occupancy::ReapUnconfirmed);
        Ok(())
    }
    pub fn restart(&mut self, fences: &mut FenceTable) {
        *fences = FenceTable::at_startup();
        self.unknown = self.reservations.keys().cloned().collect();
        for scope in self.reservations.keys() {
            let state = match self.occupancy.get(scope) {
                Some(Occupancy::Live | Occupancy::Adopted) => Occupancy::Adopted,
                None | Some(Occupancy::ReapUnconfirmed) => Occupancy::ReapUnconfirmed,
                Some(Occupancy::Gone) => Occupancy::Gone,
            };
            self.occupancy.insert(scope.clone(), state);
        }
    }
    /// Authoritative observation of a surviving scope; never reauthorizes it.
    pub fn confirm_live(&mut self, scope: &ScopeId) -> Result<(), PermitRefusal> {
        if !self.reservations.contains_key(scope) {
            return Err(PermitRefusal::NoReservation);
        }
        if self.unknown.remove(scope) {
            self.occupancy.insert(scope.clone(), Occupancy::Adopted);
            Ok(())
        } else {
            Err(PermitRefusal::NotSpawnable)
        }
    }
    /// Only confirmed reap or authoritative absence may release a reservation.
    pub fn confirm_gone(&mut self, scope: &ScopeId) -> Result<(), PermitRefusal> {
        if !self.reservations.contains_key(scope)
            && self.occupancy.get(scope) != Some(&Occupancy::Gone)
        {
            return Err(PermitRefusal::NoReservation);
        }
        self.occupancy.insert(scope.clone(), Occupancy::Gone);
        self.unknown.remove(scope);
        self.reservations.remove(scope);
        Ok(())
    }
    pub fn drained(&self, scopes: &[ScopeId]) -> bool {
        self.occupancy_known()
            && scopes
                .iter()
                .all(|s| self.occupancy(s) == Some(Occupancy::Gone))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WorkClass {
    Reconcile,
    Rework,
    ScopedRecheck,
    RoundOneReview,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct WorkId {
    pub attempt: AttemptId,
    pub class: WorkClass,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WaitEntry {
    since: ObservedAt,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReconcileTurn {
    #[default]
    Due,
    YieldToWork,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WaitLedger {
    entries: BTreeMap<WorkId, WaitEntry>,
    high_water: u64,
    last_tick: Option<u64>,
    logical_tick: u128,
    last_reconcile: BTreeMap<WorkId, u128>,
    turn: ReconcileTurn,
}

/// Every durable fact of a [`WaitLedger`], for persistence and restore.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WaitSnapshot {
    /// Immutable wait start of each eligible item.
    pub waits: BTreeMap<WorkId, ObservedAt>,
    /// Logical tick of each reconciliation's last dispatch; kept after
    /// eligibility ends.
    pub last_reconcile: BTreeMap<WorkId, u128>,
    pub high_water: u64,
    pub last_tick: Option<u64>,
    pub logical_tick: u128,
    pub turn: ReconcileTurn,
}

/// A snapshot no sequence of ledger events could have produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitRestoreRefusal {
    /// History or a clock value without any observed tick.
    NoTickObserved,
    /// A reconciliation yield without any reconciliation.
    YieldWithoutReconcile,
    StartAfterHighWater,
    TickAfterHighWater,
    ReconcileAfterLogicalTick,
    NotReconciliation,
}

impl WaitLedger {
    pub fn snapshot(&self) -> WaitSnapshot {
        WaitSnapshot {
            waits: self
                .entries
                .iter()
                .map(|(id, entry)| (id.clone(), entry.since))
                .collect(),
            last_reconcile: self.last_reconcile.clone(),
            high_water: self.high_water,
            last_tick: self.last_tick,
            logical_tick: self.logical_tick,
            turn: self.turn,
        }
    }
    /// The ledger a snapshot describes, refused when it breaks the ledger's
    /// own invariants: nothing recorded before the first observed tick, no
    /// yield without a reconciliation, no start or observed tick beyond the
    /// high-water mark, no reconciliation tick beyond the logical clock.
    pub fn restore(snapshot: WaitSnapshot) -> Result<Self, WaitRestoreRefusal> {
        if snapshot.last_tick.is_none()
            && (!snapshot.waits.is_empty()
                || !snapshot.last_reconcile.is_empty()
                || snapshot.high_water != 0
                || snapshot.logical_tick != 0
                || snapshot.turn != ReconcileTurn::Due)
        {
            return Err(WaitRestoreRefusal::NoTickObserved);
        }
        if snapshot.turn == ReconcileTurn::YieldToWork && snapshot.last_reconcile.is_empty() {
            return Err(WaitRestoreRefusal::YieldWithoutReconcile);
        }
        if snapshot
            .waits
            .values()
            .any(|since| since.0 > snapshot.high_water)
        {
            return Err(WaitRestoreRefusal::StartAfterHighWater);
        }
        if snapshot.last_tick.is_some_and(|t| t > snapshot.high_water) {
            return Err(WaitRestoreRefusal::TickAfterHighWater);
        }
        if snapshot
            .last_reconcile
            .keys()
            .any(|id| id.class != WorkClass::Reconcile)
        {
            return Err(WaitRestoreRefusal::NotReconciliation);
        }
        if snapshot
            .last_reconcile
            .values()
            .any(|tick| *tick > snapshot.logical_tick)
        {
            return Err(WaitRestoreRefusal::ReconcileAfterLogicalTick);
        }
        Ok(Self {
            entries: snapshot
                .waits
                .into_iter()
                .map(|(id, since)| (id, WaitEntry { since }))
                .collect(),
            high_water: snapshot.high_water,
            last_tick: snapshot.last_tick,
            logical_tick: snapshot.logical_tick,
            last_reconcile: snapshot.last_reconcile,
            turn: snapshot.turn,
        })
    }
    fn observe_tick(&mut self, now: ObservedAt) {
        let delta = match self.last_tick {
            Some(last) if now.0 >= last && now.0 != u64::MAX => now.0.saturating_sub(last),
            Some(last) if now.0 > last => now.0.saturating_sub(last),
            Some(_) => 1,
            None => 0,
        };
        self.logical_tick = self.logical_tick.saturating_add(u128::from(delta));
        self.last_tick = Some(now.0);
        self.high_water = self.high_water.max(now.0);
    }

    /// Duplicate eligibility reports do not reset wait age. Backward ticks
    /// cannot move the effective clock backward or invent earlier start times.
    pub fn eligible(&mut self, id: WorkId, now: ObservedAt) {
        self.observe_tick(now);
        self.entries.entry(id).or_insert(WaitEntry {
            since: ObservedAt(self.high_water),
        });
    }
    pub fn ineligible(&mut self, id: &WorkId) {
        self.entries.remove(id);
    }
    pub fn reconciled(&mut self, id: &WorkId, now: ObservedAt) {
        self.observe_tick(now);
        if id.class == WorkClass::Reconcile {
            self.last_reconcile.insert(id.clone(), self.logical_tick);
            self.turn = ReconcileTurn::YieldToWork;
        }
    }
    /// Dispatch of eligible non-reconciliation work clears the fairness yield.
    pub fn dispatched(&mut self, id: &WorkId, now: ObservedAt) {
        if id.class == WorkClass::Reconcile {
            if self.entries.contains_key(id) {
                self.reconciled(id, now);
            }
        } else if self.entries.contains_key(id) {
            self.observe_tick(now);
            self.turn = ReconcileTurn::Due;
            self.ineligible(id);
        }
    }
    pub fn wait_since(&self, id: &WorkId) -> Option<ObservedAt> {
        self.entries.get(id).map(|e| e.since)
    }
}

#[derive(
    Default,
    Debug,
    Clone,
    Copy,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LaneKind {
    #[default]
    Product,
    Maintenance,
}

/// Pick one admission, not a batch against the same quota snapshot. Missing lane or capacity fails closed.
pub fn next_in_quota(
    ledger: &mut WaitLedger,
    now: ObservedAt,
    cadence: NonZeroU64,
    lanes: &BTreeMap<WorkId, LaneKind>,
    remaining: &BTreeMap<LaneKind, usize>,
) -> Option<WorkId> {
    rank_available(ledger, now, cadence, |work| {
        lanes
            .get(work)
            .and_then(|lane| remaining.get(lane))
            .is_some_and(|slots| *slots > 0)
    })
    .into_iter()
    .next()
}

fn priority(class: WorkClass) -> u8 {
    match class {
        WorkClass::Reconcile => 0,
        WorkClass::Rework | WorkClass::ScopedRecheck => 1,
        WorkClass::RoundOneReview => 2,
        WorkClass::Ready => 3,
    }
}

/// The ledger holds eligible work only. Reconciliation dispatch must be
/// recorded before running the next ranking; its cooldown frees other lanes.
pub fn rank_finish_first(
    ledger: &mut WaitLedger,
    now: ObservedAt,
    cadence: NonZeroU64,
) -> Vec<WorkId> {
    rank_available(ledger, now, cadence, |_| true)
}

/// Rank waits that can take this turn. A builder preparing to register still
/// owns its wait, but cannot take another turn or force reconciliation to yield.
pub fn rank_available(
    ledger: &mut WaitLedger,
    now: ObservedAt,
    cadence: NonZeroU64,
    available: impl Fn(&WorkId) -> bool,
) -> Vec<WorkId> {
    ledger.observe_tick(now);
    let now = ledger.logical_tick;
    let yield_to_work = ledger.turn == ReconcileTurn::YieldToWork
        && ledger
            .entries
            .keys()
            .any(|id| id.class != WorkClass::Reconcile && available(id));
    let mut work: Vec<_> = ledger
        .entries
        .iter()
        .filter(|(id, _)| available(id))
        .filter(|(id, _)| {
            id.class != WorkClass::Reconcile
                || (!yield_to_work
                    && ledger
                        .last_reconcile
                        .get(id)
                        .is_none_or(|last| now.saturating_sub(*last) >= u128::from(cadence.get())))
        })
        .collect();
    work.sort_by_key(|(id, entry)| {
        (
            priority(id.class),
            match id.class {
                WorkClass::Reconcile => ledger.last_reconcile.get(id).copied(),
                WorkClass::Rework
                | WorkClass::ScopedRecheck
                | WorkClass::RoundOneReview
                | WorkClass::Ready => Some(u128::from(entry.since.0)),
            },
            *id,
        )
    });
    work.into_iter().map(|(id, _)| id.clone()).collect()
}
