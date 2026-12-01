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
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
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
    assets: PathBuf,
    latest: Mutex<Option<Frame>>,
}
fn project(db: &Path, policy: Option<&DraftCiPolicy>) -> Result<String> {
    let store = Store::open_projection(db)?;
    let mut report = crate::status::report(&store)?;
    report.enrich(&store, policy)?;
    serde_json::to_string(&report.dashboard()).map_err(|err| crate::Error::Invalid(err.to_string()))
}

pub(crate) fn start(home: &Path, port: u16, policy: Option<DraftCiPolicy>) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).map_err(io_at(home))?;
    let host = listener.local_addr().map_err(io_at(home))?.to_string();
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
        assets: home.join("dashboard-ui"),
        latest: Mutex::new(Some((1, first.into()))),
    });
    crate::daemon::log(&format!("dashboard: {}", server.origin));
    let publisher = server.clone();
    thread::spawn(move || {
        for id in 2..=u64::MAX {
            thread::sleep(CADENCE);
            let next = project(&db, policy.as_ref()).ok().map(|s| (id, s.into()));
            let Ok(mut latest) = publisher.latest.lock() else {
                return;
            };
            *latest = next;
        }
    });
    thread::spawn(move || {
        let slots = Arc::new(());
        for conn in listener.incoming().flatten() {
            if Arc::strong_count(&slots) > MAX_CLIENTS {
                continue;
            }
            let slot = slots.clone();
            let server = server.clone();
            thread::spawn(move || {
                let _slot = slot;
                let _ = server.handle(conn);
            });
        }
    });
    Ok(())
}
const SECURITY: &str = "Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'\r\nConnection: close\r\n";
fn response(s: &mut TcpStream, status: &str, kind: &str, data: &[u8]) -> io::Result<()> {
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
    fn handle(&self, mut s: TcpStream) -> io::Result<()> {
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
                return response(&mut s, "431 Too Large", "text/plain", b"");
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
                Ok(httparse::Status::Complete(_)) => return self.route(&mut s, &req),
                Err(_) => return response(&mut s, "400 Bad Request", "text/plain", b""),
            }
        }
    }
    fn route(&self, s: &mut TcpStream, req: &httparse::Request<'_, '_>) -> io::Result<()> {
        let mut hosts = req
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("host"));
        let mut origins = req
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("origin"));
        if hosts.next().map(|h| h.value) != Some(self.host.as_bytes())
            || hosts.next().is_some()
            || origins
                .next()
                .is_some_and(|h| h.value != self.origin.as_bytes())
            || origins.next().is_some()
        {
            return response(s, "403 Forbidden", "text/plain", b"");
        }
        if req.method != Some("GET") {
            return response(s, "405 Method Not Allowed", "text/plain", b"");
        }
        let path = req.path.unwrap_or("");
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
        let mut auth = req
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("authorization"));
        let valid = auth
            .next()
            .and_then(|h| h.value.strip_prefix(b"Bearer "))
            .is_some_and(|v| constant_time_eq::constant_time_eq(v, self.token.as_bytes()));
        if !valid || auth.next().is_some() {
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
                thread::sleep(CADENCE);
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
