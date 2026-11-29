//! `tomte stop`: ask the daemon's owner stop socket to fence and reap
//! Launches. It opens no store, so it works while SQLite is locked or the
//! state disk is full; it needs only a live `tomted serve`.

use std::path::Path;
use std::process::ExitCode;

use tomte_core::ids::LaunchId;
use tomte_core::launch::scope_unit;
use tomted::control::{self, StopAnswer, StopReportWire};
use tomted::supervisor::{ScopeStop, state_home_tag};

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
            let unit = match (launch, state_home_tag(home)) {
                (Some(id), Ok(tag)) => scope_unit(&LaunchId::new(id), &tag),
                (None, Ok(tag)) => scope_unit(&LaunchId::new("<launch-id>"), &tag),
                (_, Err(_)) => "tomte-launch-<launch-id>-<home-hash>.scope".to_owned(),
            };
            eprintln!(
                "tomte: stop: cannot reach tomted at {}: {err}\n\
                 tomte: if tomted is dead, stop the scope with `systemctl --user stop {unit}`",
                socket.display()
            );
            return ExitCode::FAILURE;
        }
    };
    if json {
        println!("{answer}");
    }
    let reports = match serde_json::from_value::<StopAnswer>(answer) {
        Ok(StopAnswer::Reports { reports }) => reports,
        Ok(StopAnswer::Error { error }) => {
            eprintln!("tomte: stop: {error}");
            return ExitCode::FAILURE;
        }
        Err(err) => {
            eprintln!("tomte: stop: unreadable answer from tomted: {err}");
            return ExitCode::FAILURE;
        }
    };
    let mut clean = true;
    if let Some(id) = launch
        && !(reports.len() == 1 && reports.iter().all(|r| r.launch == id))
    {
        eprintln!("tomte: stop: tomted did not report on launch {id}");
        clean = false;
    }
    for report in &reports {
        clean &= report.clean();
        if !json {
            print_report(report);
        }
    }
    if clean {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn print_report(report: &StopReportWire) {
    let id = &report.launch;
    println!("{id}: fenced: {}", if report.fenced { "yes" } else { "NO" });
    let scope = match report.scope {
        ScopeStop::Reaped => "reaped",
        ScopeStop::AlreadyGone => "already-gone",
        ScopeStop::Unconfirmed => "UNCONFIRMED",
    };
    println!("{id}: scope: {scope}");
    let unknown = if report.outcomes_unknown.is_empty() {
        "none".to_owned()
    } else {
        report.outcomes_unknown.join(", ")
    };
    println!("{id}: external outcomes unknown: {unknown}");
}
