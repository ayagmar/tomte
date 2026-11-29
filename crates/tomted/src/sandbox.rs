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
//! [`READY`] to the readiness descriptor, then exec. The supervisor treats a
//! Launch as spawned only after reading [`READY`]; end of file before it means
//! the sandbox never came up.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::broker::TOKEN_FILE;
use crate::manifest::SOCK_DIR;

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

/// `sandbox-exec` flag: export the broker token (see [`SandboxArgs::token_env`]).
pub const TOKEN_ENV_FLAG: &str = "--broker-token-env";
/// The variable the broker token is exported as.
pub const TOKEN_ENV: &str = "TOMTE_BROKER_TOKEN";

/// Written to the readiness descriptor once the sandbox is enforced.
pub const READY: &[u8] = b"ok\n";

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
    /// Export the Launch's broker token (read from its socket directory) to
    /// the command as `TOMTE_BROKER_TOKEN`, so it never appears in the
    /// command line or the journaled manifest.
    pub token_env: bool,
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
        if self.token_env {
            out.push(TOKEN_ENV_FLAG.into());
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
            token_env: false,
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
                Some(TOKEN_ENV_FLAG) => {
                    parsed.token_env = true;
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
    let mut created = ruleset()?;
    let rules = args
        .read_only
        .iter()
        .map(|p| (p, AccessFs::from_read(MIN_ABI)))
        .chain(
            args.read_write
                .iter()
                .map(|p| (p, AccessFs::from_all(MIN_ABI))),
        );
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

/// `sandbox-exec`: seal descriptors, enforce, signal readiness, then replace
/// this process with the command. Returns only on failure.
pub fn sandbox_exec(args: impl IntoIterator<Item = OsString>) -> HelperError {
    let parsed = match SandboxArgs::parse(args) {
        Ok(parsed) => parsed,
        Err(err) => return err,
    };
    // Reopened through /proc before Landlock applies; the new handle is
    // close-on-exec and the inherited number is sealed below.
    let mut ready = match parsed.ready_fd {
        Some(fd) => match OpenOptions::new()
            .write(true)
            .open(format!("/proc/self/fd/{fd}"))
        {
            Ok(file) => Some(file),
            Err(err) => return HelperError::Ready(err),
        },
        None => None,
    };
    if let Err(err) = seal_inherited_fds().and_then(|()| enforce(&parsed)) {
        return err;
    }
    if let Some(mut file) = ready.take()
        && let Err(err) = file.write_all(READY)
    {
        return HelperError::Ready(err);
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
            Err(err) => return HelperError::Exec(err),
        }
    }
    HelperError::Exec(cmd.exec())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Catches the rendered helper arguments drifting from what the parser
    /// accepts, which would make every launch exit with a usage error.
    #[test]
    fn rendered_arguments_parse_back() {
        let args = SandboxArgs {
            read_only: vec!["/usr".into(), "/etc".into()],
            read_write: vec!["/work".into()],
            ready_fd: Some(7),
            token_env: true,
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
        ] {
            let err = SandboxArgs::parse(bad.into_iter().map(OsString::from)).unwrap_err();
            assert_eq!(err.exit_code(), EXIT_USAGE, "{err}");
        }
    }
}
