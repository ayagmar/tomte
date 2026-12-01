//! The `pi` runtime adapter (S2-04, ADR-0003 §4): what a builder or
//! reviewer Launch running `pi` executes, the private agent directory it
//! needs, and the typed reading of a reviewer's report.
//!
//! The adapter only describes the Launch; the supervisor runs it under the
//! Tier-1 manifest like any other. Isolation contract, each part refused
//! fail-closed when unmet ([`PiRefusal`]):
//!
//! - **Clean config.** `pi` reads its config from [`AGENT_DIR`], a
//!   per-Launch directory staged from nothing but the configured credential
//!   and fixed settings; `HOME` is [`crate::manifest::AGENT_HOME`], empty.
//!   No host `~/.pi`, `~/.ssh`, `~/.config/gh`, agent socket or session store
//!   is mounted. Project-local `pi` files in the workspace are ignored
//!   (`--no-approve`), and extension, skill, prompt-template, theme and MCP
//!   discovery are off.
//! - **Minimal tool set.** `--tools bash`: `pi` has no read, write or edit
//!   tool, so the agent never reads a file into its context or writes one
//!   except through a shell command.
//! - **Credentials kept from workspace commands.** Every shell inside the
//!   Launch is the workspace shell (`crate::sandbox::workspace_shell`): a
//!   nested Landlock domain without [`AGENT_DIR`], which also refuses
//!   `ptrace`-class `/proc` access to `pi` and signals to it.
//! - **Nothing secret on the command line.** The brief path and report path
//!   are named; the credential stays in the agent directory.
//!
//! The credential is copied, not mounted: a token refreshed inside a Launch
//! stays in its copy and is deleted with it ([`AgentDir`], [`sweep_agent_dirs`]).

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use tomte_core::evidence::ReviewRole;
use tomte_core::ids::{Generation, LaunchId};
use tomte_core::launch::launch_id_is_unit_safe;

use crate::artifacts::ArtifactNames;
use crate::manifest::{
    AGENT_DIR, HOST_SHELL, LaunchDirs, LaunchExtras, RUNTIME_DIR, RuntimeFile, SOCK_DIR,
};
use crate::sandbox::REPORT_FILE_ENV;

/// The runtime binary's name under [`RUNTIME_DIR`].
pub const BINARY: &str = "pi";
/// The credential file in the agent directory, in `pi`'s `auth.json` format.
pub const AUTH_FILE: &str = "auth.json";
/// The settings file in the agent directory.
pub const SETTINGS_FILE: &str = "settings.json";
/// The agent's `HOME` under the agent directory.
const HOME_DIR: &str = "home";
/// [`LaunchDirs::agent`] under the Launch root.
const AGENT_SUBDIR: &str = "agent";
/// Largest credential file accepted.
pub const MAX_AUTH_BYTES: u64 = 64 * 1024;
/// The one `pi` release this adapter was audited against (flags, settings,
/// `auth.json` format, shell resolution). A Launch whose binary prints
/// anything else for `--version` is refused inside the sandbox before
/// readiness.
pub const SUPPORTED_VERSION: &str = "1.7.0";
/// Largest model id accepted.
const MAX_MODEL_LEN: usize = 128;

/// `--thinking`: the reasoning effort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Thinking {
    /// `off`.
    Off,
    /// `minimal`.
    Minimal,
    /// `low`.
    Low,
    /// `medium`.
    Medium,
    /// `high`.
    High,
    /// `xhigh`.
    Xhigh,
    /// `max`.
    Max,
}

impl Thinking {
    /// Every level, in increasing effort.
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    /// The `--thinking` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl fmt::Display for Thinking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An unknown `--thinking` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownThinking(pub String);

impl fmt::Display for UnknownThinking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown thinking level {:?} (expected off, minimal, low, medium, high, xhigh or max)",
            self.0
        )
    }
}

impl std::error::Error for UnknownThinking {}

