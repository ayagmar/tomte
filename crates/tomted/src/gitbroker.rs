//! The Git and forge broker: the [`Dispatcher`] behind every Launch's broker
//! socket (ADR-0002 §3, ADR-0001 §4).
//!
//! A Launch submits a candidate with the verb `submit:<oid>`. The broker:
//!
//! 1. imports exactly that object from the Launch's private clone into the
//!    daemon-owned [`TrustedRepo`] and validates it against the trusted
//!    target base fetched from the remote (pre-dispatch work);
//! 2. reads the remote branch (`expected_remote_old`), journals a
//!    `RemotePush` intent, crosses the ordering point and pushes that exact
//!    object with a lease on `expected_remote_old`;
//! 3. once the push is applied, journals a separate `PrCreate` intent whose
//!    PR body carries the intent marker ([`forge::intent_marker`]), crosses
//!    the ordering point again and creates the PR.
//!
//! The pushed branch is chosen by daemon policy (`tomte/<launch>`), never by
//! the Launch. A timeout or ambiguous answer records `TimedOut` or
//! `AmbiguousError` and reconciles at once: a push from `git ls-remote` once
//! the push's process group is gone, a PR by repo + head + base + marker
//! lookup. An unchanged remote or an absent or ambiguous PR lookup stays
//! `OutcomeUnknown`; nothing is ever retried blindly.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use tomte_core::change::CandidateEvaluated;
use tomte_core::fence::{Admission, FenceRefusal};
use tomte_core::ids::{
    BranchName, LaunchId, Oid, OpId, ProbeSeq, Quiescence, RefName, Remote, Repo,
};
use tomte_core::intent::{
    Intent, IntentEvent, IntentRefusal, IntentState, IntentTarget, Observation, OwnerDecision,
    RejectionEvidence, SerialKey, SuccessEvidence, Unknown, UnknownPhase,
};

use crate::broker::{BrokerCall, Dispatcher, Gate, Reply};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::fence::{Crossed, FenceTable, GateRefusal};
use crate::forge::{self, ForgeConfig, ForgeError, GitHub};
use crate::ids;
use crate::manifest::LaunchDirs;
use crate::quiescence::OpLocks;
use crate::supervisor::{EngineJob, JournalEntry, LAUNCHES_DIR};
use crate::trusted::{self, PushExit, TrustedRepo};

/// The broker's directory inside the state home.
pub const BROKER_DIR: &str = "broker";
/// The verb prefix of a candidate submission.
pub const SUBMIT: &str = "submit:";

/// Where intents are journaled. The daemon routes every call to its single
/// writer thread ([`WriterLog`]); tests may use an engine directly.
pub trait IntentLog: Send + Sync + fmt::Debug {
    /// Journals a new intent and its first events.
    fn journal(&self, intent: Intent, events: &[IntentEvent]) -> Result<Intent>;
    /// Appends `event` to `op`.
    fn record(&self, op: &OpId, event: &IntentEvent) -> Result<Intent>;
    /// One intent.
    fn intent(&self, op: &OpId) -> Result<Option<Intent>>;
    /// Every unresolved intent.
    fn unresolved(&self) -> Result<Vec<Intent>>;
    /// The most recent intent on `key`.
    fn latest(&self, key: &SerialKey) -> Result<Option<Intent>>;
}

fn engine(mutex: &Mutex<Engine>) -> MutexGuard<'_, Engine> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl IntentLog for Mutex<Engine> {
    fn journal(&self, intent: Intent, events: &[IntentEvent]) -> Result<Intent> {
        engine(self).journal_intent(intent, events)
    }

    fn record(&self, op: &OpId, event: &IntentEvent) -> Result<Intent> {
        engine(self).record_intent(op, event)
    }

    fn intent(&self, op: &OpId) -> Result<Option<Intent>> {
        engine(self).intent(op)
    }

    fn unresolved(&self) -> Result<Vec<Intent>> {
        engine(self).unresolved_intents()
    }

    fn latest(&self, key: &SerialKey) -> Result<Option<Intent>> {
        engine(self).latest_intent(key)
    }
}

/// The daemon's journal: each call runs on the writer thread that owns the
/// engine, in order with Launch events, and waits for its answer.
#[derive(Debug, Clone)]
pub struct WriterLog(mpsc::Sender<JournalEntry>);

