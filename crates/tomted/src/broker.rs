//! A Launch's broker socket: the one channel through which it may ask the
//! daemon for an external effect (ADR-0002 §2, §4).
//!
//! The socket lives in the Launch's private socket directory, which is bound
//! into that Launch's sandbox only. Each call is one line,
//! `<token-hex> <op-id> <verb>`, answered with one line: `ok <detail>`,
//! `refused <reason>` or `error <detail>`. A call runs:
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
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Carries out broker calls. S1-09 supplies the Git and forge broker.
pub trait Dispatcher: Send + Sync + fmt::Debug {
    /// Work before the ordering point. An error answers `error` and
    /// dispatches nothing.
    fn prepare(&self, call: &BrokerCall) -> Result<(), String>;
    /// The external call; runs only after the call crossed the ordering
    /// point.
    fn dispatch(&self, call: &BrokerCall) -> Result<String, String>;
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

    fn dispatch(&self, _call: &BrokerCall) -> Result<String, String> {
        Err("no broker operations are available yet".into())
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
        thread::spawn(move || {
            for conn in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let (launch, fences, dispatcher) =
                    (launch.clone(), Arc::clone(&fences), Arc::clone(&dispatcher));
                thread::spawn(move || serve(conn, &launch, &fences, dispatcher.as_ref()));
            }
        });
        Ok(Self { socket, closing })
    }

    /// The socket path on the host.
    pub fn socket(&self) -> &Path {
        &self.socket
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
    let call = BrokerCall {
        launch: launch.clone(),
        op: OpId::new(op),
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
    let result = dispatcher.dispatch(&call);
    drop(crossed);
    match result {
        Ok(detail) => format!("ok {detail}"),
        Err(err) => format!("error {err}"),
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
