//! The replay capsule (ADR-0001 §5, class 1): a versioned, deterministic
//! JSON snapshot of the causal record of one subject.
//!
//! - An intent subject carries the intent and every intent it retries
//!   (`supersedes`, oldest first), each with its journaled events, and the
//!   divergence records of those intents.
//! - A Launch subject carries references to its sanitized excerpts
//!   (sequence number and size, never the text) and its gap markers.
//!
//! Capsules hold ids, states, object ids, timestamps and sizes only. The
//! encoding is canonical: fields in declaration order, objects inside events
//! with sorted keys, no whitespace. [`Capsule::from_json`] accepts only a
//! canonical document of a known `schema_version` whose strings pass the
//! structured-text guard and whose intents replay through the core machine
//! to their recorded states.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tomte_core::ids::{LaunchId, OpId};
use tomte_core::intent::Intent;
use tomte_core::record::GapReason;

use crate::codec;
use crate::error::{Error, Result};
use crate::store::{GapClass, Store, gap_class_text, gap_reason_text, guard_value};

/// The capsule format this build writes and reads.
pub const CAPSULE_SCHEMA_VERSION: u32 = 1;

/// What a capsule describes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Subject {
    /// One intent and the intents it retries.
    Intent {
        /// The intent.
        op_id: String,
    },
    /// One Launch's recordings.
    Launch {
        /// The Launch.
        launch_id: String,
    },
}

impl Subject {
    /// The subject of intent `op`.
    pub fn intent(op: &OpId) -> Self {
        Self::Intent {
            op_id: op.to_string(),
        }
    }

    /// The subject of Launch `launch`.
    pub fn launch(launch: &LaunchId) -> Self {
        Self::Launch {
            launch_id: launch.to_string(),
        }
    }

    /// The stored key, such as `intent:op-…`.
    pub fn key(&self) -> String {
        match self {
            Self::Intent { op_id } => format!("intent:{op_id}"),
            Self::Launch { launch_id } => format!("launch:{launch_id}"),
        }
    }
}

/// A replay capsule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capsule {
    /// [`CAPSULE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// What it describes.
    pub subject: Subject,
    /// Intents in causal order: each retries the one before it.
    pub intents: Vec<CapsuleIntent>,
    /// Divergence records of those intents, oldest first.
    pub divergences: Vec<CapsuleDivergence>,
    /// References to stored excerpts, by sequence number.
    pub excerpts: Vec<ExcerptRef>,
    /// Gap markers, by class then reason.
    pub gaps: Vec<CapsuleGap>,
}

/// One intent in a capsule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapsuleIntent {
    /// The intent.
    pub op_id: String,
    /// Its target, as journaled.
    pub target: Value,
    /// The intent it retries.
    pub supersedes: Option<String>,
    /// The state its events replay to.
    pub state: String,
    /// Its journal, from `seq` 1.
    pub events: Vec<CapsuleEvent>,
}

/// One journaled event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapsuleEvent {
    /// Position in the intent's journal, from 1.
    pub seq: u64,
    /// When, in ms since the epoch.
    pub recorded_at: u64,
    /// The event, as journaled.
    pub event: Value,
}

/// A recorded `UnexpectedRefDivergence`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapsuleDivergence {
    /// The intent.
    pub op_id: String,
    /// The ref.
    pub ref_name: String,
    /// Expected old value (`None` is absent).
    pub expected_old: Option<String>,
    /// Expected new value.
    pub expected_new: String,
    /// What was observed (`None` is absent).
    pub observed: Option<String>,
    /// When, in ms since the epoch.
    pub recorded_at: u64,
}

/// A reference to one stored excerpt; the text stays in class 2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExcerptRef {
    /// Position in the Launch's excerpt stream.
    pub seq: u64,
    /// Stored bytes.
    pub bytes: u64,
    /// Spans redacted.
    pub redactions: u32,
}

/// A gap marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapsuleGap {
    /// `excerpt` or `raw`.
    pub class: String,
    /// `launch_cap`, `project_cap`, `raw_disabled` or `disk_pressure`.
    pub reason: String,
    /// The last record stored before the gap began (0 for none).
    pub after_seq: u64,
    /// Bytes dropped.
    pub dropped_bytes: u64,
    /// Chunks that lost bytes.
    pub dropped_chunks: u64,
}

impl Capsule {
    /// Builds the capsule of `subject` from the store and validates it.
    pub fn build(store: &Store, subject: &Subject) -> Result<Self> {
        let mut capsule = Self {
            schema_version: CAPSULE_SCHEMA_VERSION,
            subject: subject.clone(),
            intents: Vec::new(),
            divergences: Vec::new(),
            excerpts: Vec::new(),
            gaps: Vec::new(),
        };
        match subject {
            Subject::Intent { op_id } => {
                let mut next = Some(OpId::new(op_id.as_str()));
                while let Some(op) = next.take() {
                    if capsule.intents.iter().any(|i| i.op_id == op.as_str()) {
                        return Err(Error::Capsule(format!("supersedes cycle at {op}")));
                    }
                    let rows = store
                        .journal_rows(&op)?
                        .ok_or_else(|| Error::NotFound(format!("intent {op}")))?;
                    let mut events = Vec::with_capacity(rows.events.len());
                    for (seq, recorded_at, event) in rows.events {
                        events.push(CapsuleEvent {
                            seq,
                            recorded_at,
                            event: parse(&event)?,
                        });
                    }
                    let mut divergences = store
                        .divergences(&op)?
                        .into_iter()
                        .map(|d| CapsuleDivergence {
                            op_id: d.op_id,
                            ref_name: d.ref_name,
                            expected_old: d.expected_old,
                            expected_new: d.expected_new,
                            observed: d.observed,
                            recorded_at: d.recorded_at,
                        })
                        .collect::<Vec<_>>();
                    divergences.append(&mut capsule.divergences);
                    capsule.divergences = divergences;
                    next = rows.supersedes.as_deref().map(OpId::new);
                    capsule.intents.insert(
                        0,
                        CapsuleIntent {
                            op_id: op.to_string(),
                            target: parse(&rows.target)?,
                            supersedes: rows.supersedes,
                            state: rows.state,
                            events,
                        },
                    );
                }
            }
            Subject::Launch { launch_id } => {
                let launch = LaunchId::new(launch_id.as_str());
                capsule.excerpts = store
                    .excerpt_sizes(&launch)?
                    .into_iter()
                    .map(|(seq, bytes, redactions)| ExcerptRef {
                        seq,
                        bytes,
                        redactions,
                    })
                    .collect();
                capsule.gaps = store
                    .gaps(&launch)?
                    .into_iter()
                    .map(|g| CapsuleGap {
                        class: gap_class_text(g.class).to_owned(),
                        reason: gap_reason_text(g.reason).to_owned(),
                        after_seq: g.after_seq,
                        dropped_bytes: g.dropped_bytes,
                        dropped_chunks: g.dropped_chunks,
                    })
                    .collect();
            }
        }
        capsule.validate()?;
        Ok(capsule)
    }

