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
use tomte_core::{
    ids::{AttemptId, Generation, LaunchId},
    launch::{Launch, LaunchEvent},
};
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
fn frame(r: &mut impl BufRead) -> Vec<String> {
    let mut lines = r.lines().map(|s| s.unwrap());
    assert_eq!(lines.next().as_deref(), Some("HTTP/1.1 200 OK"));
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
    }
    lines.take_while(|s| !s.is_empty()).collect()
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
    let launch = Launch::registered(
        LaunchId::new("fixture-launch").unwrap(),
        id.clone(),
        Generation(1),
    );
    store
        .register_launch(&launch, "fixture.scope", "[]", 2)
        .unwrap();
    for event in [
        LaunchEvent::ScopeSpawned,
        LaunchEvent::ProcessExited(0),
        LaunchEvent::ScopeReaped,
        LaunchEvent::ReportConsumed,
    ] {
        store.record_launch_event(launch.id(), event, 3).unwrap();
    }
    // A home previously recorded with raw recording enabled. Seed the same
    // launch the CLI reports, not an orphan that the projection cannot reach.
    let db = rusqlite::Connection::open(home.join(DB_FILE)).unwrap();
    db.execute_batch("INSERT INTO excerpts VALUES ('fixture-launch', 1, 'PRIVATE-EXCERPT', length('PRIVATE-EXCERPT'), 0, 3);
        INSERT INTO raw_records VALUES ('fixture-launch', 1, 'prompt', CAST('PRIVATE-PROMPT' AS BLOB), 3);
        INSERT INTO raw_records VALUES ('fixture-launch', 2, 'pty', CAST('PRIVATE-PTY' AS BLOB), 3);").unwrap();
    drop(db);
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
    let mut login = String::new();
    request(host, "POST", "/auth/session", &valid)
        .read_to_string(&mut login)
        .unwrap();
    assert!(login.starts_with("HTTP/1.1 204 "));
    let set = login
        .lines()
        .find_map(|l| l.strip_prefix("Set-Cookie: "))
        .unwrap();
    let (cookie, attributes) = set.split_once(';').unwrap();
    assert!(
        attributes.contains("HttpOnly")
            && attributes.contains("SameSite=Strict")
            && attributes.contains("Path=/")
    );
    assert!(!set.contains(token));
    let csrf = login
        .lines()
        .find_map(|l| l.strip_prefix("X-Tomte-CSRF: "))
        .unwrap();
    let session = format!("{local}Cookie: unrelated=1; {cookie}\r\n");
    for (method, path, headers, code) in [
        ("POST", "/auth/session", session.as_str(), 403),
        ("POST", "/auth/session", &format!("{local}{auth}"), 403),
        (
            "POST",
            "/auth/session",
            &format!("{session}Origin: http://{host}\r\n"),
            401,
        ),
        (
            "POST",
            "/auth/session",
            &format!("{local}Origin: http://{host}\r\nAuthorization: Bearer wrong\r\n"),
            401,
        ),
        (
            "POST",
            "/auth/session",
            &format!("Host: evil.example\r\n{auth}Origin: http://{host}\r\n"),
            403,
        ),
        (
            "POST",
            "/auth/session",
            &format!("{local}{auth}Origin: http://evil.example\r\n"),
            403,
        ),
        (
            "GET",
            "/api/snapshot",
            &format!("{local}Cookie: {cookie}bad\r\n"),
            401,
        ),
        (
            "GET",
            "/api/events",
            &format!("{session}Origin: http://evil.example\r\n"),
            403,
        ),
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
        assert!(!reply.contains("Set-Cookie:"));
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
    assert_eq!(snapshot["activity"], before["dashboard"]);
    assert!(snapshot["activity"]["work"].to_string().contains("Parked"));
    let epoch = snapshot["epoch"].as_str().unwrap();
    let cursor = snapshot["cursor"].as_u64().unwrap();
    let db = rusqlite::Connection::open(home.join(DB_FILE)).unwrap();
    let (db_epoch, high): (String, i64) = db
        .query_row(
            "SELECT epoch,(SELECT max(cursor) FROM sse_events) FROM sse_epoch",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(db_epoch, epoch);
    assert!(high >= i64::try_from(cursor).unwrap());
    let mut cookie_snapshot = String::new();
    request(host, "GET", "/api/snapshot", &session)
        .read_to_string(&mut cookie_snapshot)
        .unwrap();
    assert!(cookie_snapshot.contains("Parked"));
    for wrong in [format!("wrong:{cursor}"), format!("{epoch}:{}", u64::MAX)] {
        assert!(
            frame(&mut request(
                host,
                "GET",
                "/api/events",
                &format!("{session}Last-Event-ID: {wrong}\r\n")
            ))
            .iter()
            .any(|s| s == "event: reset")
        );
    }
    // Leave the stream unread while the owner commits a lifecycle transition.
    cli(&["attempt", "resume", "att-ui", "--ack", "PRIVATE-NOTE"]);
    let after = status();
    assert!(after["dashboard"]["work"].to_string().contains("Active"));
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
    let delta = frame(&mut request(
        host,
        "GET",
        "/api/events",
        &format!("{session}Last-Event-ID: {epoch}:{cursor}\r\n"),
    ));
    assert_eq!(
        delta.first().unwrap(),
        &format!("id: {epoch}:{}", cursor + 1)
    );
    assert_eq!(delta[1], "event: delta");
    let origin = format!("Origin: http://{host}\r\n");
    let guard = format!("X-Tomte-CSRF: {csrf}\r\n");
    let auth_write = format!("{session}{origin}{guard}");
    let send = |method: &str, action: &str, headers: &str, key: &str, body: Value| {
        let mut socket = TcpStream::connect(host).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let body = body.to_string();
        socket.write_all(format!("{method} /api/{action} HTTP/1.1\r\n{headers}Idempotency-Key: {key}\r\nContent-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).unwrap();
        let mut reply = String::new();
        socket.read_to_string(&mut reply).unwrap();
        reply
    };
    use serde_json::json;
    let ack = json!({"incident":"hazard","note":"seen","expected_version":1});
    let mut second = String::new();
    request(host, "POST", "/auth/session", &valid)
        .read_to_string(&mut second)
        .unwrap();
    let other_csrf = second
        .lines()
        .find_map(|l| l.strip_prefix("X-Tomte-CSRF: "))
        .unwrap();
    assert_ne!(other_csrf, csrf);
    let mut mismatch = String::new();
    request(
        host,
        "GET",
        "/api/snapshot",
        &format!("{session}X-Tomte-CSRF: {other_csrf}\r\n"),
    )
    .read_to_string(&mut mismatch)
    .unwrap();
    assert!(mismatch.starts_with("HTTP/1.1 403"));
    for (method, headers, code) in [
        (
            "POST",
            format!("{session}{origin}X-Tomte-CSRF: {other_csrf}\r\n"),
            403,
        ),
        ("GET", auth_write.clone(), 405),
        ("POST", format!("{session}{origin}"), 403),
        (
            "POST",
            format!("{session}{origin}X-Tomte-CSRF: wrong\r\n"),
            403,
        ),
        ("POST", format!("{session}{guard}"), 403),
        ("POST", format!("{session}{guard}Origin: null\r\n"), 403),
        (
            "POST",
            format!("{session}{guard}Origin: http://elsewhere\r\n"),
            403,
        ),
        (
            "POST",
            format!("Host: elsewhere\r\nCookie: {cookie}\r\n{origin}{guard}"),
            403,
        ),
    ] {
        assert!(
            send(method, "acknowledge", &headers, "k", ack.clone())
                .starts_with(&format!("HTTP/1.1 {code}"))
        );
    }
    db.execute("INSERT INTO incidents(incident_id,severity,kind,entity,generation,status) VALUES ('hazard','critical','reap_unconfirmed','missing-launch',8,'open')",[]).unwrap();
    let post = |action, key, body| send("POST", action, &auth_write, key, body);
    let applied = post("acknowledge", "one", ack.clone());
    assert!(applied.contains("acknowledged"), "{applied}");
    assert_eq!(post("acknowledge", "one", ack.clone()), applied);
    let second_cookie = second
        .lines()
        .find_map(|l| l.strip_prefix("Set-Cookie: "))
        .unwrap()
        .split_once(';')
        .unwrap()
        .0;
    let second_headers =
        format!("{local}Cookie: {second_cookie}\r\n{origin}X-Tomte-CSRF: {other_csrf}\r\n");
    let clash = send("POST", "acknowledge", &second_headers, "one", ack.clone());
    assert!(clash.starts_with("HTTP/1.1 409"));
    assert!(!clash.contains("acknowledged"));
    assert_eq!(
        send("POST", "acknowledge", &second_headers, "one", ack.clone()),
        clash
    );
    assert_eq!(post("acknowledge", "one", ack.clone()), applied);
    assert!(post("acknowledge", "two", ack).starts_with("HTTP/1.1 409"));
    assert!(
        post(
            "resolve",
            "three",
            json!({"incident":"hazard","resolution":"seen","expected_version":2})
        )
        .starts_with("HTTP/1.1 409")
    );
    db.execute_batch("INSERT INTO host_cordons VALUES('local','heavy','one','manual','boot',1,NULL,10),('local','heavy','two','manual','boot',1,NULL,11)").unwrap();
    let clear = json!({"host":"local","capability":"heavy","cause":"one","expected_version":10});
    assert!(post("clear-cause", "one", clear.clone()).starts_with("HTTP/1.1 409"));
    assert!(post("clear-cause", "clear-one", clear).starts_with("HTTP/1.1 200"));
    assert_eq!(
        db.query_row(
            "SELECT group_concat(cause_key) FROM host_cordons WHERE capability='heavy'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "two"
    );
    let clear_two =
        json!({"host":"local","capability":"heavy","cause":"two","expected_version":11});
    let independent = send(
        "POST",
        "clear-cause",
        &second_headers,
        "clear-one",
        clear_two.clone(),
    );
    assert!(independent.starts_with("HTTP/1.1 200"));
    assert!(independent.contains("\"cleared\":\"two\""));
    assert_eq!(
        send(
            "POST",
            "clear-cause",
            &second_headers,
            "clear-one",
            clear_two
        ),
        independent
    );
    let version: i64 = db
        .query_row(
            "SELECT version FROM steering_targets WHERE attempt_id='att-ui'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let steer = json!({"attempt":"att-ui","expected_version":version,"next_generation":2,"choice":"explain_blocker","note":"check\nagain"});
    for credential in [token, csrf, second_cookie.split_once('=').unwrap().1] {
        let (left, right) = credential.split_at(credential.len() / 2);
        let mut split = steer.clone();
        split["note"] = format!("{left}\u{0001}{right}").into();
        // Do not put the assembled credential in assertion diagnostics.
        assert!(post("steer", "split-secret", split).starts_with("HTTP/1.1 400"));
        assert_eq!(
            db.query_row("SELECT count(*) FROM steering", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    assert!(post("steer", "four", steer).contains("pending"));
    let stored: (String, i64, String) = db
        .query_row("SELECT attempt_id,generation,note FROM steering", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(stored, ("att-ui".into(), 2, "checkagain".into()));
    db.execute("INSERT INTO decisions(decision_id,attempt_id,boot_id,deadline_elapsed_ms,status) VALUES ('late','att-ui','previous-boot',0,'open')",[]).unwrap();
    assert!(
        post(
            "answer-decision",
            "five",
            json!({"decision":"late","choice":"continue","expected_version":1})
        )
        .contains("expired_defaulted")
    );
    assert!(status()["dashboard"]["work"].to_string().contains("Parked"));
    db.execute(
        "DELETE FROM sse_events WHERE cursor=?1",
        [i64::try_from(cursor + 1).unwrap()],
    )
    .unwrap();
    for missing in [cursor, cursor + 1] {
        let lines = frame(&mut request(
            host,
            "GET",
            "/api/events",
            &format!("{session}Last-Event-ID: {epoch}:{missing}\r\n"),
        ));
        assert_eq!(lines.first().unwrap(), "event: reset");
    }
    let mut cleared = String::new();
    request(host, "POST", "/auth/logout", &auth_write)
        .read_to_string(&mut cleared)
        .unwrap();
    assert!(cleared.contains("Max-Age=0"));
    let mut revoked = String::new();
    request(host, "GET", "/api/snapshot", &session)
        .read_to_string(&mut revoked)
        .unwrap();
    assert!(revoked.starts_with("HTTP/1.1 401"));
    assert!(!fs::read_to_string(log).unwrap().contains(token));
}
