//! `tomte init`: probe the host, show the Confidentiality Disclosure,
//! require its acceptance, then create the state home and `tomte.toml`.
//! Nothing is written unless the disclosure is accepted.

use std::env;
use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Args;
use tomted::claude;
use tomted::config::{
    DisclosureAck, ForgeFile, OBSERVE_INTERVAL_SECS, RecordingSettings, RuntimeSettings, Settings,
};
use tomted::host::{self, HostTools};
use tomted::{Config, Engine};

/// Exit code when the disclosure is not accepted.
pub const NOT_ACCEPTED: u8 = 3;

#[derive(Args)]
pub struct InitArgs {
    /// Accept the Confidentiality Disclosure without the interactive prompt.
    #[arg(long)]
    accept_disclosure: bool,
    /// Do not run the Tier-1 host probe now (every Launch still runs it and
    /// refuses to start on a host that fails it).
    #[arg(long)]
    skip_probe: bool,
    /// The Claude Code executable (a single-file build); searched on PATH.
    #[arg(long, default_value = "claude")]
    claude_bin: PathBuf,
    /// The Claude model to use.
    #[arg(long)]
    model: Option<String>,
    /// A file holding the Anthropic API key.
    #[arg(long)]
    api_key_file: Option<PathBuf>,
    /// The remote URL candidates are pushed to.
    #[arg(long, requires = "forge_repo")]
    remote: Option<String>,
    /// `owner/name` on the forge behind --remote.
    #[arg(long, requires = "remote")]
    forge_repo: Option<String>,
    /// The PR base branch.
    #[arg(long, default_value = "main")]
    base_branch: String,
    /// The forge API base URL.
    #[arg(long, default_value = "https://api.github.com")]
    forge_api: String,
    /// A file holding the forge API token.
    #[arg(long)]
    forge_token_file: Option<PathBuf>,
    /// Seconds between polls of open PRs for a human merge.
    #[arg(long, default_value_t = OBSERVE_INTERVAL_SECS)]
    observe_interval_secs: u64,
    /// Record raw terminal output (class 3, capped). Off by default.
    #[arg(long)]
    raw_recording: bool,
    /// Replace an existing tomte.toml.
    #[arg(long)]
    force: bool,
}

pub fn run(home: &Path, repo: &Path, args: InitArgs) -> Result<ExitCode, tomted::Error> {
    if args.skip_probe {
        println!("host probe: skipped (each Launch still probes and fails closed)");
    } else {
        let helper = env::current_exe()
            .map_err(|e| tomted::Error::Invalid(format!("cannot locate tomte: {e}")))?;
        match host::probe(HostTools::system(helper)) {
            Ok(_) => println!("host probe: Tier-1 isolation available"),
            Err(unavailable) => {
                eprintln!("tomte: init: {unavailable}");
                eprintln!("tomte: init: nothing was written; see README \"Host requirements\"");
                return Ok(ExitCode::FAILURE);
            }
        }
    }
    println!();
    print!("{}", claude::disclosure());
    println!();
    if !accepted(args.accept_disclosure) {
        eprintln!(
            "tomte: init: the Confidentiality Disclosure was not accepted; nothing was written \
             (pass --accept-disclosure to accept it)"
        );
        return Ok(ExitCode::from(NOT_ACCEPTED));
    }
    let claude_bin = resolve_binary(&args.claude_bin)?;
    let api_key_file = args.api_key_file.as_deref().map(absolute).transpose()?;
    let forge_token_file = args.forge_token_file.as_deref().map(absolute).transpose()?;
    let repo = absolute(repo)?;
    if !args.force && Settings::path(home).exists() {
        return Err(tomted::Error::Invalid(format!(
            "{} exists; pass --force to replace it",
            Settings::path(home).display()
        )));
    }
    // Creates the state home and database and binds the repository.
    let engine = Engine::open(Config::new(home.to_path_buf(), repo.clone()))?;
    drop(engine);
    let settings = Settings {
        repo,
        runtime: RuntimeSettings {
            claude_bin,
            model: args.model,
            api_key_file,
        },
        disclosure: DisclosureAck::current(),
        forge: args
            .remote
            .zip(args.forge_repo)
            .map(|(remote, repo)| ForgeFile {
                remote,
                repo,
                base_branch: args.base_branch,
                api: args.forge_api,
                token_file: forge_token_file,
                observe_interval_secs: args.observe_interval_secs,
            }),
        recording: RecordingSettings {
            raw: args.raw_recording,
        },
    };
    settings.save(home, args.force)?;
    println!(
        "disclosure accepted: {} (version {})",
        claude::PROVIDER,
        claude::DISCLOSURE_VERSION
    );
    println!("wrote {}", Settings::path(home).display());
    println!("repository: {}", settings.repo.display());
    println!("claude: {}", settings.runtime.claude_bin.display());
    match &settings.forge {
        Some(f) => println!("forge: {} -> {} (base {})", f.remote, f.repo, f.base_branch),
        None => println!("forge: none (submissions are refused until --remote/--forge-repo)"),
    }
    Ok(ExitCode::SUCCESS)
}

/// `--accept-disclosure`, or `yes` typed on an interactive terminal.
fn accepted(flag: bool) -> bool {
    if flag {
        return true;
    }
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return false;
    }
    print!("Type \"yes\" to accept: ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    stdin.lock().read_line(&mut line).is_ok() && line.trim() == "yes"
}

fn absolute(path: &Path) -> Result<PathBuf, tomted::Error> {
    std::fs::canonicalize(path).map_err(|source| tomted::Error::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// A path with a slash is taken as given; a bare name is searched on PATH.
fn resolve_binary(bin: &Path) -> Result<PathBuf, tomted::Error> {
    if bin.components().count() > 1 {
        return absolute(bin);
    }
    env::var_os("PATH")
        .iter()
        .flat_map(env::split_paths)
        .map(|dir| dir.join(bin))
        .find(|p| p.is_file())
        .map_or_else(
            || {
                Err(tomted::Error::Invalid(format!(
                    "{} not found on PATH; pass --claude-bin",
                    bin.display()
                )))
            },
            |p| absolute(&p),
        )
}
