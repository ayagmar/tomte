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
//! 2. [`Dispatcher::prepare`], the pre-dispatch work (journaling, which may
//!    wait on SQLite);
//! 3. [`FenceTable::cross`], the atomic ordering point;
//! 4. [`Dispatcher::dispatch`], only for a call that crossed.
//!
//! A fence that lands before step 3 refuses the call there and nothing is
//! dispatched; a fence after it leaves the call in flight, reported as an
//! unknown external outcome by the stop.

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

use crate::fence::{BrokerToken, FenceTable, GateRefusal};

/// The broker socket's file name inside the Launch's socket directory.
pub const BROKER_SOCKET: &str = "broker.sock";
/// The Launch's token file inside its socket directory.
pub const TOKEN_FILE: &str = "token";

/// Longest accepted request line.
const MAX_LINE: u64 = 512;
/// A client that sends nothing for this long is dropped.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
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

/// How a dispatched call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatched {
    /// The effect is authoritatively applied.
    Applied(String),
    /// The effect authoritatively did not happen.
    Rejected(String),
    /// Timeout, lost response or ambiguous error: the call stays listed as
    /// an unknown outcome until an authoritative observer settles it
    /// ([`FenceTable::settle`]).
    Unknown(String),
}

/// Carries out broker calls. S1-09 supplies the Git and forge broker.
pub trait Dispatcher: Send + Sync + fmt::Debug {
    /// Work before the ordering point. An error answers `error` and
    /// dispatches nothing.
    fn prepare(&self, call: &BrokerCall) -> Result<(), String>;
    /// The external call; runs only after the call crossed the ordering
    /// point.
    fn dispatch(&self, call: &BrokerCall) -> Dispatched;
    /// The fence refused the call at the ordering point after `prepare`
    /// ran: nothing was dispatched.
    fn refused(&self, call: &BrokerCall, refusal: GateRefusal);
}

/// The dispatcher until S1-09: every call is answered `error` before the
/// ordering point.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoBrokerOps;

impl Dispatcher for NoBrokerOps {
    fn prepare(&self, _call: &BrokerCall) -> Result<(), String> {
        Err("no broker operations are available yet".into())
    }

    fn dispatch(&self, _call: &BrokerCall) -> Dispatched {
        Dispatched::Rejected("no broker operations are available yet".into())
    }

    fn refused(&self, _call: &BrokerCall, _refusal: GateRefusal) {}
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
    let _ = conn.set_read_timeout(Some(READ_TIMEOUT));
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
    if let Err(err) = dispatcher.prepare(&call) {
        return format!("error {err}");
    }
    let crossed = match fences.cross(launch, &token, call.op.clone()) {
        Ok(crossed) => crossed,
        Err(refusal) => {
            dispatcher.refused(&call, refusal);
            return format!("refused {}", refusal.as_str());
        }
    };
    match dispatcher.dispatch(&call) {
        Dispatched::Applied(detail) => {
            crossed.settled();
            format!("ok {detail}")
        }
        Dispatched::Rejected(detail) => {
            crossed.settled();
            format!("error {detail}")
        }
        // Dropping the ticket unsettled keeps the call listed as unknown.
        Dispatched::Unknown(detail) => format!("unknown {detail}"),
    }
}

/// Sends one call to a broker socket and returns the reply line. For the
/// owner side and tests; a Launch uses its own client.
pub fn call(socket: &Path, token: &str, op: &str, verb: &str) -> io::Result<String> {
    let mut conn = UnixStream::connect(socket)?;
    conn.set_read_timeout(Some(READ_TIMEOUT))?;
    conn.write_all(format!("{token} {op} {verb}\n").as_bytes())?;
    let mut reply = String::new();
    BufReader::new(conn.take(MAX_LINE)).read_line(&mut reply)?;
    Ok(reply.trim_end().to_owned())
}
