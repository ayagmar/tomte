//! Opt-in owner projection. Clients share a latest-value slot; neither socket
//! writes nor projection reads run on the daemon writer thread.
use crate::{
    error::{Result, io_at},
    fence::BrokerToken,
    store::Store,
};
use std::{
    fs,
    io::{self, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tomte_core::evidence::DraftCiPolicy;

pub(crate) const DEFAULT_PORT: u16 = 4780;
const CADENCE: Duration = Duration::from_secs(1);
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_CLIENTS: usize = 16;
type Frame = (u64, Arc<str>);
struct Server {
    host: String,
    origin: String,
    token: String,
    cookie_name: String,
    session: String,
    stopping: Arc<AtomicBool>,
    assets: PathBuf,
    latest: Mutex<Option<Frame>>,
}
fn project(db: &Path, policy: Option<&DraftCiPolicy>) -> Result<String> {
    let store = Store::open_projection(db)?;
    let mut report = crate::status::report(&store)?;
    report.enrich(&store, policy)?;
    serde_json::to_string(&report.dashboard()).map_err(|err| crate::Error::Invalid(err.to_string()))
}

/// The serve loop owns both threads. Waking accept and the cadence timer also
/// lets partially started dashboards unwind if the second spawn fails.
#[must_use]
pub(crate) struct Dashboard {
    address: SocketAddr,
    stopping: Arc<AtomicBool>,
    wake: io::PipeWriter,
    jobs: Vec<thread::JoinHandle<()>>,
}
impl Drop for Dashboard {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        let _ = self.wake.write_all(b"x");
        for job in self.jobs.drain(..) {
            job.thread().unpark();
            let _ = job.join();
        }
    }
}

pub(crate) fn start(home: &Path, port: u16, policy: Option<DraftCiPolicy>) -> Result<Dashboard> {
    start_with(home, port, policy, spawn_client)
}

fn spawn_client(worker: Arc<Server>, conn: Arc<TcpStream>) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("dashboard-client".into())
        .spawn(move || {
            let _ = worker.handle(&conn);
        })
}

