//! Tomte daemon. Stdout is reserved for protocol output, so printing macros
//! stay denied here (workspace lints).

use std::process::ExitCode;

fn main() -> ExitCode {
    // Skeleton only: the daemon arrives with S1-05.
    let _ = tomte_core::VERSION;
    ExitCode::SUCCESS
}
