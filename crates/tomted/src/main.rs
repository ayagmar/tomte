//! Tomte daemon. Stdout is reserved for protocol output, so printing macros
//! stay denied here (workspace lints).
//!
//! In S1-05 the engine (`tomted` library) runs in-process under the state
//! home's single-writer lock, driven by the `tomte` CLI; the long-running
//! daemon and its control socket arrive with S1-08 and S1-10.

use std::process::ExitCode;

fn main() -> ExitCode {
    let _ = tomte_core::VERSION;
    ExitCode::SUCCESS
}
