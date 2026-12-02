//! The Tier-1 Launch supervisor: the only spawn path for Launch processes
//! (ADR-0002 §1). It drives the pure `tomte_core::launch` machine and carries
//! out its effects in order.
//!
//! ```text
//! prepare: probe host ── miss ──> Failed(IsolationUnsupported), nothing created
//!          manifest + private clone + socket dir + token + broker socket
//! spawn:   durable registration (when journaled), with its resource
//!          permits reserved in the same transaction ── fail ──> nothing spawned
//!          PTY + attach bridge + readiness pipe; helper reports ready after
//!          sealing fds and enforcing Landlock ──> Running, Authorize
//!          (exit before ready ──> Failed(IsolationUnsupported))
//! wait:    leader exit ──> Revoke, reap scope ──> ExitedReportPending(Exited(code))
//! stop:    Revoke, stop scope (SIGTERM, grace, SIGKILL) ──> Failed(Stopped)
//! ```
//!
//! Resource permits (ADR-0003 §4) exist only for a journaled supervisor: a
//! Launch asking for one, or for staged artifacts, without a journal is
//! refused before anything is created. A permit follows the journaled
//! Launch events and is released only by a confirmed reap or absence:
//! `ScopeReaped`/`ScopeConfirmedGone`, or [`JournalEntry::ScopeGone`] when
//! the supervisor itself confirmed the scope gone after a setup failure or a
//! stop that ended a `Preparing` Launch. A scope not confirmed gone keeps
//! its permit until a later probe confirms it.
//!
//! Every Launch lives in a shared cell, so [`Supervisor::stop`] works from
//! any thread: it fences at the ordering point and stops the scope by its
//! deterministic name, touching only memory and `systemctl`, never SQLite.
//! Each applied event is sent to the optional [`JournalEntry`] channel in the
//! order it was applied; the daemon's writer appends it when SQLite lets it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use std::os::unix::process::ExitStatusExt;

use tomte_core::fence::{FenceEntry, FenceRefusal, FenceTable as FenceRule};
use tomte_core::ids::{AttemptId, Generation, LaunchId, OpId, Quiescence};
use tomte_core::launch::{
    ATTACH_DIR, FailureReason, Launch, LaunchEffect, LaunchEvent, LaunchIncident, LaunchRefusal,
    LaunchState, REAP_KILL_ESCALATION, REAP_TERM_GRACE, SETUP_TIMEOUT, attach_socket_file,
    home_tag, scope_unit,
};
use tomte_core::schedule::{Resource, ScopeId};

use crate::attach::{Bridge, OutputTap};
use crate::broker::{self, BROKER_SOCKET, Broker, Dispatcher, NoBrokerOps};
use crate::cmd;
use crate::fence::{FenceTable, InFlight};
use crate::host::{self, HostTools, Unavailable};
use crate::manifest::{
    IsolationManifest, LaunchDirs, LaunchExtras, ManifestError, ResourceLimits, validate_launch_id,
};
use crate::pty;
use crate::quiescence;
use crate::reconcile::{ScopeProbe, probe_scope};
use crate::sandbox::READY;
use crate::workspace;
use rustix::pipe::{PipeFlags, pipe_with};
use rustix::process::{
    Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, pidfd_open, pidfd_send_signal, waitid,
};

const POLL: Duration = Duration::from_millis(25);

/// How long spawn waits for the daemon's writer to make the registration
/// durable before refusing to spawn.
pub const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(10);

/// What to launch.
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    /// The Launch id; becomes `tomte-launch-<id>.scope`.
    pub launch: LaunchId,
    /// The owning Attempt.
    pub attempt: AttemptId,
    /// The immutable generation.
    pub generation: Generation,
    /// The daemon's local repository the private workspace is cloned from.
    pub source_repo: PathBuf,
    /// The command, resolved inside the sandbox.
    pub command: Vec<OsString>,
    /// Scope limits.
    pub limits: ResourceLimits,
    /// Extra environment and read-only runtime files.
    pub extras: LaunchExtras,
}

/// Why a Launch could not be prepared, spawned or settled.
#[derive(Debug)]
pub enum LaunchError {
    /// The host probe failed: the Launch is `Failed(IsolationUnsupported)`
    /// and nothing was created or spawned.
    IsolationUnsupported {
        /// The failed Launch.
        launch: Launch,
        /// What is missing.
        unavailable: Unavailable,
    },
    /// The manifest was refused; nothing was created or spawned.
    Manifest(ManifestError),
    /// The sandbox helper did not report readiness within [`SETUP_TIMEOUT`];
    /// the Launch is `Failed(SetupTimeout)`. `cleanup` says whether the
    /// scope was confirmed gone.
    SetupTimeout {
        /// The failed Launch.
        launch: Launch,
        /// How cleanup ended.
        cleanup: Teardown,
    },
    /// The sandbox exited before reporting readiness (bwrap, descriptor
    /// sealing or Landlock failed); the command never ran and the Launch is
    /// `Failed(IsolationUnsupported)`. `cleanup` says whether the scope was
    /// confirmed gone.
    SandboxInitFailed {
        /// The failed Launch.
        launch: Launch,
        /// How cleanup ended.
        cleanup: Teardown,
    },
    /// The state machine refused an event.
    Refused(LaunchRefusal),
    /// The fence table refused authorization.
    Fence(FenceRefusal),
    /// Durable registration failed; nothing was spawned.
    Unregistered(String),
    /// No Launch with this id is known to the supervisor.
    UnknownLaunch(LaunchId),
    /// The generation does not fit the store's signed 64-bit column.
    GenerationOutOfRange(Generation),
    /// A recorded scope unit is not this state home's name for the Launch.
    ForeignUnit {
        /// The recorded unit.
        unit: String,
        /// This home's unit for the Launch.
        expected: String,
    },
    /// Host I/O failed.
    Io(io::Error),
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IsolationUnsupported { unavailable, .. } => unavailable.fmt(f),
            Self::Manifest(err) => err.fmt(f),
            Self::SetupTimeout { cleanup, .. } => {
                write!(f, "sandbox not ready within {SETUP_TIMEOUT:?}; {cleanup}")
            }
            Self::SandboxInitFailed { cleanup, .. } => {
                write!(f, "sandbox exited before readiness; {cleanup}")
            }
            Self::Refused(r) => write!(f, "launch event refused: {r:?}"),
            Self::Fence(r) => write!(f, "fence refused authorization: {r:?}"),
            Self::Unregistered(err) => write!(f, "launch not durably registered: {err}"),
            Self::UnknownLaunch(id) => write!(f, "unknown launch {id}"),
            Self::GenerationOutOfRange(g) => {
                write!(f, "generation {} is above {}", g.0, i64::MAX)
            }
            Self::ForeignUnit { unit, expected } => write!(
                f,
                "recorded scope unit {unit} is not this state home's ({expected}); \
                 historical, never probed or stopped"
            ),
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for LaunchError {}

impl From<io::Error> for LaunchError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<ManifestError> for LaunchError {
    fn from(err: ManifestError) -> Self {
        Self::Manifest(err)
    }
}

/// Whether cleanup outside the state machine confirmed the scope gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeCleanup {
    /// The scope unit is gone; `pty_closed` says whether the PTY also closed.
    Reaped {
        /// The PTY closed and the attach socket was removed.
        pty_closed: bool,
    },
    /// The scope could not be confirmed gone within the reap deadlines. A
    /// [`LaunchIncident::ScopeUnconfirmed`] case: automatic successors must
    /// not start until the owner resolves it.
    Unconfirmed,
}

