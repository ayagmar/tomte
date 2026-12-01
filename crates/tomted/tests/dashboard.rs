//! Exercise the HTTP boundary over real sockets while the daemon holds the writer lock.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod common;
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    os::unix::fs::PermissionsExt,
    process::{Child, Command},
    time::Duration,
};
use tomte_core::ids::AttemptId;
use tomted::{engine::DB_FILE, store::Store};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn request(host: &str, method: &str, path: &str, headers: &str) -> BufReader<TcpStream> {
    let mut s = TcpStream::connect(host).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(s, "{method} {path} HTTP/1.1\r\n{headers}\r\n").unwrap();
    BufReader::new(s)
}
fn frame(r: &mut impl BufRead) -> (u64, Value) {
    let mut lines = r.lines().map(|s| s.unwrap());
    assert_eq!(lines.next().as_deref(), Some("HTTP/1.1 200 OK"));
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
    }
    let id = lines
        .next()
        .unwrap()
        .strip_prefix("id: ")
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(lines.next().as_deref(), Some("event: snapshot"));
    (
        id,
        serde_json::from_str(lines.next().unwrap().strip_prefix("data: ").unwrap()).unwrap(),
    )
}
#[test]
fn only_authenticated_same_origin_reads_share_the_cli_projection_and_recover_after_lag() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("state");
    let repo = common::fixture_repo(tmp.path());
    let cli = |args: &[&str]| {
        let out = Command::new(common::tomte_bin())
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", "/usr/bin:/bin")
            .arg("--home")
            .arg(&home)
            .arg("--repo")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let task = cli(&["task", "add", "--title", "PRIVATE-TITLE"]);
    let id = AttemptId::new("att-ui").unwrap();
    let mut store = Store::open(&home.join(DB_FILE)).unwrap();
    store
        .insert_attempt(&id, task.split_whitespace().next().unwrap(), 1)
        .unwrap();
    store.set_attempt_budget(&id, 2, 1, 1).unwrap();
    drop(store);
    cli(&["attempt", "park", "att-ui", "--reason", "PRIVATE-NOTE"]);
    // A previous daemon died without removing its session credential.
    let stale = "a".repeat(64);
    fs::write(home.join("dashboard.token"), &stale).unwrap();
    let log = tmp.path().join("stderr");
    let _process = Process(
        Command::new(env!("CARGO_BIN_EXE_tomted"))
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", "/usr/bin:/bin")
            .args(["serve", "--dashboard", "0", "--home"])
            .arg(&home)
            .arg("--repo")
            .arg(&repo)
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    common::wait_for("dashboard listener", Duration::from_secs(8), || {
        fs::read_to_string(&log)
            .unwrap()
            .contains("dashboard: http://")
    });
    let logs = fs::read_to_string(&log).unwrap();
    let host = logs
        .lines()
        .find_map(|l| l.strip_prefix("tomted: dashboard: http://"))
        .unwrap();
    assert!(host.starts_with("127.0.0.1:"));
    let path = home.join("dashboard.token");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let token = fs::read_to_string(path).unwrap();
    let token = token.trim();
    assert_eq!(token.len(), 64);
    let local = format!("Host: {host}\r\n");
    let auth = format!("Authorization: Bearer {token}\r\n");
    let valid = format!("{local}{auth}Origin: http://{host}\r\n");
    for (method, path, headers, code) in [
        ("GET", "/api/snapshot", local.as_str(), 401),
        ("GET", "/api/events", &local, 401),
        (
            "GET",
            "/api/events",
            &format!("{local}Authorization: Bearer {stale}\r\n"),
            401,
        ),
        ("GET", "/api/snapshot", &auth, 403),
        (
            "GET",
            "/api/snapshot",
            &format!("{valid}Origin: null\r\n"),
            403,
        ),
        ("GET", &format!("/api/snapshot?token={token}"), &valid, 401),
        (
            "GET",
            "/api/snapshot",
            &format!("Host: evil.example:4780\r\n{auth}"),
            403,
        ),
        (
            "GET",
            "/api/events",
            &format!("{local}{auth}Origin: http://evil.example\r\n"),
            403,
        ),
        (
            "GET",
            "/api/snapshot",
            &format!("{valid}Host: evil.example\r\n"),
            403,
        ),
        ("POST", "/api/snapshot", &valid, 405),
        ("PUT", "/api/events", &valid, 405),
        ("DELETE", "/api/task", &valid, 405),
    ] {
        let mut reply = String::new();
        request(host, method, path, headers)
            .read_to_string(&mut reply)
            .unwrap();
        assert!(reply.starts_with(&format!("HTTP/1.1 {code} ")));
        assert!(!reply.to_lowercase().contains("access-control-allow"));
    }
    let status =
        || serde_json::from_str::<Value>(&cli(&["status", "--offline", "--json"])).unwrap();
    let before = status();
    assert!(before["report"].to_string().contains("PRIVATE-NOTE"));
    let mut reply = String::new();
    request(host, "GET", "/api/snapshot", &valid)
        .read_to_string(&mut reply)
        .unwrap();
    assert!(!reply.contains("PRIVATE-"));
    let snapshot: Value = serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(snapshot, before["dashboard"]);
    assert!(snapshot["work"].to_string().contains("Parked"));
    let mut slow = request(host, "GET", "/api/events", &valid);
    let (first, data) = frame(&mut slow);
    assert_eq!(data, snapshot);
    // Leave the stream unread while the owner commits a lifecycle transition.
    cli(&["attempt", "resume", "att-ui", "--ack", "PRIVATE-NOTE"]);
    let after = status();
    assert!(after["dashboard"]["work"].to_string().contains("Active"));
    drop(slow);
    common::wait_for(
        "reconnect gets current snapshot",
        Duration::from_secs(5),
        || {
            let mut reply = String::new();
            request(host, "GET", "/api/snapshot", &valid)
                .read_to_string(&mut reply)
                .unwrap();
            reply.contains("Active")
        },
    );
    let (id, rows) = frame(&mut request(
        host,
        "GET",
        "/api/events",
        &format!("{valid}Last-Event-ID: {first}\r\n"),
    ));
    assert!(id > first);
    assert_eq!(rows, after["dashboard"]);
    assert!(!fs::read_to_string(log).unwrap().contains(token));
}
