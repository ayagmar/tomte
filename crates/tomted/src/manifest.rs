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
/// The agent's private directory (credentials, runtime config, a clean
/// `HOME`), mounted read-write only when [`LaunchExtras::agent_dir`] is set.
/// No workspace shell root contains it ([`workspace_shell_roots`]).
pub const AGENT_DIR: &str = "/run/tomte-agent";
/// `HOME` for the agent process when [`LaunchExtras::agent_dir`] is set.
pub const AGENT_HOME: &str = "/run/tomte-agent/home";
/// The host shell every agent-dir Launch's `bash` resolves to.
pub const HOST_SHELL: &str = "/usr/bin/bash";
/// Where the real shell is mounted when [`HOST_SHELL`] is replaced by the
/// workspace shell (`tomted` run as `bash`, `crate::sandbox::workspace_shell`).
pub const REAL_SHELL: &str = "/run/tomte-helper/bash";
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
    /// The agent's private directory, mounted at [`AGENT_DIR`] when
    /// [`LaunchExtras::agent_dir`] is set. Created by the runtime adapter
    /// (`crate::pi::PiPlan::stage`), not by the workspace.
    pub agent: PathBuf,
}

impl LaunchDirs {
    /// The layout under `launches_dir` for `launch`.
    pub fn new(launches_dir: &Path, launch: &LaunchId) -> Self {
        let root = launches_dir.join(launch.as_str());
        Self {
            work: root.join("work"),
            sock: root.join("sock"),
            agent: root.join("agent"),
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
    /// An agent-dir Launch needs [`HOST_SHELL`] to replace with the
    /// workspace shell; without it a shell could run outside that domain.
    MissingShell(PathBuf),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLaunchId(id) => write!(f, "invalid launch id {id:?}"),
            Self::EmptyCommand => f.write_str("empty launch command"),
            Self::RelativePath(p) => write!(f, "launch path {} is not absolute", p.display()),
            Self::InvalidRuntimeName(name) => write!(f, "invalid runtime file name {name:?}"),
            Self::InvalidEnv(key) => write!(f, "launch environment variable {key:?} refused"),
            Self::MissingShell(path) => {
                write!(
                    f,
                    "agent launch requires {} to resolve to an executable system shell",
                    path.display()
                )
            }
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
    agent_dir: bool,
    shell_targets: Vec<PathBuf>,
    staged_report: Option<PathBuf>,
    pub(crate) brief_stdin: Option<PathBuf>,
    runtime_version: Option<String>,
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
    /// Mount [`LaunchDirs::agent`] read-write at [`AGENT_DIR`], set `HOME`
    /// to [`AGENT_HOME`], and replace [`HOST_SHELL`] with the workspace
    /// shell, so every shell the agent starts drops access to [`AGENT_DIR`]
    /// before it runs a command (`crate::sandbox::workspace_shell`).
    pub agent_dir: bool,
    /// The exact `--version` output the command's binary must print,
    /// checked inside the sandbox before readiness
    /// (`crate::sandbox::check_runtime_version`).
    pub runtime_version: Option<String>,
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
        for path in [&dirs.root, &dirs.work, &dirs.sock, &dirs.agent] {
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
        let mut shell_targets = Vec::new();
        if extras.agent_dir {
            if !Path::new(HOST_SHELL).is_file() {
                return Err(ManifestError::MissingShell(HOST_SHELL.into()));
            }
            for alias in [HOST_SHELL, "/bin/bash", "/bin/sh", "/usr/bin/sh"] {
                if !Path::new(alias).is_file() {
                    return Err(ManifestError::MissingShell(alias.into()));
                }
                let Ok(canonical) = std::fs::canonicalize(alias) else {
                    return Err(ManifestError::MissingShell(alias.into()));
                };
                if !crate::sandbox::is_replaceable_shell(&canonical) {
                    return Err(ManifestError::MissingShell(alias.into()));
                }
                if !shell_targets.contains(&canonical) {
                    shell_targets.push(canonical);
                }
            }
        }
        let mut env: Vec<(String, String)> = BASE_ENV
            .iter()
            .map(|(k, v)| {
                let v = if *k == "HOME" && extras.agent_dir {
                    AGENT_HOME
                } else {
                    v
                };
                ((*k).to_owned(), v.to_owned())
            })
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
            agent_dir: extras.agent_dir,
            shell_targets,
            staged_report: None,
            brief_stdin: None,
            runtime_version: extras.runtime_version,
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

    pub(crate) fn stage_artifacts(
        &mut self,
        brief: &[u8],
        dispatch_stdin: bool,
    ) -> std::io::Result<()> {
        let names = crate::artifacts::ArtifactNames::new(&self.launch, self.generation);
        names.stage(&self.dirs.sock, brief)?;
        self.staged_report = Some(names.report.into());
        self.brief_stdin = dispatch_stdin.then(|| Path::new(SOCK_DIR).join(names.brief));
        Ok(())
    }

    pub(crate) fn artifact_role(&self) -> Option<tomte_core::evidence::ReviewRole> {
        self.staged_report.as_ref().map(|_| {
            if self.agent_dir && !self.token_env {
                tomte_core::evidence::ReviewRole::Reviewer
            } else {
                tomte_core::evidence::ReviewRole::Builder
            }
        })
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
        ]);
        if self.agent_dir && !self.token_env {
            // A reviewer gets no mutation credential, including via the token file.
            argv.extend(["--dir".into(), SOCK_DIR.into()]);
            if self.artifact_role().is_some() {
                let brief =
                    crate::artifacts::ArtifactNames::new(&self.launch, self.generation).brief;
                argv.extend([
                    "--ro-bind".into(),
                    self.dirs.sock.join(&brief).into(),
                    Path::new(SOCK_DIR).join(brief).into(),
                ]);
            }
        } else {
            argv.extend([
                "--ro-bind".into(),
                self.dirs.sock.clone().into(),
                SOCK_DIR.into(),
            ]);
        }
        argv.extend([
            "--ro-bind".into(),
            t.sandbox_helper.clone().into(),
            HELPER.into(),
        ]);
        let mut read_write = LANDLOCK_READ_WRITE.map(PathBuf::from).to_vec();
        if let Some(name) = &self.staged_report {
            let report = Path::new(SOCK_DIR).join(name);
            argv.extend([
                "--bind".into(),
                self.dirs.sock.join(name).into(),
                report.clone().into(),
            ]);
            read_write.push(report);
        }
        for file in &self.runtime {
            argv.extend([
                "--ro-bind".into(),
                file.host.clone().into(),
                Path::new(RUNTIME_DIR).join(&file.name).into(),
            ]);
        }
        if self.agent_dir {
            argv.extend([
                "--bind".into(),
                self.dirs.agent.clone().into(),
                AGENT_DIR.into(),
                "--ro-bind".into(),
                HOST_SHELL.into(),
                REAL_SHELL.into(),
            ]);
            for target in &self.shell_targets {
                argv.extend([
                    "--ro-bind".into(),
                    t.sandbox_helper.clone().into(),
                    target.clone().into(),
                ]);
            }
            read_write.push(AGENT_DIR.into());
        }
        let cwd = if self.agent_dir { AGENT_HOME } else { WORK_DIR };
        argv.extend(["--chdir".into(), cwd.into()]);
        // P3 finding 3: last mount op, so the sandbox root tmpfs is read-only.
        argv.extend(["--remount-ro", "/", "--", HELPER, SANDBOX_EXEC].map(OsString::from));
        let landlock = SandboxArgs {
            read_only: self.landlock_read_only(),
            read_write,
            ready_fd,
            brief_stdin: self.brief_stdin.clone(),
            token_env: self.token_env,
            runtime_version: self.runtime_version.clone(),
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

/// The Landlock roots of the workspace shell, computed inside the sandbox:
/// `(read_only, read_write)`. The Launch's own roots minus [`AGENT_DIR`],
/// which no root here contains. Landlock nests, so a root the Launch itself
/// lacks grants nothing.
pub fn workspace_shell_roots() -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut read_only: Vec<PathBuf> = LANDLOCK_READ_ONLY.map(PathBuf::from).to_vec();
    if Path::new(RUNTIME_DIR).is_dir() {
        read_only.push(RUNTIME_DIR.into());
    }
    for alias in USR_ALIASES {
        let real_dir = std::fs::symlink_metadata(alias).is_ok_and(|m| m.is_dir());
        if real_dir {
            read_only.push(alias.into());
        }
    }
    (read_only, LANDLOCK_READ_WRITE.map(PathBuf::from).to_vec())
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

    /// Catches an agent-dir Launch that starts in the workspace (where
    /// project config and hostile Git config live), keeps the real shell
    /// reachable at its usual path, mounts after `--remount-ro`, or a
    /// workspace shell root that would expose the agent directory.
    #[test]
    fn agent_dir_launch_starts_in_clean_home_with_the_shell_replaced() {
        let host =
            VerifiedHost::assumed(HostTools::system("/opt/tomted".into()), Tiocsti::Disabled);
        let dirs = LaunchDirs::new(Path::new("/state/launches"), &LaunchId::new("L1").unwrap());
        let manifest = IsolationManifest::tier1(
            &host,
            LaunchId::new("L1").unwrap(),
            "tomte-launch-L1-0123456789abcdef.scope".into(),
            Generation(3),
            dirs.clone(),
            vec!["/run/tomte-runtime/pi".into()],
            ResourceLimits::default(),
            LaunchExtras {
                agent_dir: true,
                ..LaunchExtras::default()
            },
        )
        .unwrap();
        let argv: Vec<String> = manifest
            .command_line(None)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        let remount = argv.iter().position(|a| a == "--remount-ro").unwrap();
        let bind = |flag: &str, src: &str, dst: &str| {
            argv.windows(3)
                .position(|w| w[0] == flag && w[1] == src && w[2] == dst)
                .unwrap_or_else(|| panic!("missing {flag} {src} {dst}"))
        };
        assert!(bind("--bind", dirs.agent.to_str().unwrap(), AGENT_DIR) < remount);
        assert!(bind("--ro-bind", HOST_SHELL, REAL_SHELL) < remount);
        assert!(bind("--ro-bind", "/opt/tomted", HOST_SHELL) < remount);
        assert!(bind("--setenv", "HOME", AGENT_HOME) < remount);
        let chdir = argv.iter().position(|a| a == "--chdir").unwrap();
        assert_eq!(argv[chdir + 1], AGENT_HOME);
        assert!(argv.windows(2).any(|w| w[0] == "--rw" && w[1] == AGENT_DIR));

        let (ro, rw) = workspace_shell_roots();
        for root in ro.iter().chain(&rw) {
            assert!(
                !Path::new(AGENT_DIR).starts_with(root) && !root.starts_with(AGENT_DIR),
                "workspace shell root {} overlaps {AGENT_DIR}",
                root.display()
            );
        }
    }

    /// Catches the TIOCSTI fallback being lost: without host-wide protection
    /// the Launch must leave the PTY session (P3 finding 4).
    #[test]
    fn tiocsti_unknown_detaches_the_session() {
        let (argv, _) = render(Tiocsti::EnabledOrUnknown);
        assert!(argv.iter().any(|a| a == "--new-session"));
    }
}