/// The result of cleaning up a Launch that never became `Running`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Teardown {
    /// The leader's exit code, if it was reaped.
    pub exit_code: Option<i32>,
    /// Whether the scope was confirmed gone.
    pub scope: ScopeCleanup,
}

impl fmt::Display for Teardown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scope = match self.scope {
            ScopeCleanup::Reaped { .. } => "scope reaped",
            ScopeCleanup::Unconfirmed => "scope NOT confirmed gone",
        };
        write!(f, "leader exit {:?}, {scope}", self.exit_code)
    }
}

/// How a Launch ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchOutcome {
    /// The Launch after its last event: `ExitedReportPending`, `Failed(Stopped)`
    /// or `Failed(ReapUnconfirmed)`.
    pub launch: Launch,
    /// The leader's exit code, `128 + signal` when killed by a signal.
    pub exit_code: Option<i32>,
    /// Incidents raised on the way.
    pub incidents: Vec<LaunchIncident>,
    /// Whether the PTY closed and the attach socket was removed. False when
    /// the scope was not confirmed gone, or a process outside it still holds
    /// the terminal.
    pub pty_closed: bool,
}

/// What the supervisor asks the daemon's SQLite writer to record, in the
/// order it happened.
#[derive(Debug)]
pub enum JournalEntry {
    /// A job on the engine itself, such as journaling a broker intent; it
    /// sends its own answer.
    Engine(EngineJob),
    /// Register a Launch in `Preparing`. Spawn waits for `durable` before
    /// creating the scope.
    Register {
        /// The Launch in `Preparing`.
        launch: Launch,
        /// Its deterministic scope unit.
        scope_unit: String,
        /// The rendered manifest command line.
        manifest: Vec<String>,
        /// Resource classes reserved for the scope in the registration's
        /// transaction; empty reserves nothing.
        resources: BTreeSet<Resource>,
        /// The manifest's generation artifacts are staged; the registration
        /// publishes them as the active generation in its transaction.
        artifact_role: Option<tomte_core::evidence::ReviewRole>,
        /// Answered once the registration committed, or failed. A
        /// rendezvous channel: the answer is handed over only to a spawn
        /// still waiting for it, so a send that fails after a commit proves
        /// the spawn gave up and will never create the scope.
        durable: mpsc::SyncSender<Result<(), String>>,
    },
    /// The supervisor confirmed the scope gone outside a journaled
    /// `ScopeReaped`/`ScopeConfirmedGone`: release its resource permit.
    ScopeGone {
        /// The scope.
        scope: ScopeId,
    },
    /// An event the in-memory Launch accepted.
    Event {
        /// The Launch.
        launch: LaunchId,
        /// The event.
        event: LaunchEvent,
    },
}

/// Work the writer thread runs on the engine it owns.
pub struct EngineJob(Box<dyn FnOnce(&mut crate::engine::Engine) + Send>);

impl EngineJob {
    /// Wraps `job`.
    pub fn new(job: impl FnOnce(&mut crate::engine::Engine) + Send + 'static) -> Self {
        Self(Box::new(job))
    }

    /// Runs the job.
    pub fn run(self, engine: &mut crate::engine::Engine) {
        (self.0)(engine);
    }
}

impl fmt::Debug for EngineJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EngineJob(..)")
    }
}

/// The directory under the state home holding each Launch's directories.
pub const LAUNCHES_DIR: &str = "launches";

/// What a stop did to the scope. On the wire: `reaped`, `already-gone`,
/// `unconfirmed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScopeStop {
    /// The scope was running and is now confirmed gone.
    Reaped,
    /// Neither a scope under the Launch's unit name nor a running launcher
    /// existed when the stop began.
    AlreadyGone,
    /// The scope could not be confirmed gone within the reap deadlines.
    Unconfirmed,
}

/// The independent stop path's report: what was fenced, what stopped, and
/// which external outcomes stay unknown, each established separately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopReport {
    /// The Launch.
    pub launch: LaunchId,
    /// Its generation.
    pub generation: Generation,
    /// The fence table holds `Fenced` for the Launch: no later broker call
    /// crosses the ordering point.
    pub fenced: bool,
    /// The scope result.
    pub scope: ScopeStop,
    /// Dispatches that crossed the ordering point before the fence and had
    /// no authoritative outcome: still running at the fence, or ended
    /// ambiguously. Their intents stay `Executing`/`OutcomeUnknown` until an
    /// authoritative observer settles them.
    pub outcomes_unknown: Vec<OpId>,
    /// The in-memory Launch state when the stop returned.
    pub state: LaunchState,
}

/// One Launch as the supervisor sees it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchStatus {
    /// The Launch record.
    pub launch: Launch,
    /// Its fence entry, if any.
    pub fence: Option<FenceEntry>,
    /// Its scope unit.
    pub scope_unit: String,
    /// Incidents raised.
    pub incidents: Vec<LaunchIncident>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Registry = Arc<Mutex<BTreeMap<LaunchId, Arc<Cell>>>>;

/// The supervisor for one daemon state directory.
#[derive(Debug)]
pub struct Supervisor {
    pub(crate) tools: HostTools,
    state_dir: PathBuf,
    home: String,
    fences: Arc<FenceTable>,
    dispatcher: Arc<dyn Dispatcher>,
    journal: Option<mpsc::Sender<JournalEntry>>,
    registry: Registry,
}

