//! Tomte command-line interface.
//!
//! The task commands run the `tomted` engine in-process: each takes the state
//! home's single-writer lock, which is a daemon start, so it reconciles
//! unresolved intents before doing anything else. `stop` and `attach` talk
//! to a running `tomted serve` over its owner sockets and open no store.

// The CLI is the one binary that talks to a human on stdout and stderr.
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod attach;
mod stop;

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use tomte_core::intent::IntentTarget;
use tomted::capsule::Subject;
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
    /// The managed Git repository.
    #[arg(long, env = "TOMTE_REPO", global = true, default_value = ".")]
    repo: PathBuf,
    /// How long startup recovery waits for a surviving Git child to exit, in milliseconds.
    #[arg(long, global = true, default_value_t = 10_000)]
    quiescence_wait_ms: u64,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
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
    #[arg(long = "dep")]
    deps: Vec<String>,
}

#[derive(Subcommand)]
enum TasksCommand {
    /// Rebuild task specs from refs/tomte/tasks/*, keeping intents and aliases.
    Reindex,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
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
    let mut config = Config::new(home, cli.repo);
    config.quiescence_wait = Duration::from_millis(cli.quiescence_wait_ms);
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
            })?;
            Ok(report_mutation(&engine, &mutation))
        }
        Command::Task(TaskCommand::Rm { task, reason }) => {
            let mutation = engine.tombstone_task(&task, &reason)?;
            Ok(report_mutation(&engine, &mutation))
        }
        Command::Task(TaskCommand::Show { task, json }) => {
            let view = engine.show(&task)?;
            if json {
                println!("{}", task_json(&view));
            } else {
                print!("{}", task_text(&view));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Tasks(TasksCommand::Reindex) => {
            let counts = engine.reindex()?;
            println!(
                "reindexed {} tasks from refs; kept {} intents and {} aliases",
                counts.tasks, counts.intents, counts.aliases
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Why { target } => {
            let intent = engine.intent_for(&target)?;
            if let IntentTarget::GitRef {
                ref_name,
                expected_old,
                expected_new,
            } = intent.target()
            {
                println!("{ref_name}: {expected_old} -> {expected_new}");
            }
            print!("{}", intent.why().render());
            for record in engine.divergences(intent.op_id())? {
                println!(
                    "divergence recorded: {} observed at {}, expected {} or {}",
                    record.ref_name,
                    record.observed.as_deref().unwrap_or("absent"),
                    record.expected_old.as_deref().unwrap_or("absent"),
                    record.expected_new
                );
            }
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
        // Handled above: restore runs before an engine is opened, attach
        // without one.
        Command::Restore { .. } | Command::Attach { .. } | Command::Stop { .. } => {
            Ok(ExitCode::SUCCESS)
        }
    }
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
