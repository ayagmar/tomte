//! The owner attach bridge: a Launch's PTY master served on an owner-only
//! Unix socket in the daemon state directory, for `tomte attach`.
//!
//! Bytes from any attached client go to the PTY; PTY output goes to every
//! attached client. The last [`REPLAY_BYTES`] of output are replayed to a new
//! client so attaching late still shows the current screen. When the PTY
//! closes (every Launch process is gone) all clients are disconnected and the
//! socket is removed. The socket directory is never mounted into a Launch.
//!
//! The PTY reader never blocks on a consumer. Each client has its own
//! bounded queue and writer thread; a client whose queue is full is
//! disconnected (it can attach again and gets the replay). The recorder's
//! [`OutputTap`] is bounded too; output it cannot take is counted and
//! handed over as [`TapItem::Dropped`], so the record shows a gap.

use std::collections::VecDeque;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Output kept for replay to a newly attached client.
pub const REPLAY_BYTES: usize = 64 * 1024;

/// Chunks queued for one attached client before it is disconnected as too
/// slow.
const CLIENT_QUEUE: usize = 256;

/// A client that cannot take output for this long is disconnected.
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// `sun_path` holds 108 bytes including the terminating NUL.
pub const MAX_SOCKET_PATH: usize = 107;

/// Items queued for the recorder.
pub const TAP_QUEUE: usize = 256;

/// Output the tap holds back while the recorder's queue is full, before it
/// starts dropping output as a gap.
pub const TAP_HOLD_BYTES: usize = 1 << 20;

/// What the recorder receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapItem {
    /// PTY output.
    Chunk(Vec<u8>),
    /// This many bytes of output were dropped here: the queue was full and
    /// the tap already held [`TAP_HOLD_BYTES`].
    Dropped(u64),
}

/// The sending half of the recorder's bounded output queue. It never
/// blocks: while the queue is full it holds output back, up to
/// [`TAP_HOLD_BYTES`], and counts what it cannot hold.
#[derive(Debug)]
pub struct OutputTap {
    tx: mpsc::SyncSender<TapItem>,
    held: Vec<u8>,
    dropped: u64,
    tail: Arc<Mutex<Vec<TapItem>>>,
    backlog: Arc<AtomicU64>,
}

/// The receiving half: the queue, then, once the queue has closed, the
/// tail the tap could not queue before it ended.
#[derive(Debug)]
pub struct TapReceiver {
    /// PTY output and drop markers, in output order.
    pub items: mpsc::Receiver<TapItem>,
    tail: Arc<Mutex<Vec<TapItem>>>,
    backlog: Arc<AtomicU64>,
}

