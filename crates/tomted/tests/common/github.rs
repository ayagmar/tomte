//! A local stand-in for the GitHub pulls API, and the broker fixture shared
//! by the broker scenarios. PR heads are read live from the fixture's bare
//! remote while a PR is open and frozen when it is merged, as on GitHub.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tomte_core::change::{Change, ChangeEvent};
use tomte_core::ids::{BranchName, LaunchId, Oid, OpId, RefValue, Remote, Repo};
use tomte_core::intent::{Intent, IntentEvent, SerialKey};
use tomted::Engine;
use tomted::forge::ForgeConfig;
use tomted::gitbroker::{BrokerConfig, IntentLog};
use tomted::store::Submission;
use tomted::trusted::CandidatePolicy;

use super::Hold;

pub const REPO: &str = "acme/widgets";

/// How the mock answers the next PR creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateMode {
    /// Create the PR and answer 201.
    Normal,
    /// Create the PR, then never answer in time (the response is lost).
    CreateThenStall,
    /// Create two PRs with the same body (as a replayed request would), then
    /// stall: the lookup is ambiguous.
    CreateTwiceThenStall,
    /// Stall without creating anything.
    StallWithoutCreate,
    /// Create the PR into another base than asked and answer 201 (a forge
    /// or proxy that rewrote the request).
    WrongBase,
    /// Answer 422 without creating anything.
    Reject,
}

#[derive(Debug, Clone)]
pub struct MockPr {
    pub number: u64,
    pub head_ref: String,
    pub base_ref: String,
    pub body: String,
    pub open: bool,
    /// The head frozen at merge time.
    pub merged_head: Option<String>,
}

#[derive(Debug)]
struct State {
    resources: BTreeMap<String, Value>,
    unavailable: Option<(String, Arc<Hold>)>,
    prs: Vec<MockPr>,
    posts: u32,
    requests: u32,
    mode: CreateMode,
}

/// The mock server. It runs until the test process ends.
#[derive(Debug, Clone)]
pub struct MockGitHub {
    url: String,
    remote: PathBuf,
    state: Arc<Mutex<State>>,
}

const STALL: Duration = Duration::from_secs(10);
pub const MERGE_SHA: &str = "1111111111111111111111111111111111111111";

impl MockGitHub {
    pub fn start(remote: &Path) -> Self {
        Self::start_at(remote, "127.0.0.1:0")
    }

