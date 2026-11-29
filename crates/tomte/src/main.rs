//! Tomte command-line interface.

// The CLI is the one binary that talks to a human on stdout and stderr.
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod attach;

use std::ffi::OsString;
use std::process::ExitCode;

const USAGE: &str = "usage: tomte --version\n       tomte attach <launch-id> [--state-dir <dir>]";

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    match first.as_ref().and_then(|a| a.to_str()) {
        Some("--version" | "-V") if args.next().is_none() => {
            println!("tomte {}", tomte_core::VERSION);
            ExitCode::SUCCESS
        }
        Some("attach") => match attach::Args::parse(args.collect::<Vec<OsString>>()) {
            Some(parsed) => attach::run(&parsed),
            None => usage(),
        },
        _ => usage(),
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}
