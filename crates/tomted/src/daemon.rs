//! `tomted serve`: the long-running daemon (ADR-0002 §1, §4).
//!
//! ```text
//! start:  engine (writer lock, intent recovery)
//!         every open Launch gets DaemonRestarted, durably, and is adopted
//!         with a fresh, empty fence table (all old tokens denied)
//!         writer thread  <── JournalEntry channel ── supervisor
//!         stop.sock thread (memory + systemctl only)
//!         one reconciler thread per adopted Launch (scope probe by name)
//!         owner.sock on the main thread (start: register, then spawn)
//! ```
//!
//! The writer thread owns the engine and appends Launch events in the order
//! they were applied. When SQLite refuses a write (writer locked, disk
//! full) it retries; nothing else waits for it except a spawn, which needs
//! its registration to be durable first.

use std::fs::{self, Permissions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tomte_core::ids::{AttemptId, Generation, LaunchId};
use tomte_core::record::RawRecording;

use crate::config::RuntimeSettings;
use crate::control::{
    CONTROL_DIR, MAX_REQUEST, StopAnswer, TryMessage, TryRequest, error_json, owner_socket,
    status_json, stop_socket,
};
use crate::engine::{Config, Engine};
use crate::error::{Error, Result, io_at};
use crate::forge::{ForgeConfig, ForgeToken};
use crate::gitbroker::{BrokerConfig, GitBroker, WriterLog};
use crate::host::HostTools;
use crate::manifest::ResourceLimits;
use crate::reconcile::Deadlines;
use crate::store::PermitCapacity;
use crate::supervisor::{JournalEntry, LaunchSpec, Supervisor};
use crate::trusted::CandidatePolicy;
use crate::workspace;

/// Pause between attempts to append a journal entry SQLite refused.
const WRITE_RETRY: Duration = Duration::from_millis(500);

/// Daemon settings.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Opt-in loopback projection listener. Zero selects an ephemeral port.
    pub dashboard: Option<u16>,
    /// The state home: database, locks, Launch directories, control sockets.
    pub home: PathBuf,
    /// The managed repository; Launch workspaces are cloned from it.
    pub repo: PathBuf,
    /// Host tools.
    pub tools: HostTools,
    /// Restart reconciliation deadlines.
    pub deadlines: Deadlines,
    /// The Git and forge broker; without it every broker call is refused.
    pub forge: Option<ForgeSettings>,
    /// The agent runtime `try` launches; without it `try` is refused.
    pub runtime: Option<RuntimeSettings>,
    /// Class 3 raw recording of Launch output.
    pub raw_recording: RawRecording,
    /// Pause between two polls of open PRs (with a forge).
    pub observe_interval: Duration,
    /// Concurrent `heavy`/`browser` Launch scopes allowed.
    pub permits: PermitCapacity,
}

/// `tomted serve` broker flags: trusted configuration only.
#[derive(Debug, Clone)]
pub struct ForgeSettings {
    /// `--remote`: the URL candidates are pushed to.
    pub remote: String,
    /// `--forge-repo`: `owner/name` behind the remote.
    pub repo: String,
    /// `--base-branch`: the PR base and trusted target base.
    pub base_branch: String,
    /// `--forge-api`: the API base URL.
    pub api_base: String,
    /// Trusted workflow and required jobs from the owner's forge settings.
    pub draft_ci: Option<tomte_core::evidence::DraftCiPolicy>,
    pub low_risk_paths: Vec<String>,
    /// `--forge-token-file`: a file holding the API token, if any.
    pub token_file: Option<PathBuf>,
    /// `--forbid-path` (repeatable, replacing the defaults),
    /// `--max-changed-files`, `--max-diff-bytes`: the candidate rules.
    pub policy: CandidatePolicy,
}

/// Budget for one forge request.
const FORGE_TIMEOUT: Duration = Duration::from_secs(30);
/// Budget for one push.
const PUSH_TIMEOUT: Duration = Duration::from_secs(120);

fn broker_config(home: &Path, git: &Path, forge: ForgeSettings) -> Result<BrokerConfig> {
    Ok(BrokerConfig {
        home: home.to_path_buf(),
        git: git.to_path_buf(),
        remote: tomte_core::ids::Remote::new(forge.remote)?,
        base_branch: tomte_core::ids::BranchName::new(forge.base_branch)?,
        forge: ForgeConfig {
            api_base: forge.api_base,
            repo: tomte_core::ids::Repo::new(forge.repo)?,
            token: forge
                .token_file
                .as_deref()
                .map(ForgeToken::from_file)
                .transpose()?,
            timeout: FORGE_TIMEOUT,
        },
        policy: forge.policy,
        push_timeout: PUSH_TIMEOUT,
        quiescence_wait: Duration::from_secs(10),
    })
}

/// Writes one line to stderr; the daemon never writes stdout.
pub(crate) fn log(message: &str) {
    let _ = writeln!(io::stderr(), "tomted: {message}");
}

/// A started daemon: the engine on its writer thread, the supervisor, the
/// stop socket and restart reconciliation, without the owner socket yet.
/// `tomted serve` and `tomte serve` add the owner socket and the landing
/// observer ([`Daemon::serve`]); `tomte try` without a running daemon uses
/// one in-process for a single Launch ([`Daemon::try_task`]).
#[derive(Debug)]
pub struct Daemon {
    pub(crate) home: PathBuf,
    pub(crate) repo: PathBuf,
    pub(crate) sup: Arc<Supervisor>,
    pub(crate) journal: WriterLog,
    pub(crate) broker: Option<Arc<GitBroker>>,
    pub(crate) draft_ci: Option<tomte_core::evidence::DraftCiPolicy>,
    pub(crate) low_risk_paths: Vec<String>,
    pub(crate) runtime: Option<RuntimeSettings>,
    observe_interval: Duration,
    dashboard: Option<u16>,
    recovery: Option<thread::JoinHandle<()>>,
    pub(crate) scheduler: std::sync::Mutex<crate::scheduler::Scheduler>,
}

/// Runs the daemon. Returns only when startup fails.
pub fn serve(config: DaemonConfig) -> Result<()> {
    Daemon::start(config)?.serve()
}