impl WriterLog {
    /// Sends jobs to the writer thread behind `journal`.
    pub fn new(journal: mpsc::Sender<JournalEntry>) -> Self {
        Self(journal)
    }

    fn ask<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Engine) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (answer, answered) = mpsc::channel();
        let job = EngineJob::new(move |engine| {
            let _ = answer.send(job(engine));
        });
        let stopped = || Error::Invalid("the journal writer has stopped".into());
        self.0
            .send(JournalEntry::Engine(job))
            .map_err(|_| stopped())?;
        answered.recv().map_err(|_| stopped())?
    }
}

impl IntentLog for WriterLog {
    fn journal(&self, intent: Intent, events: &[IntentEvent]) -> Result<Intent> {
        let events = events.to_vec();
        self.ask(move |e| e.journal_intent(intent, &events))
    }

    fn record(&self, op: &OpId, event: &IntentEvent) -> Result<Intent> {
        let (op, event) = (op.clone(), event.clone());
        self.ask(move |e| e.record_intent(&op, &event))
    }

    fn intent(&self, op: &OpId) -> Result<Option<Intent>> {
        let op = op.clone();
        self.ask(move |e| e.intent(&op))
    }

    fn unresolved(&self) -> Result<Vec<Intent>> {
        self.ask(|e| e.unresolved_intents())
    }

    fn latest(&self, key: &SerialKey) -> Result<Option<Intent>> {
        let key = key.clone();
        self.ask(move |e| e.latest_intent(&key))
    }
}

/// Broker settings. `remote` and `repo` are trusted configuration: the
/// remote URL pushed to and the forge repository behind it.
#[derive(Debug, Clone)]
pub struct BrokerConfig {
    /// The state home: `broker/` (trusted repository), `ops/` (quiescence
    /// locks) and `launches/` (Launch workspaces) live here.
    pub home: PathBuf,
    /// The `git` binary.
    pub git: PathBuf,
    /// The remote pushed to.
    pub remote: Remote,
    /// The PR base branch, which is also the trusted target base.
    pub base_branch: BranchName,
    /// The forge.
    pub forge: ForgeConfig,
    /// How long a push may run before it counts as timed out.
    pub push_timeout: Duration,
    /// How long reconciliation waits for a killed push to be gone.
    pub quiescence_wait: Duration,
}

/// The Git and forge broker (module docs).
#[derive(Debug)]
pub struct GitBroker {
    home: PathBuf,
    remote: Remote,
    repo: Repo,
    base_branch: BranchName,
    push_timeout: Duration,
    quiescence_wait: Duration,
    trusted: TrustedRepo,
    forge: GitHub,
    log: Arc<dyn IntentLog>,
    locks: OpLocks,
    fences: Arc<FenceTable>,
    /// Effects whose ticket was dropped unsettled, by the Launch they were
    /// listed under, so a later settlement unlists them from the fence.
    unknown: Mutex<BTreeMap<OpId, LaunchId>>,
}

/// What one dispatched effect came to.
enum Effect {
    /// The fence refused it at the ordering point.
    Refused(GateRefusal),
    /// It ran; the intent as it stands now.
    Ran(Box<Intent>),
}

impl GitBroker {
    /// Opens (or creates) the trusted repository under `config.home`.
    pub fn new(
        config: BrokerConfig,
        log: Arc<dyn IntentLog>,
        fences: Arc<FenceTable>,
    ) -> Result<Self> {
        let trusted = TrustedRepo::open(
            &config.git,
            &config.home.join(BROKER_DIR).join("trusted.git"),
            config.forge.token.clone(),
        )?;
        Ok(Self {
            locks: OpLocks::open(&config.home.join("ops"))?,
            repo: config.forge.repo.clone(),
            forge: GitHub::new(config.forge)?,
            home: config.home,
            remote: config.remote,
            base_branch: config.base_branch,
            push_timeout: config.push_timeout,
            quiescence_wait: config.quiescence_wait,
            trusted,
            log,
            fences,
            unknown: Mutex::default(),
        })
    }

    /// The trusted repository.
    pub fn trusted(&self) -> &TrustedRepo {
        &self.trusted
    }

