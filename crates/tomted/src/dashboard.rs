//! Loopback control room. Snapshot reads and socket writes stay off the daemon writer.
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
use crate::{gitbroker::WriterLog, store::control_room::Action};
use serde_json::{Value, json};
use std::collections::VecDeque;
type Sessions = VecDeque<(String, String)>;
struct Server {
    host: String,
    origin: String,
    token: String,
    cookie_name: String,
    sessions: Mutex<Sessions>,
    journal: WriterLog,
    db: PathBuf,
    policy: Option<DraftCiPolicy>,
    stopping: Arc<AtomicBool>,
    assets: PathBuf,
}
fn project(db: &Path, policy: Option<&DraftCiPolicy>) -> Result<String> {
    let store = Store::open_read_only(db)?;
    let ((activity, room), epoch, cursor) = store.shift_snapshot(|s| {
        let mut report = crate::status::report(s)?;
        report.enrich(s, policy)?;
        Ok((report.dashboard(), s.room(&report)?))
    })?;
    let mut payload = json!({"activity":activity,"room":room,"epoch":epoch,"cursor":cursor});
    redact_values(&mut payload);
    Ok(payload.to_string())
}

fn redact_values(value: &mut Value) {
    match value {
        Value::String(text) => *text = tomte_core::record::redact(text).text().into(),
        Value::Array(items) => items.iter_mut().for_each(redact_values),
        Value::Object(fields) => fields.values_mut().for_each(redact_values),
        _ => (),
    }
}
/// Waking accept and the cadence timer lets shutdown join all socket workers.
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