impl TapReceiver {
    /// What the tap held or dropped after its last queued item, in order.
    /// Complete once [`Self::items`] reports the queue closed.
    pub fn take_tail(&self) -> Vec<TapItem> {
        std::mem::take(&mut *self.tail.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Bytes the tap holds back or has counted as dropped and not queued
    /// yet: output that is neither in [`Self::items`] nor in the tail while
    /// the tap is still open.
    pub fn backlog(&self) -> u64 {
        self.backlog.load(Ordering::SeqCst)
    }
}

/// A bounded tap of `capacity` items.
pub fn output_tap(capacity: usize) -> (OutputTap, TapReceiver) {
    let (tx, items) = mpsc::sync_channel(capacity);
    let tail = Arc::new(Mutex::new(Vec::new()));
    let backlog = Arc::new(AtomicU64::new(0));
    (
        OutputTap {
            tx,
            held: Vec::new(),
            dropped: 0,
            tail: Arc::clone(&tail),
            backlog: Arc::clone(&backlog),
        },
        TapReceiver {
            items,
            tail,
            backlog,
        },
    )
}

impl OutputTap {
    /// Offers a chunk without blocking. Returns `false` once the receiver
    /// is gone.
    fn offer(&mut self, chunk: &[u8]) -> bool {
        let open = self.offer_inner(chunk);
        let held = u64::try_from(self.held.len()).unwrap_or(u64::MAX);
        self.backlog
            .store(held.saturating_add(self.dropped), Ordering::SeqCst);
        open
    }

    fn offer_inner(&mut self, chunk: &[u8]) -> bool {
        if !self.flush() {
            return false;
        }
        if self.held.is_empty() && self.dropped == 0 {
            match self.tx.try_send(TapItem::Chunk(chunk.to_vec())) {
                Ok(()) => return true,
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
                Err(mpsc::TrySendError::Full(_)) => {}
            }
        }
        // Held output stays in order: nothing is held after a drop until
        // the drop marker is queued.
        if self.dropped == 0 && self.held.len().saturating_add(chunk.len()) <= TAP_HOLD_BYTES {
            self.held.extend_from_slice(chunk);
        } else {
            let len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            self.dropped = self.dropped.saturating_add(len);
        }
        true
    }

    /// Queues what is held, then the drop marker, as far as there is room.
    /// Returns `false` once the receiver is gone.
    fn flush(&mut self) -> bool {
        if !self.held.is_empty() {
            match self
                .tx
                .try_send(TapItem::Chunk(std::mem::take(&mut self.held)))
            {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(TapItem::Chunk(held))) => {
                    self.held = held;
                    return true;
                }
                Err(mpsc::TrySendError::Full(TapItem::Dropped(_))) => return true,
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
            }
        }
        if self.dropped > 0 {
            match self.tx.try_send(TapItem::Dropped(self.dropped)) {
                Ok(()) => self.dropped = 0,
                Err(mpsc::TrySendError::Full(_)) => {}
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
            }
        }
        true
    }
}

impl Drop for OutputTap {
    /// Hands what is still held or counted to the receiver's tail, so it is
    /// recorded (or recorded as a gap) after the queue drains.
    fn drop(&mut self) {
        let mut tail = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.held.is_empty() {
            tail.push(TapItem::Chunk(std::mem::take(&mut self.held)));
        }
        if self.dropped > 0 {
            tail.push(TapItem::Dropped(self.dropped));
        }
        drop(tail);
        self.backlog.store(0, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct State {
    replay: VecDeque<u8>,
    /// Each attached client's output queue, drained by its writer thread.
    clients: Vec<mpsc::SyncSender<Vec<u8>>>,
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
    /// output chunk is also offered to `tap`, if any, until its receiver goes.
    pub fn start(master: File, socket: PathBuf, tap: Option<OutputTap>) -> io::Result<Self> {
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

fn pump(mut master: File, shared: &Shared, socket: &Path, mut tap: Option<OutputTap>) {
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
        if tap.as_mut().is_some_and(|t| !t.offer(chunk)) {
            tap = None;
        }
        let mut state = shared.lock();
        state.replay.extend(chunk);
        let excess = state.replay.len().saturating_sub(REPLAY_BYTES);
        state.replay.drain(..excess);
        // A full or closed queue drops the client: its writer sees the
        // queue close and shuts the connection.
        state
            .clients
            .retain(|client| client.try_send(chunk.to_vec()).is_ok());
    }
    drop(tap);
    let mut state = shared.lock();
    state.closed = true;
    state.clients.clear();
    drop(state);
    // Wake the acceptor so it sees `closed` and exits.
    let _ = UnixStream::connect(socket);
}

fn accept(listener: &UnixListener, shared: &Shared, input: &File, socket: &Path) {
    for conn in listener.incoming() {
        let Ok(client) = conn else { continue };
        let mut state = shared.lock();
        if state.closed {
            break;
        }
        let _ = client.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
        let (Ok(reader), Ok(writer)) = (client.try_clone(), input.try_clone()) else {
            continue;
        };
        let (queue, output) = mpsc::sync_channel(CLIENT_QUEUE);
        // The replay goes first, in order with the output queued after it.
        if queue
            .try_send(state.replay.iter().copied().collect())
            .is_err()
        {
            continue;
        }
        state.clients.push(queue);
        drop(state);
        thread::spawn(move || write_output(client, &output));
        thread::spawn(move || forward_input(reader, writer));
    }
    let _ = fs::remove_file(socket);
}

/// Writes one client's queued output until its queue closes (the PTY
/// closed, or the client fell behind) or a write fails, then shuts the
/// connection so the client sees the end.
fn write_output(mut client: UnixStream, output: &mpsc::Receiver<Vec<u8>>) {
    while let Ok(chunk) = output.recv() {
        if client.write_all(&chunk).is_err() {
            break;
        }
    }
    let _ = client.shutdown(std::net::Shutdown::Both);
}

/// Copies one client's bytes into the PTY until the client stops sending.
/// A client closing its write half detaches its input only.
fn forward_input(mut client: UnixStream, mut master: File) {
    let _ = io::copy(&mut client, &mut master);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Catches output the recorder could not take vanishing without a gap
    /// (or the PTY reader blocking on a slow recorder): every byte offered
    /// is queued, held, or counted as dropped, in output order.
    #[test]
    fn a_full_tap_holds_then_counts_dropped_output_in_order() {
        let (mut tap, taps) = output_tap(1);
        let big = vec![b'x'; TAP_HOLD_BYTES - 2];
        for chunk in [&b"ab"[..], b"cd", &big, b"efg", b"hi"] {
            assert!(tap.offer(chunk));
        }
        // "cd" and `big` are held; "efg" and "hi" no longer fit: dropped.
        assert_eq!(taps.items.try_recv(), Ok(TapItem::Chunk(b"ab".to_vec())));
        assert_eq!(taps.backlog(), (TAP_HOLD_BYTES + 5) as u64);
        assert!(tap.offer(b"jk"));
        let mut held = b"cd".to_vec();
        held.extend_from_slice(&big);
        assert_eq!(taps.items.try_recv(), Ok(TapItem::Chunk(held)));
        // The marker goes out before anything after the drop, and "jk",
        // offered while the marker waited, is counted with it. After it,
        // output is held again ("l").
        assert!(tap.offer(b"l"));
        assert_eq!(taps.items.try_recv(), Ok(TapItem::Dropped(7)));
        assert!(tap.offer(b"mn"));
        assert_eq!(taps.items.try_recv(), Ok(TapItem::Chunk(b"l".to_vec())));
        assert!(tap.offer(b"op"));
        // Ending with output held: it reaches the receiver's tail.
        drop(tap);
        assert_eq!(
            taps.items.try_iter().collect::<Vec<_>>(),
            [TapItem::Chunk(b"mn".to_vec())]
        );
        assert_eq!(taps.take_tail(), [TapItem::Chunk(b"op".to_vec())]);
    }
}
