//! Fail-closed Tier-1 host capability probe (ADR-0002 §2, P3).
//!
//! Every requirement is checked by running the real tool, and every miss is
//! reported; one miss is enough to refuse. A [`VerifiedHost`] can only come
//! from a probe with no misses, and an [`IsolationManifest`] can only be built
//! from a [`VerifiedHost`], so nothing spawns on an unprobed host.
//!
//! [`IsolationManifest`]: crate::manifest::IsolationManifest

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::cmd;
use crate::manifest;
use crate::sandbox;

/// Budget for each capability check.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Where `dev.tty.legacy_tiocsti` is exposed (P3 finding 4).
const LEGACY_TIOCSTI: &str = "/proc/sys/dev/tty/legacy_tiocsti";

/// The host executables the supervisor runs. Absolute paths: the daemon never
/// resolves a tool through `PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostTools {
    /// `bwrap` (bubblewrap).
    pub bwrap: PathBuf,
    /// `systemd-run`.
    pub systemd_run: PathBuf,
    /// `systemctl`.
    pub systemctl: PathBuf,
    /// util-linux `setsid`, which gives the Launch its PTY as controlling terminal.
    pub setsid: PathBuf,
    /// `git`, for the private workspace clone.
    pub git: PathBuf,
    /// The `tomted` binary, bind-mounted into the sandbox to enforce Landlock.
    pub sandbox_helper: PathBuf,
}

impl HostTools {
    /// The system tools under `/usr/bin`, with `sandbox_helper` as the
    /// Landlock helper (normally the running `tomted`).
    pub fn system(sandbox_helper: PathBuf) -> Self {
        Self {
            bwrap: "/usr/bin/bwrap".into(),
            systemd_run: "/usr/bin/systemd-run".into(),
            systemctl: "/usr/bin/systemctl".into(),
            setsid: "/usr/bin/setsid".into(),
            git: "/usr/bin/git".into(),
            sandbox_helper,
        }
    }
}

/// One Tier-1 requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requirement {
    /// Landlock ABI >= 6 with abstract-unix-socket and signal scoping.
    Landlock,
    /// Unprivileged user, PID, IPC and UTS namespaces through `bwrap`.
    Namespaces,
    /// Transient `systemd-run --user --scope` units.
    SystemdUserScope,
    /// `systemctl --user`, which stops scopes and confirms them gone.
    SystemctlUser,
    /// util-linux `setsid --ctty`.
    Setsid,
    /// `git` for the private clone.
    Git,
}

impl fmt::Display for Requirement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Landlock => "Landlock ABI >= 6 with abstract-unix and signal scoping",
            Self::Namespaces => "bwrap --unshare-user --unshare-pid --unshare-ipc --unshare-uts",
            Self::SystemdUserScope => "systemd-run --user --scope",
            Self::SystemctlUser => "systemctl --user",
            Self::Setsid => "setsid --ctty",
            Self::Git => "git",
        })
    }
}

/// A requirement that failed, with what was observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Missing {
    /// The requirement.
    pub requirement: Requirement,
    /// What the check observed.
    pub detail: String,
}

/// The host cannot run Tier-1 Launches. Nothing was spawned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable {
    /// Every failed requirement, in check order. Never empty.
    pub missing: Vec<Missing>,
}

impl Unavailable {
    /// Whether `requirement` is among the misses.
    pub fn lacks(&self, requirement: Requirement) -> bool {
        self.missing.iter().any(|m| m.requirement == requirement)
    }
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Tier-1 isolation unavailable:")?;
        for m in &self.missing {
            write!(f, " [{}: {}]", m.requirement, m.detail)?;
        }
        Ok(())
    }
}

impl std::error::Error for Unavailable {}

/// Whether TIOCSTI injection is disabled host-wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tiocsti {
    /// `dev.tty.legacy_tiocsti = 0`: a Launch cannot push input into a terminal.
    Disabled,
    /// Enabled, or the sysctl is missing (older kernels always allow it).
    EnabledOrUnknown,
}