impl Supervisor {
    /// A supervisor over `state_dir` (created `0700`). The fence table starts
    /// empty: nothing is authorized until a Launch spawns, and no token from
    /// an earlier daemon is known.
    pub fn new(tools: HostTools, state_dir: PathBuf) -> io::Result<Self> {
        workspace::private_dir(&state_dir.join(ATTACH_DIR))?;
        workspace::private_dir(&state_dir.join(LAUNCHES_DIR))?;
        Ok(Self {
            tools,
            home: state_home_tag(&state_dir)?,
            state_dir,
            fences: FenceTable::at_startup(),
            dispatcher: Arc::new(NoBrokerOps),
            journal: None,
            registry: Arc::default(),
        })
    }

    /// Serves broker calls with `dispatcher`.
    #[must_use]
    pub fn with_dispatcher(mut self, dispatcher: Arc<dyn Dispatcher>) -> Self {
        self.dispatcher = dispatcher;
        self
    }

    /// Sends registrations and applied events to `journal`; spawn then
    /// requires durable registration first.
    #[must_use]
    pub fn with_journal(mut self, journal: mpsc::Sender<JournalEntry>) -> Self {
        self.journal = Some(journal);
        self
    }

    /// The fence table shared by the stop path and the broker gate.
    pub fn fences(&self) -> &Arc<FenceTable> {
        &self.fences
    }

    /// A copy of the fence rule.
    pub fn fence_table(&self) -> FenceRule {
        self.fences.rule()
    }

    /// The host directories a Launch would use.
    pub fn launch_dirs(&self, launch: &LaunchId) -> LaunchDirs {
        LaunchDirs::new(&self.state_dir.join(LAUNCHES_DIR), launch)
    }

    /// The scope unit a new Launch of this state home gets.
    pub fn scope_unit(&self, launch: &LaunchId) -> String {
        scope_unit(launch, &self.home)
    }

    /// The owner attach socket of `launch`.
    pub fn attach_socket(&self, launch: &LaunchId) -> PathBuf {
        self.state_dir
            .join(ATTACH_DIR)
            .join(attach_socket_file(launch))
    }

    /// The host path of `launch`'s broker socket.
    pub fn broker_socket(&self, launch: &LaunchId) -> PathBuf {
        self.launch_dirs(launch).sock.join(BROKER_SOCKET)
    }

    /// Every Launch this supervisor knows, by id.
    pub fn launches(&self) -> Vec<LaunchStatus> {
        let cells: Vec<Arc<Cell>> = lock(&self.registry).values().cloned().collect();
        let rule = self.fences.rule();
        cells
            .iter()
            .map(|cell| {
                let tracked = lock(&cell.tracked);
                LaunchStatus {
                    fence: rule.entry(tracked.launch.id()),
                    launch: tracked.launch.clone(),
                    scope_unit: cell.unit.clone(),
                    incidents: tracked.incidents.clone(),
                }
            })
            .collect()
    }

    pub(crate) fn cell(&self, launch: &LaunchId) -> Result<Arc<Cell>, LaunchError> {
        lock(&self.registry)
            .get(launch)
            .cloned()
            .ok_or_else(|| LaunchError::UnknownLaunch(launch.clone()))
    }

    fn new_cell(&self, launch: Launch, unit: String) -> Arc<Cell> {
        Arc::new(Cell {
            launcher_lock: self.launch_dirs(launch.id()).root.join(LAUNCHER_LOCK),
            unit,
            systemctl: self.tools.systemctl.clone(),
            fences: Arc::clone(&self.fences),
            tracked: Mutex::new(Tracked {
                launch,
                launcher: Launcher::NotSpawned,
                incidents: Vec::new(),
                journal: self.journal.clone(),
            }),
            broker: Mutex::new(None),
        })
    }

    /// Probes the host, builds the manifest and the private workspace, mints
    /// the Launch's token and binds its broker socket. Fails closed: on any
    /// probe miss nothing is created.
    pub fn prepare(&self, spec: LaunchSpec) -> Result<PreparedLaunch, LaunchError> {
        validate_launch_id(&spec.launch)?;
        if i64::try_from(spec.generation.0).is_err() {
            return Err(LaunchError::GenerationOutOfRange(spec.generation));
        }
        let launch = Launch::registered(spec.launch.clone(), spec.attempt, spec.generation);
        let host = match host::probe(self.tools.clone()) {
            Ok(host) => host,
            Err(unavailable) => {
                let step = launch
                    .apply(LaunchEvent::CapabilityProbeFailed)
                    .map_err(LaunchError::Refused)?;
                return Err(LaunchError::IsolationUnsupported {
                    launch: step.launch,
                    unavailable,
                });
            }
        };
        let dirs = self.launch_dirs(&spec.launch);
        let unit = self.scope_unit(&spec.launch);
        let manifest = IsolationManifest::tier1(
            &host,
            spec.launch.clone(),
            unit.clone(),
            spec.generation,
            dirs.clone(),
            spec.command,
            spec.limits,
            spec.extras,
        )?;
        let attach_socket = self.attach_socket(&spec.launch);
        let broker_socket = dirs.sock.join(BROKER_SOCKET);
        for socket in [&attach_socket, &broker_socket] {
            if socket.as_os_str().len() > crate::attach::MAX_SOCKET_PATH {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("socket path too long: {}", socket.display()),
                )
                .into());
            }
        }
        workspace::create(&self.tools.git, &spec.source_repo, &dirs)?;
        let token = self.fences.issue_token(&spec.launch, spec.generation)?;
        broker::write_token(&dirs.sock, &token)?;
        let broker = Broker::bind(
            broker_socket,
            spec.launch.clone(),
            Arc::clone(&self.fences),
            Arc::clone(&self.dispatcher),
        )?;
        Ok(PreparedLaunch {
            cell: self.new_cell(launch, unit),
            registry: Arc::clone(&self.registry),
            broker,
            manifest,
            attach_socket,
            output: None,
            resources: BTreeSet::new(),
        })
    }

    /// Takes over a Launch replayed from SQLite after a restart, with the
    /// scope unit recorded at its registration. A non-terminal Launch is
    /// already past `DaemonRestarted`; a `Failed(ReapUnconfirmed)` one may
    /// still have a live scope. Either becomes stoppable. Memory only: no
    /// token is issued and no broker socket is bound, removed or changed,
    /// since a recovered Launch can never dispatch again.
    ///
    /// A recorded unit that is not this state home's name for the Launch
    /// (a database restored from another home) is historical: the Launch is
    /// refused and its unit is never probed or signalled.
    pub fn adopt(&self, launch: Launch, unit: String) -> Result<(), LaunchError> {
        let expected = self.scope_unit(launch.id());
        if unit != expected {
            return Err(LaunchError::ForeignUnit { unit, expected });
        }
        let id = launch.id().clone();
        lock(&self.registry).insert(id, self.new_cell(launch, unit));
        Ok(())
    }

    /// Probe a terminal reservation without reviving the Launch or issuing
    /// a token. Keep the live cell's pidfd check when this daemon spawned it.
    pub(crate) fn probe_terminal(
        &self,
        launch: Launch,
        unit: String,
    ) -> Result<ScopeProbe, LaunchError> {
        let expected = self.scope_unit(launch.id());
        if expected != unit {
            return Err(LaunchError::ForeignUnit { unit, expected });
        }
        let cell = self
            .cell(launch.id())
            .unwrap_or_else(|_| self.new_cell(launch, unit));
        Ok(cell.probe())
    }

    /// The independent stop path. Fences `launch` at the ordering point,
    /// then stops its scope by its deterministic unit name and waits until
    /// both the scope and the launcher process are gone. It needs only
    /// memory and `systemctl`: no SQLite read or write, so it works with the
    /// writer locked or the state disk full. The applied `StopRequested` is
    /// queued for the journal, not awaited.
    pub fn stop(&self, launch: &LaunchId) -> Result<StopReport, LaunchError> {
        Ok(self.cell(launch)?.stop())
    }

    /// The owning Attempt consumed `launch`'s exit report:
    /// `ExitedReportPending` becomes `Completed`. Any other state is left
    /// as it is. Returns the state afterwards.
    pub fn report_consumed(&self, launch: &LaunchId) -> Result<LaunchState, LaunchError> {
        self.report_finished(launch, true)
    }

    pub(crate) fn report_finished(
        &self,
        launch: &LaunchId,
        valid: bool,
    ) -> Result<LaunchState, LaunchError> {
        let cell = self.cell(launch)?;
        let state = cell.launch().state();
        if let LaunchState::ExitedReportPending(_) = state {
            cell.step_from(
                state,
                if valid {
                    LaunchEvent::ReportConsumed
                } else {
                    LaunchEvent::ReportInvalid
                },
            )?;
        }
        Ok(cell.launch().state())
    }

    /// [`Supervisor::stop`] for every Launch that may still have a scope:
    /// non-terminal, or `Failed(ReapUnconfirmed)`.
    pub fn stop_all(&self) -> Vec<StopReport> {
        let cells: Vec<Arc<Cell>> = lock(&self.registry).values().cloned().collect();
        cells
            .iter()
            .filter(|cell| may_have_scope(cell.launch().state()))
            .map(|cell| cell.stop())
            .collect()
    }
}

