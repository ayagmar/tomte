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
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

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
    finished: mpsc::Receiver<()>,
}

impl std::fmt::Debug for Bridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Bridge")
    }
}

impl Bridge {
    /// Binds `socket` (mode `0600`) and starts serving `master`. Every
    /// output chunk is also sent to `tap`, if any, until its receiver goes.
    pub fn start(
        master: File,
        socket: PathBuf,
        tap: Option<mpsc::Sender<Vec<u8>>>,
    ) -> io::Result<Self> {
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
        let (done, finished) = mpsc::channel();
        let pump = {
            let shared = Arc::clone(&shared);
            let socket = socket.clone();
            let done = done.clone();
            thread::spawn(move || {
                pump(master, &shared, &socket, tap);
                let _ = done.send(());
            })
        };
        let acceptor = thread::spawn(move || {
            accept(&listener, &shared, &input, &socket);
            let _ = done.send(());
        });
        Ok(Self {
            pump,
            acceptor,
            finished,
        })
    }

    /// Waits up to `timeout` for the PTY to close and the socket to be
    /// removed; returns whether both happened. Past the timeout the threads
    /// are left detached: a process outside the reaped scope still holds the
    /// PTY slave, and the caller reports that instead of blocking.
    pub fn join(self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        for _ in 0..2 {
            let left = deadline.saturating_duration_since(Instant::now());
            if self.finished.recv_timeout(left).is_err() {
                return false;
            }
        }
        let _ = self.pump.join();
        let _ = self.acceptor.join();
        true
    }
}

fn pump(mut master: File, shared: &Shared, socket: &Path, mut tap: Option<mpsc::Sender<Vec<u8>>>) {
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
        if tap
            .as_ref()
            .is_some_and(|t| t.send(chunk.to_vec()).is_err())
        {
            tap = None;
        }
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