    pub fn start_at(remote: &Path, address: &str) -> Self {
        let listener = TcpListener::bind(address).unwrap();
        let mock = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            remote: remote.to_owned(),
            state: Arc::new(Mutex::new(State {
                resources: BTreeMap::new(),
                unavailable: None,
                prs: Vec::new(),
                posts: 0,
                requests: 0,
                mode: CreateMode::Normal,
            })),
        };
        let server = mock.clone();
        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                let server = server.clone();
                thread::spawn(move || server.serve(conn));
            }
        });
        mock
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn resource(&self, path: &str, json: Value) {
        self.state
            .lock()
            .unwrap()
            .resources
            .insert(format!("/repos/{REPO}/{path}"), json);
    }

    /// Corrupt one field of an otherwise valid response; fail on fixture drift.
    pub fn omit(&self, path: &str, pointer: &str, field: &str) {
        let mut state = self.state.lock().unwrap();
        let response = state
            .resources
            .get_mut(&format!("/repos/{REPO}/{path}"))
            .unwrap();
        assert!(
            response
                .pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(field)
                .is_some()
        );
    }

    /// Hold this GET, then return 503 on this and every subsequent poll.
    pub fn unavailable(&self, path: &str) -> Arc<Hold> {
        let hold = Arc::new(Hold::armed());
        self.state.lock().unwrap().unavailable =
            Some((format!("/repos/{REPO}/{path}"), hold.clone()));
        hold
    }

    /// A completed Actions run on the mock PR's test merge commit.
    pub fn ci(&self, head: &Oid, base: &Oid, run: u64, conclusion: &str) {
        self.ci_attempt(head, base, run, 1, conclusion);
    }
    pub fn ci_attempt(&self, head: &Oid, base: &Oid, run: u64, attempt: u64, conclusion: &str) {
        self.resource(
            &format!("commits/{MERGE_SHA}"),
            json!({"sha":MERGE_SHA,"parents":[{"sha":base.as_str()},{"sha":head.as_str()}]}),
        );
        self.resource(&format!("actions/workflows/2/runs?head_sha={MERGE_SHA}&per_page=100"),json!({"total_count":1,"workflow_runs":[{"workflow_id":2,"id":7,"head_sha":MERGE_SHA,"repository":{"full_name":REPO},"run_number":run,"run_attempt":attempt,"check_suite_id":8,"status":"completed","conclusion":conclusion}]}));
        self.resource(
            "check-suites/8",
            json!({"id":8,"app":{"id":4},"head_sha":MERGE_SHA}),
        );
        self.resource(&format!("actions/runs/7/attempts/{attempt}/jobs?per_page=100"),json!({"total_count":1,"jobs":[{"name":"test","run_id":7,"run_attempt":attempt,"status":"completed","head_sha":MERGE_SHA,"conclusion":conclusion}]}));
    }

    pub fn set_mode(&self, mode: CreateMode) {
        self.state.lock().unwrap().mode = mode;
    }

    /// Requests of any kind received.
    pub fn requests(&self) -> u32 {
        self.state.lock().unwrap().requests
    }

    /// PR creation requests received.
    pub fn posts(&self) -> u32 {
        self.state.lock().unwrap().posts
    }

    pub fn prs(&self) -> Vec<MockPr> {
        self.state.lock().unwrap().prs.clone()
    }

    /// A human retargets PR `number` to `base`.
    pub fn retarget(&self, number: u64, base: &str) {
        let mut state = self.state.lock().unwrap();
        let pr = state.prs.iter_mut().find(|p| p.number == number).unwrap();
        pr.base_ref = base.to_owned();
    }

    /// A human merges PR `number` at its current head.
    pub fn merge(&self, number: u64) {
        let mut state = self.state.lock().unwrap();
        let pr = state.prs.iter_mut().find(|p| p.number == number).unwrap();
        let head = branch_head(&self.remote, &pr.head_ref).unwrap();
        pr.open = false;
        pr.merged_head = Some(head);
    }

    fn serve(&self, conn: TcpStream) {
        let mut reader = BufReader::new(conn.try_clone().unwrap());
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).is_err() {
            return;
        }
        let mut length = 0usize;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        self.state.lock().unwrap().requests += 1;
        let mut words = request_line.split_whitespace();
        let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let base = format!("/repos/{REPO}/pulls");
        let (resource, unavailable) = {
            let state = self.state.lock().unwrap();
            let unavailable = state
                .unavailable
                .as_ref()
                .filter(|(path, _)| path == target)
                .map(|(_, hold)| hold.clone());
            (state.resources.get(target).cloned(), unavailable)
        };
        let (status, reply) = match (method, path.strip_prefix(&base)) {
            ("GET", _) if let Some(hold) = unavailable => {
                hold.pass();
                (503, json!({"message": "Service Unavailable"}))
            }
            ("GET", _) if let Some(resource) = resource => (200, resource),
            ("POST", Some("")) => match self.create(&body) {
                Some(answer) => answer,
                None => return,
            },
            ("GET", Some("")) => (200, self.list(&parse_query(query))),
            ("GET", Some(number)) => match number
                .strip_prefix('/')
                .and_then(|n| n.parse::<u64>().ok())
                .and_then(|n| self.one(n))
            {
                Some(pr) => (200, pr),
                None => (404, json!({"message": "Not Found"})),
            },
            _ => (404, json!({"message": "Not Found"})),
        };
        let text = reply.to_string();
        let mut conn = conn;
        let _ = write!(
            conn,
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
    }

    /// `None` means the response is lost (the connection stalls, then closes).
    fn create(&self, body: &[u8]) -> Option<(u16, Value)> {
        let request: Value = serde_json::from_slice(body).unwrap();
        let field = |k: &str| request[k].as_str().unwrap_or_default().to_owned();
        let (head, base, text) = (field("head"), field("base"), field("body"));
        let mode = {
            let mut state = self.state.lock().unwrap();
            state.posts += 1;
            state.mode
        };
        if branch_head(&self.remote, &head).is_none() || mode == CreateMode::Reject {
            return Some((422, json!({"message": "Validation Failed"})));
        }
        let base = if mode == CreateMode::WrongBase {
            "release".to_owned()
        } else {
            base
        };
        let copies = match mode {
            CreateMode::Normal | CreateMode::CreateThenStall | CreateMode::WrongBase => 1,
            CreateMode::CreateTwiceThenStall => 2,
            CreateMode::StallWithoutCreate | CreateMode::Reject => 0,
        };
        let mut created = None;
        for _ in 0..copies {
            let mut state = self.state.lock().unwrap();
            let number = state.prs.len() as u64 + 1;
            state.prs.push(MockPr {
                number,
                head_ref: head.clone(),
                base_ref: base.clone(),
                body: text.clone(),
                open: true,
                merged_head: None,
            });
            created = Some(number);
        }
        if matches!(mode, CreateMode::Normal | CreateMode::WrongBase) {
            return Some((201, self.one(created.unwrap()).unwrap()));
        }
        thread::sleep(STALL);
        None
    }

    fn list(&self, query: &BTreeMap<String, String>) -> Value {
        let owner = REPO.split('/').next().unwrap();
        let prs = self.prs();
        Value::Array(
            prs.iter()
                .filter(|p| {
                    query.get("head") == Some(&format!("{owner}:{}", p.head_ref))
                        && query.get("base") == Some(&p.base_ref)
                })
                .filter_map(|p| self.one(p.number))
                .collect(),
        )
    }

    fn one(&self, number: u64) -> Option<Value> {
        let pr = self.prs().into_iter().find(|p| p.number == number)?;
        let head = match &pr.merged_head {
            Some(head) => head.clone(),
            None => branch_head(&self.remote, &pr.head_ref)?,
        };
        let merged = pr.merged_head.is_some();
        Some(json!({
            "number": pr.number,
            "state": if pr.open { "open" } else { "closed" },
            "merged": merged,
            "merged_at": if merged { json!("2026-11-29T00:00:00Z") } else { Value::Null },
            "merge_commit_sha": MERGE_SHA,
            "title": "t",
            "body": pr.body,
            "head": {"ref": pr.head_ref, "sha": head},
            "base": {"ref": pr.base_ref, "sha": branch_head(&self.remote, &pr.base_ref), "repo": {"full_name": REPO}},
        }))
    }
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect()
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

