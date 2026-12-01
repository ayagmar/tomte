//! The GitHub REST client behind PR creation, PR discovery and the landing
//! observer. The forge is the single authority for PR existence, head and
//! merge state (ADR-0001 §1); this module only asks it.
//!
//! The base URL is configuration, so tests talk to a local mock server. No
//! proxy is read from the environment and redirects are never followed, so
//! the token goes only to the configured host. A request that times out is
//! [`ForgeError::TimedOut`], never a rejection: the caller records it as
//! `TimedOut` and reconciles by lookup.

use std::fmt;
use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use tomte_core::change::{ChangeEvent, ChangeState, LandingObserved};
use tomte_core::ids::{BranchName, ObservedAt, Oid, OpId, PrNumber, RefName, Repo};
use tomte_core::intent::{IntentTarget, PrLookup};

use crate::error::{Error, Result, io_at};

mod draft_ci;

/// Largest response body read.
const MAX_BODY: u64 = 4 << 20;
/// PRs asked for per lookup. A full page means the lookup may be incomplete,
/// so it is reported as failed rather than as a match or a miss.
const PAGE: usize = 100;

/// A forge API token. `Debug` never prints it.
#[derive(Clone)]
pub struct ForgeToken(String);

impl ForgeToken {
    /// Reads a token file (trailing whitespace ignored).
    pub fn from_file(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).map_err(io_at(path))?;
        let token = text.trim();
        if token.is_empty() || token.contains(char::is_whitespace) {
            return Err(Error::Invalid(format!(
                "{} does not hold a token",
                path.display()
            )));
        }
        Ok(Self(token.to_owned()))
    }

    /// The token text, for the `Authorization` header and Git's HTTP header.
    pub(crate) fn secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ForgeToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ForgeToken(..)")
    }
}

/// Where the forge is and which repository Tomte works on.
#[derive(Debug, Clone)]
pub struct ForgeConfig {
    /// API base URL, such as `https://api.github.com`.
    pub api_base: String,
    /// The repository, `owner/name`.
    pub repo: Repo,
    /// The API token, if any.
    pub token: Option<ForgeToken>,
    /// Budget for one request, connection included.
    pub timeout: Duration,
}

/// Why a forge request has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeError {
    /// No answer within the budget: the request may or may not have applied.
    TimedOut,
    /// The connection failed or broke: the request may or may not have applied.
    Transport(String),
    /// The forge answered with this non-success status.
    Status(u16),
    /// The answer could not be read.
    Malformed(String),
}

impl fmt::Display for ForgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => f.write_str("forge request timed out"),
            Self::Transport(detail) => write!(f, "forge transport: {detail}"),
            Self::Status(status) => write!(f, "forge answered {status}"),
            Self::Malformed(detail) => write!(f, "forge answer unreadable: {detail}"),
        }
    }
}

/// A pull request as the forge reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    /// Its number.
    pub number: PrNumber,
    /// The repository it belongs to (its base repository).
    pub repo: Repo,
    /// The head branch.
    pub head_branch: BranchName,
    /// The base branch.
    pub base_branch: BranchName,
    /// The head commit (at merge time, once merged).
    pub head: Oid,
    /// Current base tip, not evidence that a CI run tested it.
    pub base: Option<Oid>,
    /// The description.
    pub body: String,
    /// Open, as opposed to closed or merged.
    pub open: bool,
    /// Explicit draft status, absent on older forge responses.
    pub draft: Option<bool>,
    /// Merged.
    pub merged: bool,
    pub human_merger: bool,
    /// The commit the merge produced, once merged.
    pub merge_commit: Option<Oid>,
}

/// The GitHub client for one repository.
#[derive(Debug)]
pub struct GitHub {
    agent: ureq::Agent,
    config: ForgeConfig,
    owner: String,
}