    /// The branch daemon policy pushes `launch`'s candidates to.
    pub fn branch_for(launch: &LaunchId) -> Result<BranchName> {
        Ok(BranchName::new(format!("tomte/{launch}"))?)
    }

    fn submit(&self, gate: &Gate<'_>, candidate: &Oid) -> Result<Reply> {
        let launch = gate.launch();
        let branch = Self::branch_for(launch)?;
        let push_op = ids::new_op_id()?;
        let (head_pin, base_pin) = pins(&push_op)?;
        let work = LaunchDirs::new(&self.home.join(LAUNCHES_DIR), launch).work;
        let staging = self
            .home
            .join(BROKER_DIR)
            .join("staging")
            .join(push_op.as_str());
        let valid = self
            .trusted
            .import(&work, &staging, candidate, &head_pin)
            .and_then(|()| {
                self.trusted
                    .fetch_base(&self.remote, &self.base_branch, &base_pin)
            })
            .and_then(|base| self.trusted.validate(candidate, &base));
        if let Err(err) = valid {
            let _ = self.trusted.unpin(&head_pin);
            let _ = self.trusted.unpin(&base_pin);
            return Err(err);
        }
        let expected_remote_old = self.trusted.ls_remote(&self.remote, &branch)?;
        let push = self.journal_new(
            push_op,
            IntentTarget::RemotePush {
                remote: self.remote.clone(),
                repo: self.repo.clone(),
                branch: branch.clone(),
                expected_remote_old: expected_remote_old.clone(),
                candidate: candidate.clone(),
            },
        )?;
        let push = match self.dispatch_push(gate, &push)? {
            Effect::Refused(refusal) => return Ok(Reply::Refused(refusal)),
            Effect::Ran(push) => *push,
        };
        match push.state().outcome() {
            Some(OwnerDecision::Applied) => {}
            Some(OwnerDecision::NotApplied) => {
                return Ok(Reply::Error(format!("push={} rejected", push.op_id())));
            }
            None => {
                return Ok(Reply::Unknown(format!(
                    "push={} outcome unknown",
                    push.op_id()
                )));
            }
        }
        let pr = self.journal_new(
            ids::new_op_id()?,
            IntentTarget::PrCreate {
                repo: self.repo.clone(),
                head_branch: branch,
                base_branch: self.base_branch.clone(),
                candidate: candidate.clone(),
            },
        )?;
        let pr = match self.dispatch_pr(gate, &pr)? {
            Effect::Refused(refusal) => return Ok(Reply::Refused(refusal)),
            Effect::Ran(pr) => *pr,
        };
        let ops = format!("push={} pr={}", push.op_id(), pr.op_id());
        Ok(match (pr.state().outcome(), pr.applied_pr()) {
            (Some(OwnerDecision::Applied), Some(number)) => {
                Reply::Ok(format!("{ops} number={}", number.0))
            }
            (Some(OwnerDecision::Applied | OwnerDecision::NotApplied), _) => {
                Reply::Error(format!("{ops} not created"))
            }
            (None, _) => Reply::Unknown(format!("{ops} outcome unknown")),
        })
    }

    /// Journals a new `Pending` intent; a retry of an intent settled as not
    /// applied on the same key supersedes it.
    fn journal_new(&self, op: OpId, target: IntentTarget) -> Result<Intent> {
        let supersedes = self
            .log
            .latest(&target.serial_key())?
            .filter(|prior| prior.state().outcome() == Some(OwnerDecision::NotApplied))
            .map(|prior| prior.op_id().clone());
        self.log.journal(Intent::new(op, target, supersedes), &[])
    }

    /// The ordering point for `intent`: refused, its refusal is journaled
    /// (`FencedBeforeDispatch`); admitted, `Executing` is journaled before
    /// the effect may run.
    fn cross(&self, gate: &Gate<'_>, intent: &Intent) -> Result<Result<Crossed, GateRefusal>> {
        let op = intent.op_id();
        match gate.cross(op.clone()) {
            Err(refusal) => {
                let why = match refusal {
                    GateRefusal::Fence(fence) => fence,
                    // The token changed since the early check: this daemon
                    // no longer authorizes it.
                    GateRefusal::BadToken => FenceRefusal::NotAuthorized,
                };
                self.log
                    .record(op, &IntentEvent::Dispatch(Admission::Refused(why)))?;
                Ok(Err(refusal))
            }
            Ok(crossed) => {
                if let Err(err) = self
                    .log
                    .record(op, &IntentEvent::Dispatch(Admission::Admitted))
                {
                    // Nothing was dispatched: the intent stays `Pending`,
                    // which a restart settles as refused.
                    crossed.settled();
                    return Err(err);
                }
                Ok(Ok(crossed))
            }
        }
    }

