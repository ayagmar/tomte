//! The owner control sockets and their one-line JSON protocol, shared by
//! `tomted serve` and the `tomte` CLI.
//!
//! Both sockets live in `<home>/control/` (mode `0700`, sockets `0600`) and
//! are never mounted into a Launch.
//!
//! - `stop.sock`, the independent stop path: `stop <launch-id>`, `stop-all`
//!   and `status`. Its handler touches only memory and `systemctl`.
//! - `owner.sock`: `start <json>`, which registers a Launch in SQLite before
//!   spawning it.
//!
//! Every answer is one JSON object; failures carry `"error"`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tomte_core::fence::FenceEntry;

use crate::store::state_label;
use crate::supervisor::{LaunchStatus, ScopeStop, StopReport};

/// The control directory inside the state home.
pub const CONTROL_DIR: &str = "control";
/// The owner stop socket.
pub const STOP_SOCKET: &str = "stop.sock";
/// The owner command socket.
pub const OWNER_SOCKET: &str = "owner.sock";

/// Longest accepted request line.
pub(crate) const MAX_REQUEST: u64 = 64 * 1024;

/// How long a client waits for an answer: a stop may take the full reap
/// budget (`systemctl stop`, then confirmation).
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);

/// `<home>/control/stop.sock`.
pub fn stop_socket(home: &Path) -> PathBuf {
    home.join(CONTROL_DIR).join(STOP_SOCKET)
}

/// `<home>/control/owner.sock`.
pub fn owner_socket(home: &Path) -> PathBuf {
    home.join(CONTROL_DIR).join(OWNER_SOCKET)
}

/// Sends one request line and parses the JSON answer.
pub fn request(socket: &Path, line: &str) -> io::Result<Value> {
    let mut conn = UnixStream::connect(socket)?;
    conn.set_read_timeout(Some(ANSWER_TIMEOUT))?;
    conn.write_all(format!("{line}\n").as_bytes())?;
    let mut answer = String::new();
    BufReader::new(conn.take(MAX_REQUEST)).read_line(&mut answer)?;
    serde_json::from_str(&answer).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// One stop report on the wire, as the daemon sends it and `tomte stop`
/// reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopReportWire {
    /// The Launch.
    pub launch: String,
    /// Its generation.
    pub generation: u64,
    /// The fence table holds `Fenced` for it.
    pub fenced: bool,
    /// The scope result.
    pub scope: ScopeStop,
    /// Op ids whose external outcome is unknown.
    pub outcomes_unknown: Vec<String>,
    /// The Launch state when the stop returned.
    pub state: String,
}

impl StopReportWire {
    /// Fenced, and the scope confirmed gone (`reaped` or `already-gone`).
    pub fn clean(&self) -> bool {
        let gone = match self.scope {
            ScopeStop::Reaped | ScopeStop::AlreadyGone => true,
            ScopeStop::Unconfirmed => false,
        };
        self.fenced && gone
    }
}

impl From<&StopReport> for StopReportWire {
    fn from(report: &StopReport) -> Self {
        Self {
            launch: report.launch.as_str().to_owned(),
            generation: report.generation.0,
            fenced: report.fenced,
            scope: report.scope,
            outcomes_unknown: report
                .outcomes_unknown
                .iter()
                .map(|op| op.as_str().to_owned())
                .collect(),
            state: state_label(report.state),
        }
    }
}

/// The stop socket's answer to `stop <id>` and `stop-all`: reports, or an
/// error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StopAnswer {
    /// One report per Launch stopped.
    Reports {
        /// The reports.
        reports: Vec<StopReportWire>,
    },
    /// The request failed.
    Error {
        /// Why.
        error: String,
    },
}

impl StopAnswer {
    /// The answer for `reports`.
    pub fn reports<'a>(reports: impl IntoIterator<Item = &'a StopReport>) -> Self {
        Self::Reports {
            reports: reports.into_iter().map(StopReportWire::from).collect(),
        }
    }

    /// As one JSON value.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(error_json)
    }
}

/// A Launch status on the wire.
pub fn status_json(status: &LaunchStatus) -> Value {
    json!({
        "launch": status.launch.id().as_str(),
        "generation": status.launch.generation().0,
        "state": state_label(status.launch.state()),
        "scope_unit": status.scope_unit,
        "fence": match status.fence {
            None => "none".to_owned(),
            Some(FenceEntry::Authorized(g)) => format!("authorized:{}", g.0),
            Some(FenceEntry::Fenced(g)) => format!("fenced:{}", g.0),
        },
        "incidents": status.incidents.iter().map(|i| format!("{i:?}")).collect::<Vec<_>>(),
    })
}

/// An error answer.
pub fn error_json(message: impl std::fmt::Display) -> Value {
    json!({ "error": message.to_string() })
}
