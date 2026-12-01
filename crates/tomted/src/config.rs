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

use crate::claude;
use crate::daemon::{DaemonConfig, ForgeSettings};
use crate::error::{Error, Result, io_at};
use crate::host::HostTools;
use crate::reconcile::Deadlines;
use crate::store::PermitCapacity;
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
    /// Host resource permit capacities.
    #[serde(default, skip_serializing_if = "ResourceSettings::is_default")]
    pub resources: ResourceSettings,
}

/// `[runtime]`: exactly one adapter. Existing Claude configurations retain their format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum RuntimeSettings {
    /// Claude Code, using an optional Anthropic API key.
    Claude {
        /// A single-file executable mounted read-only.
        claude_bin: PathBuf,
        /// Model override.
        model: Option<String>,
        /// Host credential file.
        api_key_file: Option<PathBuf>,
    },
    /// Pi, with an explicit provider/model and thinking level.
    Pi {
        /// Standalone Pi executable, mounted read-only.
        pi_bin: PathBuf,
        /// Provider-qualified model.
        model: String,
        /// Reasoning effort.
        thinking: crate::pi::Thinking,
        /// Optional reviewer model from the same provider.
        reviewer_model: Option<String>,
        /// Owner-only provider credential file.
        credential_file: PathBuf,
    },
}

impl RuntimeSettings {
    /// The Pi seats selected by the owner, if this is a Pi runtime.
    pub fn pi(&self) -> Option<crate::pi::PiRuntime> {
        let Self::Pi {
            pi_bin,
            model,
            thinking,
            reviewer_model,
            credential_file,
        } = self
        else {
            return None;
        };
        let seat = |name: &str| crate::pi::PiModel {
            model: name.into(),
            thinking: *thinking,
        };
        Some(crate::pi::PiRuntime {
            binary: pi_bin.clone(),
            auth_file: credential_file.clone(),
            builder: seat(model),
            reviewer: seat(reviewer_model.as_ref().unwrap_or(model)),
        })
    }

    /// The provider to which this runtime sends the task and source.
    pub fn disclosure(&self) -> DisclosureAck {
        match self {
            Self::Claude { .. } => DisclosureAck::current(),
            Self::Pi {
                model,
                reviewer_model,
                ..
            } => DisclosureAck {
                provider: format!("pi:{};{}", model, reviewer_model.as_ref().unwrap_or(model)),
                version: 1,
            },
        }
    }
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
    /// When absent the daemon does not collect CI evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_ci: Option<DraftCiSettings>,
    /// Seconds between polls of open PRs for a human merge.
    #[serde(default = "default_interval")]
    pub observe_interval_secs: u64,
}

/// GitHub Actions identifiers, not user-controlled workflow or app names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DraftCiSettings {
    pub app_id: std::num::NonZeroU64,
    pub workflow_id: std::num::NonZeroU64,
    pub required_leaves: Vec<String>,
    /// Exact repository paths eligible for one-round review. No match is standard risk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub low_risk_paths: Vec<String>,
}

impl DraftCiSettings {
    pub fn policy(&self) -> tomte_core::evidence::DraftCiPolicy {
        tomte_core::evidence::DraftCiPolicy {
            producer: self.app_id.to_string(),
            workflow: self.workflow_id.to_string(),
            required_leaves: self.required_leaves.clone(),
        }
    }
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

/// `[resources]`: how many Launch scopes may hold each host resource class
/// at once (ADR-0003 §4). Lowering a capacity never revokes a held permit;
/// it only refuses new reservations until confirmed releases bring the
/// count under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceSettings {
    /// Concurrent `heavy` scopes.
    #[serde(default = "default_heavy")]
    pub heavy: usize,
    /// Concurrent `browser` scopes.
    #[serde(default = "default_browser")]
    pub browser: usize,
}

impl Default for ResourceSettings {
    fn default() -> Self {
        Self {
            heavy: PermitCapacity::DEFAULT.heavy,
            browser: PermitCapacity::DEFAULT.browser,
        }
    }
}

impl ResourceSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The capacity the store judges reservations against.
    pub fn capacity(self) -> PermitCapacity {
        PermitCapacity {
            heavy: self.heavy,
            browser: self.browser,
        }
    }
}

fn default_heavy() -> usize {
    PermitCapacity::DEFAULT.heavy
}

fn default_browser() -> usize {
    PermitCapacity::DEFAULT.browser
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
        if settings.disclosure != settings.runtime.disclosure() {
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
            dashboard: None,
            home: home.to_path_buf(),
            repo: self.repo.clone(),
            tools: HostTools::system(helper),
            deadlines: Deadlines::default(),
            forge: self.forge.as_ref().map(|f| ForgeSettings {
                remote: f.remote.clone(),
                repo: f.repo.clone(),
                base_branch: f.base_branch.clone(),
                api_base: f.api.clone(),
                draft_ci: f.draft_ci.as_ref().map(DraftCiSettings::policy),
                low_risk_paths: f
                    .draft_ci
                    .as_ref()
                    .map(|p| p.low_risk_paths.clone())
                    .unwrap_or_default(),
                token_file: f.token_file.clone(),
                policy: CandidatePolicy::default(),
            }),
            runtime: Some(self.runtime.clone()),
            raw_recording: self.raw_recording(),
            observe_interval: Duration::from_secs(
                self.forge
                    .as_ref()
                    .map_or(OBSERVE_INTERVAL_SECS, |f| f.observe_interval_secs.max(1)),
            ),
            permits: self.resources.capacity(),
        }
    }
}
