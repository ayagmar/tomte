//! Store side of recording classes 2 and 3, their gap markers, and sealed
//! replay capsules (ADR-0001 §5).
//!
//! Each recording call is one `BEGIN IMMEDIATE` transaction that reads what
//! the Launch already stores, plans the chunk with `tomte_core::record`, and
//! writes the kept prefix and the gap together, so a cap is never passed
//! and a drop is never silent. The `excerpts_cap` and `raw_records_cap`
//! triggers refuse an over-cap insert even if a caller skips the planner.

use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use tomte_core::ids::{LaunchId, OpId};
use tomte_core::record::{self, Gap, GapReason, Plan, RawKind, RawRecording, Redacted};

use super::{Store, int, uint};
use crate::error::{Error, Result};

/// The class a gap belongs to. Structured records are never dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GapClass {
    /// Class 2.
    Excerpt,
    /// Class 3.
    Raw,
}

/// A stored sanitized excerpt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    /// Position in the Launch's excerpt stream, from 1.
    pub seq: u64,
    /// Redacted text.
    pub text: String,
    /// Spans redacted from the chunk this text came from.
    pub redactions: u32,
    /// When, in ms since the epoch.
    pub recorded_at: u64,
}

/// A stored raw record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawRecord {
    /// Position in the Launch's raw stream, from 1.
    pub seq: u64,
    /// Prompt or PTY output.
    pub kind: RawKind,
    /// The bytes as received.
    pub data: Vec<u8>,
    /// When, in ms since the epoch.
    pub recorded_at: u64,
}

/// A gap marker: bytes of one class and reason that were not stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapRecord {
    /// The Launch.
    pub launch_id: String,
    /// Excerpt or raw.
    pub class: GapClass,
    /// Why.
    pub reason: GapReason,
    /// The last record stored before the gap began (0 for none).
    pub after_seq: u64,
    /// Bytes dropped in total.
    pub dropped_bytes: u64,
    /// Chunks that lost bytes.
    pub dropped_chunks: u64,
    /// When the gap began, in ms since the epoch.
    pub first_at: u64,
    /// The latest drop, in ms since the epoch.
    pub last_at: u64,
}

/// What one recording call stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recorded {
    /// The new record's sequence number, if anything was kept.
    pub seq: Option<u64>,
    /// Bytes stored.
    pub kept_bytes: usize,
    /// What was dropped, also recorded as a gap marker.
    pub gap: Option<Gap>,
}

/// One intent's journal rows, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalRows {
    /// Encoded target.
    pub target: String,
    /// The intent this one retries.
    pub supersedes: Option<String>,
    /// Derived state label.
    pub state: String,
    /// `(seq, recorded_at, encoded event)`, in order.
    pub events: Vec<(u64, u64, String)>,
}

