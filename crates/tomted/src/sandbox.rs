//! The in-sandbox helper: `tomted sandbox-exec` runs inside `bwrap`, enforces
//! Landlock ABI >= 6 (filesystem roots plus abstract-unix-socket and signal
//! scoping, P3 finding 1) and then execs the Launch command. `tomted
//! landlock-check` is the host probe's view of the same requirement.
//!
//! Both refuse with [`EXIT_LANDLOCK_UNAVAILABLE`] rather than run with a
//! weaker ruleset: compatibility is a hard requirement, never best effort.
//!
//! `sandbox-exec` order: open the readiness descriptor, mark every inherited
//! descriptor above stdio close-on-exec and verify it, enforce Landlock, write
//! [`READY`] to the readiness descriptor, then exec. For a steered print-mode
//! runtime the helper instead starts the child with the brief as stdin and
//! writes [`BRIEF_DISPATCHED`] only after every byte has left its stdin pipe.
//! The supervisor requires the marker for that Launch. EOF is not readiness.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::broker::TOKEN_FILE;
use crate::manifest::{HOST_SHELL, REAL_SHELL, SOCK_DIR, WORK_DIR, workspace_shell_roots};

use landlock::{
    ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreated, RulesetCreatedAttr, RulesetStatus, Scope,
};

/// Subcommand that enforces Landlock and execs the Launch command.
pub const SANDBOX_EXEC: &str = "sandbox-exec";
/// Subcommand that checks Landlock ABI >= 6 support without restricting.
pub const LANDLOCK_CHECK: &str = "landlock-check";

/// Landlock is missing, disabled, or older than ABI 6.
pub const EXIT_LANDLOCK_UNAVAILABLE: u8 = 90;
/// Malformed helper arguments.
pub const EXIT_USAGE: u8 = 92;
/// A path rule could not be added.
pub const EXIT_RULE: u8 = 93;
/// The command could not be executed after enforcement.
pub const EXIT_EXEC: u8 = 94;
/// An inherited descriptor could not be made close-on-exec.
pub const EXIT_FD_LEAK: u8 = 95;
/// The readiness descriptor could not be opened or written.
pub const EXIT_READY: u8 = 96;
/// The runtime binary is not the supported version ([`SandboxArgs::runtime_version`]).
pub const EXIT_RUNTIME_VERSION: u8 = 91;

/// `sandbox-exec` flag: check the runtime version before readiness.
pub const RUNTIME_VERSION_FLAG: &str = "--runtime-version";
/// Budget for the runtime version check, well inside the setup timeout.
const VERSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Most bytes of `--version` output read.
const VERSION_OUTPUT_MAX: usize = 64;

/// `sandbox-exec` flag: export the broker token (see [`SandboxArgs::token_env`]).
pub const TOKEN_ENV_FLAG: &str = "--broker-token-env";
/// The variable the broker token is exported as.
pub const TOKEN_ENV: &str = "TOMTE_BROKER_TOKEN";

/// Written to the readiness descriptor once the sandbox is enforced.
pub const READY: &[u8] = b"ok\n";
/// The runtime drained the complete generation brief from its private stdin pipe.
/// Ordinary pre-exec readiness is deliberately not a dispatch receipt.
pub(crate) const BRIEF_DISPATCHED: &[u8] = b"brief\n";

/// `O_CLOEXEC` as `/proc/<pid>/fdinfo` reports it in `flags:` (octal).
const O_CLOEXEC: u32 = 0o2_000_000;

/// The minimum ABI: 6 is the first with `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET`.
const MIN_ABI: ABI = ABI::V6;

/// Why the helper refused.
#[derive(Debug)]
pub enum HelperError {
    /// Landlock cannot be enforced at [`MIN_ABI`].
    LandlockUnavailable(String),
    /// Malformed arguments.
    Usage(String),
    /// A path rule failed.
    Rule(PathBuf, String),
    /// `execve` failed.
    Exec(std::io::Error),
    /// A descriptor above stdio would be inherited by the command.
    FdLeak(String),
    /// The readiness descriptor failed.
    Ready(std::io::Error),
    /// `<command> --version` failed, timed out, or did not print exactly
    /// the supported version.
    RuntimeVersion(String),
}

