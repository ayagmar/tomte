//! Store side of recording classes 2 and 3, their gap markers, retention,
//! and sealed replay capsules (ADR-0001 §5).
//!
//! The write paths are crate-private and take only policy-carrying types:
//! an excerpt must be a [`Redacted`] (made only by the core redactor), raw
//! records follow the [`tomte_core::record::RawRecording`] the store was
//! opened with, and a capsule is validated and canonically encoded here.
//! Each recording call is one `BEGIN IMMEDIATE` transaction that prunes
//! expired excerpts, reads what the Launch already stores, plans the chunk
//! with `tomte_core::record` and writes the kept prefix and the gap
//! together, so a cap is never passed and a drop is never silent. The
//! `excerpts_cap` and `raw_records_cap` triggers refuse an over-cap insert
//! even if this module is bypassed.

use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use tomte_core::ids::{LaunchId, OpId};
use tomte_core::record::{self, GapClass, GapReason, Plan, RawKind, Redacted};

use super::{Store, int, uint};
use crate::capsule::{CAPSULE_SCHEMA_VERSION, Capsule, Subject};
use crate::error::{Error, Result};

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

/// A gap marker: bytes of one class that were not stored, or were pruned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapRecord {
    /// The Launch.
    pub launch_id: String,
    /// Excerpt or raw.
    pub class: GapClass,
    /// Why.
    pub reason: GapReason,
    /// The last record stored before the gap began (0 for none). Drops with
    /// the same reason and nothing stored in between share one marker.
    pub after_seq: u64,
    /// For `Expired`: excerpts `1..=through_seq` were pruned.
    pub through_seq: Option<u64>,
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
    pub gap: Option<record::Gap>,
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

/// An excerpt's size, as a capsule references it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExcerptSize {
    /// Sequence number.
    pub seq: u64,
    /// Stored bytes.
    pub bytes: u64,
    /// Spans redacted.
    pub redactions: u32,
}