pub(crate) fn start(
    home: &Path,
    port: u16,
    policy: Option<DraftCiPolicy>,
    journal: WriterLog,
) -> Result<Dashboard> {
    start_with(home, port, policy, journal, spawn_client)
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
    journal: WriterLog,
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

    let server = Arc::new(Server {
        origin: format!("http://{host}"),
        host,
        token,
        // A browser cookie must never double as the on-disk login credential.
        sessions: Mutex::default(),
        journal,
        db,
        policy,
        cookie_name: format!("tomte_session_{}", address.port()),
        stopping: dashboard.stopping.clone(),
        assets: home.join("dashboard-ui"),
    });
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
fn header<'a>(req: &httparse::Request<'_, 'a>, name: &str) -> Option<&'a str> {
    let mut matches = req
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case(name));
    let value = std::str::from_utf8(matches.next()?.value).ok()?;
    matches.next().is_none().then_some(value)
}
impl Server {
    fn scrub(&self, data: String) -> io::Result<String> {
        let mut clean = data.replace(&self.token, "[REDACTED]");
        for (cookie, csrf) in self
            .sessions
            .lock()
            .map_err(|_| io::ErrorKind::Other)?
            .iter()
        {
            clean = clean
                .replace(cookie, "[REDACTED]")
                .replace(csrf, "[REDACTED]");
        }
        Ok(clean)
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
                Ok(httparse::Status::Complete(end)) => {
                    return self.route(s, &req, bytes.get(end..).unwrap_or_default(), deadline);
                }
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
    fn cookie(&self, req: &httparse::Request<'_, '_>) -> Option<String> {
        let mut headers = req
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("cookie"));
        let value = headers
            .next()
            .and_then(|h| std::str::from_utf8(h.value).ok())?;
        let mut values = value
            .split(';')
            .filter_map(|pair| pair.trim().split_once('='))
            .filter(|(name, _)| *name == self.cookie_name);
        let (_, v) = values.next()?;
        if headers.next().is_some() || values.next().is_some() {
            return None;
        }
        self.sessions
            .lock()
            .ok()?
            .iter()
            .find(|(k, _)| constant_time_eq::constant_time_eq(k.as_bytes(), v.as_bytes()))
            .map(|(_, csrf)| csrf.clone())
    }
    fn authenticated_csrf(&self, req: &httparse::Request<'_, '_>) -> Option<String> {
        let csrf = self.cookie(req)?;
        constant_time_eq::constant_time_eq(csrf.as_bytes(), header(req, "X-Tomte-CSRF")?.as_bytes())
            .then_some(csrf)
    }
    fn route(
        &self,
        mut s: &TcpStream,
        req: &httparse::Request<'_, '_>,
        buffered: &[u8],
        deadline: Instant,
    ) -> io::Result<()> {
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
        if matches!(path, "/auth/session" | "/auth/logout") {
            if origin != Some(self.origin.as_bytes()) {
                return response(s, "403 Forbidden", "text/plain", b"");
            }
            let (cookie, csrf) = match req.method {
                Some("POST") if path == "/auth/logout" => {
                    let Some(csrf) = self.authenticated_csrf(req) else {
                        return response(s, "403 Forbidden", "text/plain", b"");
                    };
                    self.sessions
                        .lock()
                        .map_err(|_| io::ErrorKind::Other)?
                        .retain(|(_, v)| v != &csrf);
                    ("; Max-Age=0".into(), String::new())
                }
                Some("POST") if self.bearer(req) => {
                    let pair = (
                        BrokerToken::generate()?.to_hex(),
                        BrokerToken::generate()?.to_hex(),
                    );
                    let mut sessions = self.sessions.lock().map_err(|_| io::ErrorKind::Other)?;
                    if sessions.len() >= 64 {
                        sessions.pop_front();
                    }
                    sessions.push_back(pair.clone());
                    pair
                }
                Some("POST") => return response(s, "401 Unauthorized", "text/plain", b""),
                _ => return response(s, "405 Method Not Allowed", "text/plain", b""),
            };
            return write!(
                s,
                "HTTP/1.1 204 No Content\r\n{SECURITY}X-Tomte-CSRF: {csrf}\r\nSet-Cookie: {}={cookie}; HttpOnly; SameSite=Strict; Path=/\r\n\r\n",
                self.cookie_name
            );
        }
        if let Some(action) = path.strip_prefix("/api/").filter(|p| {
            matches!(
                *p,
                "acknowledge" | "resolve" | "clear-cause" | "answer-decision" | "steer"
            )
        }) {
            if req.method != Some("POST") {
                return response(s, "405 Method Not Allowed", "text/plain", b"");
            }
            let Some(csrf) = self
                .authenticated_csrf(req)
                .filter(|_| origin == Some(self.origin.as_bytes()))
            else {
                return response(s, "403 Forbidden", "text/plain", b"");
            };
            // Stable for this session without persisting an authentication credential.
            let session_id = ring::digest::digest(&ring::digest::SHA256, csrf.as_bytes());
            let bad = || response(s, "400 Bad Request", "text/plain", b"");
            let Some(key) = header(req, "Idempotency-Key").filter(|k| {
                !k.is_empty()
                    && k.len() <= 80
                    && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }) else {
                return bad();
            };
            let Some(len) = header(req, "content-length")
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|n| *n <= 4096 && *n >= buffered.len())
            else {
                return bad();
            };
            if req
                .headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("transfer-encoding"))
            {
                return bad();
            }
            let mut body = buffered.to_vec();
            body.resize(len, 0);
            let mut rest = body
                .get_mut(buffered.len()..)
                .ok_or(io::ErrorKind::InvalidInput)?;
            while !rest.is_empty() {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return bad();
                }
                s.set_read_timeout(Some(left))?;
                let n = s.read(rest)?;
                if n == 0 {
                    return bad();
                }
                rest = rest.get_mut(n..).ok_or(io::ErrorKind::InvalidInput)?;
            }
            let Ok(Value::Object(mut fields)) = serde_json::from_slice(&body) else {
                return bad();
            };
            if fields.insert("action".into(), action.into()).is_some() {
                return bad();
            }
            let Some(version) = fields.remove("expected_version").and_then(|v| v.as_i64()) else {
                return bad();
            };
            let fields = Value::Object(fields);
            let raw = format!("{key} {fields}");
            if self.scrub(raw.clone())? != raw {
                return bad();
            }
            if tomte_core::record::check_identifier(key).is_err() {
                return bad();
            }
            let Ok(command) = serde_json::from_value::<Action>(fields) else {
                return bad();
            };
            // Deserialization strips controls and redacts the note. Check the exact text
            // that will enter SQLite, not just the pre-normalization request above.
            let normalized = json!(command).to_string();
            if self.scrub(normalized.clone())? != normalized {
                return bad();
            }
            let key = key.to_owned();
            return match self
                .journal
                .ask(move |e| e.store.control(session_id.as_ref(), key, version, command))
            {
                Ok((code, data)) => {
                    let mut value = serde_json::from_str(&data).map_err(io::Error::other)?;
                    redact_values(&mut value);
                    response(
                        s,
                        if code == 200 {
                            "200 OK"
                        } else {
                            "409 Conflict"
                        },
                        "application/json",
                        self.scrub(value.to_string())?.as_bytes(),
                    )
                }
                Err(crate::Error::Invalid(_)) => bad(),
                Err(_) => response(s, "503 Unavailable", "text/plain", b""),
            };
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
        // A tab restoring its session must not combine its token with another tab's cookie.
        if req
            .headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("X-Tomte-CSRF"))
            && self.authenticated_csrf(req).is_none()
        {
            return response(s, "403 Forbidden", "text/plain", b"");
        }
        if !self.bearer(req) && self.cookie(req).is_none() {
            return response(s, "401 Unauthorized", "text/plain", b"");
        }
        if path == "/api/snapshot" {
            return match project(&self.db, self.policy.as_ref()) {
                Ok(data) => response(
                    s,
                    "200 OK",
                    "application/json",
                    self.scrub(data)?.as_bytes(),
                ),
                Err(_) => response(s, "503 Unavailable", "text/plain", b""),
            };
        }
        write!(
            s,
            "HTTP/1.1 200 OK\r\n{SECURITY}Content-Type: text/event-stream\r\n\r\n"
        )?;
        let reset = b"event: reset\ndata: {}\n\n";
        let Some((epoch, mut cursor)) = header(req, "Last-Event-ID")
            .and_then(|v| v.split_once(':'))
            .and_then(|(e, c)| Some((e, c.parse::<u64>().ok()?)))
        else {
            return s.write_all(reset);
        };
        while !self.stopping.load(Ordering::Acquire) {
            if !self.bearer(req) && self.cookie(req).is_none() {
                break;
            }
            let Ok(Some(batch)) =
                Store::open_read_only(&self.db).and_then(|store| store.replay(epoch, cursor))
            else {
                return s.write_all(reset);
            };
            let full = batch.len() == 256;
            for (id, topic) in batch {
                let data = self.scrub(
                    json!({"topic":tomte_core::record::redact(&topic).text()}).to_string(),
                )?;
                write!(s, "id: {epoch}:{id}\nevent: delta\ndata: {data}\n\n")?;
                cursor = u64::try_from(id).map_err(|_| io::ErrorKind::InvalidData)?;
            }
            if !full {
                s.write_all(b": heartbeat\n\n")?;
                thread::park_timeout(CADENCE);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    #[test]
    fn a_refused_thread_does_not_kill_accept_and_drop_closes_live_streams() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join(crate::engine::DB_FILE)).unwrap();
        let (_, epoch, cursor) = store.shift_snapshot(|_| Ok(())).unwrap();
        let mut first = true;
        let (writer, _) = std::sync::mpsc::channel();
        let dashboard = start_with(
            dir.path(),
            0,
            None,
            WriterLog::new(writer),
            move |worker, conn| {
                if std::mem::take(&mut first) {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                spawn_client(worker, conn)
            },
        )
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
            "GET /api/events HTTP/1.1\r\nHost: {addr}\r\nLast-Event-ID: {epoch}:{cursor}\r\nAuthorization: Bearer {}\r\n\r\n",
            token.trim()
        )
        .unwrap();
        let mut reader = io::BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "HTTP/1.1 200 OK\r\n");
        while line != ": heartbeat\n" {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
        }
        drop(dashboard);
        reader.read_to_end(&mut Vec::new()).unwrap();
        let _rebound = TcpListener::bind(addr).unwrap();
    }
}
