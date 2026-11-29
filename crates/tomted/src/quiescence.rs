//! Quiescence of local mutation subprocesses (ADR-0001 §4, scenario 2).
//!
//! Before spawning a Git CAS, `tomted` creates `<home>/ops/<op_id>.lock` and
//! takes an exclusive `flock` on it, then hands that open file to the child
//! as its stdin. The lock belongs to the open file description, so it stays
//! held while the child lives, even if `tomted` is killed. After a restart,
//! the child is confirmed gone exactly when the lock can be taken again. A
//! missing lock file means no child was ever spawned for the op.
//!
//! Nothing else may open these files, and a process that inherits the child's
//! stdin keeps the op unquiescent, which errs on the safe side.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tomte_core::ids::{OpId, Quiescence};

use crate::error::{Result, io_at};

/// How often a busy lock is retried while waiting.
const RETRY: Duration = Duration::from_millis(20);

/// The per-op lock directory.
#[derive(Debug, Clone)]
pub struct OpLocks {
    dir: PathBuf,
}

impl OpLocks {
    /// The locks under `dir`, created if missing.
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir).map_err(io_at(dir))?;
        Ok(Self {
            dir: dir.to_path_buf(),
        })
    }

    fn path(&self, op: &OpId) -> PathBuf {
        self.dir.join(format!("{op}.lock"))
    }

    /// Creates and exclusively locks the op's lock file. Pass a clone to the
    /// child's stdin before spawning it.
    pub fn acquire(&self, op: &OpId) -> Result<File> {
        acquire_file(&self.path(op))
    }

    /// Whether every process holding the op's lock has exited, waiting up to
    /// `wait` for it to be released.
    pub fn probe(&self, op: &OpId, wait: Duration) -> Result<Quiescence> {
        probe_file(&self.path(op), wait)
    }

    /// Removes the op's lock file once its intent is settled.
    pub fn release(&self, op: &OpId) -> Result<()> {
        let path = self.path(op);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_at(&path)(e)),
        }
    }

    /// The op ids that have a lock file.
    pub fn list(&self) -> Result<Vec<OpId>> {
        let mut ops = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(io_at(&self.dir))? {
            let entry = entry.map_err(io_at(&self.dir))?;
            if let Some(op) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(".lock"))
            {
                ops.push(OpId::new(op)?);
            }
        }
        ops.sort();
        Ok(ops)
    }
}

/// Creates and exclusively locks the lock file at `path`; hand a clone to a
/// child's stdin to make the lock live as long as the child.
pub fn acquire_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(io_at(path))?;
    file.lock().map_err(io_at(path))?;
    Ok(file)
}

/// Whether every process holding the lock at `path` has exited, waiting up to
/// `wait`. A missing file means no child was ever given it.
pub fn probe_file(path: &Path, wait: Duration) -> Result<Quiescence> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Quiescence::Confirmed),
        Err(e) => return Err(io_at(path)(e)),
    };
    let deadline = Instant::now().checked_add(wait);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Quiescence::Confirmed),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(io_at(path)(e)),
        }
        if deadline.is_none_or(|d| Instant::now() >= d) {
            return Ok(Quiescence::NotConfirmed);
        }
        std::thread::sleep(RETRY);
    }
}

/// Like [`acquire_file`], but returns `None` instead of waiting when another
/// process (a surviving child) holds the lock.
pub fn try_acquire_file(path: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(io_at(path))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(io_at(path)(e)),
    }
}
