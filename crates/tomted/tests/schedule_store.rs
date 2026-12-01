//! S2-03 durable resource permits and Wait Ledger against a real SQLite
//! store: restart invalidation, aggregate capacity across connections,
//! confirmed-only release, and monotonic wait accounting under duplicate
//! reports and clock rollback.

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::path::PathBuf;

use tempfile::TempDir;
use tomte_core::fence::FenceTable;
use tomte_core::ids::{AttemptId, Generation, LaunchId, ObservedAt};
use tomte_core::launch::{ExitKind, FailureReason, Launch, LaunchEvent, LaunchState};
use tomte_core::schedule::{
    Occupancy, PermitRefusal, Resource, ResourcePermitTable, ScopeId, WaitLedger, WorkClass,
    WorkId, rank_finish_first,
};
use tomted::store::{PermitCapacity, PermitOp, Store, WaitEvent};

struct Home {
    _dir: TempDir,
    db: PathBuf,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        Self { _dir: dir, db }
    }

    fn open(&self) -> Store {
        Store::open(&self.db).unwrap()
    }

    fn sql(&self, statement: &str) -> rusqlite::Result<usize> {
        rusqlite::Connection::open(&self.db)?.execute(statement, [])
    }

    fn state(&self, s: &ScopeId) -> (String, bool) {
        rusqlite::Connection::open(&self.db)
            .unwrap()
            .query_row(
                "SELECT state, awaiting_probe FROM resource_permits WHERE launch_id = ?1",
                [s.launch.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }
}

fn attempt(n: usize) -> AttemptId {
    AttemptId::new(format!("attempt-{n}")).unwrap()
}

fn scope(n: usize) -> ScopeId {
    ScopeId {
        launch: LaunchId::new(format!("launch-{n}")).unwrap(),
        generation: Generation(u64::try_from(n).unwrap() + 1),
    }
}

/// Registers `count` Launches, the permit rows' foreign keys.
fn register(store: &mut Store, count: usize) {
    store.insert_attempt(&attempt(0), "tm-task", 1).unwrap();
    for n in 0..count {
        register_one(store, n).unwrap();
    }
}

fn register_one(store: &mut Store, n: usize) -> tomted::Result<()> {
    let s = scope(n);
    let launch = Launch::registered(s.launch.clone(), attempt(0), s.generation);
    store.register_launch(&launch, &format!("tomte-launch-{n}.scope"), "{}", 1)
}

fn event(store: &mut Store, n: usize, event: LaunchEvent) -> LaunchState {
    store
        .record_launch_event(&scope(n).launch, event, 2)
        .unwrap()
        .state()
}

/// Reserves, spawns and runs Launch `n`.
fn run(store: &mut Store, c: PermitCapacity, n: usize, resources: &[Resource]) {
    apply(store, c, reserve(n, resources)).unwrap();
    apply(store, c, PermitOp::Spawn(scope(n))).unwrap();
    assert_eq!(
        event(store, n, LaunchEvent::ScopeSpawned),
        LaunchState::Running
    );
}

fn set(resources: &[Resource]) -> BTreeSet<Resource> {
    resources.iter().copied().collect()
}

const fn cap(heavy: usize, browser: usize) -> PermitCapacity {
    PermitCapacity { heavy, browser }
}

fn apply(store: &mut Store, capacity: PermitCapacity, op: PermitOp) -> Result<(), PermitRefusal> {
    store.apply_permit(capacity, &op).unwrap()
}

fn reserve(n: usize, resources: &[Resource]) -> PermitOp {
    PermitOp::Reserve(scope(n), set(resources))
}

/// A daemon restart that kept permits only in memory, or forgot which
/// scopes still need a probe, would admit new heavy work while the previous
/// Launch's scope may still be running.
#[test]
fn restart_blocks_admission_until_every_scope_is_probed() {
    let home = Home::new();
    let mut store = home.open();
    register(&mut store, 3);
    let c = cap(1, 1);
    let (live, unspawned) = (scope(0), scope(1));
    apply(&mut store, c, reserve(0, &[Resource::Heavy])).unwrap();
    apply(&mut store, c, PermitOp::Spawn(live.clone())).unwrap();
    apply(&mut store, c, reserve(1, &[Resource::Browser])).unwrap();
    assert_eq!(
        apply(&mut store, c, reserve(2, &[Resource::Heavy])),
        Err(PermitRefusal::Capacity)
    );
    assert_eq!(home.state(&live), ("live".into(), false));
    drop(store);

    let mut store = home.open();
    assert_eq!(store.restart_permits().unwrap(), 2);
    assert_eq!(store.restart_permits().unwrap(), 2, "idempotent");
    assert_eq!(home.state(&live), ("adopted".into(), true));
    assert_eq!(home.state(&unspawned), ("reap_unconfirmed".into(), true));
    // Nothing is admitted, and nothing written, until every scope is probed.
    assert_eq!(
        apply(&mut store, c, reserve(2, &[])),
        Err(PermitRefusal::OccupancyUnknown)
    );
    apply(&mut store, c, PermitOp::ConfirmLive(live.clone())).unwrap();
    // The probe result survives a reopen that is not a restart.
    drop(store);
    let mut store = home.open();
    let table = store.permits(c).unwrap();
    assert!(!table.awaiting_probe(&live) && table.awaiting_probe(&unspawned));
    apply(&mut store, c, PermitOp::ConfirmGone(unspawned.clone())).unwrap();
    assert!(store.permits(c).unwrap().occupancy_known());
    // The adopted scope still holds the heavy permit.
    assert_eq!(
        apply(&mut store, c, reserve(2, &[Resource::Heavy])),
        Err(PermitRefusal::Capacity)
    );
    apply(&mut store, c, reserve(2, &[Resource::Browser])).unwrap();
    assert_eq!(home.state(&scope(2)), ("reserved".into(), false));
}

/// Capacity is an aggregate over every row: two writers that each checked
/// it against their own earlier view would both admit a heavy scope.
#[test]
fn competing_writers_share_one_capacity() {
    let home = Home::new();
    let mut a = home.open();
    register(&mut a, 2);
    let mut b = home.open();
    let c = cap(1, 1);
    assert!(a.permits(c).unwrap().reserved(Resource::Heavy) == 0);
    assert!(b.permits(c).unwrap().reserved(Resource::Heavy) == 0);
    apply(&mut a, c, reserve(0, &[Resource::Heavy])).unwrap();
    assert_eq!(
        apply(&mut b, c, reserve(1, &[Resource::Heavy])),
        Err(PermitRefusal::Capacity)
    );
}

/// A replayed reserve after the permit was released must not be
/// acknowledged as held: the caller would run without a permit SQLite
/// records as occupied.
#[test]
fn stale_replay_after_release_is_refused() {
    let home = Home::new();
    let mut a = home.open();
    register(&mut a, 1);
    let mut b = home.open();
    let c = cap(1, 1);
    let op = reserve(0, &[Resource::Heavy]);
    apply(&mut b, c, op.clone()).unwrap();
    assert_eq!(apply(&mut b, c, op.clone()), Ok(()), "replay while held");
    apply(&mut a, c, PermitOp::ConfirmGone(scope(0))).unwrap();
    assert_eq!(apply(&mut b, c, op), Err(PermitRefusal::NotSpawnable));
    assert_eq!(home.state(&scope(0)), ("gone".into(), false));
}

/// A permit freed on timeout, on a stop request, by a failed write or by
/// deleting its row would let a second heavy job start beside a scope
/// nobody saw exit.
#[test]
fn only_confirmed_gone_releases_a_permit() {
    let home = Home::new();
    let mut store = home.open();
    register(&mut store, 2);
    let c = cap(1, 0);
    let old = scope(0);
    apply(&mut store, c, reserve(0, &[Resource::Heavy])).unwrap();
    apply(&mut store, c, PermitOp::Spawn(old.clone())).unwrap();
    apply(&mut store, c, PermitOp::Stop(old.clone())).unwrap();
    assert_eq!(home.state(&old), ("reap_unconfirmed".into(), false));
    drop(store);

    let mut store = home.open();
    store.restart_permits().unwrap();
    assert_eq!(store.permits(c).unwrap().reserved(Resource::Heavy), 1);
    assert!(home.sql("DELETE FROM resource_permits").is_err());
    apply(&mut store, c, PermitOp::ConfirmGone(old.clone())).unwrap();
    assert_eq!(home.state(&old), ("gone".into(), false));

    // A write SQLite refuses (an unregistered generation) commits nothing.
    let unregistered = ScopeId {
        launch: scope(1).launch,
        generation: Generation(99),
    };
    assert!(
        store
            .apply_permit(c, &PermitOp::Reserve(unregistered, set(&[Resource::Heavy])))
            .is_err()
    );
    assert_eq!(store.permits(c).unwrap().reserved(Resource::Heavy), 0);

    // The release is final.
    assert!(
        home.sql("UPDATE resource_permits SET state = 'live'")
            .is_err()
    );
    assert_eq!(
        store.permits(c).unwrap().occupancy(&old),
        Some(Occupancy::Gone)
    );
    apply(&mut store, c, reserve(1, &[Resource::Heavy])).unwrap();
}

/// Lowering a capacity in config between runs must not silently drop a
/// reservation whose scope may still be running.
#[test]
fn lowered_capacity_keeps_every_reservation() {
    let home = Home::new();
    let mut store = home.open();
    register(&mut store, 3);
    for n in 0..2 {
        apply(&mut store, cap(2, 1), reserve(n, &[Resource::Heavy])).unwrap();
        apply(&mut store, cap(2, 1), PermitOp::Spawn(scope(n))).unwrap();
    }
    drop(store);

    let mut store = home.open();
    store.restart_permits().unwrap();
    let c = cap(1, 1);
    assert_eq!(store.permits(c).unwrap().reserved(Resource::Heavy), 2);
    for n in 0..2 {
        apply(&mut store, c, PermitOp::ConfirmLive(scope(n))).unwrap();
    }
    apply(&mut store, c, PermitOp::ConfirmGone(scope(0))).unwrap();
    assert_eq!(
        apply(&mut store, c, reserve(2, &[Resource::Heavy])),
        Err(PermitRefusal::Capacity)
    );
    apply(&mut store, c, PermitOp::ConfirmGone(scope(1))).unwrap();
    apply(&mut store, c, reserve(2, &[Resource::Heavy])).unwrap();
}

/// A permit released on a stop request or a reap timeout would let heavy
/// work start beside a scope nobody saw exit; one kept after a confirmed
/// reap would leak capacity.
#[test]
fn only_confirmed_launch_events_release_permits() {
    let home = Home::new();
    let mut store = home.open();
    register(&mut store, 3);
    let c = cap(1, 1);
    run(&mut store, c, 0, &[Resource::Heavy]);
    run(&mut store, c, 1, &[Resource::Browser]);

    event(&mut store, 0, LaunchEvent::StopRequested);
    assert_eq!(
        event(&mut store, 0, LaunchEvent::ReapDeadlineExpired),
        LaunchState::Failed(FailureReason::ReapUnconfirmed)
    );
    assert_eq!(home.state(&scope(0)), ("live".into(), false));
    assert_eq!(
        apply(&mut store, c, reserve(2, &[Resource::Heavy])),
        Err(PermitRefusal::Capacity)
    );

    assert_eq!(
        event(&mut store, 1, LaunchEvent::ProcessExited(0)),
        LaunchState::Reaping(ExitKind::Normal(0))
    );
    assert_eq!(home.state(&scope(1)), ("live".into(), false));
    event(&mut store, 1, LaunchEvent::ScopeReaped);
    assert_eq!(home.state(&scope(1)), ("gone".into(), false));
    apply(&mut store, c, reserve(2, &[Resource::Browser])).unwrap();
}

/// New work registered while a restarted scope is still unprobed could run
/// beside it; the probes recorded as Launch events are what clear it.
#[test]
fn restart_gates_registration_until_launch_probes_confirm_every_scope() {
    let home = Home::new();
    let mut store = home.open();
    register(&mut store, 2);
    let c = cap(1, 1);
    run(&mut store, c, 0, &[Resource::Heavy]);
    run(&mut store, c, 1, &[Resource::Browser]);
    drop(store);

    let mut store = home.open();
    assert_eq!(store.restart_permits().unwrap(), 2);
    for n in 0..2 {
        event(&mut store, n, LaunchEvent::DaemonRestarted);
    }
    assert!(matches!(
        register_one(&mut store, 2),
        Err(tomted::Error::Admission(_))
    ));
    // An accepted event that confirms nothing keeps the scope unknown.
    event(&mut store, 0, LaunchEvent::HeartbeatTimedOut);
    assert_eq!(home.state(&scope(0)), ("adopted".into(), true));

    event(&mut store, 0, LaunchEvent::ScopeConfirmedLive);
    assert_eq!(home.state(&scope(0)), ("adopted".into(), false));
    assert!(
        register_one(&mut store, 2).is_err(),
        "launch-1 is still unprobed"
    );
    event(&mut store, 1, LaunchEvent::ScopeConfirmedGone);
    assert_eq!(home.state(&scope(1)), ("gone".into(), false));
    register_one(&mut store, 2).unwrap();
    // A repeated liveness probe is accepted by the Launch and changes no permit.
    event(&mut store, 0, LaunchEvent::ScopeConfirmedLive);
    assert_eq!(home.state(&scope(0)), ("adopted".into(), false));
    assert_eq!(
        apply(&mut store, c, reserve(2, &[Resource::Heavy])),
        Err(PermitRefusal::Capacity),
        "the adopted scope still holds the heavy permit"
    );
}

fn work(n: usize, class: WorkClass) -> WorkId {
    WorkId {
        attempt: attempt(n),
        class,
    }
}

fn cadence() -> NonZeroU64 {
    NonZeroU64::new(3).unwrap()
}

/// A duplicate eligibility report that reset the wait start, or a clock
/// rollback that backdated new work or rewound the cadence, would reorder
/// Finish-First after a restart.
#[test]
fn wait_ledger_ignores_duplicates_and_rollback_across_restarts() {
    let home = Home::new();
    let mut store = home.open();
    for n in 0..3 {
        store.insert_attempt(&attempt(n), "tm-task", 1).unwrap();
    }
    let (rework, ready, reconcile) = (
        work(0, WorkClass::Rework),
        work(1, WorkClass::Ready),
        work(2, WorkClass::Reconcile),
    );
    store
        .record_wait(&WaitEvent::Eligible(rework.clone(), ObservedAt(100)))
        .unwrap();
    store
        .record_wait(&WaitEvent::Eligible(rework.clone(), ObservedAt(150)))
        .unwrap();
    // Rollback: new work starts at the high-water mark, not in the past.
    store
        .record_wait(&WaitEvent::Eligible(ready.clone(), ObservedAt(40)))
        .unwrap();
    store
        .record_wait(&WaitEvent::Eligible(reconcile.clone(), ObservedAt(40)))
        .unwrap();
    drop(store);

    let mut store = home.open();
    let ledger = store.wait_ledger().unwrap();
    assert_eq!(ledger.wait_since(&rework), Some(ObservedAt(100)));
    assert_eq!(ledger.wait_since(&ready), Some(ObservedAt(150)));
    let ticks_before = ledger.snapshot().logical_tick;
    let ledger = store
        .record_wait(&WaitEvent::Dispatched(reconcile.clone(), ObservedAt(30)))
        .unwrap();
    assert!(ledger.snapshot().logical_tick > ticks_before);
    assert_eq!(
        store.rank_work(ObservedAt(30), cadence()).unwrap(),
        vec![rework.clone(), ready.clone()],
        "one reconciliation dispatch yields to other eligible work"
    );
    drop(store);

    let mut store = home.open();
    store
        .record_wait(&WaitEvent::Dispatched(rework.clone(), ObservedAt(31)))
        .unwrap();
    let ranked = store.rank_work(ObservedAt(200), cadence()).unwrap();
    assert_eq!(ranked, vec![reconcile.clone(), ready.clone()]);

    // A writer that moved a wait start or rewound the clock is refused.
    assert!(
        home.sql("UPDATE wait_ledger SET wait_started_at = 0 WHERE wait_started_at IS NOT NULL")
            .is_err()
    );
    assert!(home.sql("UPDATE wait_clock SET logical_tick = 0").is_err());
    assert!(
        home.sql("UPDATE wait_ledger SET last_reconcile_tick = NULL")
            .is_err()
    );
}

/// A missing or impossible clock would make the next observation the
/// "first" tick, silently resetting cooldown and fairness after a restart.
#[test]
fn concurrent_reconciliations_never_split_the_clock_and_item_snapshot() {
    let home = Home::new();
    let mut writer = home.open();
    writer.insert_attempt(&attempt(0), "tm-task", 0).unwrap();
    let item = work(0, WorkClass::Reconcile);
    writer
        .record_wait(&WaitEvent::Reconciled(item.clone(), ObservedAt(0)))
        .unwrap();
    let reader = Store::open_read_only(&home.db).unwrap();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let writes = scope.spawn(|| {
            barrier.wait();
            for tick in 1..=500 {
                writer
                    .record_wait(&WaitEvent::Reconciled(item.clone(), ObservedAt(tick)))
                    .unwrap();
            }
        });
        barrier.wait();
        loop {
            let snapshot = reader.wait_ledger().unwrap().snapshot();
            assert_eq!(
                snapshot.last_reconcile.get(&item),
                Some(&snapshot.logical_tick)
            );
            if writes.is_finished() {
                break;
            }
        }
        writes.join().unwrap();
    });
    assert_eq!(reader.wait_ledger().unwrap().snapshot().high_water, 500);
}

