//! The Tier-1 Launch supervisor: the only spawn path for Launch processes
//! (ADR-0002 §1). It drives the pure `tomte_core::launch` machine and carries
//! out its effects in order.
//!
//! ```text
//! prepare: probe host ── miss ──> Failed(IsolationUnsupported), nothing created
//!          manifest + private clone + socket dir
//! spawn:   PTY + attach bridge, scope spawned and seen active ──> Running, Authorize
//! wait:    leader exit ──> Revoke, reap scope ──> ExitedReportPending(Exited(code))
//! stop:    Revoke, stop scope (SIGTERM, grace, SIGKILL) ──> Failed(Stopped)
//! ```
//!
//! S1-07 keeps the Launch record and the fence table in memory; durable
//! registration before spawn and the linearized fence arrive with S1-05 and
//! S1-08.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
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
use crate::workspace;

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
    /// The scope never became active within [`SETUP_TIMEOUT`]; the process
    /// was killed and the Launch is `Failed(SetupTimeout)`.
    SetupTimeout(Launch),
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
            Self::SetupTimeout(_) => write!(f, "scope not active within {SETUP_TIMEOUT:?}"),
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

    /// Polls until the scope unit is gone, then records `ScopeReaped`; after
    /// [`REAP_KILL_ESCALATION`] records `ReapDeadlineExpired` instead.
    fn confirm_reaped(&mut self) -> Result<(), LaunchError> {
        let unit = self.unit();
        let deadline = Instant::now() + REAP_KILL_ESCALATION;
        loop {
            match unit_state(&self.systemctl, &unit) {
                Ok(UnitState::NotFound) => return self.step(LaunchEvent::ScopeReaped),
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
                return self.step(LaunchEvent::ReapDeadlineExpired);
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

    /// Spawns the scope on a fresh PTY and waits until systemd reports it
    /// active (or the leader already exited).
    pub fn spawn(self) -> Result<RunningLaunch, LaunchError> {
        let Self {
            mut tracked,
            manifest,
            attach_socket,
        } = self;
        let pty = pty::open()?;
        let bridge = Bridge::start(pty.master, attach_socket.clone())?;
        let argv = manifest.command_line();
        let mut args = argv.into_iter();
        let program = args.next().unwrap_or_default();
        let mut child = {
            let mut cmd = Command::new(program);
            cmd.args(args)
                .stdin(pty.slave.try_clone()?)
                .stdout(pty.slave.try_clone()?)
                .stderr(pty.slave);
            cmd::user_manager(&mut cmd).spawn()?
            // `cmd` drops here, closing the daemon's copies of the slave.
        };
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let unit = tracked.unit();
        loop {
            let active = matches!(unit_state(&tracked.systemctl, &unit), Ok(UnitState::Active));
            if active || child.try_wait()?.is_some() {
                break;
            }
            if Instant::now() >= deadline {
                tracked.stop_scope();
                let _ = child.kill();
                let _ = child.wait();
                tracked.step(LaunchEvent::SetupTimeout)?;
                bridge.join();
                return Err(LaunchError::SetupTimeout(tracked.launch));
            }
            thread::sleep(POLL);
        }
        tracked.step(LaunchEvent::ScopeSpawned)?;
        Ok(RunningLaunch {
            tracked,
            child,
            bridge: Some(bridge),
            manifest,
            attach_socket,
            settled: false,
        })
    }
}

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

impl fmt::Debug for Bridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Bridge")
    }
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
        let deadline = Instant::now() + REAP_KILL_ESCALATION;
        let status = loop {
            if let Some(status) = self.child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                break self.child.wait()?;
            }
            thread::sleep(POLL);
        };
        self.settle(Some(exit_code(status)))
    }

    fn settle(&mut self, exit_code: Option<i32>) -> Result<LaunchOutcome, LaunchError> {
        self.settled = true;
        self.tracked.confirm_reaped()?;
        if let Some(bridge) = self.bridge.take() {
            bridge.join();
        }
        Ok(LaunchOutcome {
            launch: self.tracked.launch.clone(),
            exit_code,
            incidents: self.tracked.incidents.clone(),
        })
    }
}

impl Drop for RunningLaunch {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let _ = self.tracked.step(LaunchEvent::StopRequested);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(-1)
}
