//! The Claude Code runtime adapter (S1-10): what a builder Launch runs, and
//! the Confidentiality Disclosure `tomte init` shows for it.
//!
//! The adapter only describes the Launch; the supervisor runs it under the
//! Tier-1 manifest like any other. Nothing task-specific or secret goes on
//! the command line, because the rendered manifest is journaled in SQLite
//! and visible in the host process table:
//!
//! - the task prompt is staged as a generation-scoped brief and the command
//!   only names that file;
//! - the API key (optional) is copied to `/run/tomte/anthropic-api-key` and
//!   read by Claude Code's `apiKeyHelper`, then deleted when the Launch ends;
//! - the broker token reaches the agent as `TOMTE_BROKER_TOKEN`, set by the
//!   in-sandbox helper from the Launch's token file just before exec.
//!
//! The Claude Code binary is mounted read-only at
//! `/run/tomte-runtime/claude`, so it must be a single-file build.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use crate::artifacts::ArtifactNames;
use tomte_core::ids::{Generation, LaunchId};

use crate::error::{Error, Result, io_at};
use crate::manifest::{HELPER, LaunchExtras, RUNTIME_DIR, RuntimeFile, SOCK_DIR};
use crate::task::TaskSpec;

/// The hosted LLM provider a Claude Launch sends data to.
pub const PROVIDER: &str = "Anthropic";
/// Bumped whenever [`disclosure`] changes what it says; an older acceptance
/// in `tomte.toml` is then refused.
pub const DISCLOSURE_VERSION: u32 = 1;
/// The API key file in the Launch's socket directory.
pub const API_KEY_FILE: &str = "anthropic-api-key";
/// The runtime binary's name under [`RUNTIME_DIR`].
const BINARY: &str = "claude";

/// The Confidentiality Disclosure. Transparency, not enforcement: Tomte
/// cannot see or limit what the agent sends to its provider.
pub fn disclosure() -> String {
    format!(
        "Confidentiality Disclosure (version {DISCLOSURE_VERSION})

Tomte runs Claude Code, a coding agent backed by a hosted LLM operated by
{PROVIDER}. While a Launch runs, the agent sends to {PROVIDER}'s API:

  - source code from the private clone of your repository it works in,
  - the task's title, description and acceptance criteria (the prompt),
  - the output of the commands and tools it runs in its sandbox.

{PROVIDER}'s terms and data retention policy govern that data. Tomte
isolates the agent from your home directory, credentials and other
Launches, but it does not inspect or limit what the agent sends to its
provider. Do not run Tomte on code you may not share with {PROVIDER}.
"
    )
}

/// The Claude Code runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeRuntime {
    /// The host executable.
    pub binary: PathBuf,
    /// `--model`, if set.
    pub model: Option<String>,
    /// A host file holding the Anthropic API key.
    pub api_key_file: Option<PathBuf>,
}

