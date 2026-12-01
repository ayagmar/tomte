//! `tomte serve`, `tomte try` and `tomte status`.

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use serde_json::Value;
use tomte_core::attempt::AttemptState;
use tomted::config::Settings;
use tomted::control::{self, TryMessage, TryOutcome, TryRequest};
use tomted::daemon::{self, Daemon};
use tomted::engine::DB_FILE;
use tomted::forge::{ForgeConfig, ForgeToken, GitHub};
use tomted::status::{self, AttemptReport};
use tomted::store::Store;
use tomted::{Config, Engine, Error};

fn helper() -> Result<PathBuf, Error> {
    env::current_exe().map_err(|e| Error::Invalid(format!("cannot locate tomte: {e}")))
}

/// The repository a home manages: the one in its `tomte.toml`. An explicit
/// `--repo` must name that same repository; anything else is refused rather
/// than silently ignored or silently obeyed.
pub fn managed_repo(
    flag: Option<&Path>,
    home: &Path,
    settings: &Settings,
) -> Result<PathBuf, Error> {
    let Some(flag) = flag else {
        return Ok(settings.repo.clone());
    };
    let canonical = |p: &Path| {
        std::fs::canonicalize(p).map_err(|e| Error::Invalid(format!("--repo {}: {e}", p.display())))
    };
    let given = canonical(flag)?;
    let managed = std::fs::canonicalize(&settings.repo).unwrap_or_else(|_| settings.repo.clone());
    if given == managed {
        Ok(settings.repo.clone())
    } else {
        Err(Error::Invalid(format!(
            "--repo {} is not the repository {} manages ({}, from {}); \
             omit --repo, or use another --home",
            given.display(),
            home.display(),
            managed.display(),
            Settings::path(home).display()
        )))
    }
}

/// `tomte serve`: the daemon in the foreground, configured by tomte.toml.
pub fn serve(home: &Path, dashboard: Option<u16>) -> Result<ExitCode, Error> {
    let settings = Settings::require(home)?;
    let mut config = settings.daemon_config(home, helper()?);
    config.dashboard = dashboard;
    daemon::serve(config)?;
    Ok(ExitCode::SUCCESS)
}

/// Fall back to a single writer only if no connection was established.
/// A lost reply after sending a mutation must never cause a second dispatch.
pub fn recover(config: Config, request: control::RecoveryRequest) -> Result<ExitCode, Error> {
    println!("{}", recovery_reply(config, request)?);
    Ok(ExitCode::SUCCESS)
}

pub fn recovery_reply(config: Config, request: control::RecoveryRequest) -> Result<Value, Error> {
    use std::io::ErrorKind;
    use std::os::unix::net::UnixStream;
    let socket = control::owner_socket(&config.home);
    let answer = match UnixStream::connect(&socket) {
        Ok(conn) => {
            let line =
                serde_json::to_string(&request).map_err(|e| Error::Invalid(e.to_string()))?;
            control::request_on(conn, &format!("recover {line}")).map_err(|source| Error::Io {
                path: socket,
                source,
            })?
        }
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            match request {
                control::RecoveryRequest::Rehearse { .. }
                | control::RecoveryRequest::StartShift { .. } => {
                    return Err(Error::Admission(
                        "shift rehearsal requires a running daemon".into(),
                    ));
                }
                control::RecoveryRequest::Shift { command } => {
                    Engine::open(config)?.shift_command(command)?
                }
                control::RecoveryRequest::Resolve { op, resolution } => {
                    let intent = Engine::open(config)?
                        .owner_resolve(&tomte_core::ids::OpId::new(op)?, &resolution)?;
                    control::resolution_reply(&intent)
                }
                control::RecoveryRequest::Attempt { attempt, command } => {
                    let mut e = Engine::open(config)?;
                    let id = tomte_core::ids::AttemptId::new(attempt)?;
                    e.attempt_offline(&id, command)?;
                    status::attempt_report(e.store(), id)?.to_json()
                }
                control::RecoveryRequest::Finish { submission } => {
                    let settings =
                        Settings::require(&config.home)?.daemon_config(&config.home, helper()?);
                    daemon::finish_offline(config, settings, &submission)?
                }
            }
        }
        Err(source) => {
            return Err(Error::Io {
                path: socket,
                source,
            });
        }
    };
    if let Some(error) = answer.get("error").and_then(Value::as_str) {
        return Err(Error::Invalid(error.to_owned()));
    }
    Ok(answer)
}

