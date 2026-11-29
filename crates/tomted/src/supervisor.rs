//! The Tier-1 Launch supervisor: the only spawn path for Launch processes
//! (ADR-0002 §1). It drives the pure `tomte_core::launch` machine and carries
//! out its effects in order.
//!
//! ```text
//! prepare: probe host ── miss ──> Failed(IsolationUnsupported), nothing created
//!          manifest + private clone + socket dir + token + broker socket
//! spawn:   durable registration (when journaled) ── fail ──> nothing spawned
//!          PTY + attach bridge + readiness pipe; helper reports ready after
//!          sealing fds and enforcing Landlock ──> Running, Authorize
//!          (exit before ready ──> Failed(IsolationUnsupported))
//! wait:    leader exit ──> Revoke, reap scope ──> ExitedReportPending(Exited(code))
//! stop:    Revoke, stop scope (SIGTERM, grace, SIGKILL) ──> Failed(Stopped)
//! ```
//!
//! Every Launch lives in a shared cell, so [`Supervisor::stop`] works from
//! any thread: it fences at the ordering point and stops the scope by its
//! deterministic name, touching only memory and `systemctl`, never SQLite.
//! Each applied event is sent to the optional [`JournalEntry`] channel in the
//! order it was applied; the daemon's writer appends it when SQLite lets it.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io;
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use std::os::unix::process::ExitStatusExt;

use tomte_core::fence::{FenceEntry, FenceRefusal, FenceTable as FenceRule};
use tomte_core::ids::{AttemptId, Generation, LaunchId, OpId};
use tomte_core::launch::{
    ATTACH_DIR, Launch, LaunchEffect, LaunchEvent, LaunchIncident, LaunchRefusal, LaunchState,
    REAP_KILL_ESCALATION, REAP_TERM_GRACE, SETUP_TIMEOUT, attach_socket_file, scope_unit,
};

use crate::attach::Bridge;
use crate::broker::{self, BROKER_SOCKET, Broker, Dispatcher, NoBrokerOps};
use crate::cmd;
use crate::fence::FenceTable;
use crate::host::{self, HostTools, Unavailable};
use crate::manifest::{
    IsolationManifest, LaunchDirs, ManifestError, ResourceLimits, validate_launch_id,
};
use crate::pty;
use crate::sandbox::READY;
use crate::workspace;
use rustix::pipe::{PipeFlags, pipe_with};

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
    /// Register a Launch in `Preparing`. Spawn waits for `durable` before
    /// creating the scope.
    Register {
        /// The Launch in `Preparing`.
        launch: Launch,
        /// Its deterministic scope unit.
        scope_unit: String,
        /// The rendered manifest command line.
        manifest: Vec<String>,
        /// Answered once the registration committed, or failed.
        durable: mpsc::Sender<Result<(), String>>,
    },
    /// An event the in-memory Launch accepted.
    Event {
        /// The Launch.
        launch: LaunchId,
        /// The event.
        event: LaunchEvent,
    },
}