impl Daemon {
    /// Takes the writer lock, recovers, adopts restarted Launches and binds
    /// the stop socket.
    pub fn start(config: DaemonConfig) -> Result<Self> {
        let DaemonConfig {
            dashboard,
            home,
            repo,
            tools,
            deadlines,
            forge,
            runtime,
            raw_recording,
            observe_interval,
            permits,
        } = config;
        let mut engine_config = Config::new(home.clone(), repo.clone());
        engine_config.raw_recording = raw_recording;
        engine_config.permits = permits;
        let mut engine = Engine::open(engine_config)?;
        if let Some(f) = &forge {
            engine.admission_target = Some((
                tomte_core::ids::Repo::new(&f.repo)?,
                tomte_core::ids::RefName::new(format!("refs/heads/{}", f.base_branch))?,
            ));
        }
        engine.runtime_capability = runtime.as_ref().map(|r| {
            if r.pi().is_some() {
                "runtime-pi"
            } else {
                "runtime-claude"
            }
        });
        let restarted = engine.restart_launches()?;
        let (journal, entries) = mpsc::channel();
        let git = tools.git.clone();
        let mut sup = Supervisor::new(tools, home.clone())
            .map_err(io_at(&home))?
            .with_journal(journal.clone());
        let low_risk_paths = forge
            .as_ref()
            .map(|f| f.low_risk_paths.clone())
            .unwrap_or_default();
        let draft_ci = forge.as_ref().and_then(|f| f.draft_ci.clone());
        let broker = match forge {
            Some(forge) => {
                let broker = Arc::new(GitBroker::new(
                    broker_config(&home, &git, forge)?,
                    Arc::new(WriterLog::new(journal.clone())),
                    Arc::clone(sup.fences()),
                )?);
                sup = sup.with_dispatcher(broker.clone());
                Some(broker)
            }
            None => None,
        };
        let sup = Arc::new(sup);
        let sweep = crate::pi::sweep_agent_dirs(&home.join(crate::supervisor::LAUNCHES_DIR));
        if let Some((path, err)) = sweep.failed.into_iter().next() {
            return Err(io_at(&path)(err));
        }
        thread::spawn(move || writer(engine, &entries));
        if let Some(broker) = &broker {
            // Before any Launch can submit: drop pins a crash left behind.
            match broker.sweep_pins() {
                Ok(removed) => {
                    for pin in removed {
                        log(&format!("removed orphaned candidate pin {pin}"));
                    }
                }
                Err(err) => log(&format!("broker pin sweep: {err}")),
            }
        }
        // No `try` runs yet, so a runtime credential left in a Launch's
        // socket directory belongs to a session a crash cut off.
        sweep_credentials(&home);

        // The stop socket is bound before anything a Launch could have touched;
        // restart never rebinds broker sockets. Adoption is memory only, so it
        // cannot fail on anything a Launch controls, and it completes before the
        // stop loop serves: `stop-all` never misses an adopted Launch.
        let control_dir = home.join(CONTROL_DIR);
        workspace::private_dir(&control_dir).map_err(io_at(&control_dir))?;
        let stop = bind(&stop_socket(&home))?;
        let mut adopted = Vec::new();
        for (launch, unit) in restarted {
            match sup.adopt(launch.clone(), unit) {
                Ok(()) => adopted.push(launch),
                Err(err) => log(&format!("{}: not adopted: {err}", launch.id())),
            }
        }
        {
            let sup = Arc::clone(&sup);
            thread::spawn(move || serve_stop(&stop, &sup));
        }
        let writer_log = WriterLog::new(journal);
        // Before `start` returns, so before any new Attempt can be admitted
        // (owner socket or in-process try): an Attempt with no Launch now
        // can only be one a crash cut off.
        let orphans = writer_log.ask(|e| e.close_orphan_attempts())?;
        if orphans > 0 {
            log(&format!(
                "{orphans} attempt(s) ended before their Launch registered"
            ));
        }
        let mut settling = Vec::new();
        for launch in adopted {
            if launch.state().is_terminal() {
                continue;
            }
            let sup = Arc::clone(&sup);
            settling.push(thread::spawn(move || {
                match sup.reconcile(launch.id(), deadlines) {
                    Ok(state) => log(&format!("reconciled {}: {state:?}", launch.id())),
                    Err(err) => log(&format!("reconcile {}: {err}", launch.id())),
                }
                launch.id().clone()
            }));
        }
        let recovery = {
            let (sup, broker, writer) = (Arc::clone(&sup), broker.clone(), writer_log.clone());
            thread::spawn(move || recover_sessions(&sup, broker.as_deref(), &writer, settling))
        };
        let daemon = Self {
            dashboard,
            home,
            repo,
            sup,
            journal: writer_log,
            recovery: Some(recovery),
            scheduler: Default::default(),
            low_risk_paths,
            draft_ci,
            broker,
            runtime,
            observe_interval,
        };
        // `try` may use an in-process daemon without starting the periodic
        // serve loop. Give every terminal scope its initial probe here too.
        let mut cursor = String::new();
        loop {
            let previous = cursor.clone();
            if let Err(err) = daemon.reconcile_terminal_permit(&mut cursor) {
                log(&format!("terminal scope: {err}"));
            }
            if cursor.is_empty() || cursor == previous {
                break;
            }
        }
        Ok(daemon)
    }

    /// The supervisor.
    pub fn supervisor(&self) -> &Arc<Supervisor> {
        &self.sup
    }

