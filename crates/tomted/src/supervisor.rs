//! The Tier-1 Launch supervisor: the only spawn path for Launch processes
//! (ADR-0002 §1). It drives the pure `tomte_core::launch` machine and carries
//! out its effects in order.
//!
//! ```text
//! prepare: probe host ── miss ──> Failed(IsolationUnsupported), nothing created
//!          manifest + private clone + socket dir
//! spawn:   PTY + attach bridge + readiness pipe; helper reports ready after
//!          sealing fds and enforcing Landlock ──> Running, Authorize
//!          (exit before ready ──> Failed(IsolationUnsupported))
//! wait:    leader exit ──> Revoke, reap scope ──> ExitedReportPending(Exited(code))
//! stop:    Revoke, stop scope (SIGTERM, grace, SIGKILL) ──> Failed(Stopped)
//! ```
//!
//! S1-07 keeps the Launch record and the fence table in memory; durable
//! registration before spawn and the linearized fence arrive with S1-05 and
//! S1-08.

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

use tomte_core::fence::{FenceRefusal, FenceTable};
use tomte_core::ids::{AttemptId, Generation, LaunchId};
use tomte_core::launch::{
    ATTACH_DIR, Launch, LaunchEffect, LaunchEvent, LaunchIncident, LaunchRefusal, LaunchState,
    REAP_KILL_ESCALATION, REAP_TERM_GRACE, SETUP_TIMEOUT, attach_socket_file,
};

use crate::attach::Bridge;
use crate::cmd;
use crate::host::{self, HostTools, Unavailable};
use crate::manifest::{
    IsolationManifest, LaunchDirs, ManifestError, ResourceLimits, validate_launch_id,
};
use crate::pty;
use crate::sandbox::READY;
use crate::workspace;
use rustix::pipe::{PipeFlags, pipe_with};

const POLL: Duration = Duration::from_millis(25);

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

type Fence = Arc<Mutex<FenceTable>>;

fn lock(fence: &Fence) -> MutexGuard<'_, FenceTable> {
    fence.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The supervisor for one daemon state directory.
#[derive(Debug)]
pub struct Supervisor {
    tools: HostTools,
    state_dir: PathBuf,
    fence: Fence,
}

impl Supervisor {
    /// A supervisor over `state_dir` (created `0700`). The fence table starts
    /// empty: nothing is authorized until a Launch spawns.
    pub fn new(tools: HostTools, state_dir: PathBuf) -> io::Result<Self> {
        workspace::private_dir(&state_dir.join(ATTACH_DIR))?;
        workspace::private_dir(&state_dir.join("launches"))?;
        Ok(Self {
            tools,
            state_dir,
            fence: Arc::new(Mutex::new(FenceTable::at_startup())),
        })
    }

    /// A copy of the fence table.
    pub fn fence_table(&self) -> FenceTable {
        lock(&self.fence).clone()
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

    /// Probes the host, builds the manifest and the private workspace. Fails
    /// closed: on any probe miss nothing is created.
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
        if attach_socket.as_os_str().len() > crate::attach::MAX_SOCKET_PATH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("attach socket path too long: {}", attach_socket.display()),
            )
            .into());
        }
        workspace::create(&self.tools.git, &spec.source_repo, &dirs)?;
        Ok(PreparedLaunch {
            tracked: Tracked {
                launch,
                fence: Arc::clone(&self.fence),
                systemctl: self.tools.systemctl.clone(),
                incidents: Vec::new(),
            },
            manifest,
            attach_socket,
        })
    }
}

/// The Launch record plus what its effects act on.
#[derive(Debug)]
struct Tracked {
    launch: Launch,
    fence: Fence,
    systemctl: PathBuf,
    incidents: Vec<LaunchIncident>,
}

impl Tracked {
    fn unit(&self) -> String {
        tomte_core::launch::scope_unit(self.launch.id())
    }

    /// Applies `event` and carries out its effects in the returned order.
    fn step(&mut self, event: LaunchEvent) -> Result<(), LaunchError> {
        let step = self.launch.apply(event).map_err(LaunchError::Refused)?;
        self.launch = step.launch;
        for effect in step.effects {
            match effect {
                LaunchEffect::Authorize(generation) => lock(&self.fence)
                    .authorize(self.launch.id(), generation)
                    .map_err(LaunchError::Fence)?,
                LaunchEffect::Revoke(generation) => {
                    lock(&self.fence).fence(self.launch.id(), generation);
                }
                LaunchEffect::SignalScope | LaunchEffect::ReapDescendants => self.stop_scope(),
                LaunchEffect::RaiseIncident(incident) => self.incidents.push(incident),
            }
        }
        Ok(())
    }

