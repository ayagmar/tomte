//! Tomte daemon. Stdout is reserved for protocol output, so printing macros
//! stay denied here (workspace lints); diagnostics go to stderr.

use std::io::Write;
use std::process::ExitCode;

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
        // Skeleton only: the daemon arrives with S1-05.
        _ => {
            let _ = tomte_core::VERSION;
            ExitCode::SUCCESS
        }
    }
}

fn fail(err: &HelperError) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "tomted: {err}");
    ExitCode::from(err.exit_code())
}