impl GitHub {
    /// A client for `config`. The repository must be `owner/name`, and a
    /// token is only accepted with an `https://` API base: plain `http://`
    /// is for unauthenticated loopback tests.
    pub fn new(config: ForgeConfig) -> Result<Self> {
        if config.token.is_some() && !config.api_base.starts_with("https://") {
            return Err(Error::Invalid(format!(
                "a forge token is only sent over HTTPS; {} is not an https:// URL",
                config.api_base
            )));
        }
        let owner = match config.repo.as_str().split_once('/') {
            Some((owner, name)) if !owner.is_empty() && !name.is_empty() && !name.contains('/') => {
                owner.to_owned()
            }
            Some(_) | None => {
                return Err(Error::Invalid(format!(
                    "forge repository {} is not owner/name",
                    config.repo
                )));
            }
        };
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(config.timeout))
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(None)
            .user_agent("tomte")
            .build()
            .new_agent();
        Ok(Self {
            agent,
            config,
            owner,
        })
    }

    /// The repository.
    pub fn repo(&self) -> &Repo {
        &self.config.repo
    }

    /// The API origin requests go to.
    pub fn origin(&self) -> Result<String> {
        origin(&self.config.api_base)
    }

    fn url(&self, tail: &str) -> String {
        format!(
            "{}/repos/{}/pulls{tail}",
            self.config.api_base.trim_end_matches('/'),
            self.config.repo
        )
    }

    fn with_headers<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        let request = request
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        match &self.config.token {
            Some(token) => request.header("Authorization", format!("Bearer {}", token.secret())),
            None => request,
        }
    }

    /// A public repository may answer anonymous reads. Require the configured credential
    /// and verify push access on this specific repository without mutating it.
    pub fn auth_ready(&self) -> Result<()> {
        if self.config.token.is_none() {
            return Err(Error::Admission("no forge credential configured".into()));
        }
        let url = format!(
            "{}/repos/{}",
            self.config.api_base.trim_end_matches('/'),
            self.config.repo
        );
        let repo = answer(self.with_headers(self.agent.get(url)).call(), 200)
            .map_err(|_| Error::Admission("authenticated repository lookup failed".into()))?;
        if repo.pointer("/permissions/push").and_then(Value::as_bool) != Some(true) {
            return Err(Error::Admission(
                "repository push access not confirmed".into(),
            ));
        }
        Ok(())
    }

    /// Opens a PR from `head` into `base`.
    pub fn create_pr(
        &self,
        head: &BranchName,
        base: &BranchName,
        title: &str,
        body: &str,
    ) -> Result<PullRequest, ForgeError> {
        let payload = serde_json::json!({
            "title": title,
            "head": head.as_str(),
            "base": base.as_str(),
            "body": body,
        })
        .to_string();
        let response = self
            .with_headers(self.agent.post(self.url("")))
            .content_type("application/json")
            .send(payload);
        parse_pull(&answer(response, 201)?)
    }

    /// Every PR, in any state, from `head` (in this repository) into `base`.
    pub fn find_prs(
        &self,
        head: &BranchName,
        base: &BranchName,
    ) -> Result<Vec<PullRequest>, ForgeError> {
        let response = self
            .with_headers(self.agent.get(self.url("")))
            .query("state", "all")
            .query("head", format!("{}:{head}", self.owner))
            .query("base", base.as_str())
            .query("per_page", PAGE.to_string())
            .call();
        let Value::Array(items) = answer(response, 200)? else {
            return Err(ForgeError::Malformed("PR list is not an array".into()));
        };
        if items.len() >= PAGE {
            return Err(ForgeError::Malformed(format!(
                "{PAGE} or more PRs from {head} into {base}; the lookup may be incomplete"
            )));
        }
        items.iter().map(parse_pull).collect()
    }

    /// One PR by number.
    pub fn pull(&self, pr: PrNumber) -> Result<PullRequest, ForgeError> {
        let response = self
            .with_headers(self.agent.get(self.url(&format!("/{}", pr.0))))
            .call();
        parse_pull(&answer(response, 200)?)
    }
}