    /// `systemctl --user stop`: SIGTERM to every process in the scope, then
    /// SIGKILL after `TimeoutStopSec` ([`REAP_TERM_GRACE`]). Errors are not
    /// fatal here: [`Tracked::confirm_reaped`] decides.
    fn stop_scope(&self) {
        let unit = self.unit();
        if matches!(unit_state(&self.systemctl, &unit), Ok(UnitState::NotFound)) {
            return;
        }
        let _ = cmd::run(
            cmd::user_manager(&mut Command::new(&self.systemctl))
                .args(["--user", "stop", "--", &unit]),
            REAP_TERM_GRACE + REAP_KILL_ESCALATION,
        );
    }

    /// Polls up to [`REAP_KILL_ESCALATION`] until the scope unit is gone,
    /// clearing a `failed` unit on the way.
    fn wait_unit_gone(&self) -> bool {
        let unit = self.unit();
        let deadline = Instant::now() + REAP_KILL_ESCALATION;
        loop {
            match unit_state(&self.systemctl, &unit) {
                Ok(UnitState::NotFound) => return true,
                Ok(UnitState::Failed) => {
                    let _ = cmd::run(
                        cmd::user_manager(&mut Command::new(&self.systemctl)).args([
                            "--user",
                            "reset-failed",
                            "--",
                            &unit,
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

/// A Launch with its workspace ready and nothing spawned.
#[derive(Debug)]
pub struct PreparedLaunch {
    tracked: Tracked,
    manifest: IsolationManifest,
    attach_socket: PathBuf,
}

impl PreparedLaunch {
    /// The Launch record (`Preparing`).
    pub fn launch(&self) -> &Launch {
        &self.tracked.launch
    }

    /// The manifest the Launch will run under.
    pub fn manifest(&self) -> &IsolationManifest {
        &self.manifest
    }

    /// Spawns the scope on a fresh PTY and waits for the sandbox helper to
    /// report readiness, which it does only after sealing inherited
    /// descriptors and enforcing Landlock. Only then is the Launch `Running`
    /// and authorized. From the moment of spawn the returned or dropped
    /// [`RunningLaunch`] owns cleanup, so every error path stops the scope.
    pub fn spawn(self) -> Result<RunningLaunch, LaunchError> {
        let Self {
            tracked,
            manifest,
            attach_socket,
        } = self;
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
        let mut running = RunningLaunch {
            tracked,
            child,
            bridge: Some(bridge),
            manifest,
            attach_socket,
            settled: false,
        };
        match await_ready(ready_read) {
            Readiness::Ready => {
                running.tracked.step(LaunchEvent::ScopeSpawned)?;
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
    tracked: Tracked,
    child: Child,
    bridge: Option<Bridge>,
    manifest: IsolationManifest,
    attach_socket: PathBuf,
    settled: bool,
}

impl RunningLaunch {
    /// The Launch record.
    pub fn launch(&self) -> &Launch {
        &self.tracked.launch
    }

    /// The state.
    pub fn state(&self) -> LaunchState {
        self.tracked.launch.state()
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
    /// outcome (`ExitedReportPending(Exited(code))` when reaped).
    pub fn wait(mut self) -> Result<LaunchOutcome, LaunchError> {
        let status = self.child.wait()?;
        let code = exit_code(status);
        self.tracked.step(LaunchEvent::ProcessExited(code))?;
        self.settle(Some(code))
    }

    /// Revokes, stops the scope (SIGTERM, grace, SIGKILL), reaps the leader
    /// and returns the outcome (`Failed(Stopped)` when reaped).
    pub fn stop(mut self) -> Result<LaunchOutcome, LaunchError> {
        self.tracked.step(LaunchEvent::StopRequested)?;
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
        let reaped = self.tracked.wait_unit_gone();
        self.settled = true;
        self.tracked.step(if reaped {
            LaunchEvent::ScopeReaped
        } else {
            LaunchEvent::ReapDeadlineExpired
        })?;
        let pty_closed = reaped && self.bridge.take().is_some_and(|b| b.join(PTY_DRAIN));
        Ok(LaunchOutcome {
            launch: self.tracked.launch.clone(),
            exit_code,
            incidents: self.tracked.incidents.clone(),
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
        let (id, generation) = (
            self.tracked.launch.id().clone(),
            self.tracked.launch.generation(),
        );
        lock(&self.tracked.fence).fence(&id, generation);
        self.tracked.stop_scope();
        let exit_code = self.reap_leader();
        let scope = if self.tracked.wait_unit_gone() {
            ScopeCleanup::Reaped {
                pty_closed: self.bridge.take().is_some_and(|b| b.join(PTY_DRAIN)),
            }
        } else {
            self.tracked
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
        let _ = self.tracked.step(event);
        self.tracked.launch.clone()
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
