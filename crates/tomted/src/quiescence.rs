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
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tomte_core::ids::{OpId, Quiescence};

use crate::error::{Result, io_at};

/// How often a busy lock is retried while waiting.
const RETRY: Duration = Duration::from_millis(20);

/// What spawning a particular push established. A missing row is neither
/// variant: an old daemon or a crash may have left a running group behind.
#[derive(Debug, Clone)]
pub enum PushChild {
    NotSpawned,
    Group {
        boot_id: String,
        pid_namespace: i64,
        pgid: u32,
    },
}

/// Upper bound on the boot in which this push could have started. For a
/// legacy push this is the migration boot, not a claimed spawn time.
#[derive(Debug)]
pub struct BootWitness {
    pub(crate) machine: String,
    pub(crate) boot: String,
}

const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

fn read_id(path: &str) -> Result<String> {
    let path = Path::new(path);
    Ok(fs::read_to_string(path)
        .map_err(io_at(path))?
        .trim()
        .to_owned())
}

impl BootWitness {
    pub(crate) fn current() -> Result<Self> {
        let witness = Self {
            machine: read_id("/etc/machine-id")?,
            boot: read_id(BOOT_ID)?,
        };
        if !witness.valid() {
            return Err(crate::Error::Invalid(
                "missing or invalid machine or boot identity".into(),
            ));
        }
        Ok(witness)
    }

    fn valid(&self) -> bool {
        self.machine.len() == 32
            && lower_hex(&self.machine)
            && self.machine.bytes().any(|b| b != b'0')
            && valid_boot_id(&self.boot)
    }
}
fn lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub(crate) fn valid_boot_id(id: &str) -> bool {
    id.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && id.split('-').all(lower_hex)
        && id.bytes().any(|b| b != b'0' && b != b'-')
}

#[derive(Debug, Default)]
pub struct PushProof {
    pub child: Option<PushChild>,
    pub(crate) witness: Option<BootWitness>,
}

fn host_identity() -> Result<(String, i64)> {
    let ns = Path::new("/proc/self/ns/pid");
    Ok((
        read_id(BOOT_ID)?,
        i64::try_from(fs::metadata(ns).map_err(io_at(ns))?.ino())
            .map_err(|_| crate::Error::Invalid("PID namespace inode out of range".into()))?,
    ))
}

impl PushChild {
    pub(crate) fn spawned(pgid: u32) -> Result<Self> {
        let (boot_id, pid_namespace) = host_identity()?;
        Ok(Self::Group {
            boot_id,
            pid_namespace,
            pgid,
        })
    }
}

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

    /// A free lock is necessary but not sufficient: a descendant may close
    /// stdin. Never interpret ESRCH from a different PID namespace or boot.
    pub fn probe_push(&self, op: &OpId, proof: PushProof, wait: Duration) -> Result<Quiescence> {
        let start = Instant::now();
        if self.probe(op, wait)? == Quiescence::NotConfirmed {
            return Ok(Quiescence::NotConfirmed);
        }
        if let Some(witness) = proof.witness {
            let now = BootWitness::current()?;
            if !witness.valid() || witness.machine != now.machine {
                return Ok(Quiescence::NotConfirmed);
            }
            if witness.boot != now.boot {
                return Ok(Quiescence::Confirmed);
            }
        }
        let Some(child) = proof.child else {
            return Ok(Quiescence::NotConfirmed);
        };
        if let PushChild::Group {
            boot_id,
            pid_namespace,
            pgid,
        } = child
        {
            if host_identity()? != (boot_id, pid_namespace) {
                return Ok(Quiescence::NotConfirmed);
            }
            while !crate::trusted::group_gone(pgid) {
                if start.elapsed() >= wait {
                    return Ok(Quiescence::NotConfirmed);
                }
                std::thread::sleep(RETRY);
            }
        }
        Ok(Quiescence::Confirmed)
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
