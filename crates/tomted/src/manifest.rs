//! The explicit Tier-1 Isolation Manifest (ADR-0002 §2) and the one command
//! line it renders to:
//!
//! ```text
//! setsid --ctty --wait
//!  systemd-run --user --scope --unit tomte-launch-<id>.scope -p <limits>
//!   bwrap --unshare-user --unshare-pid --unshare-ipc --unshare-uts --clearenv
//!         <read-only system> --proc --dev --tmpfs /tmp
//!         --bind <work> /work --bind <sock> /run/tomte --remount-ro /
//!    tomted sandbox-exec --ro .. --rw ..   (Landlock ABI >= 6, scoped)
//!     <command>
//! ```
//!
//! Nothing outside the read-only system paths and the Launch's own root is
//! mounted, so owner `$HOME`, daemon state and sibling Launches have no path
//! in the namespace; Landlock repeats the same roots inside it (P3 finding 2).

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use tomte_core::ids::{Generation, LaunchId};
use tomte_core::launch::{REAP_TERM_GRACE, launch_id_is_unit_safe};

use crate::host::{Tiocsti, VerifiedHost};
use crate::sandbox::{SANDBOX_EXEC, SandboxArgs};

/// The four namespaces every Launch unshares. No network namespace: S1
/// permits outbound network (ADR-0002 §2), so abstract sockets are scoped by
/// Landlock instead (P3 finding 1).
pub const NAMESPACE_FLAGS: [&str; 4] = [
    "--unshare-user",
    "--unshare-pid",
    "--unshare-ipc",
    "--unshare-uts",
];

/// `systemd-run` flags shared by every scope, probe included. Environment
/// expansion is off: systemd-run would otherwise rewrite `$VAR` and
/// `${...}` in the Launch command before it reaches the sandbox.
pub const SCOPE_FLAGS: [&str; 5] = [
    "--user",
    "--scope",
    "--quiet",
    "--collect",
    "--expand-environment=no",
];

/// The Launch workspace inside the sandbox.
pub const WORK_DIR: &str = "/work";
/// The Launch's private socket directory inside the sandbox.
pub const SOCK_DIR: &str = "/run/tomte";
/// Where the Landlock helper is mounted inside the sandbox. The Launch may
/// run it again for its broker client (`tomted submit`).
pub const HELPER: &str = "/run/tomte-helper/tomted";
/// The helper's directory inside the sandbox.
const HELPER_DIR: &str = "/run/tomte-helper";
/// Where runtime binaries (the agent CLI) are mounted read-only.
pub const RUNTIME_DIR: &str = "/run/tomte-runtime";
/// Environment the manifest always sets; a Launch spec cannot override it.
const BASE_ENV: [(&str, &str); 4] = [
    ("PATH", "/usr/bin:/run/tomte-runtime"),
    ("HOME", WORK_DIR),
    ("TERM", "xterm-256color"),
    // P3 finding 5: LANG set explicitly so Python does not add LC_CTYPE.
    ("LANG", "C.UTF-8"),
];

/// Read-only system roots for Landlock. `/dev` is read-write for ttys and
/// `/dev/null`.
/// [`SOCK_DIR`] is read-only: connecting to the broker socket and reading
/// the token need no write access, and a writable directory would let a
/// Launch replace the socket the daemon later removes or rebinds.
const LANDLOCK_READ_ONLY: [&str; 5] = ["/usr", "/etc", "/proc", SOCK_DIR, HELPER_DIR];
const LANDLOCK_READ_WRITE: [&str; 3] = ["/dev", WORK_DIR, "/tmp"];

/// System files under `/etc` the toolchain and TLS need. Optional ones may be
/// absent on a host.
const ETC_REQUIRED: [&str; 1] = ["/etc/ssl"];
const ETC_OPTIONAL: [&str; 6] = [
    "/etc/ca-certificates",
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/nsswitch.conf",
    "/etc/ld.so.cache",
    "/etc/localtime",
];
/// Top-level directories that are symlinks into `/usr` on merged-usr hosts.
const USR_ALIASES: [&str; 4] = ["/bin", "/sbin", "/lib", "/lib64"];