impl Store {
    /// Prunes expired excerpts, then stores the part of `excerpt` the caps
    /// allow and a gap for the rest.
    pub(crate) fn record_excerpt(
        &mut self,
        launch: &LaunchId,
        excerpt: &Redacted,
        now: u64,
    ) -> Result<Recorded> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        prune_expired(&tx, now)?;
        let sum = |sql: &str, p: &[&dyn rusqlite::ToSql]| {
            tx.query_row(sql, p, |r| r.get::<_, i64>(0).map(uint))
        };
        let launch_used = sum(
            "SELECT coalesce(sum(bytes), 0) FROM excerpts WHERE launch_id = ?1",
            &[&launch.as_str()],
        )?;
        let project_used = sum("SELECT coalesce(sum(bytes), 0) FROM excerpts", &[])?;
        let plan = record::plan_excerpt(excerpt.text(), launch_used, project_used);
        let last = last_seq(&tx, GapClass::Excerpt, launch)?;
        let seq = match excerpt.text().get(..plan.keep) {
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
                        excerpt.redactions(),
                        int(now)
                    ],
                )?;
                Some(seq)
            }
            Some(_) | None => None,
        };
        add_gap(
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

    /// Stores a raw chunk under the store's raw policy and cap, and a gap
    /// for the rest. Disabled, nothing but the gap is written.
    pub(crate) fn record_raw(
        &mut self,
        launch: &LaunchId,
        kind: RawKind,
        data: &[u8],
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
        let plan = record::plan_raw(self.raw, data.len(), used);
        let last = last_seq(&tx, GapClass::Raw, launch)?;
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
        add_gap(&tx, launch, GapClass::Raw, plan, seq.unwrap_or(last), now)?;
        tx.commit()?;
        Ok(outcome(plan, seq))
    }

    /// Records a whole chunk of `len` bytes as dropped for `reason`.
    pub(crate) fn record_dropped(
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
        let last = last_seq(&tx, class, launch)?;
        let plan = record::plan_dropped(len, reason);
        add_gap(&tx, launch, class, plan, last, now)?;
        tx.commit()?;
        Ok(outcome(plan, None))
    }

    /// Prunes every excerpt past its retention (ADR-0001 §5: 14 days),
    /// recording an `expired` gap per Launch. Returns the bytes freed.
    pub(crate) fn prune_expired(&mut self, now: u64) -> Result<u64> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let freed = prune_expired(&tx, now)?;
        tx.commit()?;
        Ok(freed)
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

    /// The sizes of the stored excerpts of `launch`, in order.
    pub fn excerpt_sizes(&self, launch: &LaunchId) -> Result<Vec<ExcerptSize>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, bytes, redactions FROM excerpts WHERE launch_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map([launch.as_str()], |r| {
            Ok(ExcerptSize {
                seq: uint(r.get(0)?),
                bytes: uint(r.get(1)?),
                redactions: r.get(2)?,
            })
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

    /// The gap markers of `launch`, by class, then position, then reason.
    pub fn gaps(&self, launch: &LaunchId) -> Result<Vec<GapRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT class, reason, after_seq, through_seq, dropped_bytes, dropped_chunks,
                    first_at, last_at
             FROM recording_gaps WHERE launch_id = ?1 ORDER BY class, after_seq, reason",
        )?;
        let rows = stmt.query_map([launch.as_str()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                uint(r.get(2)?),
                r.get::<_, Option<i64>>(3)?.map(uint),
                [r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?].map(uint),
            ))
        })?;
        rows.map(|row| {
            let (class, reason, after_seq, through_seq, [bytes, chunks, first_at, last_at]) = row?;
            Ok(GapRecord {
                launch_id: launch.to_string(),
                class: gap_class_from(&class)?,
                reason: gap_reason_from(&reason)?,
                after_seq,
                through_seq,
                dropped_bytes: bytes,
                dropped_chunks: chunks,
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

    /// Validates `capsule` against itself and this store, then stores its
    /// canonical encoding, or finds the identical one already sealed.
    /// Returns its id.
    pub(crate) fn insert_capsule(&mut self, capsule: &Capsule, now: u64) -> Result<u64> {
        capsule.validate()?;
        self.check_capsule_refs(capsule)?;
        let body = capsule.to_json()?;
        let subject = capsule.subject.key();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO replay_capsules (subject, schema_version, body, sealed_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![subject, CAPSULE_SCHEMA_VERSION, body, int(now)],
        )?;
        let id = tx.query_row(
            "SELECT capsule_id FROM replay_capsules WHERE subject = ?1 AND body = ?2",
            [&subject, &body],
            |r| r.get::<_, i64>(0).map(uint),
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// Loads sealed capsule `id`: decoded, validated, filed under its own
    /// subject and schema version, and consistent with the stored data.
    pub fn capsule(&self, id: u64) -> Result<Option<(Capsule, String)>> {
        let row: Option<(String, i64, String)> = self
            .conn
            .query_row(
                "SELECT subject, schema_version, body FROM replay_capsules WHERE capsule_id = ?1",
                [int(id)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((subject, version, body)) = row else {
            return Ok(None);
        };
        let capsule = Capsule::from_json(&body)?;
        if capsule.subject.key() != subject || i64::from(capsule.schema_version) != version {
            return Err(Error::Capsule(format!(
                "capsule {id} is filed as {subject} (schema {version})"
            )));
        }
        self.check_capsule_refs(&capsule)?;
        Ok(Some((capsule, body)))
    }

    /// Loads every sealed capsule; the first invalid one fails. Returns how
    /// many there are.
    pub fn verify_capsules(&self) -> Result<usize> {
        let mut stmt = self
            .conn
            .prepare("SELECT capsule_id FROM replay_capsules ORDER BY capsule_id")?;
        let ids = stmt
            .query_map([], |r| r.get::<_, i64>(0).map(uint))?
            .collect::<Result<Vec<_>, _>>()?;
        for id in &ids {
            self.capsule(*id)
                .map_err(|e| Error::Capsule(format!("capsule {id}: {e}")))?;
        }
        Ok(ids.len())
    }

    /// The capsule's references point at stored data: each intent is
    /// journaled with at least the capsule's events, each excerpt reference
    /// is stored at its size or was pruned, and each gap marker is stored
    /// as recorded or grown since (markers only grow).
    fn check_capsule_refs(&self, capsule: &Capsule) -> Result<()> {
        let bad = |detail: String| Err(Error::Capsule(detail));
        let decode = |json: &str| serde_json::from_str::<serde_json::Value>(json).ok();
        for intent in &capsule.intents {
            let op = OpId::new(intent.op_id.as_str())?;
            let Some(rows) = self.journal_rows(&op)? else {
                return bad(format!("references intent {op} that is not journaled"));
            };
            // Target and retry link never change once journaled; events and
            // divergences are append-only, so the capsule's are a prefix.
            let prefix = rows.events.iter().zip(&intent.events).all(|(row, event)| {
                row.0 == event.seq
                    && row.1 == event.recorded_at
                    && decode(&row.2).as_ref() == Some(&event.event)
            });
            if decode(&rows.target).as_ref() != Some(&intent.target)
                || rows.supersedes != intent.supersedes
                || rows.events.len() < intent.events.len()
                || !prefix
            {
                return bad(format!("intent {op} journal differs from the capsule"));
            }
            let stored = self.divergences(&op)?;
            let mut sealed = capsule
                .divergences
                .iter()
                .filter(|d| d.op_id == intent.op_id);
            for (d, s) in sealed.by_ref().zip(&stored) {
                let same = (&d.ref_name, &d.expected_old, &d.expected_new, &d.observed)
                    == (&s.ref_name, &s.expected_old, &s.expected_new, &s.observed)
                    && d.recorded_at == s.recorded_at;
                if !same {
                    return bad(format!("intent {op} divergences differ from the capsule"));
                }
            }
            // More sealed divergences than stored ones.
            if sealed.next().is_some() {
                return bad(format!("intent {op} divergences differ from the capsule"));
            }
        }
        let Subject::Launch { launch_id } = &capsule.subject else {
            return Ok(());
        };
        let launch = LaunchId::new(launch_id.as_str())?;
        let stored = self.excerpt_sizes(&launch)?;
        let gaps = self.gaps(&launch)?;
        let pruned_through = gaps.iter().filter_map(|g| g.through_seq).max().unwrap_or(0);
        for r in &capsule.excerpts {
            let present = stored
                .iter()
                .any(|s| (s.seq, s.bytes, s.redactions) == (r.seq, r.bytes, r.redactions));
            if !present && r.seq > pruned_through {
                return bad(format!("references excerpt {} that is not stored", r.seq));
            }
        }
        // A marker only grows: each later drop adds a chunk of at least
        // one byte, each later prune a chunk and a higher `through_seq`.
        for g in &capsule.gaps {
            let found = gaps.iter().any(|s| {
                let same_marker = gap_class_text(s.class) == g.class
                    && gap_reason_text(s.reason) == g.reason
                    && s.after_seq == g.after_seq;
                let unchanged = (s.dropped_chunks, s.dropped_bytes, s.through_seq)
                    == (g.dropped_chunks, g.dropped_bytes, g.through_seq);
                let grown = s.dropped_chunks > g.dropped_chunks
                    && s.dropped_bytes >= g.dropped_bytes
                    && match (s.through_seq, g.through_seq) {
                        (None, None) => {
                            s.dropped_bytes - g.dropped_bytes >= s.dropped_chunks - g.dropped_chunks
                        }
                        (Some(now), Some(then)) => now > then,
                        (Some(_), None) | (None, Some(_)) => false,
                    };
                same_marker && (unchanged || grown)
            });
            if !found {
                return bad(format!("references gap {g:?} that is not stored"));
            }
        }
        Ok(())
    }
}

/// The last sequence number used in `class` for `launch`, pruned excerpts
/// included, so numbering never restarts.
fn last_seq(conn: &Connection, class: GapClass, launch: &LaunchId) -> Result<u64> {
    let sql = match class {
        GapClass::Excerpt => "SELECT coalesce(max(seq), 0) FROM excerpts WHERE launch_id = ?1",
        GapClass::Raw => "SELECT coalesce(max(seq), 0) FROM raw_records WHERE launch_id = ?1",
    };
    let stored = conn.query_row(sql, [launch.as_str()], |r| r.get::<_, i64>(0).map(uint))?;
    let pruned = conn.query_row(
        "SELECT coalesce(max(through_seq), 0) FROM recording_gaps
         WHERE launch_id = ?1 AND class = ?2",
        [launch.as_str(), gap_class_text(class)],
        |r| r.get::<_, i64>(0).map(uint),
    )?;
    Ok(stored.max(pruned))
}

/// Records the gap of `plan`, if any. A drop right after the same kind of
/// drop (same reason, nothing stored since) adds to that marker; any other
/// drop starts a marker at its own position.
fn add_gap(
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
         ON CONFLICT (launch_id, class, reason, after_seq) DO UPDATE SET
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

/// Deletes, per Launch, the excerpt prefix up to its last expired record
/// (so what is left stays contiguous), and records it in one `expired`
/// marker per Launch with `through_seq`. Returns the bytes freed.
fn prune_expired(conn: &Connection, now: u64) -> Result<u64> {
    let cutoff = int(record::retention_cutoff(now));
    let mut stmt = conn.prepare(
        "SELECT launch_id, max(seq) FROM excerpts WHERE recorded_at < ?1 GROUP BY launch_id",
    )?;
    let expired = stmt
        .query_map([cutoff], |r| Ok((r.get::<_, String>(0)?, uint(r.get(1)?))))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut freed = 0u64;
    for (launch, through) in expired {
        let (bytes, chunks): (i64, i64) = conn.query_row(
            "SELECT coalesce(sum(bytes), 0), count(*) FROM excerpts
             WHERE launch_id = ?1 AND seq <= ?2",
            params![launch, int(through)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        conn.execute(
            "DELETE FROM excerpts WHERE launch_id = ?1 AND seq <= ?2",
            params![launch, int(through)],
        )?;
        conn.execute(
            "INSERT INTO recording_gaps
                (launch_id, class, reason, after_seq, through_seq, dropped_bytes,
                 dropped_chunks, first_at, last_at)
             VALUES (?1, 'excerpt', 'expired', 0, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT (launch_id, class, reason, after_seq) DO UPDATE SET
                through_seq = excluded.through_seq,
                dropped_bytes = dropped_bytes + excluded.dropped_bytes,
                dropped_chunks = dropped_chunks + excluded.dropped_chunks,
                last_at = excluded.last_at",
            params![launch, int(through), bytes, chunks, int(now)],
        )?;
        freed = freed.saturating_add(uint(bytes));
    }
    Ok(freed)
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
        GapReason::Expired => "expired",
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
        GapReason::Expired,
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
/// The types already keep raw content out; this catches a field that
/// carries it anyway.
pub fn guard_structured(what: &str, json: &str) -> Result<()> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| Error::Invalid(format!("{what} is not JSON: {e}")))?;
    guard_value(what, &value)
}

/// [`guard_structured`] on one column value.
pub fn guard_text(what: &str, text: &str) -> Result<()> {
    record::check_structured_text(text).map_err(|reason| Error::RawContent {
        what: what.to_owned(),
        reason,
    })
}

/// [`guard_structured`] on a parsed value.
pub fn guard_value(what: &str, value: &serde_json::Value) -> Result<()> {
    match value {
        serde_json::Value::String(text) => guard_text(what, text),
        serde_json::Value::Array(items) => items.iter().try_for_each(|v| guard_value(what, v)),
        serde_json::Value::Object(map) => map.values().try_for_each(|v| guard_value(what, v)),
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            Ok(())
        }
    }
}