/// The origin of a URL: lowercase `scheme://host[:port]`, without user
/// info, path, query or fragment. Requests and credentials go only there.
pub fn origin(url: &str) -> Result<String> {
    let bad = || Error::Invalid(format!("{url} is not an http(s) URL"));
    let (scheme, rest) = url.split_once("://").ok_or_else(bad)?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err(bad());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    if host.is_empty() {
        return Err(bad());
    }
    Ok(format!("{scheme}://{}", host.to_ascii_lowercase()))
}

fn answer(
    response: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    expected: u16,
) -> Result<Value, ForgeError> {
    let mut response = response.map_err(|err| match err {
        ureq::Error::Timeout(_) => ForgeError::TimedOut,
        ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::TimedOut => ForgeError::TimedOut,
        other => ForgeError::Transport(other.to_string()),
    })?;
    let status = response.status().as_u16();
    if status != expected {
        return Err(ForgeError::Status(status));
    }
    let text = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY)
        .read_to_string()
        .map_err(|err| match err {
            ureq::Error::Timeout(_) => ForgeError::TimedOut,
            other => ForgeError::Transport(other.to_string()),
        })?;
    serde_json::from_str(&text).map_err(|e| ForgeError::Malformed(e.to_string()))
}

fn parse_pull(value: &Value) -> Result<PullRequest, ForgeError> {
    let field =
        |path: &[&str]| -> Option<&Value> { path.iter().try_fold(value, |v, key| v.get(key)) };
    let text = |path: &[&str]| -> Result<String, ForgeError> {
        field(path)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| ForgeError::Malformed(format!("missing {}", path.join("."))))
    };
    let malformed = |what: &str| ForgeError::Malformed(format!("invalid {what}"));
    let number = field(&["number"])
        .and_then(Value::as_u64)
        .ok_or_else(|| malformed("number"))?;
    let merge_commit = match field(&["merge_commit_sha"]).and_then(Value::as_str) {
        Some(sha) => Some(Oid::parse(sha).map_err(|_| malformed("merge_commit_sha"))?),
        None => None,
    };
    // The single-PR answer has `merged`; list answers only `merged_at`.
    let merged = match field(&["merged"]).and_then(Value::as_bool) {
        Some(merged) => merged,
        None => field(&["merged_at"]).is_some_and(|v| !v.is_null()),
    };
    Ok(PullRequest {
        number: PrNumber(number),
        repo: Repo::new(text(&["base", "repo", "full_name"])?).map_err(|_| malformed("repo"))?,
        head_branch: BranchName::new(text(&["head", "ref"])?).map_err(|_| malformed("head"))?,
        base_branch: BranchName::new(text(&["base", "ref"])?).map_err(|_| malformed("base"))?,
        head: Oid::parse(&text(&["head", "sha"])?).map_err(|_| malformed("head sha"))?,
        base: field(&["base", "sha"])
            .and_then(Value::as_str)
            .map(Oid::parse)
            .transpose()
            .map_err(|_| malformed("base sha"))?,
        body: field(&["body"])
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        open: text(&["state"])? == "open",
        merged,
        human_merger: field(&["merged_by", "type"]).and_then(Value::as_str) == Some("User")
            && field(&["merged_by", "id"])
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 0)
            && field(&["auto_merge"]).is_none_or(Value::is_null)
            && field(&["performed_via_github_app"]).is_none_or(Value::is_null),
        draft: field(&["draft"]).and_then(Value::as_bool),
        merge_commit,
    })
}

/// The idempotency marker a `PrCreate` intent writes into the PR body. It is
/// derived only from the journaled intent, so recovery recomputes it exactly:
/// op id, repository, head and base branches, and candidate object.
pub fn intent_marker(op: &OpId, target: &IntentTarget) -> Option<String> {
    match target {
        IntentTarget::PrCreate {
            repo,
            head_branch,
            base_branch,
            candidate,
        } => Some(format!(
            "<!-- tomte:intent={op} repo={repo} head={head_branch} base={base_branch} candidate={candidate} -->"
        )),
        IntentTarget::GitRef { .. } | IntentTarget::RemotePush { .. } => None,
    }
}