/// One `bwrap` mount operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mount {
    /// `--ro-bind src dst`.
    ReadOnly(PathBuf, PathBuf),
    /// `--ro-bind-try src dst`: skipped when `src` is absent.
    ReadOnlyTry(PathBuf, PathBuf),
    /// `--symlink target link`.
    Symlink(PathBuf, PathBuf),
}

/// The read-only system view: `/usr`, its merged-usr aliases as on the host,
/// and the `/etc` files above.
pub fn system_mounts() -> Vec<Mount> {
    let mut mounts = vec![Mount::ReadOnly("/usr".into(), "/usr".into())];
    for alias in USR_ALIASES {
        let path = Path::new(alias);
        match std::fs::read_link(path) {
            Ok(target) => mounts.push(Mount::Symlink(target, path.into())),
            Err(_) => mounts.push(Mount::ReadOnlyTry(path.into(), path.into())),
        }
    }
    for etc in ETC_REQUIRED {
        mounts.push(Mount::ReadOnly(etc.into(), etc.into()));
    }
    for etc in ETC_OPTIONAL {
        mounts.push(Mount::ReadOnlyTry(etc.into(), etc.into()));
    }
    mounts
}

/// Renders mounts as `bwrap` arguments.
pub fn render_mounts(mounts: &[Mount]) -> Vec<OsString> {
    let mut out: Vec<OsString> = Vec::new();
    for mount in mounts {
        let (flag, a, b) = match mount {
            Mount::ReadOnly(src, dst) => ("--ro-bind", src, dst),
            Mount::ReadOnlyTry(src, dst) => ("--ro-bind-try", src, dst),
            Mount::Symlink(target, link) => ("--symlink", target, link),
        };
        out.extend([flag.into(), a.clone().into(), b.clone().into()]);
    }
    out
}

/// Per-scope cgroup limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceLimits {
    /// `TasksMax`.
    pub tasks_max: u32,
    /// `MemoryMax`, bytes.
    pub memory_max_bytes: u64,
    /// `CPUQuota`, percent of one CPU.
    pub cpu_quota_percent: u32,
    /// `IOWeight` (1..=10000, systemd default 100). Enforced only where the
    /// user manager has the `io` controller delegated.
    pub io_weight: u16,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            tasks_max: 512,
            memory_max_bytes: 4 << 30,
            cpu_quota_percent: 200,
            // Below the default, so the owner's own work wins under contention.
            io_weight: 50,
        }
    }
}

/// A host file mounted read-only at `/run/tomte-runtime/<name>`, such as the
/// agent CLI binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeFile {
    /// The host file.
    pub host: PathBuf,
    /// Its name under [`RUNTIME_DIR`]: `[A-Za-z0-9._-]+`, not `.` or `..`.
    pub name: String,
}

/// The host directories private to one Launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchDirs {
    /// The Launch root, `0700`, holding everything below.
    pub root: PathBuf,
    /// The private Git clone, mounted read-write at [`WORK_DIR`].
    pub work: PathBuf,
    /// The private socket directory, mounted at [`SOCK_DIR`].
    pub sock: PathBuf,
}

impl LaunchDirs {
    /// The layout under `launches_dir` for `launch`.
    pub fn new(launches_dir: &Path, launch: &LaunchId) -> Self {
        let root = launches_dir.join(launch.as_str());
        Self {
            work: root.join("work"),
            sock: root.join("sock"),
            root,
        }
    }
}

