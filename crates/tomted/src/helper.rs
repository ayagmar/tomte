//! The subcommands every Tomte binary answers before its own CLI, because
//! the running binary is the helper mounted into each Launch:
//!
//! - `sandbox-exec` and `landlock-check` (`crate::sandbox`), run by the
//!   supervisor and the host probe;
//! - the workspace shell of an agent-dir Launch, when executed as
//!   `/usr/bin/bash` (by `/proc/self/exe`, never `argv[0]`;
//!   `crate::sandbox::workspace_shell`);
//! - `submit [<rev>]`, the broker client the agent runs inside its sandbox
//!   as `/run/tomte-helper/tomted submit HEAD`.

use std::ffi::OsString;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use crate::broker::{self, BROKER_SOCKET, TOKEN_FILE};
use crate::manifest::SOCK_DIR;
use crate::sandbox::{self, HelperError, TOKEN_ENV};

/// The broker client subcommand.
pub const SUBMIT: &str = "submit";

/// Runs `args[1]` if it is a helper subcommand; `None` otherwise.
pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    dispatch_with_identity(args, sandbox::running_as_shell())
}

const EXIT_UNKNOWN_IDENTITY: u8 = 97;

fn dispatch_with_identity(args: &[OsString], identity: std::io::Result<bool>) -> Option<ExitCode> {
    match identity {
        Err(err) => {
            say(&format!(
                "tomted: cannot identify executable via /proc/self/exe: {err}"
            ));
            return Some(ExitCode::from(EXIT_UNKNOWN_IDENTITY));
        }
        Ok(true) => {
            return Some(fail(&sandbox::workspace_shell(
                args.iter().skip(1).cloned(),
            )));
        }
        Ok(false) => {}
    }
    let rest = || args.iter().skip(2).cloned();
    match args.get(1).and_then(|a| a.to_str()) {
        Some(sandbox::SANDBOX_EXEC) => Some(match sandbox::sandbox_exec(rest()) {
            Ok(code) => ExitCode::from(code),
            Err(err) => fail(&err),
        }),
        Some(sandbox::LANDLOCK_CHECK) => Some(match sandbox::check_landlock() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => fail(&err),
        }),
        Some(SUBMIT) => Some(submit(&rest().collect::<Vec<_>>())),
        _ => None,
    }
}

fn fail(err: &HelperError) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "tomted: {err}");
    ExitCode::from(err.exit_code())
}

fn say(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// `submit [<rev>]`: resolves `rev` (default `HEAD`) to a commit in the
/// current repository and submits exactly that object over the Launch's
/// broker socket. Prints the broker's reply; exits 0 only on `ok`.
fn submit(args: &[OsString]) -> ExitCode {
    let rev = match args {
        [] => "HEAD".to_owned(),
        [rev] => rev.to_string_lossy().into_owned(),
        _ => {
            say("usage: tomted submit [<rev>]");
            return ExitCode::from(2);
        }
    };
    let resolved = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{rev}^{{commit}}"))
        .output();
    let oid = match resolved {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        Ok(_) => {
            say(&format!("tomted submit: {rev} is not a commit"));
            return ExitCode::from(2);
        }
        Err(err) => {
            say(&format!("tomted submit: git: {err}"));
            return ExitCode::from(2);
        }
    };
    let socket = std::env::var_os("TOMTE_BROKER_SOCKET").map_or_else(
        || PathBuf::from(SOCK_DIR).join(BROKER_SOCKET),
        PathBuf::from,
    );
    let token = match std::env::var(TOKEN_ENV) {
        Ok(token) => token,
        Err(_) => match std::fs::read_to_string(PathBuf::from(SOCK_DIR).join(TOKEN_FILE)) {
            Ok(token) => token.trim().to_owned(),
            Err(err) => {
                say(&format!("tomted submit: no broker token: {err}"));
                return ExitCode::from(2);
            }
        },
    };
    let op = match crate::ids::new_op_id() {
        Ok(op) => op,
        Err(err) => {
            say(&format!("tomted submit: {err}"));
            return ExitCode::from(2);
        }
    };
    match broker::call(&socket, &token, op.as_str(), &format!("submit:{oid}")) {
        Ok(reply) => {
            say(&format!("tomted submit {oid}: {reply}"));
            if reply.starts_with("ok ") {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            say(&format!(
                "tomted submit: broker {}: {err}",
                socket.display()
            ));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_identity_refuses_every_subcommand_and_the_normal_cli() {
        for subcommand in [
            sandbox::SANDBOX_EXEC,
            sandbox::LANDLOCK_CHECK,
            SUBMIT,
            "serve",
        ] {
            let args = [OsString::from("tomted"), OsString::from(subcommand)];
            let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
            assert_eq!(
                dispatch_with_identity(&args, Err(denied)),
                Some(ExitCode::from(EXIT_UNKNOWN_IDENTITY))
            );
        }
    }
}