/// The tag that makes this state home's scope units unique on the host
/// (`tomte-launch-<id>-<tag>.scope`): a hash of its canonical path.
pub fn state_home_tag(state_dir: &Path) -> io::Result<String> {
    Ok(home_tag(
        fs::canonicalize(state_dir)?.as_os_str().as_bytes(),
    ))
}

/// Whether a Launch in `state` may still have a scope to stop.
pub fn may_have_scope(state: LaunchState) -> bool {
    match state {
        LaunchState::Failed(FailureReason::ReapUnconfirmed) => true,
        LaunchState::Completed | LaunchState::Failed(_) => false,
        LaunchState::Preparing
        | LaunchState::Running
        | LaunchState::Unreachable(_)
        | LaunchState::AwaitingReauthorization(_)
        | LaunchState::Reaping(_)
        | LaunchState::ExitedReportPending(_) => true,
    }
}

/// The launcher lock file inside the Launch root (never mounted into the
/// sandbox).
pub const LAUNCHER_LOCK: &str = "launcher.lock";

/// One Launch's shared record.
#[derive(Debug)]
pub(crate) struct Cell {
    pub(crate) unit: String,
    /// Held (`flock`) by the launcher and everything it starts until the
    /// sandbox closes inherited descriptors, also across a daemon restart.
    launcher_lock: PathBuf,
    pub(crate) systemctl: PathBuf,
    fences: Arc<FenceTable>,
    tracked: Mutex<Tracked>,
    broker: Mutex<Option<Broker>>,
}

/// The process the supervisor spawned to create the scope (`setsid` →
/// `systemd-run` → `bwrap`). Moves from `None` to `Spawned` only under the
/// cell lock and only while the Launch is `Preparing`, so once a stop has
/// moved the Launch on, no launcher can start.
///
/// `NotSpawned → Running → Exited`; the pidfd is closed on `Exited`, so a
/// long-running daemon keeps no descriptor per finished Launch. A launcher
/// from before a restart is seen only through [`LAUNCHER_LOCK`].
#[derive(Debug)]
enum Launcher {
    /// None was started by this daemon: not yet, never (stopped first), or
    /// the Launch was adopted after a restart.
    NotSpawned,
    /// Started and not yet seen to exit; observed through its pidfd.
    Running(OwnedFd),
    /// Seen to exit (or reaped); the pidfd is closed.
    Exited,
}

/// The Launch record and what its effects need. Guarded by the cell's
/// mutex, which is never held across a scope stop or SQLite.
#[derive(Debug)]
struct Tracked {
    launch: Launch,
    launcher: Launcher,
    incidents: Vec<LaunchIncident>,
    journal: Option<mpsc::Sender<JournalEntry>>,
}

/// What applying one event did at the fence.
#[derive(Debug, Default)]
struct Applied {
    /// `SignalScope` or `ReapDescendants` is due.
    signal: bool,
    /// The `Revoke` snapshot, taken before any scope I/O.
    revoked: Option<Vec<InFlight>>,
}

impl Cell {
    pub(crate) fn launch(&self) -> Launch {
        lock(&self.tracked).launch.clone()
    }

    fn incidents(&self) -> Vec<LaunchIncident> {
        lock(&self.tracked).incidents.clone()
    }

    /// Applies `event` and carries out its effects in the returned order:
    /// authorization and revocation at the fence under the cell lock, then
    /// the scope stop after releasing it.
    pub(crate) fn step(&self, event: LaunchEvent) -> Result<(), LaunchError> {
        self.step_if(|_| true, event).map(|_| ())
    }

    /// [`Cell::step`] only while the state is still `expected`; returns
    /// whether the event was applied.
    pub(crate) fn step_from(
        &self,
        expected: LaunchState,
        event: LaunchEvent,
    ) -> Result<bool, LaunchError> {
        self.step_if(|state| state == expected, event)
    }

    fn step_if(
        &self,
        guard: impl FnOnce(LaunchState) -> bool,
        event: LaunchEvent,
    ) -> Result<bool, LaunchError> {
        let Some(applied) = self.apply(guard, event)? else {
            return Ok(false);
        };
        if applied.signal {
            stop_scope(&self.systemctl, &self.unit);
        }
        Ok(true)
    }

