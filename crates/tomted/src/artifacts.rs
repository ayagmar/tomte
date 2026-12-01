//! Per-Launch artifacts. A name is never reused, even when staging a later
//! file in the pair fails. Only registration makes a staged pair active.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use rusqlite::{Transaction, params};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use tomte_core::ids::{Generation, LaunchId};
use tomte_core::launch::Launch;

use crate::error::{Error, Result};

/// Basenames under the Launch's private socket directory.
#[derive(Debug, PartialEq, Eq)]
pub struct ArtifactNames {
    /// Read-only task input.
    pub brief: String,
    /// The only writable file below `/run/tomte`.
    pub report: String,
}

impl ArtifactNames {
    /// Names for one immutable Launch identity. The manifest validates the
    /// id before it can be used in a filesystem operation.
    pub fn new(launch: &LaunchId, generation: Generation) -> Self {
        let prefix = format!("launch-{launch}-g{}", generation.0);
        Self {
            brief: format!("{prefix}-brief.md"),
            report: format!("{prefix}-report.md"),
        }
    }

    pub(crate) fn stage(&self, dir: &Path, brief: &[u8]) -> io::Result<()> {
        stage_file(dir, &self.brief, brief)?;
        stage_file(dir, &self.report, b"")?;
        // Persist the names of the freshly created sock, Launch root and
        // launches directory as well as the files inside sock before SQLite
        // may publish their reference.
        for parent in dir.ancestors().take(4) {
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    }
}

fn stage_file(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!(".{name}.tmp"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        renameat_with(CWD, &tmp, CWD, dir.join(name), RenameFlags::NOREPLACE)?;
        Ok(())
    })();
    if result.is_err() {
        fs::remove_file(&tmp)?;
    }
    result
}

/// Called inside the same transaction that registers the Launch and reserves
/// its permits. Non-terminal scopes and failures without proof of absence
/// both block replacement, even across daemon restarts.
pub(crate) fn publish(
    tx: &Transaction<'_>,
    launch: &Launch,
    role: tomte_core::evidence::ReviewRole,
) -> Result<()> {
    let generation = i64::try_from(launch.generation().0)
        .map_err(|_| Error::Invalid("artifact generation out of range".into()))?;
    let blocked: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM launches l WHERE attempt_id=?1 AND launch_id!=?2 AND
         NOT EXISTS(SELECT 1 FROM review_seats peer JOIN review_seats me USING(attempt_id,epoch) WHERE me.launch_id=?2 AND peer.launch_id=l.launch_id AND ?4 AND l.generation=?3) AND
         (generation >= ?3 OR terminal=0 OR NOT EXISTS(
            SELECT 1 FROM confirmed_launch_absence a WHERE a.launch_id=l.launch_id)))",
        params![launch.attempt().as_str(), launch.id().as_str(), generation, role==tomte_core::evidence::ReviewRole::Reviewer],
        |r| r.get(0),
    )?;
    if blocked {
        return Err(Error::Admission(
            "obsolete launch has not drained or generation is not newer".into(),
        ));
    }
    let role = match role {
        tomte_core::evidence::ReviewRole::Reviewer => "reviewer",
        tomte_core::evidence::ReviewRole::Builder => "builder",
    };
    tx.execute("INSERT INTO active_launch_artifacts(attempt_id, launch_id, generation, role) VALUES (?1,?2,?3,?4)
                ON CONFLICT(attempt_id) DO UPDATE SET launch_id=excluded.launch_id, generation=excluded.generation, role=excluded.role",
                params![launch.attempt().as_str(), launch.id().as_str(), generation, role])?;
    Ok(())
}