    /// Runs `job` on the writer thread's engine and waits for its answer.
    /// Every entry queued before it has been applied when it runs.
    pub fn ask<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Engine) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.journal.ask(job)
    }

    fn reconcile_terminal_permit(&self, cursor: &mut String) -> Result<()> {
        use crate::reconcile::ScopeProbe;
        use crate::store::PermitOp;
        let after = cursor.clone();
        let Some((launch, unit)) =
            self.ask(move |engine| engine.store().terminal_permit(&after))?
        else {
            cursor.clear();
            return Ok(());
        };
        *cursor = launch.id().to_string();
        let scope = tomte_core::schedule::ScopeId {
            launch: launch.id().clone(),
            generation: launch.generation(),
        };
        let confirmation = match self
            .sup
            .probe_terminal(launch, unit)
            .map_err(|err| Error::Invalid(err.to_string()))?
        {
            ScopeProbe::Gone => PermitOp::ConfirmGone(scope),
            ScopeProbe::Live => PermitOp::ConfirmLive(scope),
            ScopeProbe::Unidentifiable(_) => return Ok(()),
        };
        self.ask(move |engine| engine.store.confirm_terminal_permit(&confirmation))
    }

    /// Binds the owner socket, starts the landing observer, and serves
    /// owner requests until the process ends.
    pub fn serve(mut self) -> Result<()> {
        let owner = bind(&owner_socket(&self.home))?;
        let _dashboard = self
            .dashboard
            .map(|port| crate::dashboard::start(&self.home, port, self.draft_ci.clone()))
            .transpose()?;
        // Own the worker in the serving scope, not the scheduler's long-lived Arc.
        let home = self.home.clone();
        let reader = crate::telemetry::LinuxReader::default();
        let _sampler = crate::telemetry::Sampler::start(self.journal.clone(), move || {
            crate::telemetry::Reading::collect(&reader, &home)
        });
        let recovery = self.recovery.take();
        let (ready, recovered) = mpsc::channel();
        let needs_broker = self.broker.is_some();
        if let Some(broker) = self.broker.clone() {
            let journal = self.journal.clone();
            let interval = self.observe_interval.max(Duration::from_secs(1));
            let (mut cursor, mut change_cursor) = (String::new(), String::new());
            // Bounded maintenance for submissions outside a projected task.
            thread::spawn(move || {
                if recovered.recv().is_err() {
                    return;
                }
                loop {
                    thread::sleep(interval);
                    let after = cursor.clone();
                    match journal.ask(move |engine| engine.store().next_broker_unknown(&after)) {
                        Ok(Some(op)) => {
                            cursor = op.to_string();
                            if let Err(err) = broker.poll_unknown(&op) {
                                log(&format!("poll {op}: {err}"));
                            }
                        }
                        Ok(None) => cursor.clear(),
                        Err(err) => log(&format!("broker poll: {err}")),
                    }
                    let after = change_cursor.clone();
                    match journal.ask(move |engine| engine.store().next_untracked(&after)) {
                        Ok(Some(push)) => {
                            change_cursor = push.to_string();
                            if let Err(err) = broker.track_submission(&push) {
                                log(&format!("track {push}: {err}"));
                            }
                        }
                        Ok(None) => change_cursor.clear(),
                        Err(err) => log(&format!("change recovery: {err}")),
                    }
                }
            });
        }
        let daemon = Arc::new(self);
        {
            let daemon = Arc::clone(&daemon);
            thread::spawn(move || {
                if recovery.is_some_and(|job| job.join().is_err()) {
                    log("scheduler stopped: startup recovery panicked");
                    return;
                }
                if needs_broker {
                    let _ = ready.send(());
                }
                // A slow forge poll must not postpone a boot deadline.
                let timer = Arc::downgrade(&daemon);
                thread::spawn(move || {
                    while let Some(d) = timer.upgrade() {
                        let pending = d.ask(|e| {
                            use crate::telemetry::{LinuxReader, Reader};
                            let clock = || LinuxReader::default().now().ok();
                            let expired = e.store.sweep_decisions(clock)?;
                            if e.store.sweep_shift(clock)? || expired > 0 {
                                e.store.default_drains()
                            } else {
                                Ok(Vec::new())
                            }
                        });
                        match pending {
                            Ok(ids) => {
                                for id in ids {
                                    if let Err(err) = crate::scheduler::drain(&d, id) {
                                        log(&format!("shift drain: {err}"));
                                    }
                                }
                            }
                            Err(err) => log(&format!("shift deadline: {err}")),
                        }
                        drop(d);
                        thread::sleep(Duration::from_secs(1));
                    }
                });
                let mut cursor = String::new();
                loop {
                    if let Err(err) = daemon.reconcile_terminal_permit(&mut cursor) {
                        log(&format!("terminal scope: {err}"));
                    }
                    thread::sleep(daemon.observe_interval.max(Duration::from_secs(1)));
                    for line in crate::observer::tick(&daemon, crate::scheduler::Dispatch::Periodic)
                    {
                        log(&line);
                    }
                }
            });
        }
        log(&format!("serving {}", daemon.home.display()));
        for conn in owner.incoming() {
            let Ok(conn) = conn else { continue };
            let daemon = Arc::clone(&daemon);
            // A start or a try runs for as long as its Launch, so each
            // request gets its own thread.
            thread::spawn(move || {
                let _ = owner_connection(conn, &daemon);
            });
        }
        Ok(())
    }
}

/// Finishes what `try` sessions cut off by a crash left undone, once restart
/// reconciliation has settled (orphan Attempts were already closed in
/// [`Daemon::start`]): adopted `try` Launches that exited get
/// `ReportConsumed`; the broker's unresolved intents are reconciled; every
/// submission with push and PR applied gets its Change tracked; each missing
/// Launch or settled-intent capsule is sealed. Each step is idempotent and
/// repeats at every start.
fn recover_sessions(
    sup: &Supervisor,
    broker: Option<&GitBroker>,
    writer: &WriterLog,
    settling: Vec<thread::JoinHandle<LaunchId>>,
) {
    for handle in settling {
        let Ok(launch) = handle.join() else { continue };
        let id = launch.clone();
        let recovery = writer.ask(move |e| {
            if e.store().interrupted_reviewer(&id)? {
                Ok(Some(false))
            } else {
                Ok(e.store().launch_has_attempt(&id)?.then_some(true))
            }
        });
        match recovery {
            Ok(Some(valid)) => {
                if let Err(err) = sup.report_finished(&launch, valid) {
                    log(&format!("{launch}: report: {err}"));
                }
            }
            Ok(None) => {}
            Err(err) => log(&format!("{launch}: report recovery: {err}")),
        }
    }
    if let Some(broker) = broker {
        match broker.reconcile_unresolved() {
            Ok(results) => {
                for result in results {
                    match result {
                        Ok(intent) => log(&format!(
                            "reconciled {}: {}",
                            intent.op_id(),
                            intent.why().state
                        )),
                        Err(err) => log(&format!("broker reconcile: {err}")),
                    }
                }
            }
            Err(err) => log(&format!("broker reconcile: {err}")),
        }
        match broker.track_changes(None) {
            Ok(ops) => {
                for op in ops {
                    log(&format!("tracking the change of {op}"));
                }
            }
            Err(err) => log(&format!("change recovery: {err}")),
        }
    }
    match writer.ask(|e| e.seal_unsealed()) {
        Ok(subjects) => {
            for subject in subjects {
                log(&format!("sealed the capsule of {subject}"));
            }
        }
        Err(err) => log(&format!("capsule recovery: {err}")),
    }
}