/// Why a manifest was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    /// Launch ids become unit names, hostnames and file names
    /// (`tomte_core::launch::launch_id_is_unit_safe`).
    InvalidLaunchId(String),
    /// No command to run.
    EmptyCommand,
    /// A Launch directory is not absolute.
    RelativePath(PathBuf),
    /// A runtime file name is not a plain file name.
    InvalidRuntimeName(String),
    /// An environment variable name is malformed or one the manifest owns.
    InvalidEnv(String),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLaunchId(id) => write!(f, "invalid launch id {id:?}"),
            Self::EmptyCommand => f.write_str("empty launch command"),
            Self::RelativePath(p) => write!(f, "launch path {} is not absolute", p.display()),
            Self::InvalidRuntimeName(name) => write!(f, "invalid runtime file name {name:?}"),
            Self::InvalidEnv(key) => write!(f, "launch environment variable {key:?} refused"),
        }
    }
}

impl std::error::Error for ManifestError {}

/// Refuses ids that are not unit-, hostname- and file-name-safe.
pub fn validate_launch_id(id: &LaunchId) -> Result<(), ManifestError> {
    if launch_id_is_unit_safe(id) {
        Ok(())
    } else {
        Err(ManifestError::InvalidLaunchId(id.as_str().to_owned()))
    }
}

/// Everything one Tier-1 Launch is allowed to see and do. Built only by
/// [`IsolationManifest::tier1`] from a [`VerifiedHost`]; fields are fixed
/// once built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolationManifest {
    launch: LaunchId,
    generation: Generation,
    unit: String,
    tools: crate::host::HostTools,
    system: Vec<Mount>,
    dirs: LaunchDirs,
    new_session: bool,
    limits: ResourceLimits,
    env: Vec<(String, String)>,
    runtime: Vec<RuntimeFile>,
    token_env: bool,
    command: Vec<OsString>,
}

/// What a Launch adds to the fixed manifest: environment variables (never
/// one of the manifest's own) and read-only runtime files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchExtras {
    /// Extra environment, set after the manifest's own.
    pub env: Vec<(String, String)>,
    /// Export the broker token as `TOMTE_BROKER_TOKEN` inside the sandbox.
    pub token_env: bool,
    /// Files mounted under [`RUNTIME_DIR`].
    pub runtime: Vec<RuntimeFile>,
}

impl IsolationManifest {
    /// The Tier-1 manifest for `launch` on a probed host, running in the
    /// scope `unit` (`tomte_core::launch::scope_unit`).
    #[allow(clippy::too_many_arguments)]
    pub fn tier1(
        host: &VerifiedHost,
        launch: LaunchId,
        unit: String,
        generation: Generation,
        dirs: LaunchDirs,
        command: Vec<OsString>,
        limits: ResourceLimits,
        extras: LaunchExtras,
    ) -> Result<Self, ManifestError> {
        validate_launch_id(&launch)?;
        if command.is_empty() {
            return Err(ManifestError::EmptyCommand);
        }
        for path in [&dirs.root, &dirs.work, &dirs.sock] {
            if !path.is_absolute() {
                return Err(ManifestError::RelativePath(path.clone()));
            }
        }
        for file in &extras.runtime {
            let plain = !file.name.is_empty()
                && file.name != "."
                && file.name != ".."
                && file
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
            if !plain {
                return Err(ManifestError::InvalidRuntimeName(file.name.clone()));
            }
            if !file.host.is_absolute() {
                return Err(ManifestError::RelativePath(file.host.clone()));
            }
        }
        for (key, _) in &extras.env {
            let shaped = key != crate::sandbox::TOKEN_ENV
                && !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
            if !shaped || BASE_ENV.iter().any(|(base, _)| base == key) {
                return Err(ManifestError::InvalidEnv(key.clone()));
            }
        }
        let mut env: Vec<(String, String)> = BASE_ENV
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        env.extend(extras.env);
        Ok(Self {
            unit,
            launch,
            generation,
            tools: host.tools().clone(),
            system: system_mounts(),
            dirs,
            // P3 finding 4: without host-wide TIOCSTI protection, detach the
            // Launch from the PTY session so it cannot inject input.
            new_session: match host.tiocsti() {
                Tiocsti::Disabled => false,
                Tiocsti::EnabledOrUnknown => true,
            },
            limits,
            env,
            runtime: extras.runtime,
            token_env: extras.token_env,
            command,
        })
    }