    /// Settles the fence ticket when the intent is settled; otherwise drops
    /// it, leaving the effect listed as unknown until [`Self::reconcile`].
    fn finish(&self, launch: &LaunchId, crossed: Crossed, intent: &Intent) -> Result<()> {
        if intent.state().is_terminal() {
            crossed.settled();
            self.locks.release(intent.op_id())
        } else {
            self.unknown_ops()
                .insert(intent.op_id().clone(), launch.clone());
            drop(crossed);
            Ok(())
        }
    }

    fn unknown_ops(&self) -> MutexGuard<'_, BTreeMap<OpId, LaunchId>> {
        self.unknown.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn dispatch_push(&self, gate: &Gate<'_>, intent: &Intent) -> Result<Effect> {
        let IntentTarget::RemotePush {
            remote,
            branch,
            expected_remote_old,
            candidate,
            ..
        } = intent.target()
        else {
            return Err(Error::Invalid("not a push intent".into()));
        };
        let op = intent.op_id();
        let lock = self.locks.acquire(op)?;
        let child_stdin = lock.try_clone().map_err(|e| Error::Io {
            path: self.home.clone(),
            source: e,
        })?;
        let crossed = match self.cross(gate, intent)? {
            Err(refusal) => {
                drop((lock, child_stdin));
                self.locks.release(op)?;
                return Ok(Effect::Refused(refusal));
            }
            Ok(crossed) => crossed,
        };
        let (exit, leader) = match self.trusted.spawn_push(
            remote,
            branch,
            candidate,
            expected_remote_old,
            child_stdin,
        ) {
            Ok(child) => {
                let leader = child.id();
                (
                    trusted::wait_push(child, branch, self.push_timeout),
                    Some(leader),
                )
            }
            Err(err) => (
                PushExit::Ambiguous(format!("push not started: {err}")),
                None,
            ),
        };
        drop(lock);
        let after = match exit {
            PushExit::Applied => self.log.record(
                op,
                &IntentEvent::AuthoritativeSuccess(SuccessEvidence::PushExitedOk),
            )?,
            PushExit::Rejected(_) => self.log.record(
                op,
                &IntentEvent::AuthoritativeRejection(RejectionEvidence::RemotePushRejected),
            )?,
            PushExit::Ambiguous(_) => {
                self.log.record(op, &IntentEvent::AmbiguousError)?;
                self.reconcile_with(op, leader)?
            }
            PushExit::TimedOut => {
                self.log.record(op, &IntentEvent::TimedOut)?;
                self.reconcile_with(op, leader)?
            }
        };
        self.finish(gate.launch(), crossed, &after)?;
        Ok(Effect::Ran(Box::new(after)))
    }

    fn dispatch_pr(&self, gate: &Gate<'_>, intent: &Intent) -> Result<Effect> {
        let IntentTarget::PrCreate {
            head_branch,
            base_branch,
            candidate,
            ..
        } = intent.target()
        else {
            return Err(Error::Invalid("not a PR intent".into()));
        };
        let op = intent.op_id();
        let (title, body) = pr_text(op, intent.target())?;
        let crossed = match self.cross(gate, intent)? {
            Err(refusal) => return Ok(Effect::Refused(refusal)),
            Ok(crossed) => crossed,
        };
        let created = self
            .forge
            .create_pr(head_branch, base_branch, &title, &body);
        let after = match created {
            Ok(pr) if &pr.head == candidate => self.log.record(
                op,
                &IntentEvent::AuthoritativeSuccess(SuccessEvidence::PrCreated {
                    pr: pr.number,
                    head: pr.head,
                }),
            )?,
            // A PR with another head is not ours to credit: look it up.
            Ok(_) | Err(ForgeError::Transport(_) | ForgeError::Malformed(_)) => {
                self.log.record(op, &IntentEvent::AmbiguousError)?;
                self.reconcile(op)?
            }
            Err(ForgeError::Status(status)) => {
                let rejection =
                    IntentEvent::AuthoritativeRejection(RejectionEvidence::ForgeStatus(status));
                let current = self
                    .log
                    .intent(op)?
                    .ok_or_else(|| Error::NotFound(op.to_string()))?;
                match current.apply(&rejection) {
                    Ok(_) => self.log.record(op, &rejection)?,
                    // 5xx, 408, 429: the request may have applied.
                    Err(IntentRefusal::NotAuthoritativeRejection) | Err(_) => {
                        self.log.record(op, &IntentEvent::AmbiguousError)?;
                        self.reconcile(op)?
                    }
                }
            }
            Err(ForgeError::TimedOut) => {
                self.log.record(op, &IntentEvent::TimedOut)?;
                self.reconcile(op)?
            }
        };
        self.finish(gate.launch(), crossed, &after)?;
        Ok(Effect::Ran(Box::new(after)))
    }