impl HelperError {
    /// The process exit code for this error.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::LandlockUnavailable(_) => EXIT_LANDLOCK_UNAVAILABLE,
            Self::Usage(_) => EXIT_USAGE,
            Self::Rule(..) => EXIT_RULE,
            Self::Exec(_) => EXIT_EXEC,
            Self::FdLeak(_) => EXIT_FD_LEAK,
            Self::Ready(_) => EXIT_READY,
            Self::RuntimeVersion(_) => EXIT_RUNTIME_VERSION,
        }
    }
}

impl std::fmt::Display for HelperError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LandlockUnavailable(why) => {
                write!(
                    f,
                    "landlock: unavailable (need ABI >= 6 with abstract-unix scoping): {why}"
                )
            }
            Self::Usage(why) => write!(f, "sandbox-exec: {why}"),
            Self::Rule(path, why) => write!(f, "landlock: rule for {}: {why}", path.display()),
            Self::Exec(err) => write!(f, "sandbox-exec: exec failed: {err}"),
            Self::FdLeak(why) => write!(f, "sandbox-exec: inherited descriptor: {why}"),
            Self::Ready(err) => write!(f, "sandbox-exec: readiness descriptor: {err}"),
            Self::RuntimeVersion(why) => write!(f, "sandbox-exec: unsupported runtime: {why}"),
        }
    }
}

/// Parsed `sandbox-exec` arguments.
#[derive(Debug, PartialEq, Eq)]
pub struct SandboxArgs {
    /// Directories readable and executable.
    pub read_only: Vec<PathBuf>,
    /// Directories with full access.
    pub read_write: Vec<PathBuf>,
    /// Descriptor number to write [`READY`] to after enforcement.
    pub ready_fd: Option<u32>,
    /// A private generation brief to hand to the runtime as stdin, after enforcement.
    pub brief_stdin: Option<PathBuf>,
    /// Export the Launch's broker token (read from its socket directory) to
    /// the command as `TOMTE_BROKER_TOKEN`, so it never appears in the
    /// command line or the journaled manifest.
    pub token_env: bool,
    /// Refuse before readiness unless `<command> --version`, run with an
    /// empty environment in `/`, prints exactly this version.
    pub runtime_version: Option<String>,
    /// The command and its arguments.
    pub command: Vec<OsString>,
}

impl SandboxArgs {
    /// Renders the helper arguments, after the subcommand name.
    pub fn to_args(&self) -> Vec<OsString> {
        let mut out = Vec::new();
        if let Some(fd) = self.ready_fd {
            out.push("--ready-fd".into());
            out.push(fd.to_string().into());
        }
        if let Some(path) = &self.brief_stdin {
            out.extend(["--brief-stdin".into(), path.clone().into_os_string()]);
        }
        if self.token_env {
            out.push(TOKEN_ENV_FLAG.into());
        }
        if let Some(version) = &self.runtime_version {
            out.push(RUNTIME_VERSION_FLAG.into());
            out.push(version.into());
        }
        for path in &self.read_only {
            out.push("--ro".into());
            out.push(path.clone().into_os_string());
        }
        for path in &self.read_write {
            out.push("--rw".into());
            out.push(path.clone().into_os_string());
        }
        out.push("--".into());
        out.extend(self.command.iter().cloned());
        out
    }

    /// Parses `[--ready-fd N] --ro P | --rw P ... -- command args...`.
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, HelperError> {
        let mut parsed = Self {
            read_only: Vec::new(),
            read_write: Vec::new(),
            ready_fd: None,
            brief_stdin: None,
            token_env: false,
            runtime_version: None,
            command: Vec::new(),
        };
        let mut args = args.into_iter();
        loop {
            let Some(flag) = args.next() else {
                return Err(HelperError::Usage("missing `--` before the command".into()));
            };
            let target = match flag.to_str() {
                Some("--") => break,
                Some("--ready-fd") => {
                    let fd = args.next().and_then(|v| v.to_str()?.parse().ok());
                    match fd {
                        Some(fd) if fd > 2 && parsed.ready_fd.is_none() => {
                            parsed.ready_fd = Some(fd)
                        }
                        _ => {
                            return Err(HelperError::Usage(
                                "--ready-fd needs one fd above 2".into(),
                            ));
                        }
                    }
                    continue;
                }
                Some("--brief-stdin") => {
                    let path = args.next().map(PathBuf::from).filter(|p| report_file(p));
                    if parsed.brief_stdin.is_some() || path.is_none() {
                        return Err(HelperError::Usage("invalid generation brief".into()));
                    }
                    parsed.brief_stdin = path;
                    continue;
                }
                Some(TOKEN_ENV_FLAG) => {
                    parsed.token_env = true;
                    continue;
                }
                Some(RUNTIME_VERSION_FLAG) => {
                    let version = args.next().and_then(|v| v.into_string().ok());
                    match version {
                        Some(v) if parsed.runtime_version.is_none() && version_is_plain(&v) => {
                            parsed.runtime_version = Some(v);
                        }
                        _ => {
                            return Err(HelperError::Usage(format!(
                                "{RUNTIME_VERSION_FLAG} needs one plain version"
                            )));
                        }
                    }
                    continue;
                }
                Some("--ro") => &mut parsed.read_only,
                Some("--rw") => &mut parsed.read_write,
                _ => return Err(HelperError::Usage(format!("unknown argument {flag:?}"))),
            };
            let Some(path) = args.next() else {
                return Err(HelperError::Usage(format!("{flag:?} needs a path")));
            };
            target.push(PathBuf::from(path));
        }
        parsed.command = args.collect();
        if parsed.command.is_empty() {
            return Err(HelperError::Usage("no command".into()));
        }
        Ok(parsed)
    }
}