    /// The fence half of a step: apply, journal, authorize or revoke, and
    /// retire the broker socket once the Launch is fenced or terminal. No
    /// scope I/O.
    fn apply(
        &self,
        guard: impl FnOnce(LaunchState) -> bool,
        event: LaunchEvent,
    ) -> Result<Option<Applied>, LaunchError> {
        let mut applied = Applied::default();
        let retired = {
            let mut tracked = lock(&self.tracked);
            if !guard(tracked.launch.state()) {
                return Ok(None);
            }
            let step = tracked.launch.apply(event).map_err(LaunchError::Refused)?;
            tracked.launch = step.launch;
            if let Some(journal) = &tracked.journal {
                let _ = journal.send(JournalEntry::Event {
                    launch: tracked.launch.id().clone(),
                    event,
                });
            }
            let id = tracked.launch.id().clone();
            for effect in step.effects {
                match effect {
                    LaunchEffect::Authorize(generation) => self
                        .fences
                        .authorize(&id, generation)
                        .map_err(LaunchError::Fence)?,
                    LaunchEffect::Revoke(generation) => {
                        applied
                            .revoked
                            .get_or_insert_with(Vec::new)
                            .extend(self.fences.fence(&id, generation));
                    }
                    LaunchEffect::SignalScope | LaunchEffect::ReapDescendants => {
                        applied.signal = true;
                    }
                    LaunchEffect::RaiseIncident(incident) => tracked.incidents.push(incident),
                }
            }
            if applied.revoked.is_some() || tracked.launch.state().is_terminal() {
                lock(&self.broker).take()
            } else {
                None
            }
        };
        // Dropping the broker unbinds it; done outside the cell lock.
        drop(retired);
        Ok(Some(applied))
    }

    /// Starts the launcher, only while the Launch is still `Preparing`, and
    /// hands it the broker socket. Under the cell lock, so it is ordered
    /// against a stop: either the stop sees the launcher and waits for it,
    /// or the launcher never starts.
    fn spawn_launcher(
        &self,
        cmd: &mut Command,
        ready: OwnedFd,
        broker: Broker,
    ) -> Result<Child, LaunchError> {
        let mut tracked = lock(&self.tracked);
        if tracked.launch.state() != LaunchState::Preparing {
            return Err(LaunchError::Refused(LaunchRefusal::Terminal));
        }
        // The daemon's copy is closed by the spawn: only the launcher side
        // holds the lock from here.
        let held = quiescence::acquire_file(&self.launcher_lock)
            .map_err(|err| io::Error::other(err.to_string()))?;
        let mut child =
            cmd::spawn_inheriting(cmd::user_manager(cmd), [ready, OwnedFd::from(held)])?;
        match pidfd_open(Pid::from_child(&child), PidfdFlags::empty()) {
            Ok(pidfd) => tracked.launcher = Launcher::Running(pidfd),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::from(err).into());
            }
        }
        *lock(&self.broker) = Some(broker);
        Ok(child)
    }

    /// Whether no launcher can still create the scope: the launcher this
    /// daemon spawned has exited (checked with `WNOWAIT`, leaving the exit
    /// status to the `Child` owner), and nothing holds [`LAUNCHER_LOCK`],
    /// which also covers a launcher from before a restart.
    pub(crate) fn launcher_quiescent(&self) -> bool {
        {
            let mut tracked = lock(&self.tracked);
            let exited = match &tracked.launcher {
                Launcher::NotSpawned | Launcher::Exited => true,
                Launcher::Running(pidfd) => match waitid(
                    WaitId::PidFd(pidfd.as_fd()),
                    WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
                ) {
                    Ok(Some(_)) => true,
                    Ok(None) => false,
                    // Already reaped by the `Child` owner.
                    Err(err) => err == rustix::io::Errno::CHILD,
                },
            };
            if !exited {
                return false;
            }
            if let Launcher::Running(_) = tracked.launcher {
                tracked.launcher = Launcher::Exited;
            }
        }
        // An unreadable lock counts as held: unconfirmed, never gone.
        matches!(
            quiescence::probe_file(&self.launcher_lock, Duration::ZERO),
            Ok(Quiescence::Confirmed)
        )
    }

    /// The `Child` owner reaped the launcher: close its pidfd.
    fn launcher_reaped(&self) {
        lock(&self.tracked).launcher = Launcher::Exited;
    }

    /// SIGKILLs a launcher that has not created the scope yet.
    fn kill_launcher(&self) {
        if let Launcher::Running(pidfd) = &lock(&self.tracked).launcher {
            let _ = pidfd_send_signal(pidfd, Signal::KILL);
        }
    }

    /// Probes the scope by its unit. A unit that is not loaded while a
    /// launcher may still create it is unidentifiable, not gone.
    pub(crate) fn probe(&self) -> ScopeProbe {
        match probe_scope(&self.systemctl, &self.unit) {
            ScopeProbe::Gone if !self.launcher_quiescent() => {
                ScopeProbe::Unidentifiable("launcher still running".into())
            }
            probe @ (ScopeProbe::Live | ScopeProbe::Gone | ScopeProbe::Unidentifiable(_)) => probe,
        }
    }

    fn stop(&self) -> StopReport {
        let launch = self.launch();
        let (id, generation) = (launch.id().clone(), launch.generation());
        // `StopRequested` fences where the state calls for it; a terminal
        // Launch refuses it, which changes nothing here. The scope I/O is
        // done below, after the snapshot.
        let revoked = match self.apply(|_| true, LaunchEvent::StopRequested) {
            Ok(Some(applied)) => applied.revoked,
            Ok(None) | Err(_) => None,
        };
        // Fence unconditionally (sticky, idempotent) when the stop
        // transition had no `Revoke`: `Preparing`, already reaping, or
        // terminal. Either way the snapshot is taken before any scope I/O,
        // and the broker socket is retired.
        let mut unknown = match revoked {
            Some(snapshot) => snapshot,
            None => self.fences.fence(&id, generation),
        };
        drop(lock(&self.broker).take());
        let scope = self.reap_scope();
        match scope {
            ScopeStop::Reaped | ScopeStop::AlreadyGone => self.released(),
            ScopeStop::Unconfirmed => {}
        }
        // Calls that crossed before the fence and ended ambiguously during
        // the reap stay unknown too.
        unknown.extend(self.fences.in_flight(&id));
        let mut outcomes_unknown: Vec<OpId> = Vec::new();
        for f in unknown {
            if !outcomes_unknown.contains(&f.op) {
                outcomes_unknown.push(f.op);
            }
        }
        StopReport {
            fenced: matches!(self.fences.rule().entry(&id), Some(FenceEntry::Fenced(_))),
            launch: id,
            generation,
            scope,
            outcomes_unknown,
            state: self.launch().state(),
        }
    }

    /// Stops the scope and waits until it is gone and the launcher has
    /// exited, so a scope still being created cannot appear after the
    /// report. `AlreadyGone` only when neither existed when the stop began.
    fn reap_scope(&self) -> ScopeStop {
        let deadline = Instant::now() + REAP_TERM_GRACE + REAP_KILL_ESCALATION * 2;
        let mut seen = !self.launcher_quiescent();
        loop {
            let present = !matches!(
                unit_state(&self.systemctl, &self.unit),
                Ok(UnitState::NotFound)
            );
            if present {
                seen = true;
                stop_scope(&self.systemctl, &self.unit);
            }
            let quiescent = self.launcher_quiescent();
            if quiescent && wait_unit_gone(&self.systemctl, &self.unit) {
                return if seen {
                    ScopeStop::Reaped
                } else {
                    ScopeStop::AlreadyGone
                };
            }
            if !quiescent && !present {
                self.kill_launcher();
            }
            if Instant::now() >= deadline {
                return ScopeStop::Unconfirmed;
            }
            thread::sleep(POLL);
        }
    }

    fn register(
        &self,
        journal: &mpsc::Sender<JournalEntry>,
        manifest: &IsolationManifest,
        resources: BTreeSet<Resource>,
    ) -> Result<(), LaunchError> {
        let (durable, done) = mpsc::sync_channel(0);
        let entry = JournalEntry::Register {
            launch: self.launch(),
            scope_unit: self.unit.clone(),
            manifest: manifest
                .command_line(None)
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
            resources,
            artifact_role: manifest.artifact_role(),
            durable,
        };
        journal
            .send(entry)
            .map_err(|_| LaunchError::Unregistered("journal writer gone".into()))?;
        let answer = done.recv_timeout(REGISTRATION_TIMEOUT);
        // Dropped before returning, so a commit the writer finishes later
        // fails its handoff and the writer abandons the registration.
        drop(done);
        match answer {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(LaunchError::Unregistered(err)),
            Err(_) => Err(LaunchError::Unregistered(format!(
                "not durable within {REGISTRATION_TIMEOUT:?}"
            ))),
        }
    }

    /// Queues the release of the scope's resource permit, once the scope is
    /// confirmed gone. Only for a terminal Launch, whose terminal event was
    /// queued first: a non-terminal one is settled by its own reap event
    /// (`ScopeReaped`/`ScopeConfirmedGone`), so the permit and the Launch
    /// never disagree. Without a journal there is no permit.
    fn released(&self) {
        let tracked = lock(&self.tracked);
        if !tracked.launch.state().is_terminal() {
            return;
        }
        if let Some(journal) = &tracked.journal {
            let _ = journal.send(JournalEntry::ScopeGone {
                scope: ScopeId {
                    launch: tracked.launch.id().clone(),
                    generation: tracked.launch.generation(),
                },
            });
        }
    }

    /// Releases the permit only on an authoritative absence: the unit is
    /// not loaded and no launcher can still create it.
    fn release_if_gone(&self) {
        if self.probe() == ScopeProbe::Gone {
            self.released();
        }
    }

    /// A registered Launch whose spawn failed before a [`RunningLaunch`]
    /// owned it: end it (unless a stop already did) and release its permit
    /// if the scope is confirmed absent. Otherwise the permit stays until a
    /// later probe confirms the scope gone.
    fn abandon(&self) {
        let _ = self.step_from(LaunchState::Preparing, LaunchEvent::CapabilityProbeFailed);
        self.release_if_gone();
    }
}