/// Removes the runtime credential file from every Launch's socket
/// directory. Called at start, before any `try` runs.
fn sweep_credentials(home: &Path) {
    let launches = home.join(crate::supervisor::LAUNCHES_DIR);
    let Ok(entries) = fs::read_dir(&launches) else {
        return;
    };
    for entry in entries.flatten() {
        let key = entry.path().join("sock").join(crate::claude::API_KEY_FILE);
        match fs::remove_file(&key) {
            Ok(()) => log(&format!("removed abandoned credential {}", key.display())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => log(&format!("credential sweep {}: {err}", key.display())),
        }
    }
}

/// Messages queued for a `try` client before it is disconnected as too
/// slow.
const TRY_CLIENT_QUEUE: usize = 1024;

/// How long the stop loop waits on one client's request line or answer.
const STOP_CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

/// The stop socket's loop, on its own thread from startup: one request at a
/// time, served on this thread, so the stop path never needs a new thread
/// or anything another component holds.
fn serve_stop(listener: &UnixListener, sup: &Supervisor) {
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        let _ = conn.set_read_timeout(Some(STOP_CLIENT_TIMEOUT));
        let _ = conn.set_write_timeout(Some(STOP_CLIENT_TIMEOUT));
        let _ = answer(conn, |line| stop_request(line, sup));
    }
}

/// Binds an owner socket (`0600`), replacing the file a killed daemon left:
/// the writer lock proves no other daemon serves this home.
fn bind(path: &Path) -> Result<UnixListener> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(io_at(path)(err)),
        Ok(()) | Err(_) => {}
    }
    let listener = UnixListener::bind(path).map_err(io_at(path))?;
    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(io_at(path))?;
    Ok(listener)
}

fn answer(conn: UnixStream, handler: impl FnOnce(&str) -> Value) -> io::Result<()> {
    let mut writer = conn.try_clone()?;
    let mut line = String::new();
    BufReader::new(conn.take(MAX_REQUEST)).read_line(&mut line)?;
    let reply = handler(line.trim_end());
    writer.write_all(format!("{reply}\n").as_bytes())
}

/// The stop socket: memory and `systemctl` only, never the engine.
fn stop_request(line: &str, sup: &Supervisor) -> Value {
    let mut words = line.split_ascii_whitespace();
    match (words.next(), words.next(), words.next()) {
        (Some("stop"), Some(id), None) => match LaunchId::new(id) {
            Err(err) => error_json(Error::from(err)),
            Ok(id) => match sup.stop(&id) {
                Ok(report) => StopAnswer::reports([&report]).to_json(),
                Err(err) => error_json(err),
            },
        },
        (Some("stop-all"), None, None) => StopAnswer::reports(&sup.stop_all()).to_json(),
        (Some("status"), None, None) => {
            let launches: Vec<Value> = sup.launches().iter().map(status_json).collect();
            json!({ "launches": launches })
        }
        _ => error_json("expected `stop <launch-id>`, `stop-all` or `status`"),
    }
}

/// `start` request body.
#[derive(Debug, Deserialize)]
struct StartRequest {
    launch: String,
    attempt: String,
    generation: u64,
    command: Vec<String>,
    /// Resource permits reserved with the registration.
    #[serde(default)]
    resources: Vec<ResourceName>,
}

/// A resource class on the owner socket: `heavy` or `browser`.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ResourceName {
    Heavy,
    Browser,
}

impl From<ResourceName> for tomte_core::schedule::Resource {
    fn from(name: ResourceName) -> Self {
        match name {
            ResourceName::Heavy => Self::Heavy,
            ResourceName::Browser => Self::Browser,
        }
    }
}

/// One owner connection: `try <json>` streams its messages; any other
/// request gets one answer line.
fn owner_connection(conn: UnixStream, daemon: &Daemon) -> io::Result<()> {
    let mut writer = conn.try_clone()?;
    let mut line = String::new();
    BufReader::new(conn.take(MAX_REQUEST)).read_line(&mut line)?;
    let line = line.trim_end();
    if let Some(body) = line.strip_prefix("try ") {
        let request: TryRequest = match serde_json::from_str(body) {
            Ok(request) => request,
            Err(err) => {
                let reply = TryMessage::Error(format!("bad try request: {err}"));
                return writer.write_all(format!("{}\n", reply.to_json()).as_bytes());
            }
        };
        // The recorder never writes to the client: messages go through a
        // bounded queue to a writer thread. A client that is gone, or so
        // slow that the queue fills, is disconnected and gets nothing more;
        // the Launch and its record go on.
        let _ = writer.set_write_timeout(Some(STOP_CLIENT_TIMEOUT));
        let control = writer.try_clone()?;
        let (queue, lines) = mpsc::sync_channel::<String>(TRY_CLIENT_QUEUE);
        let forward = thread::spawn(move || {
            for line in lines {
                if writer.write_all(line.as_bytes()).is_err() {
                    break;
                }
            }
            let _ = writer.shutdown(std::net::Shutdown::Both);
        });
        let mut queue = Some(queue);
        let mut send = |message: TryMessage| {
            let line = format!("{}\n", message.to_json());
            if let Some(q) = &queue
                && q.try_send(line).is_err()
            {
                queue = None;
                let _ = control.shutdown(std::net::Shutdown::Both);
            }
        };
        let last = match daemon.try_task(&request.task, &mut send) {
            Ok(outcome) => TryMessage::Outcome(outcome),
            Err(err) => TryMessage::Error(err.to_string()),
        };
        // Recording is over: the last message may wait for room.
        if let Some(q) = queue.take() {
            let _ = q.send(format!("{}\n", last.to_json()));
        }
        let _ = forward.join();
        return Ok(());
    }
    let reply = if let Some(body) = line.strip_prefix("recover ") {
        serde_json::from_str(body)
            .map_err(|err| Error::Invalid(format!("invalid recovery request: {err}")))
            .and_then(|request| recover(daemon, request))
            .unwrap_or_else(error_json)
    } else if line == "host-sample" {
        daemon
            .ask(|e| {
                use crate::telemetry::{LinuxReader, Reader};
                Ok(json!(
                    e.host_sample(LinuxReader::default().now().ok().as_ref())
                ))
            })
            .unwrap_or_else(error_json)
    } else {
        owner_request(line, &daemon.sup, &daemon.repo)
    };
    writer.write_all(format!("{reply}\n").as_bytes())
}

