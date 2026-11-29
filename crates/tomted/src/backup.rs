//! `tomte backup` / `tomte restore` (ADR-0001 §3).
//!
//! A backup directory holds a consistent SQLite online backup (`tomte.db`),
//! a Git bundle of every `refs/tomte/*` ref and the objects they reach
//! (`refs.bundle`, absent when there are no refs), and `backup.json`, which
//! lists the refs. The writer lock is held throughout, so the database and
//! the refs are captured with no mutation in between. Staging pins of
//! unsettled intents are included, so a restored intent still has its
//! `expected_new` commit.

use std::fs::{self, File};
use std::io::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use tomte_core::ids::{Oid, RefName};

use crate::engine::{Config, DB_FILE, Engine, RESTORE_MARKER, claim_repo, take_locks};
use crate::error::{Error, Result, io_at};
use crate::store::Store;

const MANIFEST: &str = "backup.json";
const BUNDLE: &str = "refs.bundle";
const FORMAT: u32 = 1;
const REF_ROOT: &str = "refs/tomte/";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    tomte_version: String,
    database: String,
    bundle: Option<String>,
    refs: Vec<ManifestRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestRef {
    name: String,
    oid: String,
}

/// What a backup or restore captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupSummary {
    /// `refs/tomte/*` refs in the bundle.
    pub refs: usize,
}

