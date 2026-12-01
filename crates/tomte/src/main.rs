//! Tomte command-line interface.
//!
//! The task commands run the `tomted` engine in-process: each takes the state
//! home's single-writer lock, which is a daemon start, so it reconciles
//! unresolved intents before doing anything else. While a daemon serves the
//! home, `status`, `why` and `task show` read the database read-only
//! instead. `stop` and `attach` talk to a running daemon over its owner
//! sockets and open no store. `try` uses the serving daemon, or starts one
//! in-process for its single Launch.
//!
//! The binary is also the sandbox helper mounted into each Launch, so it
//! answers `sandbox-exec`, `landlock-check` and `submit` before parsing its
//! own arguments (`tomted::helper`).

// The CLI is the one binary that talks to a human on stdout and stderr.
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod attach;
mod init;
mod run;
mod shift;
mod stop;

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use tomte_core::intent::IntentTarget;
use tomted::capsule::Subject;
use tomted::config::Settings;
use tomted::{Config, Engine, Mutation, NewTask, TaskView};

#[derive(Parser)]
#[command(
    name = "tomte",
    version,
    about = "Evidence-driven change authorization for coding agents"
)]
struct Cli {
    /// State home (database and locks). Default: $XDG_STATE_HOME/tomte or ~/.local/state/tomte.
    #[arg(long, env = "TOMTE_HOME", global = true)]
    home: Option<PathBuf>,
    /// The managed Git repository. Default: the one in tomte.toml, else `.`.
    #[arg(long, env = "TOMTE_REPO", global = true)]
    repo: Option<PathBuf>,
    /// How long startup recovery waits for a surviving Git child to exit, in milliseconds.
    #[arg(long, global = true, default_value_t = 10_000)]
    quiescence_wait_ms: u64,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Shift(shift::Commands),
    /// Probe the host, accept the Confidentiality Disclosure and write tomte.toml.
    Init(init::InitArgs),
    /// Run the daemon in the foreground with the settings in tomte.toml.
    Serve {
        /// Start the read-only loopback dashboard (default port 4780).
        #[arg(long, num_args = 0..=1, default_missing_value = "4780", value_name = "PORT")]
        dashboard: Option<u16>,
    },
    /// Run one Claude builder Launch for a task, end to end.
    Try {
        /// Task id or #alias.
        task: String,
        /// Print JSON lines instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Tasks, Attempts, Launches, submissions and PRs, unresolved intents,
    /// divergences and whether tomted is serving.
    Status {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Do not poll the forge for merged PRs.
        #[arg(long)]
        offline: bool,
    },
    /// Resolve a parked intent after inspecting its target.
    #[command(subcommand)]
    Intent(IntentCommand),
    /// Recover the PR step of an already-pushed submission.
    #[command(subcommand)]
    Submission(SubmissionCommand),
    /// Park, resume or request rework on a journaled Attempt.
    #[command(subcommand)]
    Attempt(AttemptCommand),
    /// Native task operations.
    #[command(subcommand)]
    Task(TaskCommand),
    /// Operations over all tasks.
    #[command(subcommand)]
    Tasks(TasksCommand),
    /// Explain why a task's latest intent, or an intent, is in its state.
    Why {
        /// Task id, #alias, or op id.
        target: String,
    },
    /// Seal and print the replay capsule of a task's latest intent or an op.
    Capsule {
        /// Task id, #alias, or op id.
        target: String,
    },
    /// Back up the state database and refs/tomte/* into a new directory.
    Backup {
        /// Destination directory; must not exist.
        dest: PathBuf,
    },
    /// Restore a backup into an empty state home and repository.
    Restore {
        /// Backup directory.
        src: PathBuf,
    },
    /// Fence and stop a Launch (or all) through tomted's owner stop socket,
    /// without touching the state database.
    Stop {
        /// The Launch id; omit with --all.
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        launch: Option<String>,
        /// Stop every non-terminal Launch.
        #[arg(long)]
        all: bool,
        /// Print the daemon's JSON answer.
        #[arg(long)]
        json: bool,
    },
    /// Attach this terminal to a running Launch; `Ctrl-]` detaches.
    Attach {
        /// `<launch-id> [--state-dir <dir>]`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<OsString>,
    },
}

const ATTACH_USAGE: &str = "usage: tomte attach <launch-id> [--state-dir <dir>]";

#[derive(Subcommand)]
enum SubmissionCommand {
    /// Create or recover the PR without pushing the branch again.
    Finish { submission_id: String },
}

#[derive(Subcommand)]
enum AttemptCommand {
    Park {
        attempt_id: String,
        #[arg(long)]
        reason: Option<String>,
    },
    Resume {
        attempt_id: String,
        #[arg(long)]
        ack: String,
    },
    Rework {
        attempt_id: String,
    },
}

#[derive(Subcommand)]
enum IntentCommand {
    /// Record an owner decision, not an authoritative observation.
    Resolve {
        op_id: String,
        #[arg(long, value_enum)]
        decision: Decision,
        #[arg(long)]
        rationale: String,
        /// Required only for a PR creation resolved as applied.
        #[arg(long)]
        pr: Option<u64>,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Decision {
    Applied,
    NotApplied,
}

#[derive(Subcommand)]
enum TaskCommand {
    /// Create a task under refs/tomte/tasks/<id>.
    Add(AddArgs),
    /// Show a task's specification.
    Show {
        /// Task id or #alias.
        task: String,
        /// Print the specification as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Retire a task with a tombstone operation.
    Rm {
        /// Task id or #alias.
        task: String,
        /// Why the task is retired.
        #[arg(long)]
        reason: String,
    },
}

#[derive(Args)]
struct AddArgs {
    /// One-line title.
    #[arg(long)]
    title: String,
    /// Description.
    #[arg(long, default_value = "")]
    body: String,
    /// An acceptance criterion; repeatable.
    #[arg(long = "accept")]
    acceptance: Vec<String>,
    /// A task id or #alias this task depends on; repeatable.
    #[arg(long = "depends-on", visible_alias = "dep")]
    deps: Vec<String>,
    #[arg(long, value_parser=["product","maintenance"],default_value="product")]
    lane: String,
    #[arg(long = "write-path")]
    write_paths: Vec<String>,
    #[arg(long)]
    dual_review: bool,
}

#[derive(Subcommand)]
enum TasksCommand {
    /// Rebuild task specs from refs/tomte/tasks/*, keeping intents and aliases.
    Reindex,
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().collect();
    if let Some(code) = tomted::helper::dispatch(&args) {
        return code;
    }
    let cli = Cli::parse_from(args);
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("tomte: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode, tomted::Error> {
    // Attach talks to the daemon's attach socket; it opens no store.
    if let Command::Attach { args } = cli.command {
        return Ok(match attach::Args::parse(args) {
            Some(parsed) => attach::run(&parsed),
            None => {
                eprintln!("{ATTACH_USAGE}");
                ExitCode::from(2)
            }
        });
    }
    let home = match cli.home {
        Some(home) => home,
        None => default_home()?,
    };
    // Stop talks to the daemon's stop socket; it opens no store.
    if let Command::Stop { launch, json, .. } = &cli.command {
        return Ok(stop::run(&home, launch.as_deref(), *json));
    }
    let settings = Settings::load(&home)?;
    let repo = match (&cli.command, settings) {
        // init records the repository; replacing it needs `--force`.
        (Command::Init(_), settings) => cli
            .repo
            .or_else(|| settings.map(|s| s.repo))
            .unwrap_or_else(|| PathBuf::from(".")),
        (_, Some(settings)) => run::managed_repo(cli.repo.as_deref(), &home, &settings)?,
        (_, None) => cli.repo.unwrap_or_else(|| PathBuf::from(".")),
    };
    match cli.command {
        Command::Init(args) => return init::run(&home, &repo, args),
        Command::Serve { dashboard } => return run::serve(&home, dashboard),
        Command::Try { task, json } => return run::try_task(&home, &task, json),
        _ => {}
    }
    let mut config = Config::new(home, repo);
    config.quiescence_wait = Duration::from_millis(cli.quiescence_wait_ms);
    match cli.command {
        Command::Shift(cmd) => return cmd.run(config),
        Command::Attempt(cmd) => {
            use tomted::control::{AttemptCommand as Wire, RecoveryRequest};
            let (attempt, command) = match cmd {
                AttemptCommand::Park { attempt_id, reason } => (attempt_id, Wire::Park { reason }),
                AttemptCommand::Resume { attempt_id, ack } => (attempt_id, Wire::Resume { ack }),
                AttemptCommand::Rework { attempt_id } => (attempt_id, Wire::Rework),
            };
            return run::recover(config, RecoveryRequest::Attempt { attempt, command });
        }
        Command::Intent(IntentCommand::Resolve {
            op_id,
            decision,
            rationale,
            pr,
        }) => {
            use tomted::control::{Decision as Wire, RecoveryRequest, Resolution};
            return run::recover(
                config,
                RecoveryRequest::Resolve {
                    op: op_id,
                    resolution: Resolution {
                        decision: match decision {
                            Decision::Applied => Wire::Applied,
                            Decision::NotApplied => Wire::NotApplied,
                        },
                        rationale,
                        pr,
                    },
                },
            );
        }
        Command::Submission(SubmissionCommand::Finish { submission_id }) => {
            return run::recover(
                config,
                tomted::control::RecoveryRequest::Finish {
                    submission: submission_id,
                },
            );
        }
        Command::Status { json, offline } => return run::status(config, json, offline),
        Command::Why { target } => return why(config, &target),
        Command::Task(TaskCommand::Show { task, json }) => {
            let access = run::Access::open(config)?;
            if let run::Access::Engine(engine) = &access {
                report_recovery(engine);
            }
            let view = access.store().task_view(&task)?;
            if json {
                println!("{}", task_json(&view));
            } else {
                print!("{}", task_text(&view));
            }
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }
    if let Command::Restore { src } = &cli.command {
        let (engine, summary) = Engine::restore(config, src)?;
        report_recovery(&engine);
        println!(
            "restored {} refs into {}; projection matches refs",
            summary.refs,
            engine.home().display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    let mut engine = Engine::open(config)?;
    report_recovery(&engine);
    match cli.command {
        Command::Task(TaskCommand::Add(args)) => {
            let mutation = engine.add_task(NewTask {
                title: args.title,
                body: args.body,
                acceptance: args.acceptance,
                deps: args.deps,
                policy: tomted::task::TaskPolicy {
                    lane: if args.lane == "product" {
                        tomte_core::schedule::LaneKind::Product
                    } else {
                        tomte_core::schedule::LaneKind::Maintenance
                    },
                    write_paths: tomte_core::write_paths::WritePathSet::new(
                        args.write_paths
                            .into_iter()
                            .map(tomte_core::write_paths::RepoPath::try_from)
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|e| tomted::Error::Invalid(e.into()))?,
                    ),
                    review_seats: if args.dual_review {
                        tomte_core::seat_review::ReviewSeatPolicy::Dual
                    } else {
                        tomte_core::seat_review::ReviewSeatPolicy::Single
                    },
                },
            })?;
            Ok(report_mutation(&engine, &mutation))
        }
        Command::Task(TaskCommand::Rm { task, reason }) => {
            let mutation = engine.tombstone_task(&task, &reason)?;
            Ok(report_mutation(&engine, &mutation))
        }
        Command::Tasks(TasksCommand::Reindex) => {
            let counts = engine.reindex()?;
            println!(
                "reindexed {} tasks from refs; kept {} intents and {} aliases",
                counts.tasks, counts.intents, counts.aliases
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Capsule { target } => {
            let intent = engine.intent_for(&target)?;
            let sealed = engine.seal_capsule(&Subject::intent(intent.op_id()))?;
            println!("{}", sealed.json);
            Ok(ExitCode::SUCCESS)
        }
        Command::Backup { dest } => {
            let summary = engine.backup(&dest)?;
            println!(
                "backed up the state database and {} refs to {}",
                summary.refs,
                dest.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        // Handled above, without this engine.
        Command::Restore { .. }
        | Command::Shift(_)
        | Command::Attach { .. }
        | Command::Stop { .. }
        | Command::Init(_)
        | Command::Attempt(_)
        | Command::Intent(_)
        | Command::Submission(_)
        | Command::Serve { .. }
        | Command::Try { .. }
        | Command::Status { .. }
        | Command::Why { .. }
        | Command::Task(TaskCommand::Show { .. }) => Ok(ExitCode::SUCCESS),
    }
}

/// `tomte why`: the intent tree (an op, or the task's latest ref intent),
/// its divergences, and for a task its latest Attempt with its Launches,
/// submission intents and Change.
fn why(config: Config, target: &str) -> Result<ExitCode, tomted::Error> {
    if target == "host" {
        let s = tomted::store::Store::open_read_only(&config.home.join(tomted::engine::DB_FILE))?;
        use std::io::{self, Write};
        let report = run::host_report(&config.home, &s)?;
        let mut stdout = io::stdout().lock();
        if let Err(source) = writeln!(stdout, "{report}").and_then(|()| stdout.flush())
            && source.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(tomted::Error::Io {
                path: "stdout".into(),
                source,
            });
        }
        return Ok(ExitCode::SUCCESS);
    }
    let policy = run::reporting_policy(&config.home)?;
    let access = run::Access::open(config)?;
    if let run::Access::Engine(engine) = &access {
        report_recovery(engine);
    }
    let store = access.store();
    let intent = store.intent_for(target)?;
    if let IntentTarget::GitRef {
        ref_name,
        expected_old,
        expected_new,
    } = intent.target()
    {
        println!("{ref_name}: {expected_old} -> {expected_new}");
    }
    print!("{}", intent.why().render());
    for record in store.divergences(intent.op_id())? {
        println!(
            "divergence recorded: {} observed at {}, expected {} or {}",
            record.ref_name,
            record.observed.as_deref().unwrap_or("absent"),
            record.expected_old.as_deref().unwrap_or("absent"),
            record.expected_new
        );
    }
    // A task whose create never applied has no projection to report on.
    let projected =
        !tomted::ids::is_op_id(target) && store.task(&store.resolve_task(target)?)?.is_some();
    if projected {
        let mut report = tomted::status::task_report(store, target)?;
        if let Some(attempt) = &mut report.attempt {
            attempt.enrich(
                store,
                policy.as_ref(),
                tomte_core::ids::ObservedAt(tomted::ids::now_ms()),
            )?;
            println!();
            print!("{}", report.render());
            print!("{}", report.explain());
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn default_home() -> Result<PathBuf, tomted::Error> {
    if let Some(state) = env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(state).join("tomte"));
    }
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".local/state/tomte"))
        .ok_or_else(|| {
            tomted::Error::Invalid("set --home, TOMTE_HOME, XDG_STATE_HOME or HOME".into())
        })
}

fn report_recovery(engine: &Engine) {
    for note in engine.recovery() {
        if note.awaiting_local_child {
            eprintln!(
                "tomte: recovery: {} is {}; its git child is still running, see `tomte why {}`",
                note.op, note.state, note.op
            );
        } else {
            eprintln!("tomte: recovery: {} is {}", note.op, note.state);
        }
    }
}

fn report_mutation(engine: &Engine, mutation: &Mutation) -> ExitCode {
    let op = mutation.intent.op_id();
    if mutation.applied() {
        let alias = engine
            .show(&mutation.task_id)
            .ok()
            .and_then(|view| view.alias)
            .map(|a| format!(" (#{a})"))
            .unwrap_or_default();
        println!("{}{alias}", mutation.task_id);
        ExitCode::SUCCESS
    } else {
        let state = mutation.intent.why().state;
        if mutation.intent.state().is_terminal() {
            eprintln!(
                "tomte: {} was not applied: intent {op} is {state}; see `tomte why {op}`",
                mutation.task_id
            );
        } else {
            eprintln!(
                "tomte: outcome of {} is unknown: intent {op} is {state}; do not retry, see `tomte why {op}`",
                mutation.task_id
            );
        }
        ExitCode::FAILURE
    }
}

fn task_json(view: &TaskView) -> String {
    let spec = &view.spec;
    let json = serde_json::json!({
        "task_id": spec.task_id,
        "alias": view.alias,
        "title": spec.title,
        "body": spec.body,
        "acceptance": spec.acceptance,
        "deps": spec.deps,
        "lane":spec.policy.lane,"write_paths":spec.policy.write_paths,"review_seats":spec.policy.review_seats,
        "tombstone": spec.tombstone,
        "head_oid": spec.head_oid,
        "op_count": spec.op_count,
    });
    serde_json::to_string_pretty(&json).unwrap_or_default()
}

fn task_text(view: &TaskView) -> String {
    let spec = &view.spec;
    let mut out = String::new();
    let alias = view.alias.map(|a| format!(" (#{a})")).unwrap_or_default();
    out.push_str(&format!("{}{alias}: {}\n", spec.task_id, spec.title));
    match &spec.tombstone {
        Some(reason) => out.push_str(&format!("status: tombstoned ({reason})\n")),
        None => out.push_str("status: active\n"),
    }
    out.push_str(&format!(
        "head: {} ({} ops)\n",
        spec.head_oid, spec.op_count
    ));
    if !spec.deps.is_empty() {
        out.push_str(&format!("deps: {}\n", spec.deps.join(", ")));
    }
    if !spec.acceptance.is_empty() {
        out.push_str("acceptance:\n");
        for criterion in &spec.acceptance {
            out.push_str(&format!("  - {criterion}\n"));
        }
    }
    if !spec.body.is_empty() {
        out.push_str(&format!("\n{}\n", spec.body));
    }
    out
}
