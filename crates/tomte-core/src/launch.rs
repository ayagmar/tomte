//! `Launch`: the isolated process lifecycle (`docs/spec/state-machines.md` §2,
//! ADR-0002).
//!
//! Transitions return ordered [`LaunchEffect`]s for the supervisor to carry
//! out, so "revoke mutation capability before signaling or reaping the scope"
//! is a property of the returned list. The generation is fixed at
//! registration and no event changes it. A heartbeat timeout never declares a
//! Launch dead: only a deterministic scope probe (or its deadline) does.

use core::time::Duration;

use crate::ids::{AttemptId, Generation, LaunchId};

/// Host capability probe and private workspace setup budget.
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Deterministic scope probe budget for an `Unreachable` Launch.
pub const SCOPE_PROBE_DEADLINE: Duration = Duration::from_secs(30);
/// Budget for an owner to reauthorize a live scope found after a restart,
/// before it is fenced and stopped.
pub const REAUTHORIZATION_DEADLINE: Duration = Duration::from_secs(30);
/// Grace between SIGTERM and SIGKILL while reaping.
pub const REAP_TERM_GRACE: Duration = Duration::from_secs(10);
/// Time after SIGKILL before an unconfirmed reap escalates.
pub const REAP_KILL_ESCALATION: Duration = Duration::from_secs(15);
/// Budget for the owning Attempt to consume the exit report.
pub const REPORT_ACK_DEADLINE: Duration = Duration::from_secs(60);

/// Why a Launch was forced to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    /// An owner or Attempt stop request.
    StopRequested,
    /// The progress deadline passed.
    ProgressTimeout,
    /// A scope found live after a restart was not reauthorized in time.
    NotReauthorized,
}

/// How the leader process ended, carried through `Reaping`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitKind {
    /// The leader exited by itself with this code.
    Normal(i32),
    /// Tomte stopped the Launch.
    Forced(StopCause),
}

/// How the exit became known, carried into `ExitedReportPending`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitRecord {
    /// The leader exited with this code and the scope was reaped.
    Exited(i32),
    /// After a restart the deterministic scope was confirmed gone; the exit
    /// code is not known.
    ScopeGone,
}

/// Why a Launch entered `Unreachable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnreachableOrigin {
    /// The daemon restarted between registration and confirmed spawn.
    RestartWhilePreparing,
    /// The daemon restarted while the Launch was running.
    RestartWhileRunning,
}

/// Terminal failure reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureReason {
    /// A required isolation capability is missing; nothing was spawned.
    IsolationUnsupported,
    /// Setup did not finish in time.
    SetupTimeout,
    /// Stopped by request.
    Stopped,
    /// The scope could not be confirmed empty or identified.
    ReapUnconfirmed,
    /// The exit report never arrived.
    ReportMissing,
    /// The exit report failed validation.
    ReportInvalid,
    /// Stopped for missing the progress deadline.
    ProgressTimeout,
    /// The daemon restarted before the scope was spawned, and the scope is gone.
    Crash,
    /// A scope found live after a restart was stopped without reauthorization.
    NotReauthorized,
}

/// The `Launch` lifecycle states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchState {
    /// Registered; probing host capabilities and building the workspace.
    Preparing,
    /// Spawned and authorized at its generation.
    Running,
    /// Scope status unconfirmed; mutation capability denied.
    Unreachable(UnreachableOrigin),
    /// Scope verified live after a restart, but liveness is not authorization:
    /// capability stays denied until an explicit reauthorization.
    AwaitingReauthorization(UnreachableOrigin),
    /// Capability revoked; waiting for the scope to be confirmed empty.
    Reaping(ExitKind),
    /// Scope gone; waiting for the owning Attempt to consume the report.
    ExitedReportPending(ExitRecord),
    /// Terminal: fenced, reaped, and report consumed.
    Completed,
    /// Terminal failure.
    Failed(FailureReason),
}

impl LaunchState {
    /// Terminal states refuse every event.
    pub fn is_terminal(&self) -> bool {
        match self {
            Self::Completed | Self::Failed(_) => true,
            Self::Preparing
            | Self::Running
            | Self::Unreachable(_)
            | Self::AwaitingReauthorization(_)
            | Self::Reaping(_)
            | Self::ExitedReportPending(_) => false,
        }
    }
}

