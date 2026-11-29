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

use crate::engine::{Config, DB_FILE, Engine, take_writer_lock};
use crate::error::{Error, Result, io_at};
use crate::git::Git;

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
    /// Writes a backup into `dest`, which must not exist yet.
    pub fn backup(&self, dest: &Path) -> Result<BackupSummary> {
        if dest.exists() {
            return Err(Error::Backup(format!(
                "backup destination {} already exists",
                dest.display()
            )));
        }
        fs::create_dir_all(dest).map_err(io_at(dest))?;
        self.store.checkpoint()?;
        self.store.backup_to(&dest.join(DB_FILE))?;
        let refs = self.git.list_refs(REF_ROOT)?;
        let bundle = if refs.is_empty() {
            None
        } else {
            let names: Vec<_> = refs.iter().map(|(name, _)| name.clone()).collect();
            self.git.bundle_create(&dest.join(BUNDLE), &names)?;
            Some(BUNDLE.to_owned())
        };
        let manifest = Manifest {
            format: FORMAT,
            tomte_version: tomte_core::VERSION.to_owned(),
            database: DB_FILE.to_owned(),
            bundle,
            refs: refs
                .iter()
                .map(|(name, oid)| ManifestRef {
                    name: name.to_string(),
                    oid: oid.to_string(),
                })
                .collect(),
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

    /// Restores the backup in `src` into an empty state home and a
    /// repository without `refs/tomte/*`, then opens the engine (which
    /// reconciles) and checks every task projection against its ref.
    pub fn restore(config: Config, src: &Path) -> Result<(Self, BackupSummary)> {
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
        let writer = take_writer_lock(&config.home)?;
        let db = config.home.join(DB_FILE);
        if db.exists() {
            return Err(Error::Backup(format!(
                "state home {} already has a database",
                config.home.display()
            )));
        }
        let git = Git::open(&config.repo)?;
        if !git.list_refs(REF_ROOT)?.is_empty() {
            return Err(Error::Backup(format!(
                "repository {} already has {REF_ROOT}* refs",
                config.repo.display()
            )));
        }
        if let Some(bundle) = &manifest.bundle {
            git.bundle_fetch(&src.join(bundle))?;
        }
        let restored: Vec<ManifestRef> = git
            .list_refs(REF_ROOT)?
            .iter()
            .map(|(name, oid)| ManifestRef {
                name: name.to_string(),
                oid: oid.to_string(),
            })
            .collect();
        let mut expected = manifest.refs.clone();
        expected.sort_by(|a, b| a.name.cmp(&b.name));
        if restored != expected {
            return Err(Error::Backup(
                "restored refs do not match the backup manifest".into(),
            ));
        }
        let source_db = src.join(&manifest.database);
        fs::copy(&source_db, &db).map_err(io_at(&source_db))?;
        let engine = Self::open_locked(config, writer, true)?;
        let mismatches = engine.projection_mismatches()?;
        if !mismatches.is_empty() {
            return Err(Error::Backup(format!(
                "restored projection does not match the refs: {}",
                mismatches.join("; ")
            )));
        }
        Ok((
            engine,
            BackupSummary {
                refs: manifest.refs.len(),
            },
        ))
    }
}