fn ruleset() -> Result<RulesetCreated, HelperError> {
    let unavailable =
        |err: landlock::RulesetError| HelperError::LandlockUnavailable(err.to_string());
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(MIN_ABI))
        .and_then(|r| r.scope(Scope::from_all(MIN_ABI)))
        .and_then(Ruleset::create)
        .map_err(unavailable)
}

/// Checks that a ruleset with every ABI 6 filesystem right and both scopes
/// can be created. Restricts nothing.
pub fn check_landlock() -> Result<(), HelperError> {
    ruleset().map(drop)
}

/// Restricts the calling process to `args`' roots with abstract-unix-socket
/// and signal scoping, and fails unless fully enforced with `no_new_privs`.
pub fn enforce(args: &SandboxArgs) -> Result<(), HelperError> {
    enforce_with_file(args, None)
}

/// [`enforce`], plus read and write access to the single file `file`.
fn enforce_with_file(args: &SandboxArgs, file: Option<&Path>) -> Result<(), HelperError> {
    let mut created = ruleset()?;
    if let Some(path) = file {
        let fd = PathFd::new(path).map_err(|e| HelperError::Rule(path.into(), e.to_string()))?;
        let access = AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::Truncate;
        created = created
            .add_rule(PathBeneath::new(fd, access))
            .map_err(|e| HelperError::Rule(path.into(), e.to_string()))?;
    }
    let rules = args
        .read_only
        .iter()
        .map(|p| (p, AccessFs::from_read(MIN_ABI)))
        .chain(args.read_write.iter().map(|p| {
            (
                p,
                if p.is_file() {
                    AccessFs::from_file(MIN_ABI)
                } else {
                    AccessFs::from_all(MIN_ABI)
                },
            )
        }));
    for (path, access) in rules {
        let fd = PathFd::new(path).map_err(|e| HelperError::Rule(path.clone(), e.to_string()))?;
        created = created
            .add_rule(PathBeneath::new(fd, access))
            .map_err(|e| HelperError::Rule(path.clone(), e.to_string()))?;
    }
    let status = created
        .restrict_self()
        .map_err(|e| HelperError::LandlockUnavailable(e.to_string()))?;
    match status.ruleset {
        RulesetStatus::FullyEnforced if status.no_new_privs => Ok(()),
        RulesetStatus::FullyEnforced
        | RulesetStatus::PartiallyEnforced
        | RulesetStatus::NotEnforced => Err(HelperError::LandlockUnavailable(format!(
            "ruleset {:?}",
            status.ruleset
        ))),
    }
}

/// Marks every descriptor above stdio close-on-exec, then checks each one
/// in `/proc/self/fdinfo`: a descriptor the daemon inherited from its own
/// parent must never reach the Launch command.
pub fn seal_inherited_fds() -> Result<(), HelperError> {
    close_fds::CloseFdsBuilder::new().cloexecfrom(3);
    let leak = |why: String| HelperError::FdLeak(why);
    let entries = std::fs::read_dir("/proc/self/fdinfo").map_err(|e| leak(e.to_string()))?;
    for entry in entries {
        let entry = entry.map_err(|e| leak(e.to_string()))?;
        let Some(fd) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if fd <= 2 {
            continue;
        }
        // The directory being listed is itself open and may be gone by now;
        // any other read failure refuses, since this is a fail-closed check.
        let info = match std::fs::read_to_string(entry.path()) {
            Ok(info) => info,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(leak(format!("fd {fd}: fdinfo unreadable: {err}"))),
        };
        let flags = info
            .lines()
            .find_map(|l| l.strip_prefix("flags:"))
            .and_then(|v| u32::from_str_radix(v.trim(), 8).ok())
            .ok_or_else(|| leak(format!("fd {fd}: no flags in fdinfo")))?;
        if flags & O_CLOEXEC == 0 {
            return Err(leak(format!("fd {fd} is not close-on-exec")));
        }
    }
    Ok(())
}