/// What a stop did to the scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeStop {
    /// The scope was running and is now confirmed gone.
    Reaped,
    /// No scope existed under the Launch's unit name.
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
    /// not finished: their intents stay `Executing`/`OutcomeUnknown` until
    /// an authoritative observer settles them.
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
        workspace::private_dir(&state_dir.join("launches"))?;
        Ok(Self {
            tools,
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
        LaunchDirs::new(&self.state_dir.join("launches"), launch)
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

    fn new_cell(&self, launch: Launch) -> Arc<Cell> {
        Arc::new(Cell {
            unit: scope_unit(launch.id()),
            systemctl: self.tools.systemctl.clone(),
            fences: Arc::clone(&self.fences),
            tracked: Mutex::new(Tracked {
                launch,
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
        let manifest = IsolationManifest::tier1(
            &host,
            spec.launch.clone(),
            spec.generation,
            dirs.clone(),
            spec.command,
            spec.limits,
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
            cell: self.new_cell(launch),
            registry: Arc::clone(&self.registry),
            broker,
            manifest,
            attach_socket,
        })
    }

    /// Takes over a Launch replayed from SQLite after a restart (already
    /// past `DaemonRestarted`). No token is issued, so its broker socket,
    /// rebound when its socket directory still exists, refuses every call.
    pub fn adopt(&self, launch: Launch) -> io::Result<()> {
        let id = launch.id().clone();
        let cell = self.new_cell(launch);
        let sock_dir = self.launch_dirs(&id).sock;
        if sock_dir.is_dir() {
            *lock(&cell.broker) = Some(Broker::bind(
                sock_dir.join(BROKER_SOCKET),
                id.clone(),
                Arc::clone(&self.fences),
                Arc::clone(&self.dispatcher),
            )?);
        }
        lock(&self.registry).insert(id, cell);
        Ok(())
    }

    /// The independent stop path. Fences `launch` at the ordering point,
    /// then stops its scope by its deterministic unit name and confirms it
    /// gone. It needs only memory and `systemctl`: no SQLite read or write,
    /// so it works with the writer locked or the state disk full. The
    /// applied `StopRequested` is queued for the journal, not awaited.
    pub fn stop(&self, launch: &LaunchId) -> Result<StopReport, LaunchError> {
        Ok(self.cell(launch)?.stop())
    }

    /// [`Supervisor::stop`] for every non-terminal Launch.
    pub fn stop_all(&self) -> Vec<StopReport> {
        let cells: Vec<Arc<Cell>> = lock(&self.registry).values().cloned().collect();
        cells
            .iter()
            .filter(|cell| !cell.launch().state().is_terminal())
            .map(|cell| cell.stop())
            .collect()
    }
}

/// One Launch's shared record.
#[derive(Debug)]
pub(crate) struct Cell {
    pub(crate) unit: String,
    pub(crate) systemctl: PathBuf,
    fences: Arc<FenceTable>,
    tracked: Mutex<Tracked>,
    broker: Mutex<Option<Broker>>,
}

/// The Launch record and what its effects need. Guarded by the cell's
/// mutex, which is never held across a scope stop or SQLite.
#[derive(Debug)]
struct Tracked {
    launch: Launch,
    incidents: Vec<LaunchIncident>,
    journal: Option<mpsc::Sender<JournalEntry>>,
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
        let mut signal = false;
        {
            let mut tracked = lock(&self.tracked);
            if !guard(tracked.launch.state()) {
                return Ok(false);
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
                        self.fences.fence(&id, generation);
                    }
                    LaunchEffect::SignalScope | LaunchEffect::ReapDescendants => signal = true,
                    LaunchEffect::RaiseIncident(incident) => tracked.incidents.push(incident),
                }
            }
        }
        if signal {
            stop_scope(&self.systemctl, &self.unit);
        }
        Ok(true)
    }

    fn stop(&self) -> StopReport {
        let launch = self.launch();
        let (id, generation) = (launch.id().clone(), launch.generation());
        let present = !matches!(
            unit_state(&self.systemctl, &self.unit),
            Ok(UnitState::NotFound)
        );
        // `StopRequested` fences and signals where the state calls for it;
        // a terminal Launch refuses it, which changes nothing here.
        let _ = self.step(LaunchEvent::StopRequested);
        // Fence unconditionally (sticky, idempotent): a Launch still
        // `Preparing`, or one whose stop transition has no `Revoke`, is
        // fenced too. What crossed before this point and is still running
        // is the unknown external outcome.
        let outcomes_unknown = self
            .fences
            .fence(&id, generation)
            .into_iter()
            .map(|f| f.op)
            .collect();
        stop_scope(&self.systemctl, &self.unit);
        let scope = if !wait_unit_gone(&self.systemctl, &self.unit) {
            ScopeStop::Unconfirmed
        } else if present {
            ScopeStop::Reaped
        } else {
            ScopeStop::AlreadyGone
        };
        StopReport {
            fenced: matches!(self.fences.rule().entry(&id), Some(FenceEntry::Fenced(_))),
            launch: id,
            generation,
            scope,
            outcomes_unknown,
            state: self.launch().state(),
        }
    }

    fn register(
        &self,
        journal: &mpsc::Sender<JournalEntry>,
        manifest: &IsolationManifest,
    ) -> Result<(), LaunchError> {
        let (durable, done) = mpsc::channel();
        let entry = JournalEntry::Register {
            launch: self.launch(),
            scope_unit: self.unit.clone(),
            manifest: manifest
                .command_line(None)
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
            durable,
        };
        journal
            .send(entry)
            .map_err(|_| LaunchError::Unregistered("journal writer gone".into()))?;
        match done.recv_timeout(REGISTRATION_TIMEOUT) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(LaunchError::Unregistered(err)),
            Err(_) => Err(LaunchError::Unregistered(format!(
                "not durable within {REGISTRATION_TIMEOUT:?}"
            ))),
        }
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
        } = self;
        let journal = lock(&cell.tracked).journal.clone();
        if let Some(journal) = &journal {
            cell.register(journal, &manifest)?;
        }
        *lock(&cell.broker) = Some(broker);
        let pty = pty::open()?;
        let bridge = Bridge::start(pty.master, attach_socket.clone())?;
        let (ready_read, ready_write) = pipe_with(PipeFlags::CLOEXEC).map_err(io::Error::from)?;
        let ready_fd = u32::try_from(ready_write.as_raw_fd())
            .map_err(|_| io::Error::other("negative descriptor"))?;
        let argv = manifest.command_line(Some(ready_fd));
        let mut args = argv.into_iter();
        let program = args.next().unwrap_or_default();
        let child = {
            let mut cmd = Command::new(program);
            cmd.args(args)
                .stdin(pty.slave.try_clone()?)
                .stdout(pty.slave.try_clone()?)
                .stderr(pty.slave);
            cmd::spawn_inheriting(cmd::user_manager(&mut cmd), ready_write)?
            // `cmd` drops here, closing the daemon's copies of the slave.
        };
        // From here a stop can reach the Launch, also during the readiness wait.
        lock(&registry).insert(manifest.launch().clone(), Arc::clone(&cell));
        let mut running = RunningLaunch {
            cell,
            child,
            bridge: Some(bridge),
            manifest,
            attach_socket,
            settled: false,
        };
        match await_ready(ready_read) {
            // A stop that landed during setup leaves the Launch terminal, so
            // `ScopeSpawned` is refused and the drop tears the scope down.
            Readiness::Ready => {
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

fn await_ready(read: OwnedFd) -> Readiness {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut got = Vec::new();
        let _ = File::from(read)
            .take(READY.len() as u64)
            .read_to_end(&mut got);
        let _ = tx.send(got == READY);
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
    pub fn wait(mut self) -> Result<LaunchOutcome, LaunchError> {
        let status = self.child.wait()?;
        let code = exit_code(status);
        self.cell
            .step_from(LaunchState::Running, LaunchEvent::ProcessExited(code))?;
        self.settle(Some(code))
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
                Ok(Some(status)) => return Some(exit_code(status)),
                Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
                Ok(None) | Err(_) => {
                    let _ = self.child.kill();
                    return self.child.wait().ok().map(exit_code);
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

    /// Cleanup outside the state machine (setup failures and drop): fence,
    /// stop the scope, reap the leader, confirm the scope gone, drain the
    /// PTY. Every step is bounded: at most `systemctl stop`'s budget, then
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
    fn fail_setup(&mut self, event: LaunchEvent) -> Launch {
        let _ = self.cell.step(event);
        self.cell.launch()
    }
}

impl Drop for RunningLaunch {
    /// Last-resort cleanup with the same bounds as [`RunningLaunch::teardown`].
    /// A drop cannot report an unconfirmed scope; `wait`, `stop` and the
    /// setup errors do.
    fn drop(&mut self) {
        if !self.settled {
            let _ = self.teardown();
        }
    }
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(-1)
}
