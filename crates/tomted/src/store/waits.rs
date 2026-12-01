//! The durable Wait Ledger (ADR-0003, Finish-First): each eligible item's
//! immutable wait start, each reconciliation's logical cadence tick, and the
//! ledger clock (high-water mark, last observed tick, logical tick, turn).
//!
//! SQLite is the only copy. Every event loads the ledger, applies it through
//! `tomte_core::schedule::WaitLedger`, and writes the difference in one
//! transaction, so a restart resumes from exactly the committed ledger and
//! a failed write changes nothing. Triggers refuse a moved wait start or a
//! backward high-water mark or logical tick even from a buggy writer.

use std::collections::BTreeSet;
use std::num::NonZeroU64;

use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use tomte_core::ids::{AttemptId, ObservedAt};
use tomte_core::schedule::{
    ReconcileTurn, WaitLedger, WaitSnapshot, WorkClass, WorkId, rank_finish_first,
};

use super::Store;
use crate::error::{Error, Result};

/// One Wait Ledger event, applied by the core and then persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitEvent {
    /// The item became (or was reported again as) eligible at a tick.
    Eligible(WorkId, ObservedAt),
    /// The item stopped being eligible.
    Ineligible(WorkId),
    /// A reconciliation ran, even after its eligibility ended.
    Reconciled(WorkId, ObservedAt),
    /// The item was dispatched.
    Dispatched(WorkId, ObservedAt),
}

impl Store {
    /// The committed Wait Ledger.
    pub fn wait_ledger(&self) -> Result<WaitLedger> {
        if !self.conn.is_autocommit() {
            // The dashboard already pinned a read transaction for the full report.
            return load(&self.conn);
        }
        let tx = self.conn.unchecked_transaction()?;
        let ledger = load(&tx)?;
        tx.commit()?;
        Ok(ledger)
    }

    /// Applies `event` to the committed ledger and persists the result.
    pub fn record_wait(&mut self, event: &WaitEvent) -> Result<WaitLedger> {
        let (ledger, ()) = self.with_ledger(|ledger| match event {
            WaitEvent::Eligible(id, now) => ledger.eligible(id.clone(), *now),
            WaitEvent::Ineligible(id) => ledger.ineligible(id),
            WaitEvent::Reconciled(id, now) => ledger.reconciled(id, *now),
            WaitEvent::Dispatched(id, now) => ledger.dispatched(id, *now),
        })?;
        Ok(ledger)
    }

    /// Ranks the committed ledger (`rank_finish_first`) and persists the
    /// tick the ranking observes.
    pub fn rank_work(&mut self, now: ObservedAt, cadence: NonZeroU64) -> Result<Vec<WorkId>> {
        let (_, ranked) = self.with_ledger(|ledger| rank_finish_first(ledger, now, cadence))?;
        Ok(ranked)
    }

    /// Replace eligibility and rank in a single SQLite snapshot. A crash
    /// cannot publish only half of a scheduler tick.
    pub(crate) fn schedule_tick(
        &mut self,
        ids: &BTreeSet<WorkId>,
        preparing: &BTreeSet<AttemptId>,
        now: ObservedAt,
        cadence: NonZeroU64,
    ) -> Result<Option<WorkId>> {
        let (_, first) = self.with_ledger(|ledger| {
            let staging =
                |w: &WorkId| w.class == WorkClass::Ready && preparing.contains(&w.attempt);
            for old in ledger
                .snapshot()
                .waits
                .keys()
                .filter(|w| !ids.contains(*w) && !staging(w))
            {
                ledger.ineligible(old);
            }
            for id in ids {
                ledger.eligible(id.clone(), now);
            }
            tomte_core::schedule::rank_available(ledger, now, cadence, |w| !staging(w))
                .into_iter()
                .next()
        })?;
        Ok(first)
    }

    fn with_ledger<T>(&mut self, f: impl FnOnce(&mut WaitLedger) -> T) -> Result<(WaitLedger, T)> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = load(&tx)?;
        let mut after = before.clone();
        let out = f(&mut after);
        save(&tx, &before.snapshot(), &after.snapshot())?;
        tx.commit()?;
        Ok((after, out))
    }
}

fn class_text(class: WorkClass) -> &'static str {
    match class {
        WorkClass::Reconcile => "reconcile",
        WorkClass::Rework => "rework",
        WorkClass::ScopedRecheck => "scoped_recheck",
        WorkClass::RoundOneReview => "round_one_review",
        WorkClass::Ready => "ready",
    }
}

fn parse_class(text: &str) -> Option<WorkClass> {
    Some(match text {
        "reconcile" => WorkClass::Reconcile,
        "rework" => WorkClass::Rework,
        "scoped_recheck" => WorkClass::ScopedRecheck,
        "round_one_review" => WorkClass::RoundOneReview,
        "ready" => WorkClass::Ready,
        _ => return None,
    })
}

fn turn_text(turn: ReconcileTurn) -> &'static str {
    match turn {
        ReconcileTurn::Due => "due",
        ReconcileTurn::YieldToWork => "yield_to_work",
    }
}

fn parse_turn(text: &str) -> Option<ReconcileTurn> {
    match text {
        "due" => Some(ReconcileTurn::Due),
        "yield_to_work" => Some(ReconcileTurn::YieldToWork),
        _ => None,
    }
}

/// Refused, not clamped: a clamped tick would replay as another one.
fn int<T: Copy + std::fmt::Display>(what: &str, value: T) -> Result<i64>
where
    i64: TryFrom<T>,
{
    i64::try_from(value)
        .map_err(|_| Error::Invalid(format!("wait ledger {what} {value} is above {}", i64::MAX)))
}

