//! A Launch's broker socket: the one channel through which it may ask the
//! daemon for an external effect (ADR-0002 §2, §4).
//!
//! The socket lives in the Launch's private socket directory, which is bound
//! into that Launch's sandbox only. Each call is one line,
//! `<token-hex> <op-id> <verb>`, answered with one line: `ok <detail>`,
//! `refused <reason>`, `error <detail>` or `unknown <detail>`. At most
//! [`MAX_CONNECTIONS`] are served at once. A call runs:
//!
//! 1. an early token and fence check;
//! 2. [`Dispatcher::serve`], which does its pre-dispatch work (validation,
//!    journaling, which may wait on SQLite) and then crosses the atomic
//!    ordering point, [`Gate::cross`], immediately before **each** external
//!    effect. Only a [`Crossed`] ticket lets an effect run.
//!
//! A fence that lands before a crossing refuses the effect there and nothing
//! is dispatched; a fence after it leaves the effect in flight, reported as
//! an unknown external outcome by the stop.

use std::fmt;
use std::fs::{self, Permissions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use tomte_core::ids::{LaunchId, OpId};

use crate::fence::{BrokerToken, Crossed, FenceTable, GateRefusal};

/// The broker socket's file name inside the Launch's socket directory.
pub const BROKER_SOCKET: &str = "broker.sock";
/// The Launch's token file inside its socket directory.
pub const TOKEN_FILE: &str = "token";

/// Longest accepted request line.
const MAX_LINE: u64 = 512;
/// A client that has not sent its request line after this long is dropped.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long [`call`] waits for the reply. A submission runs a push and a PR
/// creation, each with its own budget, plus reconciliation, so the reply can
/// take minutes; this only bounds a wedged daemon.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Connections served at once per Launch. Their threads run in the daemon,
/// outside the Launch's cgroup, so a Launch cannot open more; extra
/// connections are answered `refused busy` and closed by the acceptor.
pub const MAX_CONNECTIONS: usize = 4;

/// One parsed broker call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerCall {
    /// The Launch whose socket received the call.
    pub launch: LaunchId,
    /// The correlation key the Launch chose.
    pub op: OpId,
    /// What it asks for.
    pub verb: String,
}

/// The answer to one broker call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Every effect the call asked for is authoritatively applied.
    Ok(String),
    /// The fence refused an effect at the ordering point; that effect was
    /// not dispatched.
    Refused(GateRefusal),
    /// The call failed, or an effect was authoritatively rejected.
    Error(String),
    /// Timeout, lost response or ambiguous error: an effect's outcome is
    /// unknown until an authoritative observer settles it
    /// ([`FenceTable::settle`]).
    Unknown(String),
}

impl Reply {
    /// The reply line, kept to one line whatever the detail holds.
    fn line(&self) -> String {
        let line = match self {
            Self::Ok(detail) => format!("ok {detail}"),
            Self::Refused(refusal) => format!("refused {}", refusal.as_str()),
            Self::Error(detail) => format!("error {detail}"),
            Self::Unknown(detail) => format!("unknown {detail}"),
        };
        line.replace(['\n', '\r'], " ")
    }
}

/// The ordering point for one call's effects: the calling Launch and the
/// token it presented, checked again on every crossing.
#[derive(Debug)]
pub struct Gate<'a> {
    launch: &'a LaunchId,
    token: &'a BrokerToken,
    fences: &'a Arc<FenceTable>,
}

impl Gate<'_> {
    /// The Launch the call came from.
    pub fn launch(&self) -> &LaunchId {
        self.launch
    }

    /// [`FenceTable::cross`] for the effect correlated by `op`: refused once
    /// the Launch is fenced, else listed in flight until the ticket settles.
    pub fn cross(&self, op: OpId) -> Result<Crossed, GateRefusal> {
        self.fences.cross(self.launch, self.token, op)
    }
}

