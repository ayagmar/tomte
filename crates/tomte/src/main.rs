//! Tomte command-line interface.

// The CLI is the one binary that talks to a human on stdout and stderr.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match (args.next().as_deref(), args.next()) {
        (Some("--version" | "-V"), None) => {
            println!("tomte {}", tomte_core::VERSION);
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("usage: tomte --version");
            ExitCode::from(2)
        }
    }
}