    /// One reconcile probe of a broker intent in `OutcomeUnknown`: a push is observed with `git
    /// ls-remote` once its local child is quiescent, a PR by lookup. A held
    /// observation is committed at once. Settled, parked and other intents
    /// are returned unchanged.
    pub fn reconcile(&self, op: &OpId) -> Result<Intent> {
        self.reconcile_with(op, None)
    }

    fn reconcile_with(&self, op: &OpId, leader: Option<u32>) -> Result<Intent> {
        let intent = self
            .log
            .intent(op)?
            .ok_or_else(|| Error::NotFound(op.to_string()))?;
        if !probing(&intent) {
            return Ok(intent);
        }
        let observation = match intent.target() {
            IntentTarget::RemotePush { remote, branch, .. } => {
                if self.push_quiescence(op, leader)? == Quiescence::NotConfirmed {
                    return Ok(intent);
                }
                match self.trusted.ls_remote(remote, branch) {
                    Ok(value) => Observation::Ref {
                        value,
                        local_child: Quiescence::Confirmed,
                    },
                    Err(_) => Observation::ProbeFailed,
                }
            }
            IntentTarget::PrCreate {
                head_branch,
                base_branch,
                ..
            } => {
                let marker = forge::intent_marker(op, intent.target())
                    .ok_or_else(|| Error::Invalid("not a PR intent".into()))?;
                match self.forge.find_prs(head_branch, base_branch) {
                    Ok(prs) => Observation::Pr(forge::lookup(&prs, op, &marker)),
                    Err(_) => Observation::ProbeFailed,
                }
            }
            // Local task refs are reconciled by the engine.
            IntentTarget::GitRef { .. } => return Ok(intent),
        };
        let probe = ProbeSeq(intent.last_probe().0.saturating_add(1));
        self.log
            .record(op, &IntentEvent::ObservationTaken { probe, observation })?;
        let after = self.log.record(op, &IntentEvent::ObservationCommitted)?;
        if after.state().is_terminal() {
            if let Some(launch) = self.unknown_ops().remove(op) {
                self.fences.settle(&launch, op);
            }
            self.locks.release(op)?;
        }
        Ok(after)
    }