/// Carries out broker calls. Each external effect crosses the gate first and
/// settles its ticket only on an authoritative outcome (an effect that ends
/// ambiguously drops it, leaving the effect listed as unknown).
pub trait Dispatcher: Send + Sync + fmt::Debug {
    /// Serves one call that passed the early token check.
    fn serve(&self, call: &BrokerCall, gate: &Gate<'_>) -> Reply;
}

/// A dispatcher with no operations: every call is answered `error` before
/// any ordering point.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoBrokerOps;

impl Dispatcher for NoBrokerOps {
    fn serve(&self, _call: &BrokerCall, _gate: &Gate<'_>) -> Reply {
        Reply::Error("no-broker-operations".into())
    }
}

/// A bound broker socket. Dropping it stops accepting and removes the
/// socket file.
#[derive(Debug)]
pub struct Broker {
    socket: PathBuf,
    closing: Arc<AtomicBool>,
}

impl Broker {
    /// Binds `socket` (mode `0600`, replacing a stale file left by a killed
    /// daemon) and serves calls for `launch`.
    pub fn bind(
        socket: PathBuf,
        launch: LaunchId,
        fences: Arc<FenceTable>,
        dispatcher: Arc<dyn Dispatcher>,
    ) -> io::Result<Self> {
        match fs::remove_file(&socket) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            Ok(()) | Err(_) => {}
        }
        let listener = UnixListener::bind(&socket)?;
        fs::set_permissions(&socket, Permissions::from_mode(0o600))?;
        let closing = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closing);
        let active = Arc::new(AtomicUsize::new(0));
        thread::spawn(move || {
            for conn in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut conn) = conn else { continue };
                if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    active.fetch_sub(1, Ordering::SeqCst);
                    let _ = conn.set_write_timeout(Some(Duration::from_millis(100)));
                    let _ = conn.write_all(b"refused busy\n");
                    continue;
                }
                let slot = Slot(Arc::clone(&active));
                let (launch, fences, dispatcher) =
                    (launch.clone(), Arc::clone(&fences), Arc::clone(&dispatcher));
                thread::spawn(move || {
                    serve(conn, &launch, &fences, dispatcher.as_ref());
                    drop(slot);
                });
            }
        });
        Ok(Self { socket, closing })
    }

    /// The socket path on the host.
    pub fn socket(&self) -> &Path {
        &self.socket
    }
}

/// One of [`MAX_CONNECTIONS`], released when its connection ends.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::SeqCst);
        // Wake the acceptor so it sees the flag.
        let _ = UnixStream::connect(&self.socket);
        let _ = fs::remove_file(&self.socket);
    }
}

/// Writes `token` to the Launch's token file (mode `0600`).
pub fn write_token(sock_dir: &Path, token: &BrokerToken) -> io::Result<()> {
    let path = sock_dir.join(TOKEN_FILE);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)?;
    fs::set_permissions(&path, Permissions::from_mode(0o600))?;
    file.write_all(token.to_hex().as_bytes())?;
    file.sync_all()
}

fn serve(
    conn: UnixStream,
    launch: &LaunchId,
    fences: &Arc<FenceTable>,
    dispatcher: &dyn Dispatcher,
) {
    let _ = conn.set_read_timeout(Some(REQUEST_TIMEOUT));
    let Ok(mut writer) = conn.try_clone() else {
        return;
    };
    let mut line = String::new();
    if BufReader::new(conn.take(MAX_LINE))
        .read_line(&mut line)
        .is_err()
    {
        return;
    }
    let reply = answer(&line, launch, fences, dispatcher);
    let _ = writer.write_all(format!("{reply}\n").as_bytes());
}

fn answer(
    line: &str,
    launch: &LaunchId,
    fences: &Arc<FenceTable>,
    dispatcher: &dyn Dispatcher,
) -> String {
    let mut words = line.split_ascii_whitespace();
    let (Some(token), Some(op), Some(verb), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return "error malformed request".into();
    };
    let Some(token) = BrokerToken::from_hex(token) else {
        return format!("refused {}", GateRefusal::BadToken.as_str());
    };
    if let Err(refusal) = fences.check(launch, &token) {
        return format!("refused {}", refusal.as_str());
    }
    let Ok(op) = OpId::new(op) else {
        return "error malformed request".into();
    };
    let call = BrokerCall {
        launch: launch.clone(),
        op,
        verb: verb.to_owned(),
    };
    let gate = Gate {
        launch,
        token: &token,
        fences,
    };
    dispatcher.serve(&call, &gate).line()
}

/// Sends one call to a broker socket and returns the reply line, waiting up
/// to [`REPLY_TIMEOUT`] for it. For the owner side and tests; a Launch uses
/// its own client.
pub fn call(socket: &Path, token: &str, op: &str, verb: &str) -> io::Result<String> {
    let mut conn = UnixStream::connect(socket)?;
    conn.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    conn.set_read_timeout(Some(REPLY_TIMEOUT))?;
    conn.write_all(format!("{token} {op} {verb}\n").as_bytes())?;
    let mut reply = String::new();
    BufReader::new(conn.take(MAX_LINE)).read_line(&mut reply)?;
    Ok(reply.trim_end().to_owned())
}
