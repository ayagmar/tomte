//! The engine's recording API (ADR-0001 §5): sanitized excerpts, opt-in raw
//! records, sealed replay capsules, and the storage guard run before writes.
//!
//! Every write asks `tomte_core::record::admit_write` once: under disk
//! pressure a ref mutation or a capsule seal is refused with
//! [`Error::DiskPressure`] before anything is written, a recording shrinks
//! to its gap marker, and startup recovery still runs. Over the WAL target
//! the store is checkpointed first; the next write then truncates the WAL
//! to the target.

use std::path::Path;

use tomte_core::ids::LaunchId;
use tomte_core::record::{
    self, GapClass, GapReason, Pressure, RawKind, RawRecording, Redacted, WriteAdmission, WriteKind,
};

use crate::capsule::{Capsule, Subject};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::ids::now_ms;
use crate::store::{Checkpoint, Excerpt, GapRecord, RawRecord, Recorded};

/// The measured state of the state volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageStatus {
    /// WAL file size.
    pub wal_bytes: u64,
    /// Bytes available on the state volume.
    pub free_bytes: u64,
    /// What the limits make of them.
    pub pressure: Pressure,
}

/// A sealed capsule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedCapsule {
    /// Its row id.
    pub id: u64,
    /// The capsule.
    pub capsule: Capsule,
    /// Its canonical JSON.
    pub json: String,
}

impl Engine {
    /// Redacts `text` as one complete chunk and records it. Streams use an
    /// [`record::ExcerptSanitizer`] and [`Self::record_redacted`].
    pub fn record_excerpt(&mut self, launch: &LaunchId, text: &str) -> Result<Recorded> {
        self.record_redacted(launch, &record::redact(text))
    }

    /// Stores what the excerpt caps allow of a redacted excerpt; the rest
    /// becomes a gap marker.
    pub fn record_redacted(&mut self, launch: &LaunchId, excerpt: &Redacted) -> Result<Recorded> {
        let now = now_ms();
        match self.admit(WriteKind::Recording)? {
            WriteAdmission::Write => self.store.record_excerpt(launch, excerpt, now),
            WriteAdmission::GapOnly | WriteAdmission::Refuse => self.store.record_dropped(
                launch,
                GapClass::Excerpt,
                excerpt.text().len(),
                GapReason::DiskPressure,
                now,
            ),
        }
    }

    /// Records a raw prompt or PTY chunk under the configured raw policy:
    /// disabled, only a `raw_disabled` gap marker is written.
    pub fn record_raw(
        &mut self,
        launch: &LaunchId,
        kind: RawKind,
        data: &[u8],
    ) -> Result<Recorded> {
        let now = now_ms();
        let admission = self.admit(WriteKind::Recording)?;
        match (self.config.raw_recording, admission) {
            (RawRecording::Disabled, _) | (RawRecording::Enabled, WriteAdmission::Write) => {
                self.store.record_raw(launch, kind, data, now)
            }
            (RawRecording::Enabled, WriteAdmission::GapOnly | WriteAdmission::Refuse) => {
                self.store.record_dropped(
                    launch,
                    GapClass::Raw,
                    data.len(),
                    GapReason::DiskPressure,
                    now,
                )
            }
        }
    }

    /// The stored excerpts of `launch`.
    pub fn excerpts(&self, launch: &LaunchId) -> Result<Vec<Excerpt>> {
        self.store.excerpts(launch)
    }

    /// The stored raw records of `launch`.
    pub fn raw_records(&self, launch: &LaunchId) -> Result<Vec<RawRecord>> {
        self.store.raw_records(launch)
    }

    /// The gap markers of `launch`.
    pub fn gaps(&self, launch: &LaunchId) -> Result<Vec<GapRecord>> {
        self.store.gaps(launch)
    }

    /// Builds, round-trips and stores the capsule of `subject`. Sealing the
    /// same facts again returns the same row.
    pub fn seal_capsule(&mut self, subject: &Subject) -> Result<SealedCapsule> {
        self.require_admitted(WriteKind::CapsuleSeal)?;
        let capsule = Capsule::build(&self.store, subject)?;
        let json = capsule.to_json()?;
        if Capsule::from_json(&json)? != capsule {
            return Err(Error::Capsule("does not round-trip".into()));
        }
        let id = self.store.insert_capsule(&capsule, now_ms())?;
        Ok(SealedCapsule { id, capsule, json })
    }

    /// Loads and validates sealed capsule `id` against the stored data.
    pub fn capsule(&self, id: u64) -> Result<SealedCapsule> {
        let (capsule, json) = self
            .store
            .capsule(id)?
            .ok_or_else(|| Error::NotFound(format!("capsule {id}")))?;
        Ok(SealedCapsule { id, capsule, json })
    }

    /// Measures the WAL and the state volume.
    pub fn storage_status(&self) -> Result<StorageStatus> {
        let wal_bytes = self.store.wal_bytes()?;
        let free_bytes = free_bytes(&self.config.home)?;
        Ok(StorageStatus {
            wal_bytes,
            free_bytes,
            pressure: record::assess(self.config.storage, wal_bytes, free_bytes),
        })
    }

    /// Measures, checkpoints when the WAL is over its target, and returns
    /// what [`record::admit_write`] allows for `kind`. An incomplete
    /// checkpoint (a reader on an older snapshot) is retried on the next
    /// write; until then the WAL may stay above its target.
    pub(crate) fn admit(&self, kind: WriteKind) -> Result<WriteAdmission> {
        let pressure = self.storage_status()?.pressure;
        if pressure == Pressure::WalOverTarget {
            let _: Checkpoint = self.store.checkpoint()?;
        }
        Ok(record::admit_write(pressure, kind))
    }

    /// [`Self::admit`], failing with [`Error::DiskPressure`] unless the
    /// write may go ahead in full.
    pub(crate) fn require_admitted(&self, kind: WriteKind) -> Result<()> {
        match self.admit(kind)? {
            WriteAdmission::Write => Ok(()),
            WriteAdmission::GapOnly | WriteAdmission::Refuse => Err(Error::DiskPressure {
                path: self.config.home.clone(),
                free_bytes: free_bytes(&self.config.home)?,
                floor_bytes: self.config.storage.free_floor_bytes,
            }),
        }
    }
}

pub(crate) fn free_bytes(dir: &Path) -> Result<u64> {
    let stat = rustix::fs::statvfs(dir).map_err(|e| Error::Io {
        path: dir.to_path_buf(),
        source: e.into(),
    })?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}