fn recover(daemon: &Daemon, request: crate::control::RecoveryRequest) -> Result<Value> {
    use crate::control::RecoveryRequest;
    use tomte_core::ids::OpId;
    match request {
        RecoveryRequest::Rehearse { bounds } | RecoveryRequest::StartShift { bounds } => {
            let start = matches!(request, RecoveryRequest::StartShift { .. });
            if start
                && (daemon.draft_ci.is_none()
                    || daemon.runtime.as_ref().and_then(|r| r.pi()).is_none())
            {
                return Err(Error::Admission(
                    "unattended shift requires Pi reviewers and trusted Draft CI".into(),
                ));
            }
            let tier1 = crate::host::probe(daemon.sup.tools.clone())
                .map(drop)
                .map_err(|e| Error::Admission(e.to_string()));
            let forge = daemon
                .broker
                .as_ref()
                .ok_or_else(|| Error::Admission("no forge configured".into()))
                .and_then(|b| b.forge().auth_ready());
            daemon.ask(move |engine| {
                use crate::telemetry::{LinuxReader, Reader};
                let report = engine.rehearse(bounds, tier1, forge, &LinuxReader::default());
                if !start {
                    return Ok(report);
                }
                if report.get("pass").and_then(Value::as_bool) != Some(true) {
                    return Err(Error::Admission(format!(
                        "shift rehearsal failed: {report}"
                    )));
                }
                let id = engine
                    .store
                    .start_shift(bounds, &LinuxReader::default().now()?)?;
                Ok(serde_json::json!({"shift_id":id,"state":"running"}))
            })
        }
        RecoveryRequest::Shift { command } => daemon.ask(move |e| e.shift_command(command)),
        RecoveryRequest::Attempt { attempt, command } => {
            let id = tomte_core::ids::AttemptId::new(attempt)?;
            let key = id.clone();
            let sup = daemon.sup.clone();
            let stops = daemon.ask(move |e| e.owner_attempt(&key, command, Some(&sup)))?;
            if !stops.is_empty() {
                for launch in stops {
                    crate::scheduler::stop_owned(daemon, &launch)?;
                }
                let key = id.clone();
                daemon.ask(move |e| e.finish_drain(&key))?;
            }
            daemon.ask(move |e| Ok(crate::status::attempt_report(e.store(), id)?.to_json()))
        }
        RecoveryRequest::Finish { submission } => {
            finish_submission(daemon.broker.as_deref().ok_or_else(no_forge)?, &submission)
        }
        RecoveryRequest::Resolve { op, resolution } => {
            let op = OpId::new(op)?;
            let id = op.clone();
            let intent = if let Some(broker) = &daemon.broker
                && daemon.ask(move |engine| {
                    Ok(engine.intent(&id)?.is_some_and(|i| {
                        !matches!(i.target(), tomte_core::intent::IntentTarget::GitRef { .. })
                    }))
                })? {
                broker.resolve(&op, &resolution)?
            } else {
                daemon.ask(move |engine| engine.owner_resolve(&op, &resolution))?
            };
            Ok(crate::control::resolution_reply(&intent))
        }
    }
}

fn no_forge() -> Error {
    Error::Invalid("submission finish requires a configured forge".into())
}

fn finish_submission(broker: &GitBroker, submission: &str) -> Result<Value> {
    let pr = broker.finish_submission(&tomte_core::ids::OpId::new(submission)?)?;
    if !matches!(
        pr.state(),
        tomte_core::intent::IntentState::ObservedApplied(_)
    ) {
        return Err(Error::Admission(format!(
            "PR intent {}: {}; see `tomte why {}`",
            pr.op_id(),
            pr.why().state,
            pr.op_id()
        )));
    }
    Ok(
        json!({ "submission": submission, "op": pr.op_id().as_str(), "pr": pr.applied_pr().map(|n| n.0) }),
    )
}

/// Run only the PR broker under the single-writer lock. No Launch is started.
pub fn finish_offline(config: Config, settings: DaemonConfig, submission: &str) -> Result<Value> {
    let forge = settings.forge.ok_or_else(no_forge)?;
    let broker_config = broker_config(&config.home, &settings.tools.git, forge)?;
    let engine = Engine::open(config)?;
    let broker = GitBroker::new(
        broker_config,
        Arc::new(std::sync::Mutex::new(engine)),
        crate::fence::FenceTable::at_startup(),
    )?;
    finish_submission(&broker, submission)
}

