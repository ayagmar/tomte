//! The engine's recording API (ADR-0001 §5): sanitized excerpts, opt-in raw
//! records, sealed replay capsules, and the storage-pressure guard run
//! before writes.
//!
//! Under disk pressure a ref mutation or a capsule seal is refused with
//! [`Error::DiskPressure`] before anything is written, and a recording
//! becomes a `disk_pressure` gap marker. Over the WAL target the store is
//! checkpointed first; the next write then truncates the WAL to the target.

use std::path::Path;

use tomte_core::ids::LaunchId;
use tomte_core::record::{self, GapReason, Pressure, RawKind, RawRecording};

use crate::capsule::{CAPSULE_SCHEMA_VERSION, Capsule, Subject};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::ids::now_ms;
use crate::store::{Excerpt, GapClass, GapRecord, RawRecord, Recorded, guard_structured};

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
    /// Redacts `text` and stores what the excerpt caps allow; the rest
    /// becomes a gap marker.
    pub fn record_excerpt(&mut self, launch: &LaunchId, text: &str) -> Result<Recorded> {
        check_launch(launch)?;
        let sanitized = record::redact(text);
        if self.guard_storage()? == Pressure::DiskLow {
            return self.store.record_dropped(
                launch,
                GapClass::Excerpt,
                sanitized.text.len(),
                GapReason::DiskPressure,
                now_ms(),
            );
        }
        self.store.record_excerpt(launch, &sanitized, now_ms())
    }

    /// Stores a raw prompt or PTY chunk if raw recording is enabled, up to
    /// its cap; otherwise records a gap marker.
    pub fn record_raw(
        &mut self,
        launch: &LaunchId,
        kind: RawKind,
        data: &[u8],
    ) -> Result<Recorded> {
        check_launch(launch)?;
        let policy = self.config.raw_recording;
        if policy == RawRecording::Enabled && self.guard_storage()? == Pressure::DiskLow {
            return self.store.record_dropped(
                launch,
                GapClass::Raw,
                data.len(),
                GapReason::DiskPressure,
                now_ms(),
            );
        }
        self.store.record_raw(launch, kind, data, policy, now_ms())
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
        self.require_disk()?;
        let capsule = Capsule::build(&self.store, subject)?;
        let json = capsule.to_json()?;
        if Capsule::from_json(&json)? != capsule {
            return Err(Error::Capsule("does not round-trip".into()));
        }
        let id =
            self.store
                .insert_capsule(&subject.key(), CAPSULE_SCHEMA_VERSION, &json, now_ms())?;
        Ok(SealedCapsule { id, capsule, json })
    }

    /// Loads and validates sealed capsule `id`, checking that every excerpt
    /// it references is still stored at the recorded size.
    pub fn capsule(&self, id: u64) -> Result<SealedCapsule> {
        let (subject, json) = self
            .store
            .capsule_body(id)?
            .ok_or_else(|| Error::NotFound(format!("capsule {id}")))?;
        let capsule = Capsule::from_json(&json)?;
        if capsule.subject.key() != subject {
            return Err(Error::Capsule(format!(
                "capsule {id} is filed under {subject}"
            )));
        }
        if let Subject::Launch { launch_id } = &capsule.subject {
            let stored = self
                .store
                .excerpt_sizes(&LaunchId::new(launch_id.as_str()))?;
            if let Some(missing) = capsule
                .excerpts
                .iter()
                .find(|r| !stored.contains(&(r.seq, r.bytes, r.redactions)))
            {
                return Err(Error::Capsule(format!(
                    "capsule {id} references excerpt {} that is not stored",
                    missing.seq
                )));
            }
        }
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

    /// Checkpoints when the WAL is over its target, and reports the pressure.
    pub(crate) fn guard_storage(&self) -> Result<Pressure> {
        let pressure = self.storage_status()?.pressure;
        if pressure == Pressure::WalOverTarget {
            self.store.checkpoint()?;
        }
        Ok(pressure)
    }

    /// Refuses a write that must not be dropped while the disk is low.
    pub(crate) fn require_disk(&self) -> Result<()> {
        if self.guard_storage()? != Pressure::DiskLow {
            return Ok(());
        }
        Err(Error::DiskPressure {
            path: self.config.home.clone(),
            free_bytes: free_bytes(&self.config.home)?,
            floor_bytes: self.config.storage.free_floor_bytes,
        })
    }
}

/// A Launch id ends up in gap markers and capsules, so it is structured text.
fn check_launch(launch: &LaunchId) -> Result<()> {
    let json = serde_json::to_string(launch.as_str())
        .map_err(|e| Error::Invalid(format!("launch id: {e}")))?;
    guard_structured("launch id", &json)?;
    if launch.as_str().is_empty() || launch.as_str().contains('\n') {
        return Err(Error::Invalid(format!("invalid launch id {launch:?}")));
    }
    Ok(())
}

fn free_bytes(dir: &Path) -> Result<u64> {
    let stat = rustix::fs::statvfs(dir).map_err(|e| Error::Io {
        path: dir.to_path_buf(),
        source: e.into(),
    })?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}