impl Store {
    /// Stores the part of a sanitized excerpt the caps allow and a gap for
    /// the rest.
    pub fn record_excerpt(
        &mut self,
        launch: &LaunchId,
        sanitized: &Redacted,
        now: u64,
    ) -> Result<Recorded> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sum = |sql: &str, p: &[&dyn rusqlite::ToSql]| {
            tx.query_row(sql, p, |r| r.get::<_, i64>(0).map(uint))
        };
        let launch_used = sum(
            "SELECT coalesce(sum(bytes), 0) FROM excerpts WHERE launch_id = ?1",
            &[&launch.as_str()],
        )?;
        let project_used = sum("SELECT coalesce(sum(bytes), 0) FROM excerpts", &[])?;
        let plan = record::plan_excerpt(&sanitized.text, launch_used, project_used);
        let last = last_seq(&tx, "excerpts", launch)?;
        let seq = match sanitized.text.get(..plan.keep) {
            Some(text) if !text.is_empty() => {
                let seq = last.saturating_add(1);
                tx.execute(
                    "INSERT INTO excerpts (launch_id, seq, text, bytes, redactions, recorded_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        launch.as_str(),
                        int(seq),
                        text,
                        int(u64::try_from(text.len()).unwrap_or(u64::MAX)),
                        sanitized.redactions,
                        int(now)
                    ],
                )?;
                Some(seq)
            }
            Some(_) | None => None,
        };
        finish(
            &tx,
            launch,
            GapClass::Excerpt,
            plan,
            seq.unwrap_or(last),
            now,
        )?;
        tx.commit()?;
        Ok(outcome(plan, seq))
    }

    /// Stores a raw chunk under `policy` and its cap, and a gap for the rest.
    pub fn record_raw(
        &mut self,
        launch: &LaunchId,
        kind: RawKind,
        data: &[u8],
        policy: RawRecording,
        now: u64,
    ) -> Result<Recorded> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let used = tx.query_row(
            "SELECT coalesce(sum(length(data)), 0) FROM raw_records WHERE launch_id = ?1",
            [launch.as_str()],
            |r| r.get::<_, i64>(0).map(uint),
        )?;
        let plan = record::plan_raw(policy, data.len(), used);
        let last = last_seq(&tx, "raw_records", launch)?;
        let seq = match data.get(..plan.keep) {
            Some(kept) if !kept.is_empty() => {
                let seq = last.saturating_add(1);
                tx.execute(
                    "INSERT INTO raw_records (launch_id, seq, kind, data, recorded_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        launch.as_str(),
                        int(seq),
                        raw_kind_text(kind),
                        kept,
                        int(now)
                    ],
                )?;
                Some(seq)
            }
            Some(_) | None => None,
        };
        finish(&tx, launch, GapClass::Raw, plan, seq.unwrap_or(last), now)?;
        tx.commit()?;
        Ok(outcome(plan, seq))
    }

    /// Records a whole chunk of `len` bytes as dropped for `reason`.
    pub fn record_dropped(
        &mut self,
        launch: &LaunchId,
        class: GapClass,
        len: usize,
        reason: GapReason,
        now: u64,
    ) -> Result<Recorded> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let table = match class {
            GapClass::Excerpt => "excerpts",
            GapClass::Raw => "raw_records",
        };
        let last = last_seq(&tx, table, launch)?;
        let plan = record::plan_dropped(len, reason);
        finish(&tx, launch, class, plan, last, now)?;
        tx.commit()?;
        Ok(outcome(plan, None))
    }

    /// The excerpts of `launch`, in order.
    pub fn excerpts(&self, launch: &LaunchId) -> Result<Vec<Excerpt>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, text, redactions, recorded_at FROM excerpts
             WHERE launch_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map([launch.as_str()], |r| {
            Ok(Excerpt {
                seq: uint(r.get(0)?),
                text: r.get(1)?,
                redactions: r.get(2)?,
                recorded_at: uint(r.get(3)?),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// `(seq, bytes, redactions)` of every excerpt of `launch`, in order.
    pub fn excerpt_sizes(&self, launch: &LaunchId) -> Result<Vec<(u64, u64, u32)>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, bytes, redactions FROM excerpts WHERE launch_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map([launch.as_str()], |r| {
            Ok((uint(r.get(0)?), uint(r.get(1)?), r.get(2)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The raw records of `launch`, in order.
    pub fn raw_records(&self, launch: &LaunchId) -> Result<Vec<RawRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, kind, data, recorded_at FROM raw_records
             WHERE launch_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map([launch.as_str()], |r| {
            Ok((
                uint(r.get(0)?),
                r.get::<_, String>(1)?,
                r.get(2)?,
                uint(r.get(3)?),
            ))
        })?;
        rows.map(|row| {
            let (seq, kind, data, recorded_at) = row?;
            Ok(RawRecord {
                seq,
                kind: raw_kind_from(&kind)?,
                data,
                recorded_at,
            })
        })
        .collect()
    }

    /// The gap markers of `launch`, by class then reason.
    pub fn gaps(&self, launch: &LaunchId) -> Result<Vec<GapRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT class, reason, after_seq, dropped_bytes, dropped_chunks, first_at, last_at
             FROM recording_gaps WHERE launch_id = ?1 ORDER BY class, reason",
        )?;
        let rows = stmt.query_map([launch.as_str()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                [r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?].map(uint),
            ))
        })?;
        rows.map(|row| {
            let (class, reason, [after_seq, dropped_bytes, dropped_chunks, first_at, last_at]) =
                row?;
            Ok(GapRecord {
                launch_id: launch.to_string(),
                class: gap_class_from(&class)?,
                reason: gap_reason_from(&reason)?,
                after_seq,
                dropped_bytes,
                dropped_chunks,
                first_at,
                last_at,
            })
        })
        .collect()
    }

    /// The stored journal rows of `op`.
    pub fn journal_rows(&self, op: &OpId) -> Result<Option<JournalRows>> {
        let row: Option<(String, Option<String>, String)> = self
            .conn
            .query_row(
                "SELECT target, supersedes, state FROM intents WHERE op_id = ?1",
                [op.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((target, supersedes, state)) = row else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare(
            "SELECT seq, recorded_at, event FROM intent_events WHERE op_id = ?1 ORDER BY seq",
        )?;
        let events = stmt
            .query_map([op.as_str()], |r| {
                Ok((uint(r.get(0)?), uint(r.get(1)?), r.get(2)?))
            })?
            .collect::<Result<_, _>>()?;
        Ok(Some(JournalRows {
            target,
            supersedes,
            state,
            events,
        }))
    }

    /// Stores a sealed capsule body, or finds the identical one already
    /// sealed for `subject`. Returns its id.
    pub fn insert_capsule(
        &mut self,
        subject: &str,
        schema_version: u32,
        body: &str,
        now: u64,
    ) -> Result<u64> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO replay_capsules (subject, schema_version, body, sealed_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![subject, schema_version, body, int(now)],
        )?;
        let id = tx.query_row(
            "SELECT capsule_id FROM replay_capsules WHERE subject = ?1 AND body = ?2",
            [subject, body],
            |r| r.get::<_, i64>(0).map(uint),
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// A sealed capsule's subject and body.
    pub fn capsule_body(&self, id: u64) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT subject, body FROM replay_capsules WHERE capsule_id = ?1",
                [int(id)],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }
}

fn last_seq(conn: &Connection, table: &str, launch: &LaunchId) -> Result<u64> {
    Ok(conn.query_row(
        &format!("SELECT coalesce(max(seq), 0) FROM {table} WHERE launch_id = ?1"),
        [launch.as_str()],
        |r| r.get::<_, i64>(0).map(uint),
    )?)
}

/// Upserts the gap marker of `plan`, if it has one.
fn finish(
    conn: &Connection,
    launch: &LaunchId,
    class: GapClass,
    plan: Plan,
    after_seq: u64,
    now: u64,
) -> Result<()> {
    let Some(gap) = plan.gap else {
        return Ok(());
    };
    conn.execute(
        "INSERT INTO recording_gaps
            (launch_id, class, reason, after_seq, dropped_bytes, dropped_chunks, first_at, last_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?6)
         ON CONFLICT (launch_id, class, reason) DO UPDATE SET
            dropped_bytes = dropped_bytes + excluded.dropped_bytes,
            dropped_chunks = dropped_chunks + 1,
            last_at = excluded.last_at",
        params![
            launch.as_str(),
            gap_class_text(class),
            gap_reason_text(gap.reason),
            int(after_seq),
            int(gap.dropped_bytes),
            int(now)
        ],
    )?;
    Ok(())
}

fn outcome(plan: Plan, seq: Option<u64>) -> Recorded {
    Recorded {
        seq,
        kept_bytes: if seq.is_some() { plan.keep } else { 0 },
        gap: plan.gap,
    }
}

/// The stored name of a gap class.
pub fn gap_class_text(class: GapClass) -> &'static str {
    match class {
        GapClass::Excerpt => "excerpt",
        GapClass::Raw => "raw",
    }
}

/// The stored name of a gap reason.
pub fn gap_reason_text(reason: GapReason) -> &'static str {
    match reason {
        GapReason::LaunchCap => "launch_cap",
        GapReason::ProjectCap => "project_cap",
        GapReason::RawDisabled => "raw_disabled",
        GapReason::DiskPressure => "disk_pressure",
    }
}

fn raw_kind_text(kind: RawKind) -> &'static str {
    match kind {
        RawKind::Prompt => "prompt",
        RawKind::Pty => "pty",
    }
}

/// Parses a stored gap class.
pub fn gap_class_from(text: &str) -> Result<GapClass> {
    [GapClass::Excerpt, GapClass::Raw]
        .into_iter()
        .find(|c| gap_class_text(*c) == text)
        .ok_or_else(|| Error::Invalid(format!("unknown gap class {text:?}")))
}

/// Parses a stored gap reason.
pub fn gap_reason_from(text: &str) -> Result<GapReason> {
    [
        GapReason::LaunchCap,
        GapReason::ProjectCap,
        GapReason::RawDisabled,
        GapReason::DiskPressure,
    ]
    .into_iter()
    .find(|r| gap_reason_text(*r) == text)
    .ok_or_else(|| Error::Invalid(format!("unknown gap reason {text:?}")))
}

fn raw_kind_from(text: &str) -> Result<RawKind> {
    [RawKind::Prompt, RawKind::Pty]
        .into_iter()
        .find(|k| raw_kind_text(*k) == text)
        .ok_or_else(|| Error::Invalid(format!("unknown raw kind {text:?}")))
}

/// The class 1 runtime guard: every string in the encoded record `json`
/// must be structured text (`tomte_core::record::check_structured_text`).
/// The types already keep raw content out; this catches a free-text field
/// (a rationale, a remote URL with credentials) carrying it anyway.
pub fn guard_structured(what: &str, json: &str) -> Result<()> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| Error::Invalid(format!("{what} is not JSON: {e}")))?;
    guard_value(what, &value)
}

/// [`guard_structured`] on a parsed value.
pub fn guard_value(what: &str, value: &serde_json::Value) -> Result<()> {
    match value {
        serde_json::Value::String(text) => {
            record::check_structured_text(text).map_err(|reason| Error::RawContent {
                what: what.to_owned(),
                reason,
            })
        }
        serde_json::Value::Array(items) => items.iter().try_for_each(|v| guard_value(what, v)),
        serde_json::Value::Object(map) => map.values().try_for_each(|v| guard_value(what, v)),
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            Ok(())
        }
    }
}