/// Read access: the engine (recovery first), or the database read-only
/// while a daemon serves the home (it recovered at its own start). Another
/// writer, such as a `tomte` command mid-mutation, is still refused: its
/// intents may be unsettled and nothing would reconcile them.
pub enum Access {
    Engine(Box<Engine>),
    ReadOnly(Store),
}

impl Access {
    pub fn open(config: Config) -> Result<Self, Error> {
        let db = config.home.join(DB_FILE);
        let stop = control::stop_socket(&config.home);
        match Engine::open(config) {
            Ok(engine) => Ok(Self::Engine(Box::new(engine))),
            Err(Error::WriterBusy(path)) => {
                if control::request(&stop, "status").is_ok() {
                    Ok(Self::ReadOnly(Store::open_read_only(&db)?))
                } else {
                    Err(Error::WriterBusy(path))
                }
            }
            Err(err) => Err(err),
        }
    }

    pub fn store(&self) -> &Store {
        match self {
            Self::Engine(engine) => engine.store(),
            Self::ReadOnly(store) => store,
        }
    }
}

/// `tomte try <task>`: through the serving daemon, or an in-process one.
pub fn try_task(home: &Path, task: &str, json: bool) -> Result<ExitCode, Error> {
    let settings = Settings::require(home)?;
    let socket = control::owner_socket(home);
    let mut print = |message: TryMessage| print_message(&message, json);
    let line = format!(
        "try {}",
        serde_json::to_string(&TryRequest {
            task: task.to_owned()
        })
        .map_err(|e| Error::Invalid(e.to_string()))?
    );
    let mut last = None;
    let remote = control::request_stream(
        &socket,
        &line,
        |value: Value| match serde_json::from_value::<TryMessage>(value) {
            Ok(message) => {
                print(message.clone());
                last = Some(message);
            }
            Err(err) => eprintln!("tomte: try: unreadable message from tomted: {err}"),
        },
    );
    let outcome = match remote {
        Ok(()) => match last {
            Some(TryMessage::Outcome(outcome)) => outcome,
            Some(TryMessage::Error(error)) => return Err(Error::Invalid(error)),
            _ => return Err(Error::Invalid("tomted closed the connection early".into())),
        },
        // No daemon serves this home: run one in-process for this Launch.
        Err(_) => {
            let daemon = Daemon::start(settings.daemon_config(home, helper()?))?;
            eprintln!(
                "tomte: no tomted serving {}; running the Launch in-process",
                home.display()
            );
            daemon.try_task(task, &mut print)?
        }
    };
    // This Launch's own Attempt, not whichever is latest for the task.
    let attempt = tomte_core::ids::AttemptId::new(outcome.attempt.clone())?;
    let report = status::attempt_report(&Store::open_read_only(&home.join(DB_FILE))?, attempt)?;
    Ok(finish(&outcome, &report, json))
}

fn print_message(message: &TryMessage, json: bool) {
    if json {
        if !matches!(message, TryMessage::Outcome(_)) {
            println!("{}", message.to_json());
        }
        return;
    }
    match message {
        TryMessage::Started { launch, scope_unit } => {
            eprintln!(
                "tomte: launch {launch} running in {scope_unit}; `tomte attach {launch}` to watch, `tomte stop {launch}` to stop"
            );
        }
        TryMessage::Excerpt(text) => print!("{text}"),
        TryMessage::Outcome(_) | TryMessage::Error(_) => {}
    }
}

