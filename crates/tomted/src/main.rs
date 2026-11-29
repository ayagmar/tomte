//! Tomte daemon. Stdout is reserved for protocol output, so printing macros
//! stay denied here (workspace lints); diagnostics go to stderr.
//!
//! `tomted serve` runs the long-running daemon (Launch supervisor, owner stop
//! socket, restart reconciliation). The task commands still run the store
//! engine in-process from the `tomte` CLI under the same writer lock.

use std::io::Write;
use std::process::ExitCode;

use tomted::daemon;
use tomted::sandbox::{self, HelperError};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let sub = args.next();
    match sub.as_ref().and_then(|s| s.to_str()) {
        // Runs inside bwrap: enforce Landlock, then exec the Launch command.
        Some(sandbox::SANDBOX_EXEC) => fail(&sandbox::sandbox_exec(args)),
        Some(sandbox::LANDLOCK_CHECK) => match sandbox::check_landlock() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => fail(&err),
        },
        Some("serve") => serve(args),
        _ => {
            let _ = tomte_core::VERSION;
            ExitCode::SUCCESS
        }
    }
}

fn serve(args: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let helper = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => return message(&format!("cannot locate tomted: {err}"), 1),
    };
    let config = match daemon::parse_args(args, helper) {
        Ok(config) => config,
        Err(err) => return message(&format!("serve: {err}"), 2),
    };
    match daemon::serve(config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => message(&err.to_string(), 1),
    }
}

fn message(text: &str, code: u8) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "tomted: {text}");
    ExitCode::from(code)
}

fn fail(err: &HelperError) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "tomted: {err}");
    ExitCode::from(err.exit_code())
}