/// Classifies a PR lookup for the `PrCreate` intent `op`: only PRs whose body
/// carries the intent's exact marker count. The core then re-checks repo,
/// head, base and head object (`Intent::apply`).
pub fn lookup(prs: &[PullRequest], op: &OpId, marker: &str) -> PrLookup {
    let mut matching = prs.iter().filter(|pr| pr.body.contains(marker));
    match (matching.next(), matching.next()) {
        (None, _) => PrLookup::NoMatch,
        (Some(pr), None) => PrLookup::One {
            pr: pr.number,
            repo: pr.repo.clone(),
            head_branch: pr.head_branch.clone(),
            base_branch: pr.base_branch.clone(),
            marker: op.clone(),
            head: pr.head.clone(),
        },
        (Some(_), Some(_)) => PrLookup::Ambiguous,
    }
}

/// The human-merge observer: one poll of the Change's PR, as the Change event
/// it implies, or `None` when nothing changed. A landing carries the PR head
/// at merge time, so the Change classifies it against the evaluated
/// candidate (`LandedMatchingCandidate` or `LandedModifiedExternally`).
pub fn observe_change(
    forge: &GitHub,
    change: &ChangeState,
    observed_at: ObservedAt,
) -> Result<Option<ChangeEvent>, ForgeError> {
    if change.is_terminal() {
        return Ok(None);
    }
    let Some(candidate) = change.candidate() else {
        return Ok(None);
    };
    observed_pull(change, forge.pull(candidate.pr_number)?, observed_at)
}

pub(crate) fn observed_pull(
    change: &ChangeState,
    pr: PullRequest,
    observed_at: ObservedAt,
) -> Result<Option<ChangeEvent>, ForgeError> {
    let last_head = match change {
        ChangeState::OpenPrepared(candidate) => &candidate.pr_head_oid,
        ChangeState::StaleSuperseded { observed_head, .. } => observed_head,
        ChangeState::Drafting
        | ChangeState::LandedMatchingCandidate { .. }
        | ChangeState::LandedModifiedExternally { .. }
        | ChangeState::ClosedUnmerged(_) => return Ok(None),
    };
    let Some(candidate) = change.candidate() else {
        return Ok(None);
    };
    if pr.repo != candidate.repo || pr.number != candidate.pr_number {
        return Err(ForgeError::Malformed(format!(
            "asked for {} {}, got {} {}",
            candidate.repo, candidate.pr_number, pr.repo, pr.number
        )));
    }
    if pr.merged {
        let Some(landed_sha) = pr.merge_commit else {
            // Merged but the merge commit is not reported yet: poll again.
            return Ok(None);
        };
        let target_ref = RefName::new(format!("refs/heads/{}", pr.base_branch))
            .map_err(|_| ForgeError::Malformed("base branch".into()))?;
        return Ok(Some(ChangeEvent::LandingObserved(LandingObserved {
            repo: pr.repo,
            pr_number: pr.number,
            target_ref,
            merged_pr_head_oid: pr.head,
            landed_sha,
            human_merger: pr.human_merger,
            observed_at,
        })));
    }
    if !pr.open {
        return Ok(Some(ChangeEvent::ForgeObservedClosed));
    }
    let base = pr
        .base
        .ok_or_else(|| ForgeError::Malformed("missing base.sha".into()))?;
    let target_ref = RefName::new(format!("refs/heads/{}", pr.base_branch))
        .map_err(|_| ForgeError::Malformed("base branch".into()))?;
    if candidate.target_ref != target_ref {
        return Ok(Some(ChangeEvent::ForgeObservedRetarget {
            target_ref,
            base,
        }));
    }
    // Invalidate the admission before accepting a matching replacement-head poll.
    if base != candidate.target_base_oid {
        return Ok(Some(ChangeEvent::ForgeObservedBaseMoved {
            new_base_oid: base,
        }));
    }
    Ok((&pr.head != last_head).then_some(ChangeEvent::ForgeObservedHeadMoved(pr.head)))
}