/// The owner socket: `start <json>` registers, spawns and watches a Launch.
fn owner_request(line: &str, sup: &Supervisor, repo: &Path) -> Value {
    let Some(body) = line.strip_prefix("start ") else {
        return error_json("expected `start <json>`, `try <json>` or `recover <json>`");
    };
    let start: StartRequest = match serde_json::from_str(body) {
        Ok(start) => start,
        Err(err) => return error_json(format!("bad start request: {err}")),
    };
    let ids = LaunchId::new(start.launch).and_then(|l| Ok((l, AttemptId::new(start.attempt)?)));
    let (launch, attempt) = match ids {
        Ok(ids) => ids,
        Err(err) => return error_json(Error::from(err)),
    };
    let spec = LaunchSpec {
        launch,
        attempt,
        generation: Generation(start.generation),
        source_repo: repo.to_path_buf(),
        command: start.command.into_iter().map(Into::into).collect(),
        limits: ResourceLimits::default(),
        extras: crate::manifest::LaunchExtras::default(),
    };
    let resources = start.resources.into_iter().map(Into::into);
    let running = match sup
        .prepare(spec)
        .and_then(|prepared| prepared.with_resources(resources).spawn())
    {
        Ok(running) => running,
        Err(err) => return error_json(err),
    };
    let reply = json!({
        "started": running.launch().id().as_str(),
        "scope_unit": running.scope_unit(),
        "broker_socket": sup.broker_socket(running.launch().id()),
    });
    thread::spawn(move || {
        let id = running.launch().id().clone();
        match running.wait() {
            Ok(outcome) => log(&format!("{id} ended: {:?}", outcome.launch.state())),
            Err(err) => log(&format!("{id}: {err}")),
        }
    });
    reply
}

/// Appends journal entries in order. A write SQLite refuses for a reason
/// that may pass (busy writer, full disk) is retried; one the core refuses
/// is dropped and logged, because retrying cannot change the answer.
fn writer(mut engine: Engine, entries: &mpsc::Receiver<JournalEntry>) {
    for entry in entries {
        match entry {
            JournalEntry::Engine(job) => job.run(&mut engine),
            JournalEntry::Register {
                launch,
                scope_unit,
                manifest,
                resources,
                artifact_role,
                durable,
            } => {
                let result = engine
                    .register_launch(&launch, &scope_unit, &manifest, &resources, artifact_role)
                    .map_err(|err| err.to_string());
                let fresh = result.is_ok();
                // Only this registration is abandoned: a failed one (such
                // as a duplicate of an existing Launch) wrote nothing here.
                if durable.send(result).is_err() && fresh {
                    abandon_registration(&mut engine, &launch);
                }
            }
            JournalEntry::Event { launch, event } => {
                retry(&format!("{launch} {event:?}"), || {
                    engine.record_launch_event(&launch, event).map(|_| ())
                });
            }
            JournalEntry::ScopeGone { scope } => {
                let what = format!("{} {} gone", scope.launch, scope.generation);
                retry(&what, || engine.confirm_scope_gone(scope.clone()));
            }
        }
    }
}

/// The spawn stopped waiting before this writer committed its
/// registration, so it never inserted the Launch where a stop could reach
/// it and never started a launcher: the scope is known absent. End the
/// `Preparing` Launch and release its permit, so neither an orphan Launch
/// nor its reservation outlives the refused spawn.
fn abandon_registration(engine: &mut Engine, launch: &tomte_core::launch::Launch) {
    use tomte_core::launch::LaunchEvent;
    let id = launch.id().clone();
    log(&format!(
        "{id}: registration committed after its spawn gave up"
    ));
    retry(&format!("{id} abandoned"), || {
        engine
            .record_launch_event(&id, LaunchEvent::SetupTimeout)
            .map(|_| ())
    });
    let scope = tomte_core::schedule::ScopeId {
        launch: id.clone(),
        generation: launch.generation(),
    };
    retry(&format!("{id} gone"), || {
        engine.confirm_scope_gone(scope.clone())
    });
}

/// Runs `write` until SQLite takes it. A refusal retrying cannot change
/// (`Admission`, `NotFound`) is dropped and logged.
fn retry(what: &str, mut write: impl FnMut() -> Result<()>) {
    let mut attempts = 0u64;
    loop {
        match write() {
            Ok(()) => break,
            Err(err @ (Error::Admission(_) | Error::NotFound(_))) => {
                log(&format!("journal dropped {what}: {err}"));
                break;
            }
            Err(err) => {
                if attempts.is_multiple_of(20) {
                    log(&format!("journal retrying {what}: {err}"));
                }
                attempts = attempts.saturating_add(1);
                thread::sleep(WRITE_RETRY);
            }
        }
    }
}