impl Engine {
    /// Writes a backup into `dest`, which must not exist yet. Refused while a
    /// mutation child may still move a ref, or while a task projection does
    /// not match its ref.
    pub fn backup(&self, dest: &Path) -> Result<BackupSummary> {
        let dest = std::path::absolute(dest).map_err(io_at(dest))?;
        self.require_quiescent("back up")?;
        // One ref snapshot: the projection is checked against it, the bundle
        // must carry exactly it, and the refs must still equal it afterwards.
        let refs = self.git.list_refs(REF_ROOT)?;
        let mismatches = self.mismatches_against(&refs)?;
        if !mismatches.is_empty() {
            return Err(Error::Backup(format!(
                "task projection does not match the refs ({}); run `tomte tasks reindex` first",
                mismatches.join("; ")
            )));
        }
        if dest.exists() {
            return Err(Error::Backup(format!(
                "backup destination {} already exists",
                dest.display()
            )));
        }
        fs::create_dir_all(&dest).map_err(io_at(&dest))?;
        self.store.checkpoint()?;
        self.store.backup_to(&dest.join(DB_FILE))?;
        let changed = || {
            Error::Backup(format!(
                "refs changed while backing up; {} is incomplete, remove it and retry",
                dest.display()
            ))
        };
        let bundle = if refs.is_empty() {
            if !self.git.list_refs(REF_ROOT)?.is_empty() {
                return Err(changed());
            }
            None
        } else {
            let names: Vec<_> = refs.iter().map(|(name, _)| name.clone()).collect();
            let path = dest.join(BUNDLE);
            self.git.bundle_create(&path, &names)?;
            // The bundle names refs, not objects: check it captured exactly
            // the values the manifest records.
            if self.git.bundle_heads(&path)? != refs || self.git.list_refs(REF_ROOT)? != refs {
                return Err(changed());
            }
            Some(BUNDLE.to_owned())
        };
        let manifest = Manifest {
            format: FORMAT,
            tomte_version: tomte_core::VERSION.to_owned(),
            database: DB_FILE.to_owned(),
            bundle,
            refs: refs.iter().map(manifest_ref).collect(),
        };
        let path = dest.join(MANIFEST);
        let json = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| Error::Backup(format!("cannot encode manifest: {e}")))?;
        let mut file = File::create(&path).map_err(io_at(&path))?;
        file.write_all(&json)
            .and_then(|()| file.sync_all())
            .map_err(io_at(&path))?;
        Ok(BackupSummary { refs: refs.len() })
    }

    /// Restores the backup in `src` into a state home without a database and
    /// a repository without `refs/tomte/*`, then opens the engine (which
    /// reconciles) and checks every task projection against its ref.
    ///
    /// The backup is validated before anything is written. A marker in the
    /// home covers the window between fetching the refs and installing the
    /// database: until it is gone a normal open is refused, and rerunning
    /// the restore resumes when the repository holds exactly the backed-up
    /// refs.
    pub fn restore(config: Config, src: &Path) -> Result<(Self, BackupSummary)> {
        let src = std::path::absolute(src).map_err(io_at(src))?;
        let manifest_path = src.join(MANIFEST);
        let raw = fs::read(&manifest_path).map_err(io_at(&manifest_path))?;
        let manifest: Manifest = serde_json::from_slice(&raw)
            .map_err(|e| Error::Backup(format!("invalid backup manifest: {e}")))?;
        if manifest.format != FORMAT {
            return Err(Error::Backup(format!(
                "backup format {} is not supported (expected {FORMAT})",
                manifest.format
            )));
        }
        let mut expected = manifest.refs.clone();
        expected.sort_by(|a, b| a.name.cmp(&b.name));

        let locks = take_locks(&config)?;
        let db = config.home.join(DB_FILE);
        let marker = config.home.join(RESTORE_MARKER);
        let resuming = marker.exists();
        if db.exists() && !resuming {
            return Err(Error::Backup(format!(
                "state home {} already has a database",
                config.home.display()
            )));
        }

        // Validate the bundle and the database before touching the targets.
        let bundle = manifest.bundle.as_ref().map(|b| src.join(b));
        if let Some(bundle) = &bundle {
            let heads: Vec<_> = locks
                .git
                .bundle_heads(bundle)?
                .iter()
                .map(manifest_ref)
                .collect();
            if heads != expected {
                return Err(Error::Backup(
                    "bundle refs do not match the backup manifest".into(),
                ));
            }
        } else if !expected.is_empty() {
            return Err(Error::Backup(
                "backup manifest lists refs but has no bundle".into(),
            ));
        }
        let staged = config.home.join(format!("{DB_FILE}.restoring"));
        if !db.exists() {
            let source_db = src.join(&manifest.database);
            fs::copy(&source_db, &staged).map_err(io_at(&source_db))?;
            // Opening checks the schema version and applies the durability
            // settings; a newer or corrupt database fails here.
            drop(Store::open(&staged)?);
        }

        let present: Vec<_> = locks
            .git
            .list_refs(REF_ROOT)?
            .iter()
            .map(manifest_ref)
            .collect();
        // A resumed restore may find some refs already fetched, each at its
        // backed-up value; anything else is not ours to overwrite.
        let partial = present.iter().all(|r| expected.contains(r));
        if !present.is_empty() && !(resuming && partial) {
            return Err(Error::Backup(format!(
                "repository {} already has {REF_ROOT}* refs",
                config.repo.display()
            )));
        }
        // Claim the repository before its refs change, so no other home can
        // open it while the restore is incomplete.
        claim_repo(&locks.git.common_dir()?, &config.home, true)?;
        File::create(&marker)
            .and_then(|f| f.sync_all())
            .map_err(io_at(&marker))?;
        if present != expected
            && let Some(bundle) = &bundle
        {
            locks.git.bundle_fetch(bundle)?;
        }
        let restored: Vec<_> = locks
            .git
            .list_refs(REF_ROOT)?
            .iter()
            .map(manifest_ref)
            .collect();
        if restored != expected {
            return Err(Error::Backup(
                "restored refs do not match the backup manifest".into(),
            ));
        }
        if !db.exists() {
            fs::rename(&staged, &db).map_err(io_at(&db))?;
        }

        // Rebinding and reconciling run with the marker still present, so a
        // crash here is resumed by rerunning the restore.
        let engine = Self::open_locked(config, locks, true)?;
        let mismatches = engine.projection_mismatches()?;
        if !mismatches.is_empty() {
            return Err(Error::Backup(format!(
                "restored projection does not match the refs: {}",
                mismatches.join("; ")
            )));
        }
        fs::remove_file(&marker).map_err(io_at(&marker))?;
        Ok((
            engine,
            BackupSummary {
                refs: manifest.refs.len(),
            },
        ))
    }
}

fn manifest_ref((name, oid): &(RefName, Oid)) -> ManifestRef {
    ManifestRef {
        name: name.to_string(),
        oid: oid.to_string(),
    }
}
