//! `tomte stop`: ask the daemon's owner stop socket to fence and reap
//! Launches. It opens no store, so it works while SQLite is locked or the
//! state disk is full; it needs only a live `tomted serve`.

use std::path::Path;
use std::process::ExitCode;

use serde_json::Value;
use tomted::control;

/// Sends the stop and prints what was fenced, what stopped and which
/// external outcomes stay unknown. Exits 0 only when every Launch is fenced
/// and its scope confirmed gone.
pub fn run(home: &Path, launch: Option<&str>, json: bool) -> ExitCode {
    let line = match launch {
        Some(id) => format!("stop {id}"),
        None => "stop-all".to_owned(),
    };
    let socket = control::stop_socket(home);
    let answer = match control::request(&socket, &line) {
        Ok(answer) => answer,
        Err(err) => {
            eprintln!(
                "tomte: stop: cannot reach tomted at {}: {err}\n\
                 tomte: if tomted is dead, stop a scope with `systemctl --user stop tomte-launch-<id>.scope`",
                socket.display()
            );
            return ExitCode::FAILURE;
        }
    };
    if json {
        println!("{answer}");
    }
    if let Some(err) = answer.get("error").and_then(Value::as_str) {
        eprintln!("tomte: stop: {err}");
        return ExitCode::FAILURE;
    }
    let reports = answer
        .get("reports")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut clean = true;
    for report in &reports {
        let field = |name: &str| report.get(name).cloned().unwrap_or(Value::Null);
        let id = field("launch");
        let id = id.as_str().unwrap_or("?");
        let fenced = field("fenced").as_bool() == Some(true);
        let scope = field("scope");
        let scope = scope.as_str().unwrap_or("unknown");
        let unknown: Vec<String> = field("outcomes_unknown")
            .as_array()
            .map(|ops| {
                ops.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        clean &= fenced && scope != "unconfirmed";
        if !json {
            println!("{id}: fenced: {}", if fenced { "yes" } else { "NO" });
            println!("{id}: scope: {scope}");
            println!(
                "{id}: external outcomes unknown: {}",
                if unknown.is_empty() {
                    "none".to_owned()
                } else {
                    unknown.join(", ")
                }
            );
        }
    }
    if clean {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
