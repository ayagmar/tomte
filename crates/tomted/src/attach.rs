//! The owner attach bridge: a Launch's PTY master served on an owner-only
//! Unix socket in the daemon state directory, for `tomte attach`.
//!
//! Bytes from any attached client go to the PTY; PTY output goes to every
//! attached client. The last [`REPLAY_BYTES`] of output are replayed to a new
//! client so attaching late still shows the current screen. When the PTY
//! closes (every Launch process is gone) all clients are disconnected and the
//! socket is removed. The socket directory is never mounted into a Launch.

use std::collections::VecDeque;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Output kept for replay to a newly attached client.
pub const REPLAY_BYTES: usize = 64 * 1024;

/// A client that cannot take output for this long is disconnected, so one
/// stuck client cannot stall the Launch's terminal.
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// `sun_path` holds 108 bytes including the terminating NUL.
pub const MAX_SOCKET_PATH: usize = 107;

#[derive(Default)]
struct State {
    replay: VecDeque<u8>,
    clients: Vec<UnixStream>,
    closed: bool,
}

#[derive(Default)]
struct Shared(Mutex<State>);

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A running bridge.
pub(crate) struct Bridge {
    pump: JoinHandle<()>,
    acceptor: JoinHandle<()>,
}

impl Bridge {
    /// Binds `socket` (mode `0600`) and starts serving `master`.
    pub fn start(master: File, socket: PathBuf) -> io::Result<Self> {
        if socket.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("attach socket path too long: {}", socket.display()),
            ));
        }
        let listener = UnixListener::bind(&socket)?;
        fs::set_permissions(&socket, Permissions::from_mode(0o600))?;
        let shared = Arc::new(Shared::default());
        let input = master.try_clone()?;
        let pump = {
            let shared = Arc::clone(&shared);
            let socket = socket.clone();
            thread::spawn(move || pump(master, &shared, &socket))
        };
        let acceptor = thread::spawn(move || accept(&listener, &shared, &input, &socket));
        Ok(Self { pump, acceptor })
    }

    /// Waits until the PTY has closed and the socket is gone. Call after the
    /// scope is reaped, when no process holds the PTY slave.
    pub fn join(self) {
        let _ = self.pump.join();
        let _ = self.acceptor.join();
    }
}

fn pump(mut master: File, shared: &Shared, socket: &Path) {
    let mut buf = [0u8; 4096];
    loop {
        let n = match master.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            // EIO: the last slave descriptor closed.
            Err(_) => break,
        };
        let chunk = buf.get(..n).unwrap_or_default();
        let mut state = shared.lock();
        state.replay.extend(chunk);
        let excess = state.replay.len().saturating_sub(REPLAY_BYTES);
        state.replay.drain(..excess);
        state
            .clients
            .retain_mut(|client| client.write_all(chunk).is_ok());
    }
    let mut state = shared.lock();
    state.closed = true;
    for client in state.clients.drain(..) {
        let _ = client.shutdown(std::net::Shutdown::Both);
    }
    drop(state);
    // Wake the acceptor so it sees `closed` and exits.
    let _ = UnixStream::connect(socket);
}

fn accept(listener: &UnixListener, shared: &Shared, input: &File, socket: &Path) {
    for conn in listener.incoming() {
        let Ok(mut client) = conn else { continue };
        let mut state = shared.lock();
        if state.closed {
            break;
        }
        let _ = client.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
        let (a, b) = state.replay.as_slices();
        if client
            .write_all(a)
            .and_then(|()| client.write_all(b))
            .is_err()
        {
            continue;
        }
        let (Ok(reader), Ok(writer)) = (client.try_clone(), input.try_clone()) else {
            continue;
        };
        state.clients.push(client);
        drop(state);
        thread::spawn(move || forward_input(reader, writer));
    }
    let _ = fs::remove_file(socket);
}

/// Copies one client's bytes into the PTY until the client stops sending.
/// A client closing its write half detaches its input only.
fn forward_input(mut client: UnixStream, mut master: File) {
    let _ = io::copy(&mut client, &mut master);
}