#[test]
fn restore_distinguishes_duplicate_scope_from_reused_launch_after_release() {
    use tomte_core::schedule::PermitRecord;
    let gone = |scope| PermitRecord {
        scope,
        resources: BTreeSet::new(),
        occupancy: Some(Occupancy::Gone),
        awaiting_probe: false,
    };
    let history: Vec<_> = (0..512).map(|n| gone(scope(n))).collect();
    let last = scope(511);
    for (extra, expected) in [
        (last.clone(), PermitRefusal::AlreadyReserved),
        (
            ScopeId {
                generation: Generation(0),
                ..last
            },
            PermitRefusal::NotSpawnable,
        ),
    ] {
        assert_eq!(
            ResourcePermitTable::restore(0, 0, history.iter().cloned().chain([gone(extra)]))
                .unwrap_err(),
            expected
        );
    }
}

#[test]
fn wait_ledger_refuses_a_missing_or_impossible_clock() {
    let fresh = |home: &Home| {
        let mut store = home.open();
        store.insert_attempt(&attempt(0), "tm-task", 1).unwrap();
        assert_eq!(store.wait_ledger().unwrap(), WaitLedger::default());
        store
    };
    // Ledger rows without any clock row.
    let home = Home::new();
    let mut store = fresh(&home);
    home.sql(
        "INSERT INTO wait_ledger (attempt_id, class, wait_started_at)
         VALUES ('attempt-0', 'ready', 0)",
    )
    .unwrap();
    assert!(store.wait_ledger().is_err());
    let event = WaitEvent::Eligible(work(0, WorkClass::Rework), ObservedAt(1));
    assert!(store.record_wait(&event).is_err());

    // A clock with values but no observed tick, or a yield to work with no
    // reconciliation ever recorded.
    let home = Home::new();
    let store = fresh(&home);
    let clock = |values: &str| {
        home.sql(&format!(
            "INSERT INTO wait_clock (id, high_water, last_tick, logical_tick, turn) VALUES {values}"
        ))
    };
    assert!(clock("(1, 5, NULL, 3, 'due')").is_err());
    clock("(1, 5, 5, 0, 'yield_to_work')").unwrap();
    assert!(store.wait_ledger().is_err());
}

