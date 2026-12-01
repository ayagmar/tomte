//! The owner control sockets and their one-line JSON protocol, shared by
//! `tomted serve` and the `tomte` CLI.
//!
//! Both sockets live in `<home>/control/` (mode `0700`, sockets `0600`) and
//! are never mounted into a Launch.
//!
//! - `stop.sock`, the independent stop path: `stop <launch-id>`, `stop-all`
//!   and `status`. Its handler touches only memory and `systemctl`.
//! - `owner.sock`: `start <json>`, which registers a Launch in SQLite before
//!   spawning it, and `try {"task": ".."}`, which runs one builder Launch for
//!   a task and streams [`TryMessage`] lines until its outcome.
//!
//! Every answer is one JSON object per line; failures carry `"error"`.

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
    request_on(UnixStream::connect(socket)?, line)
}

/// Use an established connection so a lost answer cannot trigger an offline retry.
pub fn request_on(mut conn: UnixStream, line: &str) -> io::Result<Value> {
    if line.len() as u64 >= MAX_REQUEST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "request too long",
        ));
    }
    conn.set_read_timeout(Some(ANSWER_TIMEOUT))?;
    conn.write_all(format!("{line}\n").as_bytes())?;
    let mut answer = String::new();
    BufReader::new(conn.take(MAX_REQUEST)).read_line(&mut answer)?;
    serde_json::from_str(&answer).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShiftBounds {
    pub max_duration_secs: Option<u64>,
    pub max_launches: Option<u64>,
}

/// Manual decisions accepted on the owner socket.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Decision {
    Applied,
    NotApplied,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resolution {
    pub decision: Decision,
    pub rationale: String,
    pub pr: Option<u64>,
}

impl Resolution {
    pub fn event(
        &self,
        local_child: tomte_core::ids::Quiescence,
    ) -> crate::Result<tomte_core::intent::IntentEvent> {
        use tomte_core::ids::{PrNumber, Rationale};
        use tomte_core::intent::{IntentEvent, OwnerDecision, OwnerEvidence};
        let rationale = Rationale::new(self.rationale.clone())
            .map_err(|err| crate::Error::Invalid(format!("invalid rationale: {err:?}")))?;
        let evidence = match self.pr {
            Some(0) => return Err(crate::Error::Invalid("PR number must be positive".into())),
            Some(number) => OwnerEvidence::Pr(PrNumber(number)),
            None => OwnerEvidence::None,
        };
        Ok(IntentEvent::OwnerResolved {
            decision: match self.decision {
                Decision::Applied => OwnerDecision::Applied,
                Decision::NotApplied => OwnerDecision::NotApplied,
            },
            rationale,
            local_child,
            evidence,
        })
    }
}

pub fn resolution_reply(intent: &tomte_core::intent::Intent) -> Value {
    json!({"op": intent.op_id().as_str(), "state": intent.why().state})
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum RecoveryRequest {
    StartShift {
        bounds: ShiftBounds,
    },
    Rehearse {
        bounds: ShiftBounds,
    },
    Shift {
        command: ShiftCommand,
    },
    Resolve {
        op: String,
        resolution: Resolution,
    },
    Finish {
        submission: String,
    },
    Attempt {
        attempt: String,
        command: AttemptCommand,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum ShiftCommand {
    Answer {
        decision: String,
        choice: String,
        rationale: Option<String>,
    },
    Acknowledge {
        incident: String,
        note: String,
    },
    ResolveIncident {
        incident: String,
        resolution: String,
    },
    SetCordon {
        host: String,
        capability: String,
        cause: String,
    },
    ClearCordon {
        host: String,
        capability: String,
        cause: String,
    },
    ListReceipts {
        task: Option<String>,
    },
    ShowReceipt {
        receipt: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum AttemptCommand {
    Park { reason: Option<String> },
    Resume { ack: String },
    Rework,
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

/// `try` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TryRequest {
    /// Task id or `#alias`.
    pub task: String,
}

/// How a `try` ended, once its Launch is settled and its capsules sealed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TryOutcome {
    /// The task.
    pub task_id: String,
    /// The Attempt started for it.
    pub attempt: String,
    /// The builder Launch.
    pub launch: String,
    /// The Launch state at the end.
    pub launch_state: String,
    /// The agent's exit code, if it exited by itself.
    pub exit_code: Option<i32>,
    /// Sealed replay capsules: the Launch's, then each submission intent's.
    pub capsules: Vec<u64>,
}

/// One line of a `try` stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TryMessage {
    /// The Launch is running.
    Started {
        /// The Launch.
        launch: String,
        /// Its scope unit.
        scope_unit: String,
    },
    /// Sanitized terminal output, as recorded (secrets redacted).
    Excerpt(String),
    /// The final message on success.
    Outcome(TryOutcome),
    /// The final message on failure.
    Error(String),
}

impl TryMessage {
    /// As one JSON value.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(error_json)
    }
}

/// Sends one request line and hands each JSON answer line to `each` until
/// the daemon closes the connection. No read timeout: a `try` lasts as long
/// as its Launch.
pub fn request_stream(socket: &Path, line: &str, mut each: impl FnMut(Value)) -> io::Result<()> {
    let mut conn = UnixStream::connect(socket)?;
    conn.write_all(format!("{line}\n").as_bytes())?;
    for answer in BufReader::new(conn).lines() {
        let answer = answer?;
        let value = serde_json::from_str(&answer)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        each(value);
    }
    Ok(())
}