/// Events the `Launch` machine accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchEvent {
    /// A required host capability or manifest check failed.
    CapabilityProbeFailed,
    /// Setup exceeded [`SETUP_TIMEOUT`].
    SetupTimeout,
    /// An owner or Attempt asked to stop.
    StopRequested,
    /// The daemon restarted.
    DaemonRestarted,
    /// The scope was spawned after durable registration, with a valid manifest.
    ScopeSpawned,
    /// The leader process exited with this code.
    ProcessExited(i32),
    /// The progress deadline passed.
    ProgressTimeout,
    /// The supervisor missed the heartbeat.
    HeartbeatTimedOut,
    /// The deterministic scope was verified live. Proves liveness only.
    ScopeConfirmedLive,
    /// The owner explicitly reauthorized a live scope found after a restart.
    /// Positive proof is required: the absence of a recorded stop is not
    /// proof, because a stop may have been recorded only in memory
    /// (ADR-0002 §4).
    OwnerReauthorized,
    /// [`REAUTHORIZATION_DEADLINE`] passed without reauthorization.
    ReauthorizationDeadlineExpired,
    /// The deterministic scope was confirmed absent.
    ScopeConfirmedGone,
    /// The scope probe deadline passed without identifying the scope.
    ProbeDeadlineExpired,
    /// The scope is confirmed empty: leader and all descendants gone.
    ScopeReaped,
    /// The reap escalation deadline passed.
    ReapDeadlineExpired,
    /// The owning Attempt ingested a valid report.
    ReportConsumed,
    /// No report was produced.
    ReportMissing,
    /// The report failed validation.
    ReportInvalid,
    /// [`REPORT_ACK_DEADLINE`] passed.
    AckDeadlineExpired,
}

/// Incidents a Launch raises for the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchIncident {
    /// A scope could not be confirmed empty or identified; automatic
    /// successors are blocked.
    ScopeUnconfirmed,
}

/// Side effects for the supervisor, in the order they must happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchEffect {
    /// Authorize broker dispatch at this generation (`FenceTable::authorize`).
    Authorize(Generation),
    /// Fence this generation at the ordering point (`FenceTable::fence`).
    Revoke(Generation),
    /// SIGTERM the scope, then SIGKILL after [`REAP_TERM_GRACE`].
    SignalScope,
    /// Reap remaining descendants of an exited leader.
    ReapDescendants,
    /// Raise an incident.
    RaiseIncident(LaunchIncident),
}

/// Why the `Launch` machine refused an event. A refused event changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchRefusal {
    /// The Launch is terminal.
    Terminal,
    /// The event has no transition from the current state.
    NotValidInState,
}

/// One registered Launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    id: LaunchId,
    attempt: AttemptId,
    generation: Generation,
    state: LaunchState,
}

/// The result of an accepted event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchStep {
    /// The Launch after the event.
    pub launch: Launch,
    /// Effects to carry out, in order.
    pub effects: Vec<LaunchEffect>,
}

impl Launch {
    /// A Launch as durably registered, in `Preparing`, before any spawn.
    pub fn registered(id: LaunchId, attempt: AttemptId, generation: Generation) -> Self {
        Self {
            id,
            attempt,
            generation,
            state: LaunchState::Preparing,
        }
    }

    /// The Launch id.
    pub fn id(&self) -> &LaunchId {
        &self.id
    }

    /// The owning Attempt.
    pub fn attempt(&self) -> &AttemptId {
        &self.attempt
    }

    /// The immutable generation.
    pub fn generation(&self) -> Generation {
        self.generation
    }

    /// The current state.
    pub fn state(&self) -> LaunchState {
        self.state
    }