/// Deterministic xorshift, so a failure reproduces from its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> usize {
        usize::try_from(self.next() % n).unwrap()
    }
}

/// Persistence is exact: across generated sequences with restarts and
/// plain reopens, the table loaded from SQLite equals the core table run in
/// memory, and every op has the same outcome on both.
#[test]
fn generated_permit_sequences_with_restarts_match_the_core() {
    let c = cap(2, 1);
    for seed in 1..=8u64 {
        let home = Home::new();
        let mut store = home.open();
        register(&mut store, 5);
        let mut model = ResourcePermitTable::new(c.heavy, c.browser);
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut accepted = 0usize;
        for step in 0..200 {
            let s = scope(rng.below(5));
            let op = match rng.below(8) {
                0 => {
                    drop(store);
                    store = home.open();
                    store.restart_permits().unwrap();
                    model.restart(&mut FenceTable::at_startup());
                    assert_eq!(store.permits(c).unwrap(), model, "seed {seed} step {step}");
                    continue;
                }
                1 => {
                    drop(store);
                    store = home.open();
                    assert_eq!(store.permits(c).unwrap(), model, "seed {seed} step {step}");
                    continue;
                }
                2 => {
                    let resources = [Resource::Heavy, Resource::Browser]
                        .into_iter()
                        .filter(|_| rng.below(2) == 0)
                        .collect();
                    PermitOp::Reserve(s, resources)
                }
                3 => PermitOp::Spawn(s),
                4 => PermitOp::Stop(s),
                5 => PermitOp::ConfirmLive(s),
                _ => PermitOp::ConfirmGone(s),
            };
            let expected = match &op {
                PermitOp::Reserve(s, r) => model.reserve(s.clone(), r.clone()),
                PermitOp::Spawn(s) => model.spawn(s),
                PermitOp::Stop(s) => model.stop(s),
                PermitOp::ConfirmLive(s) => model.confirm_live(s),
                PermitOp::ConfirmGone(s) => model.confirm_gone(s),
            };
            accepted += usize::from(expected.is_ok());
            let got = store.apply_permit(c, &op).unwrap();
            assert_eq!(got, expected, "seed {seed} step {step}: {op:?}");
            assert_eq!(
                store.permits(c).unwrap(),
                model,
                "seed {seed} step {step}: {op:?}"
            );
        }
        assert!(accepted > 20, "seed {seed}: only {accepted} ops accepted");
    }
}