/// `tomted serve` arguments: `--home H --repo R [--tool name=path]...
/// [--scope-probe-deadline-ms N] [--reauthorization-deadline-ms N]
/// [--heavy-permits N] [--browser-permits N]
/// [--remote URL --forge-repo OWNER/NAME [--base-branch B] [--forge-api URL]
/// [--forge-token-file F] [--forbid-path P]... [--max-changed-files N]
/// [--max-diff-bytes N]]`.
pub fn parse_args(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    helper: PathBuf,
) -> std::result::Result<DaemonConfig, String> {
    let mut home = None;
    let mut repo = None;
    let mut tools = HostTools::system(helper);
    let mut deadlines = Deadlines::default();
    let (mut remote, mut forge_repo, mut token_file) = (None, None, None);
    let mut base_branch = "main".to_owned();
    let mut api_base = "https://api.github.com".to_owned();
    let mut policy = CandidatePolicy::default();
    let mut forbidden: Option<Vec<String>> = None;
    let mut permits = PermitCapacity::DEFAULT;
    let mut dashboard = None;
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        let flag = arg.to_str().ok_or("non-UTF-8 flag")?.to_owned();
        if flag == "--dashboard" {
            dashboard = Some(
                if args
                    .peek()
                    .is_some_and(|s| !s.as_encoded_bytes().starts_with(b"--"))
                {
                    utf8(args.next().ok_or("missing dashboard port")?)?
                        .parse()
                        .map_err(|_| "invalid dashboard port")?
                } else {
                    crate::dashboard::DEFAULT_PORT
                },
            );
            continue;
        }
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        let ms = |v: std::ffi::OsString| {
            v.to_str()
                .and_then(|s| s.parse().ok())
                .map(Duration::from_millis)
                .ok_or(format!("{flag} needs milliseconds"))
        };
        match flag.as_str() {
            "--home" => home = Some(PathBuf::from(value()?)),
            "--repo" => repo = Some(PathBuf::from(value()?)),
            "--scope-probe-deadline-ms" => deadlines.scope_probe = ms(value()?)?,
            "--reauthorization-deadline-ms" => deadlines.reauthorization = ms(value()?)?,
            "--remote" => remote = Some(utf8(value()?)?),
            "--forge-repo" => forge_repo = Some(utf8(value()?)?),
            "--base-branch" => base_branch = utf8(value()?)?,
            "--forge-api" => api_base = utf8(value()?)?,
            "--forge-token-file" => token_file = Some(PathBuf::from(value()?)),
            "--forbid-path" => forbidden.get_or_insert_default().push(utf8(value()?)?),
            "--heavy-permits" | "--browser-permits" => {
                let n = value()?
                    .to_str()
                    .and_then(|s| s.parse().ok())
                    .ok_or(format!("{flag} needs a number"))?;
                if flag == "--heavy-permits" {
                    permits.heavy = n;
                } else {
                    permits.browser = n;
                }
            }
            "--max-changed-files" | "--max-diff-bytes" => {
                let n = value()?
                    .to_str()
                    .and_then(|s| s.parse().ok())
                    .ok_or(format!("{flag} needs a number"))?;
                if flag == "--max-changed-files" {
                    policy.max_changed_files = n;
                } else {
                    policy.max_diff_bytes = n;
                }
            }
            "--tool" => {
                let spec = value()?;
                let spec = spec.to_str().ok_or("non-UTF-8 --tool")?;
                let (name, path) = spec.split_once('=').ok_or("--tool needs name=path")?;
                let path = PathBuf::from(path);
                match name {
                    "bwrap" => tools.bwrap = path,
                    "systemd-run" => tools.systemd_run = path,
                    "systemctl" => tools.systemctl = path,
                    "setsid" => tools.setsid = path,
                    "git" => tools.git = path,
                    other => return Err(format!("unknown tool {other}")),
                }
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if let Some(forbidden) = forbidden {
        policy.forbidden_paths = forbidden;
    }
    let forge = match (remote, forge_repo) {
        (Some(remote), Some(repo)) => Some(ForgeSettings {
            remote,
            repo,
            base_branch,
            api_base,
            token_file,
            draft_ci: None,
            low_risk_paths: Vec::new(),
            policy,
        }),
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => {
            return Err("--remote and --forge-repo go together".into());
        }
    };
    Ok(DaemonConfig {
        dashboard,
        home: home.ok_or("--home is required")?,
        repo: repo.ok_or("--repo is required")?,
        tools,
        deadlines,
        forge,
        runtime: None,
        raw_recording: RawRecording::Disabled,
        observe_interval: Duration::from_secs(crate::config::OBSERVE_INTERVAL_SECS),
        permits,
    })
}

fn utf8(value: std::ffi::OsString) -> std::result::Result<String, String> {
    value
        .into_string()
        .map_err(|_| "non-UTF-8 value".to_owned())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::process::Command;

    use tomte_core::launch::{FailureReason, Launch, LaunchState};
    use tomte_core::schedule::{Occupancy, Resource, ScopeId};

    use super::*;

    fn engine(dir: &Path) -> Engine {
        let repo = dir.join("repo");
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let init = Command::new("git")
            .args(["init", "--quiet"])
            .arg(&repo)
            .status()
            .unwrap();
        assert!(init.success());
        Engine::open(Config::new(home, repo)).unwrap()
    }

    #[test]
    fn stalled_sensor_does_not_occupy_writer_and_sampler_drop_joins() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        let (tx, rx) = mpsc::channel();
        let journal = WriterLog::new(tx);
        let writer_thread = thread::spawn(move || writer(engine, &rx));
        let (started, entered) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let sampler = crate::telemetry::Sampler::start(journal.clone(), move || {
            started.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(3)).unwrap();
            Err(Error::Invalid("test sensor unavailable".into()))
        });
        entered.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(
            journal
                .ask(|e| Ok(e.store().active_cordons()?.is_empty()))
                .unwrap()
        );
        release.send(()).unwrap();
        drop(sampler);
        assert_eq!(entered.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        drop(journal);
        writer_thread.join().unwrap();
    }

    #[test]
    fn sampler_drop_does_not_wait_for_a_stalled_read_or_pin_the_writer() {
        let (tx, jobs) = mpsc::channel();
        let (release, blocked) = mpsc::channel::<()>();
        let (started, entered) = mpsc::channel();
        let sampler = crate::telemetry::Sampler::start(WriterLog::new(tx), move || {
            started.send(()).unwrap();
            let _ = blocked.recv();
            Err(Error::Invalid("read returned after shutdown".into()))
        });
        entered.recv_timeout(Duration::from_secs(3)).unwrap();
        let (done, dropped) = mpsc::channel();
        let shutdown = thread::spawn(move || {
            drop(sampler);
            let _ = done.send(());
        });
        let prompt = dropped.recv_timeout(Duration::from_secs(1));
        let writer_released = matches!(jobs.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        drop(release);
        drop(jobs);
        shutdown.join().unwrap();
        assert!(prompt.is_ok(), "shutdown waited for kernel I/O");
        assert!(writer_released, "stalled sensor kept the journal alive");
        assert_eq!(
            entered.recv_timeout(Duration::from_secs(1)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    /// Exercise the owner socket and journal writer with only the OS scope
    /// probe faked. A clean reply requires both fence revocation and reap.
    #[test]
    fn owner_socket_drains_live_scope_despite_earlier_launch_with_confirmed_absence() {
        use std::os::unix::fs::PermissionsExt;
        use tomte_core::{
            attempt::{AttemptEvent, AttemptState},
            launch::LaunchEvent,
        };
        let dir = tempfile::tempdir().unwrap();
        drop(engine(dir.path()));
        let systemctl = dir.path().join("systemctl");
        fs::write(
            &systemctl,
            "#!/bin/sh\nprintf 'LoadState=not-found\\nActiveState=inactive\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o700)).unwrap();
        let mut cfg = parse_args(
            [
                "--home".into(),
                dir.path().join("home").into(),
                "--repo".into(),
                dir.path().join("repo").into(),
            ],
            dir.path().join("helper"),
        )
        .unwrap();
        cfg.tools.systemctl = systemctl;
        let daemon = Arc::new(Daemon::start(cfg).unwrap());
        let l = launch("owner-stop");
        let unit = daemon.sup.scope_unit(l.id());
        let key = l.clone();
        let name = unit.clone();
        let live = daemon
            .ask(move |e| {
                e.store.insert_attempt(key.attempt(), "task", 1)?;
                e.store.set_attempt_budget(key.attempt(), 3, 1, 1)?;
                let old =
                    Launch::registered(LaunchId::new("old")?, key.attempt().clone(), Generation(1));
                e.store.register_launch(&old, "old.scope", "[]", 1)?;
                for event in [
                    LaunchEvent::ScopeSpawned,
                    LaunchEvent::StopRequested,
                    LaunchEvent::ReapDeadlineExpired,
                ] {
                    e.record_launch_event(old.id(), event)?;
                }
                e.confirm_scope_gone(scope(&old))?;
                e.store.register_launch(&key, &name, "[]", 2)?;
                e.record_launch_event(key.id(), LaunchEvent::ScopeSpawned)
            })
            .unwrap();
        daemon.sup.adopt(live, unit).unwrap();
        daemon
            .sup
            .fences()
            .authorize(l.id(), l.generation())
            .unwrap();
        let (client, server) = UnixStream::pair().unwrap();
        let d = daemon.clone();
        let handler = thread::spawn(move || owner_connection(server, &d));
        let answer=crate::control::request_on(client,r#"recover {"action":"attempt","attempt":"att-owner-stop","command":{"operation":"park","reason":"pause"}}"#).unwrap();
        handler.join().unwrap().unwrap();
        assert_eq!(answer["state"], "Parked", "{answer}");
        assert!(matches!(
            daemon.sup.fences().rule().entry(l.id()),
            Some(tomte_core::fence::FenceEntry::Fenced(_))
        ));
        daemon
            .ask(move |e| {
                assert!(e.launch(l.id())?.unwrap().state().is_terminal());
                assert!(
                    e.store
                        .attempt_records(l.attempt())?
                        .iter()
                        .any(|r| matches!(
                            r,
                            crate::store::AttemptRecord::Lifecycle {
                                event: AttemptEvent::OwnerParked,
                                state: AttemptState::DrainingLaunch(_),
                                ..
                            }
                        ))
                );
                Ok(())
            })
            .unwrap();
    }

    fn reopen(dir: &Path) -> Engine {
        Engine::open(Config::new(dir.join("home"), dir.join("repo"))).unwrap()
    }

    fn launch(id: &str) -> Launch {
        Launch::registered(
            LaunchId::new(id).unwrap(),
            AttemptId::new(format!("att-{id}")).unwrap(),
            Generation(3),
        )
    }

    fn scope(l: &Launch) -> ScopeId {
        ScopeId {
            launch: l.id().clone(),
            generation: l.generation(),
        }
    }

    /// A registration the writer commits after its spawn gave up: the
    /// spawn's receiver is gone, as it is once `REGISTRATION_TIMEOUT`
    /// expired. `waiting` instead keeps a spawn receiving the answer.
    fn register(launch: &Launch, waiting: bool) -> (JournalEntry, Option<thread::JoinHandle<()>>) {
        let (durable, done) = mpsc::sync_channel(0);
        let receiver = if waiting {
            Some(thread::spawn(move || {
                assert_eq!(done.recv().unwrap(), Ok(()));
            }))
        } else {
            drop(done);
            None
        };
        let entry = JournalEntry::Register {
            launch: launch.clone(),
            scope_unit: format!("u-{}", launch.id()),
            manifest: Vec::new(),
            resources: [Resource::Heavy].into(),
            artifact_role: None,
            durable,
        };
        (entry, receiver)
    }

    fn run_writer(engine: Engine, entries: Vec<JournalEntry>) {
        let (tx, rx) = mpsc::channel();
        for entry in entries {
            tx.send(entry).unwrap();
        }
        drop(tx);
        writer(engine, &rx);
    }

    /// Catches a late registration commit that leaves a durable `Preparing`
    /// Launch holding its heavy permit after the spawn was already refused
    /// (an orphan only a restart would clear), and an abandonment that
    /// ends a different, existing registration of the same Launch id: the
    /// abandoned Launch is `Failed(SetupTimeout)` with its permit `gone`
    /// and the next heavy Launch is admitted at capacity 1; a duplicate
    /// registration whose spawn also gave up leaves the original untouched;
    /// a spawn that took the answer keeps its registration.
    #[test]
    fn late_registration_commit_is_abandoned_without_touching_others() {
        let dir = tempfile::tempdir().unwrap();
        let (late, kept, next) = (launch("late"), launch("kept"), launch("next"));

        let (late_entry, _) = register(&late, false);
        let (kept_entry, receiver) = register(&kept, true);
        run_writer(engine(dir.path()), vec![late_entry, kept_entry]);
        receiver.unwrap().join().unwrap();

        let mut engine = reopen(dir.path());
        assert_eq!(
            engine.launch(late.id()).unwrap().unwrap().state(),
            LaunchState::Failed(FailureReason::SetupTimeout)
        );
        let permits = engine
            .store()
            .permits(crate::store::PermitCapacity::DEFAULT)
            .unwrap();
        assert_eq!(permits.occupancy(&scope(&late)), Some(Occupancy::Gone));
        assert_eq!(permits.reservation(&scope(&late)), None);
        assert_eq!(
            engine.launch(kept.id()).unwrap().unwrap().state(),
            LaunchState::Preparing
        );
        assert!(permits.reservation(&scope(&kept)).is_some());
        // `kept` holds the only heavy permit; `late` released its own.
        let heavy: BTreeSet<Resource> = [Resource::Heavy].into();
        assert!(matches!(
            engine.register_launch(&next, "u-next", &[], &heavy, None),
            Err(Error::Admission(_))
        ));
        drop(engine);

        // A duplicate of `kept` fails to register; its spawn is gone too.
        let (duplicate, _) = register(&kept, false);
        run_writer(reopen(dir.path()), vec![duplicate]);
        let engine = reopen(dir.path());
        assert_eq!(
            engine.launch(kept.id()).unwrap().unwrap().state(),
            LaunchState::Preparing
        );
        let permits = engine
            .store()
            .permits(crate::store::PermitCapacity::DEFAULT)
            .unwrap();
        assert!(permits.reservation(&scope(&kept)).is_some());
    }
}