    /// The canonical JSON encoding.
    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|e| Error::Capsule(format!("encode: {e}")))
    }

    /// Decodes and validates a canonical capsule.
    pub fn from_json(json: &str) -> Result<Self> {
        let value: Value =
            serde_json::from_str(json).map_err(|e| Error::Capsule(format!("decode: {e}")))?;
        let version = value.get("schema_version").and_then(Value::as_u64);
        if version != Some(u64::from(CAPSULE_SCHEMA_VERSION)) {
            return Err(Error::Capsule(format!(
                "schema_version {version:?} is not {CAPSULE_SCHEMA_VERSION}"
            )));
        }
        let capsule: Self =
            serde_json::from_value(value).map_err(|e| Error::Capsule(format!("decode: {e}")))?;
        if capsule.to_json()? != json {
            return Err(Error::Capsule("not in canonical encoding".into()));
        }
        capsule.validate()?;
        Ok(capsule)
    }

    /// Checks the capsule's invariants (module docs).
    pub fn validate(&self) -> Result<()> {
        let bad = |detail: String| Err(Error::Capsule(detail));
        let value =
            serde_json::to_value(self).map_err(|e| Error::Capsule(format!("encode: {e}")))?;
        guard_value("replay capsule", &value)?;
        match &self.subject {
            Subject::Intent { op_id } => {
                if self.intents.last().map(|i| &i.op_id) != Some(op_id) {
                    return bad(format!("does not end with its subject {op_id}"));
                }
                if !self.excerpts.is_empty() || !self.gaps.is_empty() {
                    return bad("an intent capsule carries no recordings".into());
                }
            }
            Subject::Launch { .. } => {
                if !self.intents.is_empty() || !self.divergences.is_empty() {
                    return bad("a Launch capsule carries no intents".into());
                }
            }
        }
        let mut previous: Option<&str> = None;
        for intent in &self.intents {
            if intent.supersedes.as_deref() != previous {
                return bad(format!(
                    "{} supersedes {:?}, expected {previous:?}",
                    intent.op_id, intent.supersedes
                ));
            }
            replay(intent)?;
            previous = Some(&intent.op_id);
        }
        if let Some(d) = self
            .divergences
            .iter()
            .find(|d| !self.intents.iter().any(|i| i.op_id == d.op_id))
        {
            return bad(format!("divergence of {} outside the capsule", d.op_id));
        }
        if !self.excerpts.windows(2).all(|w| match w {
            [a, b] => a.seq < b.seq,
            _ => true,
        }) {
            return bad("excerpt refs out of order".into());
        }
        for gap in &self.gaps {
            let known = [GapClass::Excerpt, GapClass::Raw]
                .iter()
                .any(|c| gap_class_text(*c) == gap.class)
                && [
                    GapReason::LaunchCap,
                    GapReason::ProjectCap,
                    GapReason::RawDisabled,
                    GapReason::DiskPressure,
                ]
                .iter()
                .any(|r| gap_reason_text(*r) == gap.reason);
            if !known || gap.dropped_bytes == 0 || gap.dropped_chunks == 0 {
                return bad(format!("invalid gap {gap:?}"));
            }
        }
        Ok(())
    }
}

fn parse(json: &str) -> Result<Value> {
    serde_json::from_str(json).map_err(|e| Error::Capsule(format!("stored record: {e}")))
}

/// Replays one intent's events through the core machine and checks that it
/// reaches the recorded state.
fn replay(intent: &CapsuleIntent) -> Result<()> {
    let bad = |detail: String| Error::Capsule(format!("{}: {detail}", intent.op_id));
    let target = codec::decode_target(&intent.target.to_string()).map_err(bad)?;
    let mut current = Intent::new(
        OpId::new(intent.op_id.as_str()),
        target,
        intent.supersedes.as_deref().map(OpId::new),
    );
    for (index, record) in intent.events.iter().enumerate() {
        let expected = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
        if record.seq != expected {
            return Err(bad(format!(
                "event {} where {expected} was expected",
                record.seq
            )));
        }
        let event = codec::decode_event(&record.event.to_string()).map_err(bad)?;
        current = current
            .apply(&event)
            .map_err(|refusal| bad(format!("event {expected} refused: {refusal:?}")))?;
    }
    if current.why().state != intent.state {
        return Err(bad(format!(
            "replays to {}, capsule says {}",
            current.why().state,
            intent.state
        )));
    }
    Ok(())
}