impl FromStr for Thinking {
    type Err = UnknownThinking;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|t| t.as_str() == s)
            .ok_or_else(|| UnknownThinking(s.to_owned()))
    }
}

/// The model and effort of one role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PiModel {
    /// `--model`, as `provider/id` (`openai-codex/gpt-6.2-sol`). No
    /// `:<thinking>` suffix: the effort is [`PiModel::thinking`] alone.
    pub model: String,
    /// `--thinking`.
    pub thinking: Thinking,
}

/// The `pi` runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PiRuntime {
    /// The host executable: a standalone `pi` build, mounted read-only as a
    /// single file.
    pub binary: PathBuf,
    /// A host file in `pi`'s `auth.json` format, owned by the daemon user
    /// with no group or other permission bits.
    pub auth_file: PathBuf,
    /// The builder's model.
    pub builder: PiModel,
    /// The reviewer's model.
    pub reviewer: PiModel,
}

/// Why a `pi` Launch was refused before anything was spawned.
#[derive(Debug)]
pub enum PiRefusal {
    /// The binary is missing, not a regular file, or not executable.
    Binary(PathBuf, String),
    /// The model id is not `provider/id`, is too long, carries a
    /// `:thinking` suffix, or could be read as a flag.
    Model(String),
    /// The credential file cannot be read.
    AuthUnreadable(PathBuf, io::Error),
    /// The credential file is a symlink or not a regular file.
    AuthNotRegular(PathBuf),
    /// The credential file is owned by another user.
    AuthOwner(PathBuf),
    /// The credential file grants group or other access (mode shown).
    AuthMode(PathBuf, u32),
    /// The credential file is empty or larger than [`MAX_AUTH_BYTES`].
    AuthSize(PathBuf),
    /// The credential file is not a JSON object.
    AuthFormat(PathBuf),
    /// The model provider's entry is missing or not a literal credential:
    /// `(file, provider, why)`.
    AuthEntry(PathBuf, String, String),
    /// The agent directory could not be staged (already present, or a
    /// write failed); nothing was left behind.
    Stage(PathBuf, io::Error),
}

impl fmt::Display for PiRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Binary(p, why) => write!(f, "pi binary {}: {why}", p.display()),
            Self::Model(m) => write!(f, "pi model {m:?} refused"),
            Self::AuthUnreadable(p, err) => write!(f, "pi credential {}: {err}", p.display()),
            Self::AuthNotRegular(p) => {
                write!(f, "pi credential {} is not a regular file", p.display())
            }
            Self::AuthOwner(p) => {
                write!(f, "pi credential {} is owned by another user", p.display())
            }
            Self::AuthMode(p, mode) => write!(
                f,
                "pi credential {} has mode {mode:o}; it must not be readable by group or others",
                p.display()
            ),
            Self::AuthSize(p) => write!(
                f,
                "pi credential {} is empty or over {MAX_AUTH_BYTES} bytes",
                p.display()
            ),
            Self::AuthFormat(p) => write!(
                f,
                "pi credential {} is not a pi auth.json object",
                p.display()
            ),
            Self::AuthEntry(p, provider, why) => write!(
                f,
                "pi credential {} for provider {provider:?}: {why}",
                p.display()
            ),
            Self::Stage(p, err) => write!(f, "staging pi agent dir {}: {err}", p.display()),
        }
    }
}

impl std::error::Error for PiRefusal {}

impl From<PiRefusal> for crate::Error {
    fn from(refusal: PiRefusal) -> Self {
        Self::Invalid(format!("launch refused: {refusal}"))
    }
}

/// One `pi` Launch as the adapter describes it. Holds the credential bytes,
/// so it is neither `Clone` nor printed in full.
pub struct PiPlan {
    /// The command inside the sandbox.
    pub command: Vec<OsString>,
    /// Environment, the runtime binary mount and the agent directory.
    pub extras: LaunchExtras,
    /// The generation's brief and report names under [`SOCK_DIR`].
    pub names: ArtifactNames,
    /// The role.
    pub role: ReviewRole,
    auth: Vec<u8>,
    settings: Vec<u8>,
}