/// One builder Launch as the adapter describes it.
pub struct RuntimePlan {
    /// The private, generation-scoped brief.
    pub brief: String,
    /// The command inside the sandbox.
    pub command: Vec<OsString>,
    /// Environment and the runtime binary mount.
    pub extras: LaunchExtras,
    /// Files to write into the Launch's socket directory before spawn:
    /// `(name, contents)`.
    pub files: Vec<(&'static str, Vec<u8>)>,
}

impl ClaudeRuntime {
    /// The Launch for `task` as `launch`.
    pub fn plan(
        &self,
        task: &TaskSpec,
        launch: &LaunchId,
        generation: Generation,
    ) -> Result<RuntimePlan> {
        let binary = fs::canonicalize(&self.binary).map_err(io_at(&self.binary))?;
        if !binary.is_file() {
            return Err(Error::Invalid(format!(
                "claude binary {} is not a file",
                binary.display()
            )));
        }
        let mut files = Vec::new();
        let brief = ArtifactNames::new(launch, generation).brief;
        let in_runtime = Path::new(RUNTIME_DIR).join(BINARY);
        let mut command: Vec<OsString> = vec![
            in_runtime.into(),
            "--print".into(),
            format!("Read {SOCK_DIR}/{brief} and carry out the task it describes in /work.").into(),
            "--dangerously-skip-permissions".into(),
        ];
        if let Some(model) = &self.model {
            command.extend(["--model".into(), model.into()]);
        }
        if let Some(key_file) = &self.api_key_file {
            let key = fs::read(key_file).map_err(io_at(key_file))?;
            files.push((API_KEY_FILE, key.trim_ascii().to_vec()));
            command.extend([
                "--settings".into(),
                format!(r#"{{"apiKeyHelper":"cat {SOCK_DIR}/{API_KEY_FILE}"}}"#).into(),
            ]);
        }
        let env = [
            ("TOMTE_BROKER_SOCKET", format!("{SOCK_DIR}/broker.sock")),
            ("TOMTE_LAUNCH_ID", launch.to_string()),
            ("TOMTE_TASK_ID", task.task_id.clone()),
            // Claude Code's own state stays out of the workspace (and out
            // of any candidate commit).
            ("CLAUDE_CONFIG_DIR", "/tmp/claude".to_owned()),
            ("DISABLE_AUTOUPDATER", "1".to_owned()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        Ok(RuntimePlan {
            brief: prompt(task),
            command,
            extras: LaunchExtras {
                env,
                token_env: true,
                runtime: vec![RuntimeFile {
                    host: binary,
                    name: BINARY.to_owned(),
                }],
                ..LaunchExtras::default()
            },
            files,
        })
    }
}

/// The task prompt.
pub fn prompt(task: &TaskSpec) -> String {
    let mut out = format!("# Task {}: {}\n\n", task.task_id, task.title);
    if !task.body.is_empty() {
        out.push_str(&task.body);
        out.push_str("\n\n");
    }
    if !task.acceptance.is_empty() {
        out.push_str("## Acceptance criteria\n\n");
        for criterion in &task.acceptance {
            out.push_str(&format!("- {criterion}\n"));
        }
        out.push('\n');
    }
    out.push_str(&format!(
        "## How to deliver\n\n\
         /work is a private clone of the repository. Make the change there and\n\
         commit it on the current branch. When the commit is ready, submit it\n\
         once with:\n\n    {HELPER} submit HEAD\n\n\
         Tomte checks the exact commit, pushes it and opens a pull request for\n\
         a human to review. You have no forge or SSH credentials; pushing\n\
         yourself will not work. Do not commit files outside the task's scope.\n"
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Catches task text or the API key reaching the command line or the
    /// environment, which the journaled manifest records (ADR-0001 §5).
    #[test]
    fn plan_keeps_prompt_and_key_off_the_command_line() {
        let dir = std::env::temp_dir().join(format!("tomte-claude-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (bin, key) = (dir.join("claude"), dir.join("key"));
        fs::write(&bin, "#!/bin/sh\n").unwrap();
        fs::write(&key, "sk-ant-secret-value\n").unwrap();
        let runtime = ClaudeRuntime {
            binary: bin,
            model: Some("opus".into()),
            api_key_file: Some(key),
        };
        let task = TaskSpec {
            task_id: "tm-0000000000000001".into(),
            title: "Secret title words".into(),
            body: "body words".into(),
            acceptance: vec!["criterion words".into()],
            deps: Vec::new(),
            policy: Default::default(),
            tombstone: None,
            head_oid: "a".repeat(40),
            op_count: 1,
        };
        let plan = runtime
            .plan(&task, &LaunchId::new("l-test").unwrap(), Generation(1))
            .unwrap();
        let visible: Vec<String> = plan
            .command
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .chain(plan.extras.env.iter().map(|(k, v)| format!("{k}={v}")))
            .collect();
        for leaked in ["Secret title", "body words", "criterion", "sk-ant"] {
            assert!(
                !visible.iter().any(|a| a.contains(leaked)),
                "{leaked} in {visible:?}"
            );
        }
        assert!(plan.brief.contains("Secret title words"));
        let key = &plan
            .files
            .iter()
            .find(|(n, _)| *n == API_KEY_FILE)
            .unwrap()
            .1;
        assert_eq!(key, b"sk-ant-secret-value");
        fs::remove_dir_all(&dir).unwrap();
    }
}
