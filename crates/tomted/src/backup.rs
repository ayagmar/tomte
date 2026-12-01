//! `tomte backup` / `tomte restore` (ADR-0001 §3).
//!
//! A backup directory holds a consistent SQLite online backup (`tomte.db`),
//! a Git bundle of every `refs/tomte/*` ref and the objects they reach
//! (`refs.bundle`, absent when there are no refs), and `backup.json`, which
//! lists the refs. The writer lock is held throughout, so the database and
//! the refs are captured with no mutation in between. Staging pins of
//! unsettled intents are included, so a restored intent still has its
//! `expected_new` commit.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use serde::{Deserialize, Serialize};

use tomte_core::ids::{Oid, RefName};

use crate::engine::{
    Config, DB_FILE, Engine, RESTORE_FETCH_LOCK, RESTORE_MARKER, claim_repo, take_locks,
};
use crate::error::{Error, Result, io_at};
use crate::quiescence::try_acquire_file;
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
        // The backup holds the journal and excerpts: owner-only, like the
        // state home.
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(io_at(parent))?;
        }
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dest)
            .map_err(io_at(&dest))?;
        self.store.checkpoint()?;
        let db_path = dest.join(DB_FILE);
        self.store.backup_to(&db_path)?;
        owner_only(&db_path)?;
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
            owner_only(&path)?;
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
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(io_at(&path))?;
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
        let marker_path = config.home.join(RESTORE_MARKER);
        let common = locks.git.common_dir()?;
        // `take_locks` already refused while a previous fetch child holds it.
        let fetch_lock = common.join(RESTORE_FETCH_LOCK);
        let source_db = src.join(&manifest.database);
        let identity = RestoreMarker {
            format: FORMAT,
            manifest: locks.git.hash_file(&manifest_path)?.to_string(),
            database: locks.git.hash_file(&source_db)?.to_string(),
            repo: common.to_string_lossy().into_owned(),
            phase: Phase::Fetching,
        };
        let previous = read_marker(&marker_path)?;
        if let Some(previous) = &previous {
            if (&previous.manifest, &previous.database) != (&identity.manifest, &identity.database)
            {
                return Err(Error::Backup(format!(
                    "an interrupted restore of a different backup is in {}; rerun it with that backup",
                    config.home.display()
                )));
            }
            if previous.repo != identity.repo {
                return Err(Error::Backup(format!(
                    "an interrupted restore into repository {} is in {}; rerun it there",
                    previous.repo,
                    config.home.display()
                )));
            }
            if previous.phase == Phase::Installed && !db.exists() {
                return Err(Error::Backup(format!(
                    "restore marker says the database is installed, but {} is missing",
                    db.display()
                )));
            }
        } else if db.exists() {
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
            fs::copy(&source_db, &staged).map_err(io_at(&source_db))?;
            // Opening checks the schema version and applies the durability
            // settings; a newer or corrupt database fails here, and so does
            // any sealed capsule that no longer validates against the
            // backed-up journal and recordings. Nothing is installed then.
            let checked = Store::open(&staged).and_then(|store| store.verify_capsules());
            if let Err(e) = checked {
                let _ = fs::remove_file(&staged);
                return Err(e);
            }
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
        if !present.is_empty() && !(previous.is_some() && partial) {
            return Err(Error::Backup(format!(
                "repository {} already has {REF_ROOT}* refs",
                config.repo.display()
            )));
        }
        // Claim the repository before its refs change, so no other home can
        // open it while the restore is incomplete.
        claim_repo(&common, &config.home, true)?;
        if previous.is_none() {
            write_marker(&marker_path, &identity)?;
        }
        if present != expected
            && let Some(bundle) = &bundle
        {
            // Never wait here: a holder is a fetch child that outlived its
            // restore, which `take_locks` refuses; this only closes the race.
            let lock = try_acquire_file(&fetch_lock)?.ok_or_else(|| {
                Error::Backup(
                    "the interrupted restore's git fetch is still running; retry when it exits"
                        .into(),
                )
            })?;
            let child_stdin = lock.try_clone().map_err(io_at(&fetch_lock))?;
            locks.git.bundle_fetch(bundle, child_stdin)?;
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
        write_marker(
            &marker_path,
            &RestoreMarker {
                phase: Phase::Installed,
                ..identity
            },
        )?;

        // Rebinding and reconciling run with the marker still present, so a
        // crash here is resumed by rerunning the restore.
        let mut engine = Self::open_locked(config, locks, true)?;
        engine.store.fork_cursor_epoch()?;
        let mismatches = engine.projection_mismatches()?;
        if !mismatches.is_empty() {
            return Err(Error::Backup(format!(
                "restored projection does not match the refs: {}",
                mismatches.join("; ")
            )));
        }
        fs::remove_file(&marker_path).map_err(io_at(&marker_path))?;
        match fs::remove_file(&fetch_lock) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_at(&fetch_lock)(e)),
        }
        Ok((
            engine,
            BackupSummary {
                refs: manifest.refs.len(),
            },
        ))
    }
}

/// The restore in progress: which backup, into which repository, and how
/// far it got. A resume must match all of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreMarker {
    format: u32,
    /// Git blob id of the backup's `backup.json`.
    manifest: String,
    /// Git blob id of the backup's database file.
    database: String,
    /// The target repository's common Git directory.
    repo: String,
    phase: Phase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// Refs may be partly fetched; the database is not installed yet.
    Fetching,
    /// Refs fetched and database installed; reconciliation pending.
    Installed,
}

fn read_marker(path: &Path) -> Result<Option<RestoreMarker>> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_at(path)(e)),
    };
    let marker: RestoreMarker = serde_json::from_slice(&raw).map_err(|e| {
        Error::Backup(format!(
            "unreadable restore marker {}: {e}; inspect it before removing it",
            path.display()
        ))
    })?;
    if marker.format != FORMAT {
        return Err(Error::Backup(format!(
            "restore marker {} has format {}, expected {FORMAT}",
            path.display(),
            marker.format
        )));
    }
    Ok(Some(marker))
}

fn write_marker(path: &Path, marker: &RestoreMarker) -> Result<()> {
    let json = serde_json::to_vec_pretty(marker)
        .map_err(|e| Error::Backup(format!("cannot encode restore marker: {e}")))?;
    let tmp = path.with_extension("tmp");
    File::create(&tmp)
        .and_then(|mut f| {
            f.write_all(&json)?;
            f.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, path))
        .map_err(io_at(path))
}

fn manifest_ref((name, oid): &(RefName, Oid)) -> ManifestRef {
    ManifestRef {
        name: name.to_string(),
        oid: oid.to_string(),
    }
}

/// Makes a backup file readable by its owner only.
fn owner_only(path: &Path) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(io_at(path))
}
