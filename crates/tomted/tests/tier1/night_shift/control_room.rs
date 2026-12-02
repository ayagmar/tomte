use super::*;
use http::{exchange, frame, request};
use serde_json::Value;
use std::io::Read;

pub(super) fn dashboard_host(log: &std::path::Path) -> String {
    fs::read_to_string(log)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("tomted: dashboard: http://"))
        .unwrap()
        .to_owned()
}
pub(super) fn snapshot(host: &str, headers: &str) -> Value {
    let mut text = String::new();
    request(host, "GET", "/api/snapshot", headers)
        .read_to_string(&mut text)
        .unwrap();
    assert!(text.starts_with("HTTP/1.1 200"));
    serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap()
}
#[test]
fn acknowledge_a_broker_incident_from_its_snapshot_watermark() {
    let mut n = Night::new(AGENT);
    n.add("wrong path", &["--write-path", "README"]);
    n.authorize(4);
    let log = n.home.join("serve.log");
    n.serve_with(
        &["--dashboard", "0"],
        fs::File::create(&log).unwrap().into(),
    );
    let address = dashboard_host(&log);
    let host = address.as_str();
    let token = fs::read_to_string(n.home.join("dashboard.token")).unwrap();
    let origin = format!("Host: {host}\r\nOrigin: http://{host}\r\n");
    let login = || {
        let mut reply = String::new();
        request(
            host,
            "POST",
            "/auth/session",
            &format!("{origin}Authorization: Bearer {}\r\n", token.trim()),
        )
        .read_to_string(&mut reply)
        .unwrap();
        assert!(reply.starts_with("HTTP/1.1 204"));
        let header = |name: &str| {
            reply
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .unwrap()
        };
        (
            header("Set-Cookie: ").split(';').next().unwrap().to_owned(),
            header("X-Tomte-CSRF: ").to_owned(),
        )
    };
    let (a, csrf) = login();
    let (b, other) = login();
    let snapshot = || snapshot(host, &format!("{origin}Cookie: {a}\r\n"));
    wait_for(
        "broker incident in Control Room",
        Duration::from_secs(25),
        || {
            snapshot()["room"]["incidents"]
                .as_array()
                .is_some_and(|i| !i.is_empty())
        },
    );
    let before = snapshot();
    let incident = &before["room"]["incidents"][0];
    assert_eq!(incident["status"], "open");
    let id = incident["id"].as_str().unwrap();
    assert!(id.starts_with("outside-grant:"));
    let body = json!({"incident":id,"expected_version":incident["version"],"note":"inspected"})
        .to_string();
    let post = |cookie: &str, token: &str, key: &str| {
        let mut reply = String::new();
        exchange(host,"POST","/api/acknowledge",&format!("{origin}Cookie: {cookie}\r\nX-Tomte-CSRF: {token}\r\nIdempotency-Key: {key}\r\nContent-Length: {}\r\n",body.len()),&body).read_to_string(&mut reply).unwrap();
        reply
    };
    assert!(post(&a, &other, "ack").starts_with("HTTP/1.1 403"));
    let accepted = post(&a, &csrf, "ack");
    assert!(accepted.starts_with("HTTP/1.1 200"));
    assert_eq!(post(&a, &csrf, "ack"), accepted);
    assert!(post(&b, &other, "ack").starts_with("HTTP/1.1 409"));
    assert!(post(&a, &csrf, "stale").starts_with("HTTP/1.1 409"));
    let after = snapshot();
    assert_eq!(after["room"]["incidents"][0]["status"], "acknowledged");
    let epoch = before["epoch"].as_str().unwrap();
    assert_eq!(after["epoch"], epoch);
    let cursor = before["cursor"].as_u64().unwrap();
    assert!(after["cursor"].as_u64().unwrap() > cursor);
    let replay = |id: &str| {
        frame(&mut request(
            host,
            "GET",
            "/api/events",
            &format!("{origin}Cookie: {a}\r\nLast-Event-ID: {id}\r\n"),
        ))
    };
    let high = after["cursor"].as_u64().unwrap();
    let acknowledged = &after["room"]["incidents"][0];
    assert_eq!(acknowledged["id"], id);
    assert_eq!(
        acknowledged["version"],
        incident["version"].as_i64().unwrap() + 1
    );
    // Change the row again before replay: joining to today's row would return resolved.
    n.cli(&[
        "incident",
        "resolve",
        id,
        "--resolution",
        "reviewed rejection",
    ]);
    let mut stream = request(
        host,
        "GET",
        "/api/events",
        &format!("{origin}Cookie: {a}\r\nLast-Event-ID: {epoch}:{cursor}\r\n"),
    );
    let mut deltas = Vec::new();
    for next in cursor + 1..=high {
        let lines = if next == cursor + 1 {
            frame(&mut stream)
        } else {
            http::next_frame(&mut stream)
        };
        assert!(lines.contains(&format!("id: {epoch}:{next}")));
        assert!(lines.contains(&"event: delta".to_owned()));
        let data: Value =
            serde_json::from_str(lines.iter().find_map(|s| s.strip_prefix("data: ")).unwrap())
                .unwrap();
        if data["topic"] == "incidents" {
            deltas.push(data["incident"].clone());
        }
    }
    assert_eq!(
        deltas,
        vec![json!({"id":id,"status":acknowledged["status"],"version":acknowledged["version"]})]
    );
    assert!(replay(&format!("wrong:{cursor}")).contains(&"event: reset".to_owned()));
}