/// `systemctl --user stop`: SIGTERM to every process in the scope, then
/// SIGKILL after `TimeoutStopSec` ([`REAP_TERM_GRACE`]). Errors are not
/// fatal here: [`wait_unit_gone`] decides.
pub(crate) fn stop_scope(systemctl: &Path, unit: &str) {
    if matches!(unit_state(systemctl, unit), Ok(UnitState::NotFound)) {
        return;
    }
    let _ = cmd::run(
        cmd::user_manager(&mut Command::new(systemctl)).args(["--user", "stop", "--", unit]),
        REAP_TERM_GRACE + REAP_KILL_ESCALATION,
    );
}

/// Polls up to [`REAP_KILL_ESCALATION`] until the scope unit is gone,
/// clearing a `failed` unit on the way.
pub(crate) fn wait_unit_gone(systemctl: &Path, unit: &str) -> bool {
    let deadline = Instant::now() + REAP_KILL_ESCALATION;
    loop {
        match unit_state(systemctl, unit) {
            Ok(UnitState::NotFound) => return true,
            Ok(UnitState::Failed) => {
                let _ = cmd::run(
                    cmd::user_manager(&mut Command::new(systemctl)).args([
                        "--user",
                        "reset-failed",
                        "--",
                        unit,
                    ]),
                    POLL * 40,
                );
            }
            Ok(UnitState::Active | UnitState::Other) | Err(_) => {}
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(POLL);
    }
}

/// The scope unit as `systemctl --user show` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitState {
    /// Not loaded: gone, or never created.
    NotFound,
    /// `ActiveState=active`.
    Active,
    /// `ActiveState=failed`, still loaded.
    Failed,
    /// Loaded in another state (activating, deactivating, inactive).
    Other,
}

/// Queries `unit`'s load and active state.
pub fn unit_state(systemctl: &Path, unit: &str) -> io::Result<UnitState> {
    let ran = cmd::run(
        cmd::user_manager(&mut Command::new(systemctl)).args([
            "--user",
            "show",
            "--property=LoadState,ActiveState",
            "--",
            unit,
        ]),
        Duration::from_secs(10),
    )?;
    if !ran.status.success() {
        return Err(io::Error::other(format!(
            "systemctl show {unit}: {}",
            ran.describe()
        )));
    }
    let field = |name: &str| {
        ran.stdout
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or_default()
            .to_owned()
    };
    Ok(
        match (field("LoadState").as_str(), field("ActiveState").as_str()) {
            ("not-found", _) => UnitState::NotFound,
            (_, "active") => UnitState::Active,
            (_, "failed") => UnitState::Failed,
            (_, _) => UnitState::Other,
        },
    )
}

/// A Launch with its workspace, token and broker socket ready and nothing
/// spawned.
#[derive(Debug)]
pub struct PreparedLaunch {
    cell: Arc<Cell>,
    registry: Registry,
    broker: Broker,
    manifest: IsolationManifest,
    attach_socket: PathBuf,
    output: Option<OutputTap>,
    resources: BTreeSet<Resource>,
}