/// The branch's object in the bare repository, if it exists.
pub fn branch_head(bare: &Path, branch: &str) -> Option<String> {
    let out = Command::new("/usr/bin/git")
        .arg("--git-dir")
        .arg(bare)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// A bare clone of `repo`: the remote the broker pushes to.
pub fn bare_remote(dir: &Path, repo: &Path) -> PathBuf {
    let remote = dir.join("remote.git");
    super::git(
        dir,
        &[
            "clone",
            "--quiet",
            "--bare",
            repo.to_str().unwrap(),
            remote.to_str().unwrap(),
        ],
    );
    remote
}

/// Installs an executable hook in the bare remote.
pub fn remote_hook(remote: &Path, name: &str, script: &str) {
    let path = remote.join("hooks").join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Broker settings for the fixture.
pub fn broker_config(
    home: &Path,
    remote: &Path,
    github: &MockGitHub,
    push_timeout: Duration,
    forge_timeout: Duration,
) -> BrokerConfig {
    BrokerConfig {
        home: home.to_owned(),
        git: "/usr/bin/git".into(),
        remote: Remote::new(remote.to_str().unwrap()).unwrap(),
        base_branch: BranchName::new("main").unwrap(),
        forge: ForgeConfig {
            api_base: github.url().to_owned(),
            repo: Repo::new(REPO).unwrap(),
            token: None,
            timeout: forge_timeout,
        },
        policy: CandidatePolicy::default(),
        push_timeout,
        quiescence_wait: Duration::from_secs(5),
    }
}

/// Commits `content` as `file` in the clone `work` and returns the commit.
pub fn commit(work: &Path, file: &str, content: &str) -> Oid {
    std::fs::write(work.join(file), content).unwrap();
    super::git(work, &["add", file]);
    super::git(work, &["commit", "--quiet", "-m", file]);
    let out = Command::new("/usr/bin/git")
        .arg("-C")
        .arg(work)
        .args(["rev-parse", "HEAD"])
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    Oid::parse(String::from_utf8_lossy(&out.stdout).trim()).unwrap()
}

/// The `op=` values of a broker reply such as `ok push=op-.. pr=op-..`.
pub fn reply_op(reply: &str, key: &str) -> OpId {
    let prefix = format!("{key}=");
    let value = reply
        .split_whitespace()
        .find_map(|w| w.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("no {key}= in {reply:?}"));
    OpId::new(value).unwrap()
}

pub fn remote_ref(remote: &Path, launch: &LaunchId) -> RefValue {
    match branch_head(remote, &format!("tomte/{launch}")) {
        Some(oid) => RefValue::At(Oid::parse(&oid).unwrap()),
        None => RefValue::Absent,
    }
}

/// The journal of the fixture: an engine, optionally holding one
/// `Crossing` journal write (the last durable write before an ordering
/// point) the way a wedged SQLite writer would.
#[derive(Debug)]
pub struct HeldLog {
    pub paths: Mutex<tomte_core::write_paths::WritePathSet>,
    pub engine: Mutex<Engine>,
    pub hold: Hold,
    pub after_ambiguous: Mutex<Option<Arc<Hold>>>,
    /// Which crossing write to hold: 1 is the push's, 2 the PR's.
    hold_at: Option<usize>,
    crossings: AtomicUsize,
}

impl HeldLog {
    pub fn new(engine: Engine, hold_at: Option<usize>) -> Self {
        Self {
            paths: Mutex::default(),
            engine: Mutex::new(engine),
            hold: if hold_at.is_some() {
                Hold::armed()
            } else {
                Hold::default()
            },
            hold_at,
            after_ambiguous: Mutex::default(),
            crossings: AtomicUsize::new(0),
        }
    }

    pub fn get(&self, op: &OpId) -> Intent {
        self.engine.intent(op).unwrap().unwrap()
    }

    pub fn latest(&self, key: &SerialKey) -> Option<Intent> {
        IntentLog::latest(&self.engine, key).unwrap()
    }
}

impl IntentLog for HeldLog {
    fn outside_grant(&self, launch: &LaunchId, op: &OpId) -> tomted::Result<()> {
        self.engine.outside_grant(launch, op)
    }
    fn admitted_paths(&self, _: &LaunchId) -> tomted::Result<tomted::gitbroker::BuilderScope> {
        Ok(tomted::gitbroker::BuilderScope {
            paths: self.paths.lock().unwrap().clone(),
            base: None,
        })
    }
    fn record_push_child(
        &self,
        op: &OpId,
        child: tomted::quiescence::PushChild,
    ) -> tomted::Result<()> {
        self.engine.record_push_child(op, child)
    }
    fn push_proof(&self, op: &OpId) -> tomted::Result<tomted::quiescence::PushProof> {
        self.engine.push_proof(op)
    }

    fn journal_push(&self, intent: Intent, submission: Submission) -> tomted::Result<Intent> {
        self.engine.journal_push(intent, submission)
    }

    fn journal_pr(&self, intent: Intent, push_op: &OpId) -> tomted::Result<Intent> {
        self.engine.journal_pr(intent, push_op)
    }

    fn record(&self, op: &OpId, event: &IntentEvent) -> tomted::Result<Intent> {
        if event == &IntentEvent::CrossingJournaled {
            let n = self.crossings.fetch_add(1, Ordering::SeqCst) + 1;
            if self.hold_at == Some(n) {
                // The write is held before it commits, as SQLite would.
                self.hold.pass();
            }
        }
        let result = self.engine.record(op, event)?;
        if event == &IntentEvent::AmbiguousError
            && let Some(hold) = self.after_ambiguous.lock().unwrap().take()
        {
            hold.pass();
        }
        Ok(result)
    }

    fn intent(&self, op: &OpId) -> tomted::Result<Option<Intent>> {
        self.engine.intent(op)
    }

    fn unresolved(&self) -> tomted::Result<Vec<Intent>> {
        self.engine.unresolved()
    }

    fn latest(&self, key: &SerialKey) -> tomted::Result<Option<Intent>> {
        IntentLog::latest(&self.engine, key)
    }

    fn submission(&self, push_op: &OpId) -> tomted::Result<Option<Submission>> {
        self.engine.submission(push_op)
    }

    fn submission_for_pr(&self, pr_op: &OpId) -> tomted::Result<Option<Submission>> {
        self.engine.submission_for_pr(pr_op)
    }

    fn submissions(&self, launch: &LaunchId) -> tomted::Result<Vec<Submission>> {
        self.engine.submissions(launch)
    }

    fn all_submissions(&self) -> tomted::Result<Vec<Submission>> {
        self.engine.all_submissions()
    }

    fn change(&self, push_op: &OpId) -> tomted::Result<Option<Change>> {
        IntentLog::change(&self.engine, push_op)
    }

    fn record_change(&self, push_op: &OpId, event: &ChangeEvent) -> tomted::Result<Change> {
        IntentLog::record_change(&self.engine, push_op, event)
    }
}