/// Proof that every Tier-1 requirement passed on this host.
#[derive(Debug, Clone)]
pub struct VerifiedHost {
    tools: HostTools,
    tiocsti: Tiocsti,
}

impl VerifiedHost {
    /// The probed tools.
    pub fn tools(&self) -> &HostTools {
        &self.tools
    }

    /// TIOCSTI state; when not disabled, Launches get `bwrap --new-session`.
    pub fn tiocsti(&self) -> Tiocsti {
        self.tiocsti
    }
}

/// Probes every Tier-1 requirement by running the real tools.
pub fn probe(tools: HostTools) -> Result<VerifiedHost, Unavailable> {
    let mut missing = Vec::new();
    let mut require = |requirement, result: Result<(), String>| {
        if let Err(detail) = result {
            missing.push(Missing {
                requirement,
                detail,
            });
        }
    };
    require(Requirement::Landlock, check_landlock(&tools.sandbox_helper));
    require(Requirement::Namespaces, check_namespaces(&tools.bwrap));
    require(
        Requirement::SystemdUserScope,
        check_scope(&tools.systemd_run),
    );
    require(
        Requirement::SystemctlUser,
        user_manager_ok(Command::new(&tools.systemctl).args([
            "--user",
            "show",
            "--property=Version",
        ])),
    );
    require(
        Requirement::Setsid,
        succeeds(Command::new(&tools.setsid).arg("--version")),
    );
    require(
        Requirement::Git,
        succeeds(Command::new(&tools.git).arg("--version")),
    );
    if missing.is_empty() {
        let tiocsti = match std::fs::read_to_string(LEGACY_TIOCSTI) {
            Ok(value) if value.trim() == "0" => Tiocsti::Disabled,
            Ok(_) | Err(_) => Tiocsti::EnabledOrUnknown,
        };
        Ok(VerifiedHost { tools, tiocsti })
    } else {
        Err(Unavailable { missing })
    }
}

fn succeeds(cmd: &mut Command) -> Result<(), String> {
    let ran = cmd::run(cmd.env_clear(), CHECK_TIMEOUT).map_err(|e| e.to_string())?;
    if ran.status.success() {
        Ok(())
    } else {
        Err(ran.describe())
    }
}

fn check_landlock(helper: &Path) -> Result<(), String> {
    succeeds(Command::new(helper).arg(sandbox::LANDLOCK_CHECK))
}

fn check_namespaces(bwrap: &Path) -> Result<(), String> {
    let mut cmd = Command::new(bwrap);
    cmd.args(manifest::NAMESPACE_FLAGS);
    cmd.args(manifest::render_mounts(&manifest::system_mounts()));
    cmd.args(["--proc", "/proc", "--dev", "/dev", "--", "/usr/bin/true"]);
    succeeds(&mut cmd)
}

fn check_scope(systemd_run: &Path) -> Result<(), String> {
    static PROBES: AtomicU64 = AtomicU64::new(0);
    let unit = format!(
        "tomte-probe-{}-{}",
        std::process::id(),
        PROBES.fetch_add(1, Ordering::Relaxed)
    );
    user_manager_ok(Command::new(systemd_run).args(manifest::SCOPE_FLAGS).args([
        "--unit",
        &unit,
        "--",
        "/usr/bin/true",
    ]))
}

/// Runs a user-manager tool, keeping only the bus environment it needs.
fn user_manager_ok(cmd: &mut Command) -> Result<(), String> {
    let ran = cmd::run(cmd::user_manager(cmd), CHECK_TIMEOUT).map_err(|e| e.to_string())?;
    if ran.status.success() {
        Ok(())
    } else {
        Err(ran.describe())
    }
}

#[cfg(test)]
impl VerifiedHost {
    /// A host assumed verified, for manifest rendering tests only.
    pub(crate) fn assumed(tools: HostTools, tiocsti: Tiocsti) -> Self {
        Self { tools, tiocsti }
    }
}