    /// Applies `event`. The transition table is
    /// `docs/spec/state-machines.md` §2.
    pub fn apply(&self, event: LaunchEvent) -> Result<LaunchStep, LaunchRefusal> {
        let generation = self.generation;
        let (next, effects) = match self.state {
            LaunchState::Preparing => match event {
                LaunchEvent::CapabilityProbeFailed => (
                    LaunchState::Failed(FailureReason::IsolationUnsupported),
                    vec![],
                ),
                LaunchEvent::SetupTimeout => {
                    (LaunchState::Failed(FailureReason::SetupTimeout), vec![])
                }
                LaunchEvent::StopRequested => (LaunchState::Failed(FailureReason::Stopped), vec![]),
                LaunchEvent::DaemonRestarted => (
                    LaunchState::Unreachable(UnreachableOrigin::RestartWhilePreparing),
                    vec![],
                ),
                LaunchEvent::ScopeSpawned => (
                    LaunchState::Running,
                    vec![LaunchEffect::Authorize(generation)],
                ),
                LaunchEvent::ProcessExited(_)
                | LaunchEvent::ProgressTimeout
                | LaunchEvent::HeartbeatTimedOut
                | LaunchEvent::ScopeConfirmedLive
                | LaunchEvent::ScopeConfirmedGone
                | LaunchEvent::ProbeDeadlineExpired
                | LaunchEvent::ScopeReaped
                | LaunchEvent::ReapDeadlineExpired
                | LaunchEvent::ReportConsumed
                | LaunchEvent::ReportMissing
                | LaunchEvent::ReportInvalid
                | LaunchEvent::AckDeadlineExpired
                | LaunchEvent::OwnerReauthorized
                | LaunchEvent::ReauthorizationDeadlineExpired => {
                    return Err(LaunchRefusal::NotValidInState);
                }
            },
            LaunchState::Running => match event {
                LaunchEvent::ProcessExited(code) => (
                    LaunchState::Reaping(ExitKind::Normal(code)),
                    vec![
                        LaunchEffect::Revoke(generation),
                        LaunchEffect::ReapDescendants,
                    ],
                ),
                LaunchEvent::StopRequested => forced(generation, StopCause::StopRequested),
                LaunchEvent::ProgressTimeout => forced(generation, StopCause::ProgressTimeout),
                // Broker tokens are denied by default after a restart.
                LaunchEvent::DaemonRestarted => (
                    LaunchState::Unreachable(UnreachableOrigin::RestartWhileRunning),
                    vec![],
                ),
                // Heartbeats never change the lifecycle; stalls end through
                // the progress deadline.
                LaunchEvent::HeartbeatTimedOut => (self.state, vec![]),
                LaunchEvent::CapabilityProbeFailed
                | LaunchEvent::SetupTimeout
                | LaunchEvent::ScopeSpawned
                | LaunchEvent::ScopeConfirmedLive
                | LaunchEvent::ScopeConfirmedGone
                | LaunchEvent::ProbeDeadlineExpired
                | LaunchEvent::ScopeReaped
                | LaunchEvent::ReapDeadlineExpired
                | LaunchEvent::ReportConsumed
                | LaunchEvent::ReportMissing
                | LaunchEvent::ReportInvalid
                | LaunchEvent::AckDeadlineExpired
                | LaunchEvent::OwnerReauthorized
                | LaunchEvent::ReauthorizationDeadlineExpired => {
                    return Err(LaunchRefusal::NotValidInState);
                }
            },
            LaunchState::Unreachable(origin) => match event {
                LaunchEvent::ScopeConfirmedLive => {
                    (LaunchState::AwaitingReauthorization(origin), vec![])
                }
                LaunchEvent::ScopeConfirmedGone => match origin {
                    UnreachableOrigin::RestartWhilePreparing => {
                        (LaunchState::Failed(FailureReason::Crash), vec![])
                    }
                    UnreachableOrigin::RestartWhileRunning => (
                        LaunchState::ExitedReportPending(ExitRecord::ScopeGone),
                        vec![LaunchEffect::Revoke(generation)],
                    ),
                },
                LaunchEvent::StopRequested => forced(generation, StopCause::StopRequested),
                LaunchEvent::ProbeDeadlineExpired => (
                    LaunchState::Failed(FailureReason::ReapUnconfirmed),
                    vec![
                        LaunchEffect::Revoke(generation),
                        LaunchEffect::RaiseIncident(LaunchIncident::ScopeUnconfirmed),
                    ],
                ),
                // Never dead on a heartbeat alone; a restart changes nothing known.
                LaunchEvent::HeartbeatTimedOut | LaunchEvent::DaemonRestarted => {
                    (self.state, vec![])
                }
                LaunchEvent::CapabilityProbeFailed
                | LaunchEvent::SetupTimeout
                | LaunchEvent::ScopeSpawned
                | LaunchEvent::ProcessExited(_)
                | LaunchEvent::ProgressTimeout
                | LaunchEvent::ScopeReaped
                | LaunchEvent::ReapDeadlineExpired
                | LaunchEvent::ReportConsumed
                | LaunchEvent::ReportMissing
                | LaunchEvent::ReportInvalid
                | LaunchEvent::AckDeadlineExpired
                | LaunchEvent::OwnerReauthorized
                | LaunchEvent::ReauthorizationDeadlineExpired => {
                    return Err(LaunchRefusal::NotValidInState);
                }
            },
            LaunchState::AwaitingReauthorization(origin) => match event {
                LaunchEvent::OwnerReauthorized => (
                    LaunchState::Running,
                    vec![LaunchEffect::Authorize(generation)],
                ),
                LaunchEvent::ReauthorizationDeadlineExpired => {
                    forced(generation, StopCause::NotReauthorized)
                }
                LaunchEvent::StopRequested => forced(generation, StopCause::StopRequested),
                LaunchEvent::ScopeConfirmedGone => match origin {
                    UnreachableOrigin::RestartWhilePreparing => {
                        (LaunchState::Failed(FailureReason::Crash), vec![])
                    }
                    UnreachableOrigin::RestartWhileRunning => (
                        LaunchState::ExitedReportPending(ExitRecord::ScopeGone),
                        vec![LaunchEffect::Revoke(generation)],
                    ),
                },
                // Another restart: probe the scope again.
                LaunchEvent::DaemonRestarted => (LaunchState::Unreachable(origin), vec![]),
                LaunchEvent::HeartbeatTimedOut | LaunchEvent::ScopeConfirmedLive => {
                    (self.state, vec![])
                }
                LaunchEvent::CapabilityProbeFailed
                | LaunchEvent::SetupTimeout
                | LaunchEvent::ScopeSpawned
                | LaunchEvent::ProcessExited(_)
                | LaunchEvent::ProgressTimeout
                | LaunchEvent::ProbeDeadlineExpired
                | LaunchEvent::ScopeReaped
                | LaunchEvent::ReapDeadlineExpired
                | LaunchEvent::ReportConsumed
                | LaunchEvent::ReportMissing
                | LaunchEvent::ReportInvalid
                | LaunchEvent::AckDeadlineExpired => return Err(LaunchRefusal::NotValidInState),
            },
            LaunchState::Reaping(exit) => match event {
                LaunchEvent::ScopeReaped => match exit {
                    ExitKind::Normal(code) => (
                        LaunchState::ExitedReportPending(ExitRecord::Exited(code)),
                        vec![],
                    ),
                    ExitKind::Forced(StopCause::StopRequested) => {
                        (LaunchState::Failed(FailureReason::Stopped), vec![])
                    }
                    ExitKind::Forced(StopCause::NotReauthorized) => {
                        (LaunchState::Failed(FailureReason::NotReauthorized), vec![])
                    }
                    ExitKind::Forced(StopCause::ProgressTimeout) => {
                        (LaunchState::Failed(FailureReason::ProgressTimeout), vec![])
                    }
                },
                LaunchEvent::ReapDeadlineExpired | LaunchEvent::DaemonRestarted => (
                    LaunchState::Failed(FailureReason::ReapUnconfirmed),
                    vec![LaunchEffect::RaiseIncident(
                        LaunchIncident::ScopeUnconfirmed,
                    )],
                ),
                // Already fenced and reaping: a repeated stop is a no-op.
                LaunchEvent::StopRequested => (self.state, vec![]),
                LaunchEvent::CapabilityProbeFailed
                | LaunchEvent::SetupTimeout
                | LaunchEvent::ScopeSpawned
                | LaunchEvent::ProcessExited(_)
                | LaunchEvent::ProgressTimeout
                | LaunchEvent::HeartbeatTimedOut
                | LaunchEvent::ScopeConfirmedLive
                | LaunchEvent::ScopeConfirmedGone
                | LaunchEvent::ProbeDeadlineExpired
                | LaunchEvent::ReportConsumed
                | LaunchEvent::ReportMissing
                | LaunchEvent::ReportInvalid
                | LaunchEvent::AckDeadlineExpired
                | LaunchEvent::OwnerReauthorized
                | LaunchEvent::ReauthorizationDeadlineExpired => {
                    return Err(LaunchRefusal::NotValidInState);
                }
            },
            LaunchState::ExitedReportPending(_) => match event {
                LaunchEvent::ReportConsumed => (LaunchState::Completed, vec![]),
                LaunchEvent::ReportMissing | LaunchEvent::AckDeadlineExpired => {
                    (LaunchState::Failed(FailureReason::ReportMissing), vec![])
                }
                LaunchEvent::ReportInvalid => {
                    (LaunchState::Failed(FailureReason::ReportInvalid), vec![])
                }
                // The scope is gone; nothing left to stop or re-probe.
                LaunchEvent::StopRequested | LaunchEvent::DaemonRestarted => (self.state, vec![]),
                LaunchEvent::CapabilityProbeFailed
                | LaunchEvent::SetupTimeout
                | LaunchEvent::ScopeSpawned
                | LaunchEvent::ProcessExited(_)
                | LaunchEvent::ProgressTimeout
                | LaunchEvent::HeartbeatTimedOut
                | LaunchEvent::ScopeConfirmedLive
                | LaunchEvent::ScopeConfirmedGone
                | LaunchEvent::ProbeDeadlineExpired
                | LaunchEvent::ScopeReaped
                | LaunchEvent::ReapDeadlineExpired
                | LaunchEvent::OwnerReauthorized
                | LaunchEvent::ReauthorizationDeadlineExpired => {
                    return Err(LaunchRefusal::NotValidInState);
                }
            },
            LaunchState::Completed | LaunchState::Failed(_) => return Err(LaunchRefusal::Terminal),
        };
        Ok(LaunchStep {
            launch: Self {
                state: next,
                ..self.clone()
            },
            effects,
        })
    }
}