    /// The push child holds the op lock while it lives; a push this daemon
    /// timed out also had its process group killed, which must be empty.
    fn push_quiescence(&self, op: &OpId, leader: Option<u32>) -> Result<Quiescence> {
        if self.locks.probe(op, self.quiescence_wait)? == Quiescence::NotConfirmed {
            return Ok(Quiescence::NotConfirmed);
        }
        let Some(leader) = leader else {
            return Ok(Quiescence::Confirmed);
        };
        let deadline = Instant::now().checked_add(self.quiescence_wait);
        while !trusted::group_gone(leader) {
            if deadline.is_none_or(|d| Instant::now() >= d) {
                return Ok(Quiescence::NotConfirmed);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(Quiescence::Confirmed)
    }

    /// Reconciles every unresolved push and PR intent once, as at startup.
    /// Returns the intents as they stand afterwards.
    pub fn reconcile_unresolved(&self) -> Result<Vec<Intent>> {
        let mut out = Vec::new();
        for intent in self.log.unresolved()? {
            match intent.target() {
                IntentTarget::RemotePush { .. } | IntentTarget::PrCreate { .. } => {
                    out.push(self.reconcile(intent.op_id())?);
                }
                IntentTarget::GitRef { .. } => {}
            }
        }
        Ok(out)
    }

    /// The immutable evaluated candidate of a submission whose push and PR
    /// intents are applied, for the Change's `PrCreated`: the candidate, its
    /// tree and target base from the trusted repository, and a digest of the
    /// PR title and body.
    pub fn candidate_evaluated(&self, push: &OpId, pr: &OpId) -> Result<CandidateEvaluated> {
        let load = |op: &OpId| {
            self.log
                .intent(op)?
                .ok_or_else(|| Error::NotFound(op.to_string()))
        };
        let (push, pr) = (load(push)?, load(pr)?);
        let applied = |i: &Intent| i.state().outcome() == Some(OwnerDecision::Applied);
        let (
            IntentTarget::RemotePush {
                candidate, repo, ..
            },
            IntentTarget::PrCreate {
                candidate: pr_candidate,
                ..
            },
        ) = (push.target(), pr.target())
        else {
            return Err(Error::Invalid("expected a push and a PR intent".into()));
        };
        let number = pr.applied_pr().filter(|_| applied(&push) && applied(&pr));
        let Some(pr_number) = number.filter(|_| candidate == pr_candidate) else {
            return Err(Error::Invalid(format!(
                "{} and {} are not both applied for one candidate",
                push.op_id(),
                pr.op_id()
            )));
        };
        let (_, base_pin) = pins(push.op_id())?;
        let (title, body) = pr_text(pr.op_id(), pr.target())?;
        Ok(CandidateEvaluated {
            repo: repo.clone(),
            pr_number,
            pr_head_oid: candidate.clone(),
            tree_oid: self.trusted.resolve(&format!("{candidate}^{{tree}}"))?,
            target_base_oid: self.trusted.resolve(base_pin.as_str())?,
            metadata_hash: self
                .trusted
                .digest(format!("{title}\n\n{body}").as_bytes())?
                .to_string(),
        })
    }
}

impl Dispatcher for GitBroker {
    fn serve(&self, call: &BrokerCall, gate: &Gate<'_>) -> Reply {
        let Some(hex) = call.verb.strip_prefix(SUBMIT) else {
            return Reply::Error(format!("unknown verb; expected {SUBMIT}<commit>"));
        };
        let Ok(candidate) = Oid::parse(hex) else {
            return Reply::Error(format!("{SUBMIT} needs a commit object id"));
        };
        self.submit(gate, &candidate)
            .unwrap_or_else(|err| Reply::Error(err.to_string()))
    }
}

/// Whether the reconciler may probe the intent now.
fn probing(intent: &Intent) -> bool {
    match intent.state() {
        IntentState::OutcomeUnknown(Unknown { phase, .. }) => match phase {
            UnknownPhase::Probing { .. } | UnknownPhase::ParkedProbeBudget(_) => true,
            UnknownPhase::ParkedDivergence(_) => false,
        },
        // An executing intent is still answered by its dispatcher.
        IntentState::Pending
        | IntentState::Executing(_)
        | IntentState::ObservedApplied(_)
        | IntentState::ObservedNotApplied(_)
        | IntentState::ResolvedByOwner(_) => false,
    }
}

/// The trusted repository's pins for a submission: its candidate and its
/// target base.
fn pins(push: &OpId) -> Result<(RefName, RefName)> {
    Ok((
        RefName::new(format!("refs/tomte/candidates/{push}/head"))?,
        RefName::new(format!("refs/tomte/candidates/{push}/base"))?,
    ))
}

/// The PR title and body, derived only from the journaled intent so that
/// recovery and the metadata digest recompute them exactly.
fn pr_text(op: &OpId, target: &IntentTarget) -> Result<(String, String)> {
    let marker =
        forge::intent_marker(op, target).ok_or_else(|| Error::Invalid("not a PR intent".into()))?;
    let IntentTarget::PrCreate {
        head_branch,
        candidate,
        ..
    } = target
    else {
        return Err(Error::Invalid("not a PR intent".into()));
    };
    Ok((
        format!("tomte: {head_branch}"),
        format!("{marker}\n\nCandidate {candidate}, prepared by Tomte for a human to land."),
    ))
}
