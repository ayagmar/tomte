//! `tomte.toml`: the owner's settings, written by `tomte init` into the
//! state home. It lives there and not in the managed repository, because a
//! candidate must never be able to change the policy that judges it.

use std::fs::{self, OpenOptions, Permissions};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tomte_core::record::RawRecording;

use crate::claude::{self, ClaudeRuntime};
use crate::daemon::{DaemonConfig, ForgeSettings};
use crate::error::{Error, Result, io_at};
use crate::host::HostTools;
use crate::reconcile::Deadlines;
use crate::trusted::CandidatePolicy;

/// The settings file inside the state home.
pub const SETTINGS_FILE: &str = "tomte.toml";

/// Default pause between two polls of the open PRs.
pub const OBSERVE_INTERVAL_SECS: u64 = 60;

/// The whole file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The managed repository (absolute).
    pub repo: PathBuf,
    /// The agent runtime.
    pub runtime: RuntimeSettings,
    /// The accepted Confidentiality Disclosure.
    pub disclosure: DisclosureAck,
    /// The remote and forge the broker submits to; without it every
    /// submission is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge: Option<ForgeFile>,
    /// What is recorded.
    #[serde(default)]
    pub recording: RecordingSettings,
}

/// `[runtime]`: the Claude Code runtime adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeSettings {
    /// The Claude Code executable (a single-file build), mounted read-only
    /// into each Launch.
    pub claude_bin: PathBuf,
    /// `--model`, if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// A file holding the Anthropic API key, handed to the Launch through
    /// its private socket directory, never through its command line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_file: Option<PathBuf>,
}

/// `[disclosure]`: which disclosure the owner accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisclosureAck {
    /// The provider named in it.
    pub provider: String,
    /// Its version ([`claude::DISCLOSURE_VERSION`]).
    pub version: u32,
}

impl DisclosureAck {
    /// The disclosure this build shows.
    pub fn current() -> Self {
        Self {
            provider: claude::PROVIDER.to_owned(),
            version: claude::DISCLOSURE_VERSION,
        }
    }
}

/// `[forge]`: trusted broker configuration (the `tomted serve` flags).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeFile {
    /// The URL candidates are pushed to.
    pub remote: String,
    /// `owner/name` behind it.
    pub repo: String,
    /// PR base and trusted target base.
    #[serde(default = "default_base")]
    pub base_branch: String,
    /// API base URL.
    #[serde(default = "default_api")]
    pub api: String,
    /// A file holding the API token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_file: Option<PathBuf>,
    /// Seconds between polls of open PRs for a human merge.
    #[serde(default = "default_interval")]
    pub observe_interval_secs: u64,
}

fn default_base() -> String {
    "main".into()
}

fn default_api() -> String {
    "https://api.github.com".into()
}

fn default_interval() -> u64 {
    OBSERVE_INTERVAL_SECS
}

/// `[recording]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordingSettings {
    /// Class 3: raw PTY output, opt-in.
    #[serde(default)]
    pub raw: bool,
}

impl Settings {
    /// `<home>/tomte.toml`.
    pub fn path(home: &Path) -> PathBuf {
        home.join(SETTINGS_FILE)
    }

    /// Reads the settings, or `None` when `tomte init` has not run.
    pub fn load(home: &Path) -> Result<Option<Self>> {
        let path = Self::path(home);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_at(&path)(err)),
        };
        toml::from_str(&text)
            .map(Some)
            .map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))
    }

    /// Reads the settings, refusing when `tomte init` has not run or the
    /// accepted disclosure is not the one this build shows.
    pub fn require(home: &Path) -> Result<Self> {
        let settings = Self::load(home)?.ok_or_else(|| {
            Error::Invalid(format!(
                "{} has no {SETTINGS_FILE}; run `tomte init` first",
                home.display()
            ))
        })?;
        if settings.disclosure != DisclosureAck::current() {
            return Err(Error::Invalid(format!(
                "the Confidentiality Disclosure accepted in {} is not the current one; \
                 run `tomte init --force` and accept it again",
                Self::path(home).display()
            )));
        }
        Ok(settings)
    }

    /// Writes the file (`0600`) through a temporary file and a rename.
    /// Refuses to replace an existing file unless `replace`.
    pub fn save(&self, home: &Path, replace: bool) -> Result<()> {
        let path = Self::path(home);
        if !replace && path.exists() {
            return Err(Error::Invalid(format!(
                "{} exists; pass --force to replace it",
                path.display()
            )));
        }
        let text = toml::to_string(self).map_err(|e| Error::Invalid(e.to_string()))?;
        let tmp = home.join(format!(".{SETTINGS_FILE}.tmp"));
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(io_at(&tmp))?;
        fs::set_permissions(&tmp, Permissions::from_mode(0o600)).map_err(io_at(&tmp))?;
        file.write_all(text.as_bytes()).map_err(io_at(&tmp))?;
        file.sync_all().map_err(io_at(&tmp))?;
        fs::rename(&tmp, &path).map_err(io_at(&path))
    }

    /// The runtime adapter.
    pub fn runtime(&self) -> ClaudeRuntime {
        ClaudeRuntime {
            binary: self.runtime.claude_bin.clone(),
            model: self.runtime.model.clone(),
            api_key_file: self.runtime.api_key_file.clone(),
        }
    }

    /// The raw recording policy.
    pub fn raw_recording(&self) -> RawRecording {
        if self.recording.raw {
            RawRecording::Enabled
        } else {
            RawRecording::Disabled
        }
    }

    /// The daemon configuration these settings describe, with `helper` as
    /// the in-sandbox helper binary.
    pub fn daemon_config(&self, home: &Path, helper: PathBuf) -> DaemonConfig {
        DaemonConfig {
            home: home.to_path_buf(),
            repo: self.repo.clone(),
            tools: HostTools::system(helper),
            deadlines: Deadlines::default(),
            forge: self.forge.as_ref().map(|f| ForgeSettings {
                remote: f.remote.clone(),
                repo: f.repo.clone(),
                base_branch: f.base_branch.clone(),
                api_base: f.api.clone(),
                token_file: f.token_file.clone(),
                policy: CandidatePolicy::default(),
            }),
            runtime: Some(self.runtime()),
            raw_recording: self.raw_recording(),
            observe_interval: Duration::from_secs(
                self.forge
                    .as_ref()
                    .map_or(OBSERVE_INTERVAL_SECS, |f| f.observe_interval_secs.max(1)),
            ),
        }
    }
}