impl fmt::Debug for PiPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PiPlan")
            .field("command", &self.command)
            .field("extras", &self.extras)
            .field("names", &self.names)
            .field("role", &self.role)
            .field("auth", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl PiRuntime {
    /// The Launch `launch` at `generation` in `role`. Reads and checks the
    /// credential now, so a refusal happens before any Launch directory or
    /// scope exists.
    pub fn plan(
        &self,
        launch: &LaunchId,
        generation: Generation,
        role: ReviewRole,
    ) -> Result<PiPlan, PiRefusal> {
        let binary = checked_binary(&self.binary)?;
        let model = match role {
            ReviewRole::Builder => &self.builder,
            ReviewRole::Reviewer => &self.reviewer,
        };
        let provider = provider(&model.model)
            .filter(|_| model_is_plain(&model.model))
            .ok_or_else(|| PiRefusal::Model(model.model.clone()))?;
        let auth = select_credential(&self.auth_file, &read_auth(&self.auth_file)?, provider)?;
        let names = ArtifactNames::new(launch, generation);
        let brief = format!("{SOCK_DIR}/{}", names.brief);
        let report = format!("{SOCK_DIR}/{}", names.report);
        let message = match role {
            ReviewRole::Builder => format!(
                "Read {brief} and carry out the task it describes in the repository at /work. \
                 Your only tool is the shell; every command starts in /work. When you are \
                 done, write a short report of what you changed to {report}."
            ),
            ReviewRole::Reviewer => format!(
                "Read {brief} and review the change it describes in the repository at /work. \
                 Your only tool is the shell; every command starts in /work. Write your \
                 review to {report} in the format the brief specifies."
            ),
        };
        let mut command: Vec<OsString> = vec![Path::new(RUNTIME_DIR).join(BINARY).into()];
        command.extend(
            [
                "--no-session",
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-themes",
                "--no-mcp",
                "--no-approve",
                "--offline",
                "--tools",
                "bash",
                "--model",
                model.model.as_str(),
                "--thinking",
                model.thinking.as_str(),
                "--print",
                "--",
                message.as_str(),
            ]
            .map(OsString::from),
        );
        let mut env: Vec<(String, String)> = vec![
            ("PI_CODING_AGENT_DIR".into(), AGENT_DIR.into()),
            ("PI_OFFLINE".into(), "1".into()),
            ("PI_SKIP_VERSION_CHECK".into(), "1".into()),
            ("TOMTE_LAUNCH_ID".into(), launch.to_string()),
            // The one file under the read-only socket directory the
            // workspace shell may write.
            (REPORT_FILE_ENV.into(), report.clone()),
        ];
        if role == ReviewRole::Builder {
            env.push((
                "TOMTE_BROKER_SOCKET".into(),
                format!("{SOCK_DIR}/broker.sock"),
            ));
        }
        let settings = serde_json::json!({
            "shellPath": HOST_SHELL,
            "quietStartup": true,
        })
        .to_string()
        .into_bytes();
        Ok(PiPlan {
            command,
            extras: LaunchExtras {
                env,
                // Only a builder submits; a reviewer has no use for the token.
                token_env: role == ReviewRole::Builder,
                runtime: vec![RuntimeFile {
                    host: binary,
                    name: BINARY.to_owned(),
                }],
                agent_dir: true,
                runtime_version: Some(SUPPORTED_VERSION.to_owned()),
            },
            names,
            role,
            auth,
            settings,
        })
    }
}

impl PiPlan {
    /// Creates the agent directory [`LaunchDirs::agent`] (`0700`) with the
    /// credential and settings (`0600`) and an empty `HOME`. Call after the
    /// supervisor prepared the Launch and before spawn. Refuses if the
    /// directory exists; on any later failure the directory is removed.
    pub fn stage(&self, dirs: &LaunchDirs) -> Result<AgentDir, PiRefusal> {
        let dir = &dirs.agent;
        let refuse = |err| PiRefusal::Stage(dir.clone(), err);
        DirBuilder::new().mode(0o700).create(dir).map_err(refuse)?;
        // From here every early return drops the guard and removes `dir`.
        let guard = AgentDir(dir.clone());
        DirBuilder::new()
            .mode(0o700)
            .create(dir.join(HOME_DIR))
            .map_err(refuse)?;
        write_private(&dir.join(AUTH_FILE), &self.auth).map_err(refuse)?;
        write_private(&dir.join(SETTINGS_FILE), &self.settings).map_err(refuse)?;
        let mode = fs::symlink_metadata(dir).map_err(refuse)?.mode() & 0o777;
        if mode != 0o700 {
            return Err(refuse(io::Error::other(format!(
                "directory mode {mode:o}, expected 700"
            ))));
        }
        Ok(guard)
    }
}

/// The staged agent directory, removed when dropped: when the Launch ends,
/// and on every error or unwinding path before that. A crash is covered by
/// [`sweep_agent_dirs`] at daemon start.
#[derive(Debug)]
pub struct AgentDir(PathBuf);

impl AgentDir {
    /// The host directory.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for AgentDir {
    fn drop(&mut self) {
        if let Err(err) = remove_agent_dir(&self.0) {
            crate::daemon::log(&format!("removing {}: {err}", self.0.display()));
        }
    }
}

/// Removes `dir` if it is a real directory; never follows a symlink at
/// `dir` or beneath it.
fn remove_agent_dir(dir: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(dir).map(|()| true),
        Ok(_) => Err(io::Error::other("not a directory; left in place")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// What [`sweep_agent_dirs`] did.
#[derive(Debug, Default)]
pub struct Sweep {
    /// Agent directories removed.
    pub removed: Vec<PathBuf>,
    /// Agent directories that could not be removed.
    pub failed: Vec<(PathBuf, io::Error)>,
}

/// Removes the agent directory of every Launch under `launches_dir`. Call at
/// daemon start, before any Launch is spawned. Touches only `<root>/agent`
/// of a real directory named like a Launch id, and only when `agent` is
/// itself a real directory: workspaces, sockets, symlinks and any other
/// file stay.
pub fn sweep_agent_dirs(launches_dir: &Path) -> Sweep {
    let mut sweep = Sweep::default();
    let entries = match fs::read_dir(launches_dir) {
        Ok(entries) => entries,
        Err(e) => {
            sweep.failed.push((launches_dir.to_owned(), e));
            return sweep;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                sweep.failed.push((launches_dir.to_owned(), e));
                continue;
            }
        };
        let launch_dir = match entry.file_type() {
            Ok(kind) => kind.is_dir(),
            Err(e) => {
                sweep.failed.push((entry.path(), e));
                continue;
            }
        };
        let named_like_launch = entry
            .file_name()
            .to_str()
            .and_then(|n| LaunchId::new(n).ok())
            .is_some_and(|id| {
                launch_id_is_unit_safe(&id)
                    && LaunchDirs::new(launches_dir, &id).agent == entry.path().join(AGENT_SUBDIR)
            });
        if !launch_dir || !named_like_launch {
            continue;
        }
        let agent = entry.path().join(AGENT_SUBDIR);
        match remove_agent_dir(&agent) {
            Ok(true) => sweep.removed.push(agent),
            Ok(false) => {}
            Err(err) => sweep.failed.push((agent, err)),
        }
    }
    sweep
}

fn checked_binary(path: &Path) -> Result<PathBuf, PiRefusal> {
    let refuse = |why: String| PiRefusal::Binary(path.to_owned(), why);
    let binary = fs::canonicalize(path).map_err(|e| refuse(e.to_string()))?;
    let meta = fs::metadata(&binary).map_err(|e| refuse(e.to_string()))?;
    if !meta.is_file() {
        return Err(refuse("not a regular file".into()));
    }
    if meta.permissions().mode() & 0o111 == 0 {
        return Err(refuse("not executable".into()));
    }
    Ok(binary)
}

/// `provider/id` (checked by [`provider`]): ASCII letters, digits and `._/-`, starting with a letter
/// or digit, so it can never be read as a flag or carry a `:thinking` suffix.
pub fn model_is_plain(model: &str) -> bool {
    model.len() <= MAX_MODEL_LEN
        && model
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
}

/// Reads the credential file, refusing a symlink, another owner, group or
/// other permission bits, a size outside `1..=MAX_AUTH_BYTES`, or anything
/// but a non-empty JSON object. The checks run on the opened file, so a
/// swap between check and read is caught.
fn read_auth(path: &Path) -> Result<Vec<u8>, PiRefusal> {
    let unreadable = |err| PiRefusal::AuthUnreadable(path.to_owned(), err);
    let link = fs::symlink_metadata(path).map_err(unreadable)?;
    if !link.file_type().is_file() {
        return Err(PiRefusal::AuthNotRegular(path.to_owned()));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .map_err(unreadable)?;
    let meta = file.metadata().map_err(unreadable)?;
    if !meta.is_file() || (meta.dev(), meta.ino()) != (link.dev(), link.ino()) {
        return Err(PiRefusal::AuthNotRegular(path.to_owned()));
    }
    // `/proc/self` is owned by this process's effective uid.
    let uid = fs::metadata("/proc/self").map_err(unreadable)?.uid();
    if meta.uid() != uid {
        return Err(PiRefusal::AuthOwner(path.to_owned()));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Err(PiRefusal::AuthMode(path.to_owned(), mode));
    }
    if meta.len() == 0 || meta.len() > MAX_AUTH_BYTES {
        return Err(PiRefusal::AuthSize(path.to_owned()));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_AUTH_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_AUTH_BYTES {
        return Err(PiRefusal::AuthSize(path.to_owned()));
    }
    Ok(bytes)
}

/// The provider of a plain `provider/id` model.
fn provider(model: &str) -> Option<&str> {
    let (provider, id) = model.split_once('/')?;
    (!provider.is_empty() && !id.is_empty()).then_some(provider)
}

/// `{provider: entry}` from a `pi` `auth.json`, the only credential the
/// Launch receives. The entry must be a literal API key (`type: api_key`,
/// a `key` that is neither a `!command` nor a `$ENV` template, no `env`
/// map: `pi` would run or expand those inside the Launch) or an OAuth
/// credential (`access`, `refresh`, a finite `expires`, other fields
/// scalar). Every other shape is refused.
fn select_credential(path: &Path, bytes: &[u8], provider: &str) -> Result<Vec<u8>, PiRefusal> {
    use serde_json::Value;
    let refuse =
        |why: &str| PiRefusal::AuthEntry(path.to_owned(), provider.to_owned(), why.to_owned());
    let Ok(Value::Object(mut all)) = serde_json::from_slice::<Value>(bytes) else {
        return Err(PiRefusal::AuthFormat(path.to_owned()));
    };
    let Some(Value::Object(entry)) = all.remove(provider) else {
        return Err(refuse("missing or not an object"));
    };
    let text = |key: &str| match entry.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    };
    match text("type") {
        Some("api_key") => {
            let key = text("key").ok_or_else(|| refuse("api_key without a key"))?;
            if key.starts_with('!') || key.contains('$') {
                return Err(refuse(
                    "command or environment key refused; store the literal key",
                ));
            }
            if key.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(refuse("key has whitespace or control characters"));
            }
            if entry.keys().any(|k| k != "type" && k != "key") {
                return Err(refuse("api_key allows only type and key"));
            }
        }
        Some("oauth") => {
            text("access").ok_or_else(|| refuse("oauth without access"))?;
            text("refresh").ok_or_else(|| refuse("oauth without refresh"))?;
            let finite = entry
                .get("expires")
                .and_then(Value::as_f64)
                .is_some_and(f64::is_finite);
            if !finite {
                return Err(refuse("oauth without a finite expires"));
            }
            let scalar = entry
                .values()
                .all(|v| matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_)));
            if !scalar {
                return Err(refuse("oauth fields must be scalars"));
            }
        }
        _ => return Err(refuse("type is neither api_key nor oauth")),
    }
    let mut staged = serde_json::Map::new();
    staged.insert(provider.to_owned(), Value::Object(entry));
    Ok(Value::Object(staged).to_string().into_bytes())
}