/// The same for the Wait Ledger, with ticks that repeat, jump and roll back:
/// the reopened ledger equals the in-memory core ledger after every event,
/// rankings agree, and the high-water mark and logical tick never move back.
#[test]
fn generated_wait_sequences_with_restarts_match_the_core() {
    let classes = [WorkClass::Reconcile, WorkClass::Rework, WorkClass::Ready];
    for seed in 1..=8u64 {
        let home = Home::new();
        let mut store = home.open();
        for n in 0..2 {
            store.insert_attempt(&attempt(n), "tm-task", 1).unwrap();
        }
        let mut model = WaitLedger::default();
        let mut rng = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03));
        let mut tick = 1_000u64;
        let (mut high_water, mut logical) = (0u64, 0u128);
        for step in 0..300 {
            tick = match rng.below(4) {
                0 => tick,
                1 => tick.saturating_sub(u64::try_from(rng.below(20)).unwrap()),
                _ => tick + u64::try_from(rng.below(10)).unwrap(),
            };
            let now = ObservedAt(tick);
            let id = work(rng.below(2), classes[rng.below(3)]);
            let event = match rng.below(7) {
                0 => {
                    drop(store);
                    store = home.open();
                    continue;
                }
                1 => {
                    let got = store.rank_work(now, cadence()).unwrap();
                    assert_eq!(
                        got,
                        rank_finish_first(&mut model, now, cadence()),
                        "seed {seed} step {step}"
                    );
                    None
                }
                2 => Some(WaitEvent::Ineligible(id)),
                3 => Some(WaitEvent::Reconciled(id, now)),
                4 => Some(WaitEvent::Dispatched(id, now)),
                _ => Some(WaitEvent::Eligible(id, now)),
            };
            if let Some(event) = event {
                match &event {
                    WaitEvent::Eligible(id, now) => model.eligible(id.clone(), *now),
                    WaitEvent::Ineligible(id) => model.ineligible(id),
                    WaitEvent::Reconciled(id, now) => model.reconciled(id, *now),
                    WaitEvent::Dispatched(id, now) => model.dispatched(id, *now),
                }
                assert_eq!(
                    store.record_wait(&event).unwrap(),
                    model,
                    "seed {seed} step {step}: {event:?}"
                );
            }
            let stored = store.wait_ledger().unwrap();
            assert_eq!(stored, model, "seed {seed} step {step}");
            let snapshot = stored.snapshot();
            assert!(snapshot.high_water >= high_water && snapshot.logical_tick >= logical);
            (high_water, logical) = (snapshot.high_water, snapshot.logical_tick);
        }
    }
}