/// Ordinary launches exec in place. For a steered print-mode runtime the helper
/// reports dispatch only after the runtime has read its brief from stdin.
pub fn sandbox_exec(args: impl IntoIterator<Item = OsString>) -> Result<u8, HelperError> {
    let parsed = SandboxArgs::parse(args)?;
    // Reopened through /proc before Landlock applies; the new handle is
    // close-on-exec and the inherited number is sealed below.
    let ready = match parsed.ready_fd {
        Some(fd) => match OpenOptions::new()
            .write(true)
            .open(format!("/proc/self/fd/{fd}"))
        {
            Ok(file) => Some(file),
            Err(err) => return Err(HelperError::Ready(err)),
        },
        None => None,
    };
    seal_inherited_fds()?;
    enforce(&parsed)?;
    if parsed.brief_stdin.is_some() {
        // Unlike the exec-in-place path this helper waits for the child. Its sealed
        // inherited descriptors must also be inaccessible via /proc/<parent>/fd.
        use rustix::process::{DumpableBehavior, set_dumpable_behavior};
        set_dumpable_behavior(DumpableBehavior::NotDumpable)
            .map_err(|e| HelperError::FdLeak(e.to_string()))?;
    }
    if let (Some(version), Some(program)) = (&parsed.runtime_version, parsed.command.first()) {
        check_runtime_version(Path::new(program), version)?;
    }
    let mut command = parsed.command.into_iter();
    let program = command.next().unwrap_or_default();
    let mut cmd = Command::new(program);
    cmd.args(command);
    if parsed.token_env {
        // Read after Landlock: the socket directory is a read-only root.
        match std::fs::read_to_string(Path::new(SOCK_DIR).join(TOKEN_FILE)) {
            Ok(token) => {
                cmd.env(TOKEN_ENV, token.trim());
            }
            Err(err) => return Err(HelperError::Exec(err)),
        }
    }
    if let Some(brief) = parsed.brief_stdin {
        return dispatch_brief(cmd, &brief, ready);
    }
    if let Some(mut file) = ready {
        file.write_all(READY).map_err(HelperError::Ready)?;
    }
    Err(HelperError::Exec(cmd.exec()))
}