fn start_with(
    home: &Path,
    port: u16,
    policy: Option<DraftCiPolicy>,
    mut spawn: impl FnMut(Arc<Server>, Arc<TcpStream>) -> io::Result<thread::JoinHandle<()>>
    + Send
    + 'static,
) -> Result<Dashboard> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).map_err(io_at(home))?;
    let address = listener.local_addr().map_err(io_at(home))?;
    let host = address.to_string();
    listener.set_nonblocking(true).map_err(io_at(home))?;
    let (stop, wake) = io::pipe().map_err(io_at(home))?;
    let mut dashboard = Dashboard {
        address,
        stopping: Arc::new(AtomicBool::new(false)),
        wake,
        jobs: Vec::new(),
    };
    let token = BrokerToken::generate().map_err(io_at(home))?.to_hex();
    let path = home.join("dashboard.token");
    let mut file = tempfile::NamedTempFile::new_in(home).map_err(io_at(&path))?;
    writeln!(file, "{token}").map_err(io_at(&path))?;
    file.persist(&path).map_err(|e| io_at(&path)(e.error))?;
    let db = home.join(crate::engine::DB_FILE);
    let first = project(&db, policy.as_ref())?;
    let server = Arc::new(Server {
        origin: format!("http://{host}"),
        host,
        token,
        // A browser cookie must never double as the on-disk login credential.
        session: BrokerToken::generate().map_err(io_at(home))?.to_hex(),
        cookie_name: format!("tomte_session_{}", address.port()),
        stopping: dashboard.stopping.clone(),
        assets: home.join("dashboard-ui"),
        latest: Mutex::new(Some((1, first.into()))),
    });
    let publisher = server.clone();
    dashboard.jobs.push(
        thread::Builder::new()
            .name("dashboard-publisher".into())
            .spawn(move || {
                for id in 2..=u64::MAX {
                    thread::park_timeout(CADENCE);
                    if publisher.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    let next = project(&db, policy.as_ref()).ok().map(|s| (id, s.into()));
                    let Ok(mut latest) = publisher.latest.lock() else {
                        return;
                    };
                    *latest = next;
                }
            })
            .map_err(io_at(home))?,
    );
    dashboard.jobs.push(
        thread::Builder::new()
            .name("dashboard-listener".into())
            .spawn(move || {
                let mut clients: Vec<(Weak<TcpStream>, thread::JoinHandle<()>)> = Vec::new();
                while !server.stopping.load(Ordering::Acquire) {
                    use rustix::event::{PollFd, PollFlags, poll};
                    let mut fds = [
                        PollFd::new(&listener, PollFlags::IN),
                        PollFd::new(&stop, PollFlags::IN),
                    ];
                    match poll(&mut fds, None) {
                        Err(rustix::io::Errno::INTR) => continue,
                        Err(_) => break,
                        Ok(_) if server.stopping.load(Ordering::Acquire) => break,
                        Ok(_) => (),
                    }
                    let Ok((conn, _)) = listener.accept() else {
                        thread::park_timeout(CADENCE);
                        continue;
                    };
                    clients.retain(|(_, job)| !job.is_finished());
                    if clients.len() == MAX_CLIENTS {
                        continue;
                    }
                    let conn = Arc::new(conn);
                    let socket = Arc::downgrade(&conn);
                    let worker = server.clone();
                    // On OS thread exhaustion spawn drops the closure and socket;
                    // the listener remains available for the next request.
                    if let Ok(job) = spawn(worker, conn) {
                        clients.push((socket, job));
                    }
                }
                for (socket, job) in clients {
                    if let Some(conn) = socket.upgrade() {
                        let _ = conn.shutdown(Shutdown::Both);
                    }
                    job.thread().unpark();
                    let _ = job.join();
                }
            })
            .map_err(io_at(home))?,
    );
    crate::daemon::log(&format!("dashboard: http://{}", dashboard.address));
    Ok(dashboard)
}
const SECURITY: &str = "Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: same-origin\r\nContent-Security-Policy: default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'\r\nConnection: close\r\n";
fn response(mut s: &TcpStream, status: &str, kind: &str, data: &[u8]) -> io::Result<()> {
    write!(
        s,
        "HTTP/1.1 {status}\r\n{SECURITY}Content-Type: {kind}\r\nContent-Length: {}\r\n\r\n",
        data.len()
    )?;
    s.write_all(data)
}
impl Server {
    fn frame(&self) -> Option<Frame> {
        self.latest.lock().ok()?.clone()
    }
    fn handle(&self, mut s: &TcpStream) -> io::Result<()> {
        s.set_write_timeout(Some(IO_TIMEOUT))?;
        let deadline = Instant::now() + IO_TIMEOUT;
        let mut buf = [0; 8192];
        let mut used = 0;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            s.set_read_timeout(Some(left))?;
            let Some(space) = buf.get_mut(used..).filter(|r| !r.is_empty()) else {
                return response(s, "431 Too Large", "text/plain", b"");
            };
            let n = s.read(space)?;
            if n == 0 {
                return Ok(());
            }
            used += n;
            let Some(bytes) = buf.get(..used) else {
                return Ok(());
            };
            let mut headers = [httparse::EMPTY_HEADER; 48];
            let mut req = httparse::Request::new(&mut headers);
            match req.parse(bytes) {
                Ok(httparse::Status::Partial) => continue,
                Ok(httparse::Status::Complete(_)) => return self.route(s, &req),
                Err(_) => return response(s, "400 Bad Request", "text/plain", b""),
            }
        }
    }
    fn bearer(&self, req: &httparse::Request<'_, '_>) -> bool {
        let mut auth = req
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("authorization"));
        auth.next()
            .and_then(|h| h.value.strip_prefix(b"Bearer "))
            .is_some_and(|v| constant_time_eq::constant_time_eq(v, self.token.as_bytes()))
            && auth.next().is_none()
    }
    fn cookie(&self, req: &httparse::Request<'_, '_>) -> bool {
        let mut headers = req
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("cookie"));
        let Some(value) = headers
            .next()
            .and_then(|h| std::str::from_utf8(h.value).ok())
        else {
            return false;
        };
        let mut values = value
            .split(';')
            .filter_map(|pair| pair.trim().split_once('='))
            .filter(|(name, _)| *name == self.cookie_name);
        headers.next().is_none()
            && values.next().is_some_and(|(_, v)| {
                constant_time_eq::constant_time_eq(v.as_bytes(), self.session.as_bytes())
            })
            && values.next().is_none()
    }
    fn route(&self, mut s: &TcpStream, req: &httparse::Request<'_, '_>) -> io::Result<()> {
        let mut hosts = req
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("host"));
        let mut origins = req
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("origin"));
        let origin = origins.next().map(|h| h.value);
        if hosts.next().map(|h| h.value) != Some(self.host.as_bytes())
            || hosts.next().is_some()
            || origin.is_some_and(|v| v != self.origin.as_bytes())
            || origins.next().is_some()
        {
            return response(s, "403 Forbidden", "text/plain", b"");
        }
        let path = req.path.unwrap_or("");
        if path == "/auth/session" {
            if origin != Some(self.origin.as_bytes()) {
                return response(s, "403 Forbidden", "text/plain", b"");
            }
            let cookie = match req.method {
                Some("POST") if self.bearer(req) => self.session.as_str(),
                Some("POST") => return response(s, "401 Unauthorized", "text/plain", b""),
                // Only forget the browser cookie; no execution state can be changed.
                Some("DELETE") => "; Max-Age=0",
                _ => return response(s, "405 Method Not Allowed", "text/plain", b""),
            };
            return write!(
                s,
                "HTTP/1.1 204 No Content\r\n{SECURITY}Set-Cookie: {}={cookie}; HttpOnly; SameSite=Strict; Path=/\r\n\r\n",
                self.cookie_name
            );
        }
        if req.method != Some("GET") {
            return response(s, "405 Method Not Allowed", "text/plain", b"");
        }
        if path.contains('?') {
            return response(s, "401 Unauthorized", "text/plain", b"");
        }
        let asset = match path {
            "/" => Some(("index.html", "text/html")),
            "/app.js" => Some(("app.js", "text/javascript")),
            "/app.css" => Some(("app.css", "text/css")),
            _ => None,
        };
        if let Some((file, kind)) = asset {
            return match fs::read(self.assets.join(file)) {
                Ok(data) => response(s, "200 OK", kind, &data),
                Err(_) => response(
                    s,
                    "404 Not Found",
                    "text/plain",
                    b"Install the dashboard build in TOMTE_HOME/dashboard-ui.",
                ),
            };
        }
        if !matches!(path, "/api/snapshot" | "/api/events") {
            return response(s, "404 Not Found", "text/plain", b"");
        }
        // Cookies ignore port numbers. Reject browser subrequests from another
        // port even when a no-CORS request omitted Origin.
        if req.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("sec-fetch-site")
                && !matches!(h.value, b"same-origin" | b"none")
        }) {
            return response(s, "403 Forbidden", "text/plain", b"");
        }
        if !self.bearer(req) && !self.cookie(req) {
            return response(s, "401 Unauthorized", "text/plain", b"");
        }
        let Some((mut id, mut data)) = self.frame() else {
            return response(s, "503 Unavailable", "text/plain", b"");
        };
        if path == "/api/snapshot" {
            return response(s, "200 OK", "application/json", data.as_bytes());
        }
        write!(
            s,
            "HTTP/1.1 200 OK\r\n{SECURITY}Content-Type: text/event-stream\r\n\r\n"
        )?;
        loop {
            write!(s, "id: {id}\nevent: snapshot\ndata: {data}\n\n")?;
            loop {
                if self.stopping.load(Ordering::Acquire) {
                    return Ok(());
                }
                thread::park_timeout(CADENCE);
                let Some(next) = self.frame() else {
                    return Ok(());
                };
                if next.0 > id {
                    (id, data) = next;
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    #[test]
    fn a_refused_thread_does_not_kill_accept_and_drop_closes_live_streams() {
        let dir = tempfile::tempdir().unwrap();
        Store::open(&dir.path().join(crate::engine::DB_FILE)).unwrap();
        let mut first = true;
        let dashboard = start_with(dir.path(), 0, None, move |worker, conn| {
            if std::mem::take(&mut first) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            spawn_client(worker, conn)
        })
        .unwrap();
        let addr = dashboard.address;
        let mut rejected = TcpStream::connect(addr).unwrap();
        rejected.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        assert_eq!(rejected.read(&mut [0]).unwrap(), 0);
        let token = fs::read_to_string(dir.path().join("dashboard.token")).unwrap();
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        write!(
            stream,
            "GET /api/events HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\n\r\n",
            token.trim()
        )
        .unwrap();
        let mut reader = io::BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "HTTP/1.1 200 OK\r\n");
        drop(dashboard);
        reader.read_to_end(&mut Vec::new()).unwrap();
        let _rebound = TcpListener::bind(addr).unwrap();
    }
}