impl PreparedLaunch {
    /// The Launch record (`Preparing`).
    pub fn launch(&self) -> Launch {
        self.cell.launch()
    }

    /// The manifest the Launch will run under.
    pub fn manifest(&self) -> &IsolationManifest {
        &self.manifest
    }

    /// Stages this generation's brief and report before durable registration.
    /// A failed write consumes the prepared Launch; it cannot be spawned.
    pub fn stage_artifacts(mut self, brief: &[u8]) -> Result<Self, LaunchError> {
        self.manifest.stage_artifacts(brief, false)?;
        Ok(self)
    }
    pub(crate) fn stage_steered_brief(mut self, brief: &[u8]) -> Result<Self, LaunchError> {
        self.manifest.stage_artifacts(brief, true)?;
        Ok(self)
    }

    /// Offers a copy of every PTY output chunk to `output`, for the
    /// recorder. The terminal never waits for it: output the bounded tap
    /// cannot take is reported as dropped.
    #[must_use]
    pub fn with_output(mut self, output: OutputTap) -> Self {
        self.output = Some(output);
        self
    }

    /// Reserves `resources` for the Launch's scope `(launch_id, generation)`
    /// in the same SQLite transaction as its registration, before spawn.
    /// Replaces any earlier set; the default is none. Spawn is refused at
    /// capacity, while a prior scope's occupancy is unknown, and on a
    /// supervisor without a journal.
    #[must_use]
    pub fn with_resources(mut self, resources: impl IntoIterator<Item = Resource>) -> Self {
        self.resources = resources.into_iter().collect();
        self
    }

    /// The resource classes the Launch reserves at registration.
    pub fn resources(&self) -> &BTreeSet<Resource> {
        &self.resources
    }

    /// Registers the Launch durably when the supervisor is journaled, then
    /// spawns the scope on a fresh PTY and waits for the sandbox helper to
    /// report readiness, which it does only after sealing inherited
    /// descriptors and enforcing Landlock. Only then is the Launch `Running`
    /// and authorized. From the moment of spawn the returned or dropped
    /// [`RunningLaunch`] owns cleanup, so every error path stops the scope.
    pub fn spawn(self) -> Result<RunningLaunch, LaunchError> {
        let Self {
            cell,
            registry,
            broker,
            manifest,
            attach_socket,
            output,
            resources,
        } = self;
        let journal = lock(&cell.tracked).journal.clone();
        match &journal {
            Some(journal) => cell.register(journal, &manifest, resources)?,
            // Nothing could record the permit or the publication, so none
            // may be used.
            None if !resources.is_empty() || manifest.artifact_role().is_some() => {
                return Err(LaunchError::Unregistered(
                    "resource permits and staged artifacts need a journaled supervisor".into(),
                ));
            }
            None => {}
        }
        // From here a stop can reach the Launch: before any launcher runs.
        lock(&registry).insert(manifest.launch().clone(), Arc::clone(&cell));
        let (child, bridge, ready_read) =
            match launch_scope(&cell, &manifest, &attach_socket, output, broker) {
                Ok(launched) => launched,
                Err(err) => {
                    cell.abandon();
                    return Err(err);
                }
            };
        let mut running = RunningLaunch {
            cell,
            child,
            bridge: Some(bridge),
            manifest,
            attach_socket,
            settled: false,
        };
        let dispatch = running.manifest.brief_stdin.is_some();
        match await_ready(
            ready_read,
            if dispatch {
                crate::sandbox::BRIEF_DISPATCHED
            } else {
                READY
            },
        ) {
            // A stop that landed during setup leaves the Launch terminal, so
            // `ScopeSpawned` is refused and the drop tears the scope down.
            Readiness::Ready => {
                if dispatch {
                    let writer =
                        crate::gitbroker::WriterLog::new(journal.ok_or_else(|| {
                            LaunchError::Unregistered("no steering journal".into())
                        })?);
                    let launch = running.launch().id().clone();
                    writer
                        .ask(move |e| e.store.confirm_brief_dispatch(&launch))
                        .map_err(|e| LaunchError::Unregistered(e.to_string()))?;
                }
                running.cell.step(LaunchEvent::ScopeSpawned)?;
                Ok(running)
            }
            // The cleanup result is carried in the error, never dropped: an
            // unconfirmed scope must reach the owner.
            Readiness::Closed => {
                let cleanup = running.teardown();
                let launch = running.fail_setup(LaunchEvent::CapabilityProbeFailed);
                Err(LaunchError::SandboxInitFailed { launch, cleanup })
            }
            Readiness::TimedOut => {
                let cleanup = running.teardown();
                let launch = running.fail_setup(LaunchEvent::SetupTimeout);
                Err(LaunchError::SetupTimeout { launch, cleanup })
            }
        }
    }
}

/// Opens the PTY and attach bridge and starts the launcher for a registered
/// Launch. On error no launcher was started by this call, or the one
/// started was killed and waited for.
fn launch_scope(
    cell: &Cell,
    manifest: &IsolationManifest,
    attach_socket: &Path,
    output: Option<OutputTap>,
    broker: Broker,
) -> Result<(Child, Bridge, OwnedFd), LaunchError> {
    let pty = pty::open()?;
    let bridge = Bridge::start(pty.master, attach_socket.to_path_buf(), output)?;
    let (ready_read, ready_write) = pipe_with(PipeFlags::CLOEXEC).map_err(io::Error::from)?;
    let ready_fd = u32::try_from(ready_write.as_raw_fd())
        .map_err(|_| io::Error::other("negative descriptor"))?;
    let argv = manifest.command_line(Some(ready_fd));
    let mut args = argv.into_iter();
    let program = args.next().unwrap_or_default();
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(pty.slave.try_clone()?)
        .stdout(pty.slave.try_clone()?)
        .stderr(pty.slave);
    let child = cell.spawn_launcher(&mut cmd, ready_write, broker)?;
    // Closes the daemon's copies of the slave.
    drop(cmd);
    Ok((child, bridge, ready_read))
}

/// What the readiness pipe said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Readiness {
    /// The helper wrote [`READY`] after enforcing the sandbox.
    Ready,
    /// Every writer closed without [`READY`]: the sandbox never came up.
    Closed,
    /// Nothing within [`SETUP_TIMEOUT`].
    TimedOut,
}

fn await_ready(read: OwnedFd, marker: &'static [u8]) -> Readiness {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut got = Vec::new();
        let _ = File::from(read)
            .take(marker.len() as u64)
            .read_to_end(&mut got);
        let _ = tx.send(got == marker);
    });
    match rx.recv_timeout(SETUP_TIMEOUT) {
        Ok(true) => Readiness::Ready,
        Ok(false) => Readiness::Closed,
        Err(_) => Readiness::TimedOut,
    }
}