fn dispatch_brief(
    mut cmd: Command,
    brief: &Path,
    ready: Option<std::fs::File>,
) -> Result<u8, HelperError> {
    use std::os::unix::process::ExitStatusExt;
    let mut input = std::fs::File::open(brief).map_err(HelperError::Exec)?;
    let (reader, mut writer) = std::io::pipe().map_err(HelperError::Exec)?;
    let mut child = cmd
        .stdin(reader.try_clone().map_err(HelperError::Exec)?)
        .spawn()
        .map_err(HelperError::Exec)?;
    // Keep a read descriptor solely to measure queued bytes, even if the child
    // exits. Merely writing into a kernel buffer does not acknowledge delivery.
    let received = (|| -> std::io::Result<()> {
        use std::io::{Error, ErrorKind, Read};
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + tomte_core::launch::SETUP_TIMEOUT;
        // One Linux PIPE_BUF write into an empty pipe cannot block. The child
        // inherits only the read end; the helper never reads from that end.
        let mut page = [0; 4096];
        loop {
            while rustix::io::ioctl_fionread(&reader)? != 0 {
                if child.try_wait()?.is_some() && rustix::io::ioctl_fionread(&reader)? != 0 {
                    return Err(Error::new(
                        ErrorKind::UnexpectedEof,
                        "runtime did not read its brief",
                    ));
                }
                if Instant::now() >= deadline {
                    return Err(ErrorKind::TimedOut.into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let n = input.read(&mut page)?;
            if n == 0 {
                break;
            }
            writer.write_all(page.get(..n).ok_or(ErrorKind::InvalidData)?)?;
        }
        drop(writer); // EOF for runtimes that read their entire prompt before starting work.
        if let Some(mut file) = ready {
            file.write_all(BRIEF_DISPATCHED)?;
        }
        Ok(())
    })();
    if let Err(err) = received {
        let _ = child.kill();
        let _ = child.wait();
        return Err(HelperError::Ready(err));
    }
    let status = child.wait().map_err(HelperError::Exec)?;
    Ok(status
        .code()
        .or_else(|| status.signal().map(|sig| 128_i32.saturating_add(sig)))
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(1))
}

/// `[0-9A-Za-z.+-]+`: what [`SandboxArgs::runtime_version`] may hold.
fn version_is_plain(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 32
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
}

/// Runs `program --version` inside the enforced sandbox, before readiness:
/// empty environment, working directory `/`, no stdin, stderr discarded,
/// [`VERSION_TIMEOUT`]. Passes only on exit 0 with stdout exactly
/// `version` and at most one trailing newline. The binary is trusted (it
/// is the configured runtime); the check refuses one that is not the
/// version this adapter was audited against, and names no agent path.
pub fn check_runtime_version(program: &Path, version: &str) -> Result<(), HelperError> {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use std::io::{ErrorKind, Read as _};
    use std::process::Stdio;
    let refuse = |why: String| HelperError::RuntimeVersion(why);
    let deadline = std::time::Instant::now() + VERSION_TIMEOUT;
    let mut child = Command::new(program)
        .arg("--version")
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| refuse(format!("{}: {e}", program.display())))?;
    let result = (|| {
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| refuse("missing version pipe".into()))?;
        fcntl_getfl(&stdout)
            .and_then(|flags| fcntl_setfl(&stdout, flags | OFlags::NONBLOCK))
            .map_err(|err| refuse(err.to_string()))?;
        let mut out = Vec::new();
        let mut buf = [0; VERSION_OUTPUT_MAX + 1];
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(refuse(format!(
                    "--version timed out after {VERSION_TIMEOUT:?}"
                )));
            }
            match stdout.read(&mut buf) {
                Ok(0) => {
                    if let Some(status) = child.try_wait().map_err(|err| refuse(err.to_string()))? {
                        let printed = out.strip_suffix(b"\n").unwrap_or(&out);
                        return if status.success() && printed == version.as_bytes() {
                            Ok(())
                        } else {
                            Err(refuse(format!(
                                "--version did not confirm {version:?} ({status})"
                            )))
                        };
                    }
                }
                Ok(n) => {
                    if out.len() + n > VERSION_OUTPUT_MAX {
                        return Err(refuse("--version output too long".into()));
                    }
                    out.extend(buf.iter().take(n).copied());
                    continue;
                }
                Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
                Err(e) => return Err(refuse(e.to_string())),
            }
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// Names the one file under [`SOCK_DIR`] the workspace shell may also
/// write: the generation's report.
pub const REPORT_FILE_ENV: &str = "TOMTE_REPORT_FILE";

/// The workspace shell: what `bash` is inside an agent-dir Launch
/// (`crate::manifest::LaunchExtras::agent_dir`). Seals inherited
/// descriptors, enters a nested Landlock domain without
/// `crate::manifest::AGENT_DIR`, resets `HOME` to the workspace, then execs
/// the real shell with `args`. Returns only on failure, and never runs the
/// shell unrestricted.
///
/// The nested domain is what keeps the agent's credentials from workspace
/// commands: besides the missing path, Landlock refuses a process in it
/// `ptrace` access to the agent outside it (`/proc/<pid>/environ`, `mem`
/// and `fd`), and its signal scope refuses `kill` across the boundary.
///
/// [`REPORT_FILE_ENV`], when set, names one file directly under
/// [`SOCK_DIR`] that the domain may read and write. The value cannot widen
/// anything: a nested domain only narrows the caller's.
pub fn workspace_shell(args: impl IntoIterator<Item = OsString>) -> HelperError {
    let (read_only, read_write) = workspace_shell_roots();
    let rules = SandboxArgs {
        read_only,
        read_write,
        ready_fd: None,
        brief_stdin: None,
        token_env: false,
        runtime_version: None,
        command: Vec::new(),
    };
    let report = match std::env::var_os(REPORT_FILE_ENV) {
        None => None,
        Some(path) if report_file(Path::new(&path)) => Some(PathBuf::from(path)),
        Some(path) => return HelperError::Usage(format!("{REPORT_FILE_ENV} {path:?} refused")),
    };
    if let Err(err) =
        seal_inherited_fds().and_then(|()| enforce_with_file(&rules, report.as_deref()))
    {
        return err;
    }
    let mut cmd = Command::new(REAL_SHELL);
    // Inherit the actual cwd (not $PWD) for nested shells. Only a shell
    // entering from the agent directory or outside /work needs a chdir.
    if !std::env::current_dir().is_ok_and(|cwd| cwd.starts_with(WORK_DIR)) {
        cmd.current_dir(WORK_DIR);
    }
    cmd.arg0("bash")
        .args(args)
        .env("HOME", WORK_DIR)
        .env_remove("PWD")
        .env_remove("PI_CODING_AGENT_DIR");
    HelperError::Exec(cmd.exec())
}

/// True if `path` is a plain file name directly under [`SOCK_DIR`].
fn report_file(path: &Path) -> bool {
    path.strip_prefix(SOCK_DIR)
        .ok()
        .and_then(Path::to_str)
        .is_some_and(|name| {
            !name.is_empty()
                && name != "."
                && name != ".."
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

/// True when this process was executed through the [`HOST_SHELL`] mount,
/// whatever its `argv[0]`: inside an agent-dir Launch that path is this
/// binary, and on a host it is never `tomted`.
/// System shell binaries that an `agent_dir` Launch may replace with the
/// workspace-shell wrapper (covers both Arch `/bin/sh -> bash` and Debian/Ubuntu
/// `/bin/sh -> dash`).
pub(crate) fn is_replaceable_shell(path: &Path) -> bool {
    matches!(
        path.to_str(),
        Some(HOST_SHELL | "/bin/bash" | "/usr/bin/dash" | "/bin/dash" | "/usr/bin/sh" | "/bin/sh")
    )
}

pub fn running_as_shell() -> std::io::Result<bool> {
    std::fs::read_link("/proc/self/exe").map(|exe| is_replaceable_shell(&exe))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_runtime_exec_never_emits_a_brief_dispatch_receipt() {
        use std::io::Read as _;
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief");
        std::fs::write(&brief, "fixture").unwrap();
        let (read, write) = rustix::pipe::pipe().unwrap();
        let error = dispatch_brief(
            Command::new(dir.path().join("missing-runtime")),
            &brief,
            Some(write.into()),
        )
        .unwrap_err();
        assert!(matches!(error, HelperError::Exec(_)));
        let mut bytes = Vec::new();
        std::fs::File::from(read).read_to_end(&mut bytes).unwrap();
        assert!(bytes.is_empty());
        // Even a successful exec and zero exit code cannot acknowledge unread bytes.
        let (read, write) = rustix::pipe::pipe().unwrap();
        assert!(dispatch_brief(Command::new("/usr/bin/true"), &brief, Some(write.into())).is_err());
        std::fs::File::from(read).read_to_end(&mut bytes).unwrap();
        assert!(bytes.is_empty());
    }
    /// Catches the rendered helper arguments drifting from what the parser
    /// accepts, which would make every launch exit with a usage error.
    #[test]
    fn rendered_arguments_parse_back() {
        let args = SandboxArgs {
            read_only: vec!["/usr".into(), "/etc".into()],
            read_write: vec!["/work".into()],
            ready_fd: Some(7),
            brief_stdin: Some("/run/tomte/test-brief.md".into()),
            token_env: true,
            runtime_version: Some("1.7.0".into()),
            command: vec!["/bin/sh".into(), "-c".into(), "--ro".into()],
        };
        assert_eq!(SandboxArgs::parse(args.to_args()).unwrap(), args);
    }

    /// Catches a launch running with no command, a truncated rule list, or a
    /// readiness fd that would overwrite stdio.
    #[test]
    fn malformed_arguments_are_refused() {
        for bad in [
            vec![],
            vec!["--ro"],
            vec!["--ro", "/usr"],
            vec!["--x", "/a", "--", "c"],
            vec!["--"],
            vec!["--ready-fd", "1", "--", "c"],
            vec!["--ready-fd", "x", "--", "c"],
            vec!["--runtime-version", "--", "c"],
            vec!["--runtime-version", "1 0", "--", "c"],
            vec![
                "--runtime-version",
                "1",
                "--runtime-version",
                "2",
                "--",
                "c",
            ],
        ] {
            let err = SandboxArgs::parse(bad.into_iter().map(OsString::from)).unwrap_err();
            assert_eq!(err.exit_code(), EXIT_USAGE, "{err}");
        }
    }
}