    /// The Launch id.
    pub fn launch(&self) -> &LaunchId {
        &self.launch
    }

    /// The immutable generation.
    pub fn generation(&self) -> Generation {
        self.generation
    }

    /// The deterministic scope unit, `tomte-launch-<id>-<home>.scope`.
    pub fn scope_unit(&self) -> &str {
        &self.unit
    }

    /// The Launch's host directories.
    pub fn dirs(&self) -> &LaunchDirs {
        &self.dirs
    }

    /// The full host command line, `setsid` first. `ready_fd` is the
    /// inherited descriptor the helper writes readiness to.
    pub fn command_line(&self, ready_fd: Option<u32>) -> Vec<OsString> {
        let t = &self.tools;
        let l = &self.limits;
        let mut argv: Vec<OsString> = vec![
            t.setsid.clone().into(),
            "--ctty".into(),
            "--wait".into(),
            t.systemd_run.clone().into(),
        ];
        argv.extend(SCOPE_FLAGS.map(OsString::from));
        argv.extend(
            [
                "--unit".to_owned(),
                self.unit.clone(),
                "-p".to_owned(),
                format!("TasksMax={}", l.tasks_max),
                "-p".to_owned(),
                format!("MemoryMax={}", l.memory_max_bytes),
                "-p".to_owned(),
                format!("CPUQuota={}%", l.cpu_quota_percent),
                "-p".to_owned(),
                "IOAccounting=yes".to_owned(),
                "-p".to_owned(),
                format!("IOWeight={}", l.io_weight),
                "-p".to_owned(),
                format!("TimeoutStopSec={}s", REAP_TERM_GRACE.as_secs()),
                "--".to_owned(),
            ]
            .map(OsString::from),
        );
        argv.push(t.bwrap.clone().into());
        argv.extend(NAMESPACE_FLAGS.map(OsString::from));
        argv.extend(["--hostname".into(), format!("tomte-{}", self.launch).into()]);
        if self.new_session {
            argv.push("--new-session".into());
        }
        argv.push("--clearenv".into());
        for (key, value) in &self.env {
            argv.extend(["--setenv", key.as_str(), value.as_str()].map(OsString::from));
        }
        argv.extend(render_mounts(&self.system));
        argv.extend(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"].map(OsString::from));
        argv.extend([
            "--bind".into(),
            self.dirs.work.clone().into(),
            WORK_DIR.into(),
            "--ro-bind".into(),
            self.dirs.sock.clone().into(),
            SOCK_DIR.into(),
            "--ro-bind".into(),
            t.sandbox_helper.clone().into(),
            HELPER.into(),
        ]);
        for file in &self.runtime {
            argv.extend([
                "--ro-bind".into(),
                file.host.clone().into(),
                Path::new(RUNTIME_DIR).join(&file.name).into(),
            ]);
        }
        argv.extend(["--chdir".into(), WORK_DIR.into()]);
        // P3 finding 3: last mount op, so the sandbox root tmpfs is read-only.
        argv.extend(["--remount-ro", "/", "--", HELPER, SANDBOX_EXEC].map(OsString::from));
        let landlock = SandboxArgs {
            read_only: self.landlock_read_only(),
            read_write: LANDLOCK_READ_WRITE.map(PathBuf::from).to_vec(),
            ready_fd,
            token_env: self.token_env,
            command: self.command.clone(),
        };
        argv.extend(landlock.to_args());
        argv
    }

    /// Landlock read-only roots: the system roots plus any non-merged-usr
    /// top-level directory bound from the host.
    fn landlock_read_only(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = LANDLOCK_READ_ONLY.map(PathBuf::from).to_vec();
        if !self.runtime.is_empty() {
            roots.push(RUNTIME_DIR.into());
        }
        for mount in &self.system {
            if let Mount::ReadOnlyTry(_, dst) = mount
                && USR_ALIASES.iter().any(|a| Path::new(a) == dst)
                && dst.is_dir()
            {
                roots.push(dst.clone());
            }
        }
        roots
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostTools;

    fn render(tiocsti: Tiocsti) -> (Vec<String>, LaunchDirs) {
        let host = VerifiedHost::assumed(HostTools::system("/opt/tomted".into()), tiocsti);
        let dirs = LaunchDirs::new(Path::new("/state/launches"), &LaunchId::new("L1").unwrap());
        let manifest = IsolationManifest::tier1(
            &host,
            LaunchId::new("L1").unwrap(),
            "tomte-launch-L1-0123456789abcdef.scope".into(),
            Generation(3),
            dirs.clone(),
            vec!["/bin/sh".into()],
            ResourceLimits::default(),
            LaunchExtras::default(),
        )
        .unwrap();
        let argv = manifest
            .command_line(Some(9))
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        (argv, dirs)
    }

    /// Catches a mount added after `--remount-ro /` (left writable), a
    /// dropped namespace flag, or a host path mounted that is neither system,
    /// the Launch's own directories, nor the helper.
    #[test]
    fn command_line_mounts_only_own_dirs_and_ends_read_only() {
        let (argv, dirs) = render(Tiocsti::Disabled);
        let at = |s: &str| argv.iter().position(|a| a == s).unwrap();
        let bwrap = at("/usr/bin/bwrap");
        let end = bwrap + argv.iter().skip(bwrap).position(|a| a == "--").unwrap();
        let bwrap_args = &argv[bwrap..end];
        for flag in NAMESPACE_FLAGS {
            assert!(bwrap_args.iter().any(|a| a == flag), "missing {flag}");
        }
        let remount = at("--remount-ro");
        assert_eq!((argv[remount + 1].as_str(), remount + 2), ("/", end));
        let mounting = [
            "--bind",
            "--ro-bind",
            "--ro-bind-try",
            "--symlink",
            "--tmpfs",
            "--proc",
            "--dev",
        ];
        let allowed_sources = [
            dirs.work.to_str().unwrap(),
            dirs.sock.to_str().unwrap(),
            "/opt/tomted",
        ];
        for (i, arg) in bwrap_args.iter().enumerate() {
            if !mounting.contains(&arg.as_str()) {
                continue;
            }
            assert!(bwrap + i < remount, "{arg} after --remount-ro");
            if arg == "--bind" || arg == "--ro-bind" || arg == "--ro-bind-try" {
                let src = &bwrap_args[i + 1];
                assert!(
                    src.starts_with("/usr")
                        || src.starts_with("/etc/")
                        || allowed_sources.contains(&src.as_str())
                        || USR_ALIASES.contains(&src.as_str()),
                    "unexpected mount source {src}"
                );
            }
        }
        // The workspace is the only writable bind: the socket directory is
        // read-only, so a Launch cannot replace its broker socket.
        let writable: Vec<&str> = bwrap_args
            .windows(2)
            .filter(|w| w[0] == "--bind")
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(writable, [dirs.work.to_str().unwrap()]);
        assert!(!bwrap_args.iter().any(|a| a == "--new-session"));
        assert!(bwrap_args.iter().any(|a| a == "--clearenv"));
        assert_eq!(argv.last().map(String::as_str), Some("/bin/sh"));
    }

    /// Catches the TIOCSTI fallback being lost: without host-wide protection
    /// the Launch must leave the PTY session (P3 finding 4).
    #[test]
    fn tiocsti_unknown_detaches_the_session() {
        let (argv, _) = render(Tiocsti::EnabledOrUnknown);
        assert!(argv.iter().any(|a| a == "--new-session"));
    }
}