/// Forced stop: fence at the ordering point, then signal the scope.
fn forced(generation: Generation, cause: StopCause) -> (LaunchState, Vec<LaunchEffect>) {
    (
        LaunchState::Reaping(ExitKind::Forced(cause)),
        vec![LaunchEffect::Revoke(generation), LaunchEffect::SignalScope],
    )
}

/// The deterministic systemd scope unit of a Launch (ADR-0002 §1), unique
/// on the host: `home` is [`home_tag`] of the daemon's state home, so two
/// state homes using the same Launch id never share a unit. Restart probes
/// find a Launch only by this name (persisted at registration), never by
/// PID.
pub fn scope_unit(id: &LaunchId, home: &str) -> String {
    format!("tomte-launch-{id}-{home}.scope")
}

/// A short deterministic tag for a state home: 64-bit FNV-1a of its
/// canonical path bytes, as 16 hex digits. Not a security boundary: it only
/// keeps one owner's state homes apart.
pub fn home_tag(canonical_home: &[u8]) -> String {
    let hash = canonical_home
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    format!("{hash:016x}")
}

/// Subdirectory of the daemon state directory holding owner attach sockets.
pub const ATTACH_DIR: &str = "attach";

/// File name of a Launch's owner attach socket inside [`ATTACH_DIR`].
pub fn attach_socket_file(id: &LaunchId) -> String {
    format!("{id}.sock")
}

/// Longest Launch id: keeps `tomte-<id>` within the 64-byte hostname limit
/// and the attach socket path short.
pub const MAX_LAUNCH_ID_LEN: usize = 48;

/// Whether `id` is safe as a systemd unit name, hostname and file name:
/// `[A-Za-z0-9][A-Za-z0-9_-]*`, at most [`MAX_LAUNCH_ID_LEN`] bytes. Rejects
/// path separators, dots and leading dashes, so an id can never traverse a
/// directory or be read as a command-line flag.
pub fn launch_id_is_unit_safe(id: &LaunchId) -> bool {
    let s = id.as_str();
    let mut chars = s.chars();
    s.len() <= MAX_LAUNCH_ID_LEN
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}
