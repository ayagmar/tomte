use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    process::Command,
    thread,
};
use tomted::control::{self, RecoveryRequest};

#[test]
fn why_host_exits_cleanly_when_the_pipe_reader_closes() {
    let home = tempfile::tempdir().unwrap();
    drop(tomted::store::Store::open(&home.path().join(tomted::engine::DB_FILE)).unwrap());
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let result = Command::new(env!("CARGO_BIN_EXE_tomte"))
        .env_clear()
        .env("HOME", home.path())
        .arg("--home")
        .arg(home.path())
        .args(["why", "host"])
        .stdout(writer)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(result.stderr.is_empty());
}
#[test]
fn rehearsal_exit_code_follows_the_daemon_report_and_never_runs_offline_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(home.join(control::CONTROL_DIR)).unwrap();
    let socket = control::owner_socket(&home);
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        for pass in [true, false] {
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
            let request =
                serde_json::from_str(line.trim().strip_prefix("recover ").unwrap()).unwrap();
            assert!(
                matches!(request,RecoveryRequest::Rehearse{bounds} if bounds.max_duration_secs==Some(3600)&&bounds.max_launches==Some(2))
            );
            writeln!(conn,"{}",serde_json::json!({"pass":pass,"checks":[{"name":"telemetry","pass":pass,"detail":"sample"}]})).unwrap();
        }
    });
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tomte"))
            .env_clear()
            .env("HOME", dir.path())
            .arg("--home")
            .arg(&home)
            .args([
                "shift",
                "rehearse",
                "--max-duration-secs",
                "3600",
                "--max-launches",
                "2",
            ])
            .args(args)
            .output()
            .unwrap()
    };
    let clean = run(&["--json"]);
    assert!(clean.status.success(), "{clean:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&clean.stdout).unwrap()["pass"],
        true
    );
    let blocked = run(&[]);
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stdout).contains("FAIL telemetry: sample"));
    server.join().unwrap();
    assert!(!run(&[]).status.success());
    assert!(!home.join(tomted::engine::DB_FILE).exists());
}
