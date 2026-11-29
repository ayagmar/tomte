//! Restart reconciliation of Launches (ADR-0002 §1, §4).
//!
//! After a restart every non-terminal Launch replayed from SQLite has
//! received `DaemonRestarted` and is adopted by the supervisor with no token,
//! so none can dispatch. Each is then probed strictly by its deterministic
//! scope unit, never by PID:
//!
//! - **verified live** (`ActiveState=active`): `ScopeConfirmedLive` moves it
//!   to `AwaitingReauthorization`. Liveness is not authorization: the old
//!   token stays denied, and without an owner reauthorization the scope is
//!   fenced and stopped at the reauthorization deadline;
//! - **verified gone** (unit not loaded, and no launcher holds the
//!   Launch's launcher lock): `ScopeConfirmedGone`. A launcher from before
//!   the restart that still holds it could yet create the scope, so that
//!   probe is unidentifiable;
//! - **unidentifiable** (any other answer, or `systemctl` failing): the
//!   Launch stays `Unreachable` and is probed again; nothing is signalled or
//!   adopted. Only the probe deadline ends it, as `Failed(ReapUnconfirmed)`
//!   with a `ScopeUnconfirmed` incident.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use tomte_core::ids::LaunchId;
use tomte_core::launch::{
    LaunchEvent, LaunchState, REAUTHORIZATION_DEADLINE, SCOPE_PROBE_DEADLINE,
};

use crate::supervisor::{LaunchError, Supervisor, UnitState, unit_state, wait_unit_gone};

/// Time between scope probes.
const PROBE_INTERVAL: Duration = Duration::from_millis(250);

/// Reconciliation deadlines; the defaults are the spec's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadlines {
    /// How long an unidentifiable scope is probed before
    /// `ProbeDeadlineExpired`.
    pub scope_probe: Duration,
    /// How long a live scope waits for reauthorization before it is fenced
    /// and stopped.
    pub reauthorization: Duration,
}

impl Default for Deadlines {
    fn default() -> Self {
        Self {
            scope_probe: SCOPE_PROBE_DEADLINE,
            reauthorization: REAUTHORIZATION_DEADLINE,
        }
    }
}

/// What a deterministic scope probe established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeProbe {
    /// The unit is loaded and active.
    Live,
    /// The unit is not loaded.
    Gone,
    /// Neither could be established.
    Unidentifiable(String),
}

/// Probes `unit` by name.
pub fn probe_scope(systemctl: &Path, unit: &str) -> ScopeProbe {
    match unit_state(systemctl, unit) {
        Ok(UnitState::Active) => ScopeProbe::Live,
        Ok(UnitState::NotFound) => ScopeProbe::Gone,
        Ok(state @ (UnitState::Failed | UnitState::Other)) => {
            ScopeProbe::Unidentifiable(format!("{state:?}"))
        }
        Err(err) => ScopeProbe::Unidentifiable(err.to_string()),
    }
}

impl Supervisor {
    /// Drives an adopted Launch until it no longer needs the reconciler:
    /// `ExitedReportPending` or terminal. A concurrent stop is honoured: its
    /// `Reaping` is followed through to `ScopeReaped`.
    pub fn reconcile(
        &self,
        launch: &LaunchId,
        deadlines: Deadlines,
    ) -> Result<LaunchState, LaunchError> {
        let cell = self.cell(launch)?;
        let started = Instant::now();
        let mut live_since: Option<Instant> = None;
        loop {
            let state = cell.launch().state();
            let event = match state {
                LaunchState::Unreachable(_) => match cell.probe() {
                    ScopeProbe::Live => Some(LaunchEvent::ScopeConfirmedLive),
                    ScopeProbe::Gone => Some(LaunchEvent::ScopeConfirmedGone),
                    ScopeProbe::Unidentifiable(_) => (started.elapsed() >= deadlines.scope_probe)
                        .then_some(LaunchEvent::ProbeDeadlineExpired),
                },
                LaunchState::AwaitingReauthorization(_) => {
                    let since = *live_since.get_or_insert_with(Instant::now);
                    match cell.probe() {
                        ScopeProbe::Gone => Some(LaunchEvent::ScopeConfirmedGone),
                        ScopeProbe::Live | ScopeProbe::Unidentifiable(_) => (since.elapsed()
                            >= deadlines.reauthorization)
                            .then_some(LaunchEvent::ReauthorizationDeadlineExpired),
                    }
                }
                LaunchState::Reaping(_) => Some(
                    if wait_unit_gone(&cell.systemctl, &cell.unit) && cell.launcher_quiescent() {
                        LaunchEvent::ScopeReaped
                    } else {
                        LaunchEvent::ReapDeadlineExpired
                    },
                ),
                LaunchState::Preparing
                | LaunchState::Running
                | LaunchState::ExitedReportPending(_)
                | LaunchState::Completed
                | LaunchState::Failed(_) => return Ok(state),
            };
            match event {
                // A concurrent stop may have moved the state; then the event
                // is not applied and the loop looks again.
                Some(event) => {
                    cell.step_from(state, event)?;
                }
                None => thread::sleep(PROBE_INTERVAL),
            }
        }
    }
}