/// Creates `path` with mode `0600` from the start and writes `contents`.
fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

pub use report::{
    Finding, MAX_FINDINGS, MAX_REPORT_BYTES, REPORT_FENCE, REPORT_INSTRUCTIONS, ReportDefect,
    ReviewReport, Severity, parse_report,
};

mod report;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const OAUTH: &str = r#"{"type":"oauth","access":"synthetic-access","refresh":"synthetic-refresh","expires":1e15,"accountId":"acct"}"#;

    struct Fixture {
        dir: tempfile::TempDir,
        runtime: PiRuntime,
    }

    fn fixture(auth: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("pi");
        fs::write(&binary, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let auth_file = dir.path().join("auth.json");
        write_private(&auth_file, auth.as_bytes()).unwrap();
        let model = |m: &str| PiModel {
            model: m.into(),
            thinking: Thinking::Medium,
        };
        let runtime = PiRuntime {
            binary,
            auth_file,
            builder: model("openai-codex/gpt-6.2-sol"),
            reviewer: model("openai-codex/gpt-6.2-astra"),
        };
        Fixture { dir, runtime }
    }

    fn launch() -> LaunchId {
        LaunchId::new("l-pi").unwrap()
    }

    fn plan(runtime: &PiRuntime, role: ReviewRole) -> Result<PiPlan, PiRefusal> {
        runtime.plan(&launch(), Generation(3), role)
    }

    /// Catches the adapter handing the Launch a credential it should refuse:
    /// a file others can read, a symlink, a wrong shape, an unrelated
    /// provider only, or a key `pi` would run (`!cmd`) or expand (`$VAR`,
    /// `env`) inside the sandbox; and a model id that could become a flag.
    #[test]
    fn plan_refuses_unsafe_credentials_and_models() {
        let entry = |e: &str| format!(r#"{{"openai-codex":{e}}}"#);
        let cases = [
            ("not json".to_owned(), "AuthFormat"),
            ("[1]".to_owned(), "AuthFormat"),
            (
                r#"{"anthropic":{"type":"api_key","key":"k"}}"#.to_owned(),
                "AuthEntry",
            ),
            (entry(r#""key""#), "AuthEntry"),
            (
                entry(r#"{"type":"api_key","key":"!cat /run/secret"}"#),
                "AuthEntry",
            ),
            (
                entry(r#"{"type":"api_key","key":"$TOMTE_BROKER_TOKEN"}"#),
                "AuthEntry",
            ),
            (
                entry(r#"{"type":"api_key","key":"k","env":{"A":"b"}}"#),
                "AuthEntry",
            ),
            (entry(r#"{"type":"api_key"}"#), "AuthEntry"),
            (
                entry(r#"{"type":"oauth","access":"a","refresh":"r"}"#),
                "AuthEntry",
            ),
            (
                entry(r#"{"type":"oauth","access":"a","refresh":"r","expires":1,"x":{}}"#),
                "AuthEntry",
            ),
            (entry(r#"{"type":"bearer","key":"k"}"#), "AuthEntry"),
        ];
        for (auth, want) in cases {
            let fx = fixture(&auth);
            let err = plan(&fx.runtime, ReviewRole::Builder).unwrap_err();
            assert!(format!("{err:?}").starts_with(want), "{auth}: {err:?}");
        }

        let fx = fixture(&entry(OAUTH));
        let path = &fx.runtime.auth_file;
        let refused = |rt: &PiRuntime| format!("{:?}", plan(rt, ReviewRole::Builder).unwrap_err());
        fs::set_permissions(path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(refused(&fx.runtime).starts_with("AuthMode"));
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        let link = fx.dir.path().join("link.json");
        symlink(path, &link).unwrap();
        let mut rt = fx.runtime.clone();
        rt.auth_file = link;
        assert!(refused(&rt).starts_with("AuthNotRegular"));
        rt.auth_file = fx.dir.path().join("absent.json");
        assert!(refused(&rt).starts_with("AuthUnreadable"));
        fs::write(path, "").unwrap();
        assert!(refused(&fx.runtime).starts_with("AuthSize"));
        fs::write(path, vec![b' '; MAX_AUTH_BYTES as usize + 1]).unwrap();
        assert!(refused(&fx.runtime).starts_with("AuthSize"));
        fs::write(path, entry(OAUTH)).unwrap();

        for model in [
            "--tools=read",
            "gpt-6.2-sol",
            "openai-codex/gpt:high",
            "a/",
            "a b/c",
        ] {
            let mut rt = fx.runtime.clone();
            rt.builder.model = model.into();
            assert!(refused(&rt).starts_with("Model"), "{model}");
        }
        let mut rt = fx.runtime.clone();
        rt.binary = fx.dir.path().join("absent");
        assert!(refused(&rt).starts_with("Binary"));
        fs::set_permissions(&fx.runtime.binary, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(refused(&fx.runtime).starts_with("Binary"));
    }

    /// Catches another provider's credential reaching the Launch, a secret
    /// on the journaled command line or environment, a reviewer given the
    /// broker token, or the isolation flags being dropped.
    #[test]
    fn plan_stages_only_the_model_provider_and_keeps_it_off_the_command_line() {
        let fx = fixture(&format!(
            r#"{{"openai-codex":{OAUTH},"anthropic":{{"type":"api_key","key":"sk-ant-other"}}}}"#
        ));
        for role in [ReviewRole::Builder, ReviewRole::Reviewer] {
            let plan = plan(&fx.runtime, role).unwrap();
            let staged: serde_json::Value = serde_json::from_slice(&plan.auth).unwrap();
            let expected: serde_json::Value =
                serde_json::from_str(&format!(r#"{{"openai-codex":{OAUTH}}}"#)).unwrap();
            assert_eq!(staged, expected);
            let visible: Vec<String> = plan
                .command
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .chain(plan.extras.env.iter().map(|(k, v)| format!("{k}={v}")))
                .chain([format!("{plan:?}")])
                .collect();
            for secret in ["synthetic-access", "synthetic-refresh", "sk-ant"] {
                assert!(!visible.iter().any(|a| a.contains(secret)), "{secret}");
            }
            for flag in [
                "--no-session",
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-mcp",
                "--no-approve",
                "--print",
            ] {
                assert!(visible.iter().any(|a| a == flag), "missing {flag}");
            }
            let after = |flag: &str| {
                let at = visible.iter().position(|a| a == flag).unwrap();
                visible[at + 1].clone()
            };
            assert_eq!(after("--tools"), "bash");
            assert_eq!(after("--thinking"), "medium");
            let message = visible[plan.command.len() - 1].clone();
            assert!(message.contains("/run/tomte/launch-l-pi-g3-brief.md"));
            assert!(message.contains("/run/tomte/launch-l-pi-g3-report.md"));
            assert!(plan.extras.agent_dir);
            assert_eq!(
                plan.extras.runtime_version.as_deref(),
                Some(SUPPORTED_VERSION)
            );
            let builder = role == ReviewRole::Builder;
            assert_eq!(plan.extras.token_env, builder);
            assert_eq!(
                plan.extras
                    .env
                    .iter()
                    .any(|(k, _)| k == "TOMTE_BROKER_SOCKET"),
                builder
            );
            assert_eq!(
                after("--model"),
                if builder {
                    "openai-codex/gpt-6.2-sol"
                } else {
                    "openai-codex/gpt-6.2-astra"
                }
            );
        }
    }

    /// Catches staging into a pre-existing directory (which may not be
    /// ours), files created wider than `0600`, or the credential outliving
    /// its guard.
    #[test]
    fn stage_creates_private_files_and_drop_removes_them() {
        let fx = fixture(&format!(r#"{{"openai-codex":{OAUTH}}}"#));
        let plan = plan(&fx.runtime, ReviewRole::Builder).unwrap();
        let dirs = LaunchDirs::new(fx.dir.path(), &launch());
        fs::create_dir(&dirs.root).unwrap();
        let guard = plan.stage(&dirs).unwrap();
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().mode() & 0o777;
        assert_eq!(mode(&dirs.agent), 0o700);
        assert_eq!(mode(&dirs.agent.join(AUTH_FILE)), 0o600);
        assert_eq!(mode(&dirs.agent.join(SETTINGS_FILE)), 0o600);
        assert_eq!(mode(&dirs.agent.join(HOME_DIR)), 0o700);
        let settings = fs::read_to_string(dirs.agent.join(SETTINGS_FILE)).unwrap();
        assert!(settings.contains(HOST_SHELL));
        assert!(matches!(plan.stage(&dirs), Err(PiRefusal::Stage(..))));
        assert!(
            dirs.agent.join(AUTH_FILE).exists(),
            "refusal removed a live dir"
        );
        drop(guard);
        assert!(!dirs.agent.exists());
    }

    /// Catches the startup sweep deleting anything but a real agent
    /// directory inside a Launch root: a symlinked `agent`, its target, the
    /// workspace, socket directory, or entries that are not Launch roots.
    #[test]
    fn sweep_removes_only_real_agent_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let launches = tmp.path().join("launches");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep"), "owner data").unwrap();
        let root = |name: &str| {
            let r = launches.join(name);
            fs::create_dir_all(r.join("work")).unwrap();
            fs::create_dir_all(r.join("sock")).unwrap();
            fs::write(r.join("work/file"), "w").unwrap();
            r
        };
        let real = root("l-real");
        fs::create_dir_all(real.join("agent/home")).unwrap();
        fs::write(real.join("agent/auth.json"), "{}").unwrap();
        symlink(&outside, real.join("agent/home/escape")).unwrap();
        let linked = root("l-linked");
        symlink(&outside, linked.join("agent")).unwrap();
        let file = root("l-file");
        fs::write(file.join("agent"), "not a dir").unwrap();
        let odd = launches.join("not a launch");
        fs::create_dir_all(odd.join("agent")).unwrap();

        let sweep = sweep_agent_dirs(&launches);
        assert_eq!(sweep.removed, [real.join("agent")]);
        assert!(!real.join("agent").exists());
        assert!(real.join("work/file").exists() && real.join("sock").exists());
        assert!(outside.join("keep").exists());
        assert!(
            fs::symlink_metadata(linked.join("agent"))
                .unwrap()
                .is_symlink()
        );
        assert!(file.join("agent").is_file());
        assert!(odd.join("agent").is_dir());
        assert_eq!(sweep.failed.len(), 2, "{:?}", sweep.failed);
    }

    /// Catches the CLI parser and the config deserializer disagreeing on a
    /// thinking level's spelling.
    #[test]
    fn thinking_parses_as_it_serializes() {
        for t in Thinking::ALL {
            assert_eq!(t.as_str().parse::<Thinking>().unwrap(), t);
            assert_eq!(serde_json::to_string(&t).unwrap(), format!("\"{t}\""));
        }
        assert!("High".parse::<Thinking>().is_err());
    }
}