/// Prints the outcome; exits 0 only when this Attempt's candidate PR is
/// prepared for a human or already landed.
fn finish(outcome: &TryOutcome, report: &AttemptReport, json: bool) -> ExitCode {
    let prepared = matches!(
        report.attempt.state(),
        AttemptState::PreparedForHuman(_) | AttemptState::Succeeded
    );
    if json {
        println!(
            "{}",
            serde_json::json!({
                "outcome": serde_json::to_value(outcome).unwrap_or_default(),
                "attempt": report.to_json(),
            })
        );
    } else {
        println!();
        let exit = outcome
            .exit_code
            .map_or_else(|| "no exit code".to_owned(), |c| format!("exit {c}"));
        println!(
            "launch {}: {} ({exit})",
            outcome.launch, outcome.launch_state
        );
        let capsules: Vec<String> = outcome.capsules.iter().map(u64::to_string).collect();
        println!("replay capsules sealed: {}", capsules.join(", "));
        println!("task {}", outcome.task_id);
        print!("{}", report.render());
        if !prepared {
            print!("{}", report.explain());
        }
    }
    if prepared {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

pub fn reporting_policy(home: &Path) -> Result<Option<tomte_core::evidence::DraftCiPolicy>, Error> {
    Ok(Settings::load(home)?
        .and_then(|s| s.forge?.draft_ci)
        .map(|p| p.policy()))
}

pub fn host_report(home: &std::path::Path, store: &Store) -> Result<Value, Error> {
    let sample = control::request(&control::owner_socket(home), "host-sample")
        .ok()
        .filter(|s| s.get("state").is_some())
        .unwrap_or_else(|| serde_json::json!({"state":"Unknown"}));
    Ok(serde_json::json!({"telemetry":sample,"cordons":store.active_cordons()?}))
}

/// `tomte status`.
pub fn status(config: Config, json: bool, offline: bool) -> Result<ExitCode, Error> {
    let home = config.home.clone();
    let daemon = control::request(&control::stop_socket(&home), "status").ok();
    let mut access = Access::open(config)?;
    let mut observed = Vec::new();
    if let (Access::Engine(engine), false) = (&mut access, offline)
        && let Some(forge) = Settings::load(&home)?.and_then(|s| s.forge)
    {
        let client = GitHub::new(ForgeConfig {
            api_base: forge.api,
            repo: tomte_core::ids::Repo::new(forge.repo)?,
            token: forge
                .token_file
                .as_deref()
                .map(ForgeToken::from_file)
                .transpose()?,
            timeout: Duration::from_secs(30),
        })?;
        let open = engine.open_changes()?;
        observed = tomted::observer::observe_with(&client, open, |op, event| {
            engine.record_change(op, event)
        });
    }
    let host = host_report(&home, access.store())?;
    let mut report = status::report(access.store())?;
    let policy = reporting_policy(&home)?;
    report.enrich(access.store(), policy.as_ref())?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "daemon": daemon,
                "host":host,
                "observed": observed,
                "report": report.to_json(),
                "dashboard": report.dashboard(),
            })
        );
        return Ok(ExitCode::SUCCESS);
    }
    match &daemon {
        Some(answer) => {
            let field =
                |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("?").to_owned();
            let launches = answer
                .get("launches")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            println!(
                "tomted: serving {} ({} launches known)",
                home.display(),
                launches.len()
            );
            for l in launches {
                println!(
                    "  launch {}: {} (fence {})",
                    field(&l, "launch"),
                    field(&l, "state"),
                    field(&l, "fence")
                );
            }
        }
        None => println!("tomted: not running for {}", home.display()),
    }
    println!("host: {host}");
    for line in &observed {
        println!("observed: {line}");
    }
    print!("{}", report.render());
    Ok(ExitCode::SUCCESS)
}
