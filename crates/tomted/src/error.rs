//! The one error type of the `tomted` engine.

use std::io;
use std::path::{Path, PathBuf};

use tomte_core::ids::OpId;

/// Everything the engine can refuse or fail on.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Another process holds the single-writer lock on the state home.
    #[error("another tomted process holds the writer lock on {0}")]
    WriterBusy(PathBuf),
    /// A filesystem operation failed.
    #[error("{path}: {source}")]
    Io {
        /// The path operated on.
        path: PathBuf,
        /// The OS error.
        source: io::Error,
    },
    /// SQLite failed.
    #[error("state database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// A Git subprocess failed.
    #[error("git {args}: {detail}")]
    Git {
        /// The Git arguments, without the fixed `-C`/`-c` prefix.
        args: String,
        /// Exit status and stderr.
        detail: String,
    },
    /// The repository path is not a Git repository.
    #[error("{0} is not a Git repository")]
    NotARepo(PathBuf),
    /// The state database was written by a newer `tomted`.
    #[error(
        "state database schema version {found} is newer than this tomted supports ({supported})"
    )]
    NewerSchema {
        /// The database's `user_version`.
        found: i64,
        /// The newest version this build migrates to.
        supported: i64,
    },
    /// The state home is bound to another repository.
    #[error("state home is bound to repository {bound}, not {given}")]
    RepoMismatch {
        /// The repository recorded in the state database.
        bound: String,
        /// The repository given now.
        given: String,
    },
    /// The repository is owned by another state home.
    #[error("repository is owned by state home {owner}; use that home, or remove {} if that home is gone", marker.display())]
    RepoOwned {
        /// The owning home.
        owner: String,
        /// The ownership record.
        marker: PathBuf,
    },
    /// A journaled intent no longer replays through the core machine.
    #[error("journal of {op} is corrupt: {detail}")]
    CorruptJournal {
        /// The intent.
        op: OpId,
        /// What failed.
        detail: String,
    },
    /// A task ref does not hold a valid operation log.
    #[error("task ref {ref_name} is corrupt: {detail}")]
    CorruptTask {
        /// The ref.
        ref_name: String,
        /// What failed.
        detail: String,
    },
    /// The ref already has an unresolved intent (per-ref serialization).
    #[error("{ref_name} has unresolved intent {op}; see `tomte why {op}`")]
    RefBusy {
        /// The ref.
        ref_name: String,
        /// The unresolved intent.
        op: OpId,
    },
    /// The core journal admission rule refused the intent.
    #[error("intent refused by journal admission: {0}")]
    Admission(String),
    /// No such task, alias or intent.
    #[error("{0} not found")]
    NotFound(String),
    /// The request is malformed.
    #[error("{0}")]
    Invalid(String),
    /// A backup or restore precondition failed.
    #[error("{0}")]
    Backup(String),
    /// A structured record would carry raw content (ADR-0001 §5 class 1).
    #[error("refusing to store {what} in a structured record: {reason:?}")]
    RawContent {
        /// The value refused.
        what: String,
        /// What it looked like.
        reason: tomte_core::record::RawContent,
    },
    /// The state volume is below its free-space floor (ADR-0001 §5).
    #[error(
        "state volume {} has {free_bytes} bytes free, below the {floor_bytes}-byte floor; free space and retry", path.display()
    )]
    DiskPressure {
        /// The state home.
        path: PathBuf,
        /// Free bytes available to Tomte.
        free_bytes: u64,
        /// The floor.
        floor_bytes: u64,
    },
    /// A replay capsule failed validation.
    #[error("replay capsule: {0}")]
    Capsule(String),
}

impl From<tomte_core::ids::InvalidId> for Error {
    fn from(e: tomte_core::ids::InvalidId) -> Self {
        Self::Invalid(format!("invalid identifier: {e:?}"))
    }
}

/// Engine result.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Attaches `path` to an I/O error.
pub(crate) fn io_at(path: &Path) -> impl FnOnce(io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_path_buf(),
        source,
    }
}