/// Time for the PTY to close after the scope is confirmed gone.
const PTY_DRAIN: Duration = Duration::from_secs(5);

/// A spawned Launch. Dropping it unsettled revokes and stops its scope.
#[derive(Debug)]
pub struct RunningLaunch {
    cell: Arc<Cell>,
    child: Child,
    bridge: Option<Bridge>,
    manifest: IsolationManifest,
    attach_socket: PathBuf,
    settled: bool,
}

impl RunningLaunch {
    /// The Launch record.
    pub fn launch(&self) -> Launch {
        self.cell.launch()
    }

    /// The state.
    pub fn state(&self) -> LaunchState {
        self.cell.launch().state()
    }

    /// The host PID of the scope leader (`bwrap`).
    pub fn host_pid(&self) -> u32 {
        self.child.id()
    }

    /// The deterministic scope unit.
    pub fn scope_unit(&self) -> &str {
        self.manifest.scope_unit()
    }

    /// The Launch's host directories.
    pub fn dirs(&self) -> &LaunchDirs {
        self.manifest.dirs()
    }

    /// The owner attach socket.
    pub fn attach_socket(&self) -> &Path {
        &self.attach_socket
    }

    /// Waits for the leader to exit, revokes, reaps the scope and returns the
    /// outcome (`ExitedReportPending(Exited(code))` when reaped). When the
    /// independent stop path stopped the Launch first, the exit is the
    /// stop's and the outcome is `Failed(Stopped)`.
    pub fn wait(self) -> Result<LaunchOutcome, LaunchError> {
        self.wait_with_report(|_, _| ())
            .map(|(outcome, ())| outcome)
    }

    /// Capture the isolated report before ProcessExited revokes the generation.
    /// The caller must still require a successful exit and confirmed scope reap.
    pub(crate) fn wait_with_report<T>(
        mut self,
        capture: impl FnOnce(&Launch, &FenceTable) -> T,
    ) -> Result<(LaunchOutcome, T), LaunchError> {
        let status = self.child.wait()?;
        let report = capture(&self.cell.launch(), &self.cell.fences);
        self.cell.launcher_reaped();
        let code = exit_code(status);
        self.cell
            .step_from(LaunchState::Running, LaunchEvent::ProcessExited(code))?;
        self.settle(Some(code)).map(|outcome| (outcome, report))
    }

    /// Runs the independent stop path, reaps the leader and returns the
    /// outcome (`Failed(Stopped)` when reaped).
    pub fn stop(mut self) -> Result<LaunchOutcome, LaunchError> {
        self.cell.stop();
        let code = self.reap_leader();
        self.settle(code)
    }

    /// Waits for the leader up to [`REAP_KILL_ESCALATION`], then SIGKILLs it.
    fn reap_leader(&mut self) -> Option<i32> {
        let deadline = Instant::now() + REAP_KILL_ESCALATION;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.cell.launcher_reaped();
                    return Some(exit_code(status));
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
                Ok(None) | Err(_) => {
                    let _ = self.child.kill();
                    let status = self.child.wait().ok()?;
                    self.cell.launcher_reaped();
                    return Some(exit_code(status));
                }
            }
        }
    }

    /// Confirms the scope gone within bounded time, then drains the PTY.
    /// When the scope is unconfirmed the PTY is not waited for.
    fn settle(&mut self, exit_code: Option<i32>) -> Result<LaunchOutcome, LaunchError> {
        let reaped = wait_unit_gone(&self.cell.systemctl, &self.cell.unit);
        self.settled = true;
        let launch = self.cell.launch();
        if let LaunchState::Reaping(_) = launch.state() {
            self.cell.step_from(
                launch.state(),
                if reaped {
                    LaunchEvent::ScopeReaped
                } else {
                    LaunchEvent::ReapDeadlineExpired
                },
            )?;
        }
        let pty_closed = reaped && self.bridge.take().is_some_and(|b| b.join(PTY_DRAIN));
        Ok(LaunchOutcome {
            launch: self.cell.launch(),
            exit_code,
            incidents: self.cell.incidents(),
            pty_closed,
        })
    }

    /// Cleanup outside the state machine (setup failures): fence, stop the
    /// scope, reap the leader, confirm the scope gone, drain the PTY. Every
    /// step is bounded: at most `systemctl stop`'s budget, then
    /// [`REAP_KILL_ESCALATION`] for the leader (SIGKILL after), then
    /// [`REAP_KILL_ESCALATION`] for the unit, then [`PTY_DRAIN`].
    fn teardown(&mut self) -> Teardown {
        self.settled = true;
        let launch = self.cell.launch();
        self.cell.fences.fence(launch.id(), launch.generation());
        stop_scope(&self.cell.systemctl, &self.cell.unit);
        let exit_code = self.reap_leader();
        let scope = if wait_unit_gone(&self.cell.systemctl, &self.cell.unit) {
            ScopeCleanup::Reaped {
                pty_closed: self.bridge.take().is_some_and(|b| b.join(PTY_DRAIN)),
            }
        } else {
            lock(&self.cell.tracked)
                .incidents
                .push(LaunchIncident::ScopeUnconfirmed);
            ScopeCleanup::Unconfirmed
        };
        Teardown { exit_code, scope }
    }

    /// Records a setup failure on the `Preparing` Launch. `Preparing` accepts
    /// both events, so a refusal is not expected; if one happens the Launch
    /// is returned as it stands rather than losing the cleanup result.
    /// Once the failure is recorded the Launch is terminal, and its permit
    /// is released if the scope is authoritatively absent.
    fn fail_setup(&mut self, event: LaunchEvent) -> Launch {
        let _ = self.cell.step(event);
        self.cell.release_if_gone();
        self.cell.launch()
    }
}

impl Drop for RunningLaunch {
    /// Last-resort cleanup through the same lifecycle as
    /// [`RunningLaunch::stop`]: fence, stop and reap the scope, then record
    /// `ScopeReaped` (`Failed(Stopped)`, which releases the permit) or
    /// `ReapDeadlineExpired` (`Failed(ReapUnconfirmed)`, which keeps it), so
    /// the durable Launch never stays `Running` after its scope is gone. A
    /// drop cannot report an unconfirmed scope; `wait`, `stop` and the setup
    /// errors do.
    fn drop(&mut self) {
        if !self.settled {
            self.cell.stop();
            let code = self.reap_leader();
            let _ = self.settle(code);
        }
    }
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(-1)
}