fn corrupt(what: &str) -> Error {
    Error::Invalid(format!("wait ledger row: invalid {what}"))
}

/// Registration, budget charge and release of the scheduling turn commit
/// together. A crash before spawn cannot leave the turn yielded indefinitely.
pub(super) fn launch_dispatched(
    conn: &Connection,
    attempt: &AttemptId,
    now: ObservedAt,
) -> Result<()> {
    let mut ledger = load(conn)?;
    let before = ledger.snapshot();
    for w in before
        .waits
        .keys()
        .filter(|w| &w.attempt == attempt && w.class != WorkClass::Reconcile)
    {
        ledger.dispatched(w, now);
    }
    save(conn, &before, &ledger.snapshot())
}

pub(super) fn first_ready(conn: &Connection, attempt: &AttemptId, now: ObservedAt) -> Result<()> {
    let mut ledger = load(conn)?;
    let before = ledger.snapshot();
    ledger.eligible(
        WorkId {
            attempt: attempt.clone(),
            class: WorkClass::Ready,
        },
        now,
    );
    save(conn, &before, &ledger.snapshot())
}

pub(super) fn withdraw_attempt(conn: &Connection, attempt: &AttemptId) -> Result<()> {
    let mut ledger = load(conn)?;
    let before = ledger.snapshot();
    for w in before
        .waits
        .keys()
        .filter(|w| &w.attempt == attempt && w.class != WorkClass::Reconcile)
    {
        ledger.ineligible(w);
    }
    save(conn, &before, &ledger.snapshot())
}

fn load(conn: &Connection) -> Result<WaitLedger> {
    let mut snapshot = WaitSnapshot::default();
    let clock = conn
        .query_row(
            "SELECT high_water, last_tick, logical_tick, turn FROM wait_clock WHERE id = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    if let Some((high_water, last_tick, logical_tick, turn)) = clock {
        snapshot.high_water = u64::try_from(high_water).map_err(|_| corrupt("high_water"))?;
        snapshot.last_tick = last_tick
            .map(u64::try_from)
            .transpose()
            .map_err(|_| corrupt("last_tick"))?;
        snapshot.logical_tick =
            u128::try_from(logical_tick).map_err(|_| corrupt("logical_tick"))?;
        snapshot.turn = parse_turn(&turn).ok_or_else(|| corrupt("turn"))?;
    }
    let mut stmt = conn.prepare(
        "SELECT attempt_id, class, wait_started_at, last_reconcile_tick FROM wait_ledger",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, Option<i64>>(3)?,
        ))
    })?;
    for row in rows {
        let (attempt, class, since, reconciled) = row?;
        let id = WorkId {
            attempt: AttemptId::new(attempt)?,
            class: parse_class(&class).ok_or_else(|| corrupt("class"))?,
        };
        if let Some(since) = since {
            let since = u64::try_from(since).map_err(|_| corrupt("wait_started_at"))?;
            snapshot.waits.insert(id.clone(), ObservedAt(since));
        }
        if let Some(tick) = reconciled {
            let tick = u128::try_from(tick).map_err(|_| corrupt("last_reconcile_tick"))?;
            snapshot.last_reconcile.insert(id, tick);
        }
    }
    WaitLedger::restore(snapshot)
        .map_err(|refusal| Error::Invalid(format!("wait ledger refused on restore: {refusal:?}")))
}

/// Writes what changed from `before` to `after`: the clock row first, then
/// each item whose wait start or reconcile tick moved.
fn save(conn: &Connection, before: &WaitSnapshot, after: &WaitSnapshot) -> Result<()> {
    let clock = |s: &WaitSnapshot| (s.high_water, s.last_tick, s.logical_tick, s.turn);
    if clock(before) != clock(after) {
        conn.execute(
            "INSERT INTO wait_clock (id, high_water, last_tick, logical_tick, turn)
             VALUES (1, ?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET high_water = excluded.high_water,
                 last_tick = excluded.last_tick, logical_tick = excluded.logical_tick,
                 turn = excluded.turn",
            params![
                int("high water mark", after.high_water)?,
                after.last_tick.map(|t| int("tick", t)).transpose()?,
                int("logical tick", after.logical_tick)?,
                turn_text(after.turn)
            ],
        )?;
    }
    let ids: BTreeSet<&WorkId> = [before, after]
        .into_iter()
        .flat_map(|s| s.waits.keys().chain(s.last_reconcile.keys()))
        .collect();
    for id in ids {
        let row = |s: &WaitSnapshot| (s.waits.get(id).copied(), s.last_reconcile.get(id).copied());
        let (old, new) = (row(before), row(after));
        if old == new {
            continue;
        }
        let since = new.0.map(|t| int("wait start", t.0)).transpose()?;
        let tick = new.1.map(|t| int("reconcile tick", t)).transpose()?;
        let key = params![id.attempt.as_str(), class_text(id.class)];
        match (old, new) {
            (_, (None, None)) => {
                conn.execute(
                    "DELETE FROM wait_ledger WHERE attempt_id = ?1 AND class = ?2",
                    key,
                )?;
            }
            ((None, None), _) => {
                conn.execute(
                    "INSERT INTO wait_ledger (attempt_id, class, wait_started_at, last_reconcile_tick)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![id.attempt.as_str(), class_text(id.class), since, tick],
                )?;
            }
            _ => {
                conn.execute(
                    "UPDATE wait_ledger SET wait_started_at = ?3, last_reconcile_tick = ?4
                     WHERE attempt_id = ?1 AND class = ?2",
                    params![id.attempt.as_str(), class_text(id.class), since, tick],
                )?;
            }
        }
    }
    Ok(())
}
