//! `tomte attach`: connect this terminal to a Launch's PTY through the
//! daemon's owner-only attach socket.
//!
//! Input goes to the Launch; output comes back until the Launch's terminal
//! closes. On a terminal, stdin is put in raw mode and `Ctrl-]` detaches
//! without stopping the Launch. When stdin is not a terminal, its end only
//! stops input; output keeps flowing until the Launch exits.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;

use rustix::termios::{self, OptionalActions, Termios};
use tomte_core::ids::LaunchId;
use tomte_core::launch::{ATTACH_DIR, attach_socket_file, launch_id_is_unit_safe};

/// `Ctrl-]`.
const DETACH: u8 = 0x1d;

/// Parsed `tomte attach` arguments.
pub struct Args {
    launch: LaunchId,
    state_dir: Option<PathBuf>,
}

impl Args {
    /// Parses `<launch-id> [--state-dir <dir>]`.
    pub fn parse(args: Vec<OsString>) -> Option<Self> {
        let mut launch = None;
        let mut state_dir = None;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--state-dir") => state_dir = Some(PathBuf::from(args.next()?)),
                Some(id) if launch.is_none() && !id.starts_with('-') => {
                    launch = Some(LaunchId::new(id).ok()?);
                }
                _ => return None,
            }
        }
        Some(Self {
            launch: launch?,
            state_dir,
        })
    }
}

/// The daemon state directory: `--state-dir`, `$TOMTE_STATE_DIR`,
/// `$XDG_STATE_HOME/tomte`, or `~/.local/state/tomte`.
fn state_dir(explicit: Option<&PathBuf>) -> Option<PathBuf> {
    if let Some(dir) = explicit {
        return Some(dir.clone());
    }
    let env = |key| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    env("TOMTE_STATE_DIR")
        .or_else(|| env("XDG_STATE_HOME").map(|d| d.join("tomte")))
        .or_else(|| env("HOME").map(|h| h.join(".local/state/tomte")))
}

/// Restores the terminal on drop.
struct RawMode(Termios);

impl RawMode {
    fn enter() -> Option<Self> {
        let stdin = io::stdin();
        if !termios::isatty(&stdin) {
            return None;
        }
        let saved = termios::tcgetattr(&stdin).ok()?;
        let mut raw = saved.clone();
        raw.make_raw();
        termios::tcsetattr(&stdin, OptionalActions::Now, &raw).ok()?;
        Some(Self(saved))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
    }
}

/// Runs `tomte attach`.
pub fn run(args: &Args) -> ExitCode {
    if !launch_id_is_unit_safe(&args.launch) {
        eprintln!("tomte attach: invalid launch id {:?}", args.launch.as_str());
        return ExitCode::from(2);
    }
    let Some(dir) = state_dir(args.state_dir.as_ref()) else {
        eprintln!("tomte attach: no state directory: pass --state-dir or set TOMTE_STATE_DIR");
        return ExitCode::from(2);
    };
    let socket = dir.join(ATTACH_DIR).join(attach_socket_file(&args.launch));
    let stream = match UnixStream::connect(&socket) {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!(
                "tomte attach: launch {} is not attachable at {}: {err}",
                args.launch,
                socket.display()
            );
            return ExitCode::FAILURE;
        }
    };
    let Ok(input) = stream.try_clone() else {
        eprintln!("tomte attach: cannot duplicate the attach socket");
        return ExitCode::FAILURE;
    };
    let raw = RawMode::enter();
    let interactive = raw.is_some();
    thread::spawn(move || forward_stdin(input, interactive));
    let result = copy_output(stream);
    drop(raw);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("tomte attach: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Sends stdin to the Launch. On a terminal, `Ctrl-]` detaches by closing
/// the connection; otherwise end of input closes only the write half.
fn forward_stdin(mut socket: UnixStream, interactive: bool) {
    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; 4096];
    loop {
        let n = match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let chunk = buf.get(..n).unwrap_or_default();
        let detach_at = interactive
            .then(|| chunk.iter().position(|b| *b == DETACH))
            .flatten();
        let send = detach_at.and_then(|i| chunk.get(..i)).unwrap_or(chunk);
        if socket.write_all(send).is_err() {
            return;
        }
        if detach_at.is_some() {
            let _ = socket.shutdown(Shutdown::Both);
            return;
        }
    }
    let _ = socket.shutdown(Shutdown::Write);
}

fn copy_output(mut socket: UnixStream) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    let mut buf = [0u8; 4096];
    loop {
        let n = match socket.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        stdout.write_all(buf.get(..n).unwrap_or_default())?;
        stdout.flush()?;
    }
}
