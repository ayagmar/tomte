//! The Git and forge broker: the [`Dispatcher`] behind every Launch's broker
//! socket (ADR-0002 §3, ADR-0001 §4).
//!
//! A Launch submits a candidate with the verb `submit:<oid>`. The broker:
//!
//! 1. imports exactly that object from the Launch's private clone into the
//!    daemon-owned [`TrustedRepo`] and validates it against the trusted
//!    target base and the [`CandidatePolicy`] (pre-dispatch work);
//! 2. requires the Launch's branch to be absent on the remote, journals a
//!    `RemotePush` intent with its [`Submission`] in one transaction, and
//!    pushes that exact object with a lease on the branch's absence;
//! 3. once the push is applied, journals a separate `PrCreate` intent whose
//!    PR body carries the intent marker ([`forge::intent_marker`]), and
//!    creates the PR.
//!
//! Each effect is journaled `Crossing` before its ordering point and starts
//! right after it with no durable write in between, so a stop that lands
//! during any journal wait refuses the effect (ADR-0002 §4).
//!
//! The pushed branch is chosen by daemon policy (`tomte/<launch>`), never by
//! the Launch, and a Launch prepares one candidate. A timeout or ambiguous
//! answer records `TimedOut` or `AmbiguousError` and reconciles at once: a
//! push from `git ls-remote` once the push's process group is gone, a PR by
//! repo + head + base + marker lookup. An unchanged remote or an absent or
//! ambiguous PR lookup stays `OutcomeUnknown`; nothing is ever retried
//! blindly. Recovery talks only to the remote and repository the intent
//! journaled.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use tomte_core::change::{CandidateEvaluated, Change, ChangeEvent};
use tomte_core::fence::{Admission, FenceRefusal};
use tomte_core::ids::{
    BranchName, LaunchId, Oid, OpId, ProbeSeq, Quiescence, RefName, RefValue, Remote, Repo,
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
use crate::store::Submission;
use crate::supervisor::{EngineJob, JournalEntry, LAUNCHES_DIR};
use crate::trusted::{self, CandidatePolicy, PushExit, TrustedRepo};

/// The broker's directory inside the state home.
pub const BROKER_DIR: &str = "broker";
/// The verb prefix of a candidate submission.
pub const SUBMIT: &str = "submit:";

/// Where intents and submissions are journaled. The daemon routes every
/// call to its single writer thread ([`WriterLog`]); tests may use an engine
/// directly.
pub trait IntentLog: Send + Sync + fmt::Debug {
    /// Journals a new `Pending` push intent with its submission, atomically.
    fn journal_push(&self, intent: Intent, submission: Submission) -> Result<Intent>;
    /// Journals a new `Pending` PR intent linked to the submission of
    /// `push_op`, atomically.
    fn journal_pr(&self, intent: Intent, push_op: &OpId) -> Result<Intent>;
    /// Appends `event` to `op`.
    fn record(&self, op: &OpId, event: &IntentEvent) -> Result<Intent>;
    /// One intent.
    fn intent(&self, op: &OpId) -> Result<Option<Intent>>;
    /// Every unresolved intent.
    fn unresolved(&self) -> Result<Vec<Intent>>;
    /// The most recent intent on `key`.
    fn latest(&self, key: &SerialKey) -> Result<Option<Intent>>;
    /// The submission behind the push intent `push_op`.
    fn submission(&self, push_op: &OpId) -> Result<Option<Submission>>;
    /// The submission the PR intent `pr_op` is linked to.
    fn submission_for_pr(&self, pr_op: &OpId) -> Result<Option<Submission>>;
    /// `launch`'s submissions, newest first.
    fn submissions(&self, launch: &LaunchId) -> Result<Vec<Submission>>;
    /// Every submission, oldest first.
    fn all_submissions(&self) -> Result<Vec<Submission>>;
    /// The Change of the submission `push_op`, if one is recorded.
    fn change(&self, push_op: &OpId) -> Result<Option<Change>>;
    /// Appends a Change event for the submission `push_op`.
    fn record_change(&self, push_op: &OpId, event: &ChangeEvent) -> Result<Change>;
}

fn engine(mutex: &Mutex<Engine>) -> MutexGuard<'_, Engine> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl IntentLog for Mutex<Engine> {
    fn journal_push(&self, intent: Intent, submission: Submission) -> Result<Intent> {
        engine(self).journal_push(intent, &submission)
    }

    fn journal_pr(&self, intent: Intent, push_op: &OpId) -> Result<Intent> {
        engine(self).journal_pr(intent, push_op)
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

    fn submission(&self, push_op: &OpId) -> Result<Option<Submission>> {
        engine(self).submission(push_op)
    }

    fn submission_for_pr(&self, pr_op: &OpId) -> Result<Option<Submission>> {
        engine(self).submission_for_pr(pr_op)
    }

    fn submissions(&self, launch: &LaunchId) -> Result<Vec<Submission>> {
        engine(self).submissions(launch)
    }

    fn all_submissions(&self) -> Result<Vec<Submission>> {
        engine(self).store().all_submissions()
    }

    fn change(&self, push_op: &OpId) -> Result<Option<Change>> {
        engine(self).store().change(push_op)
    }

    fn record_change(&self, push_op: &OpId, event: &ChangeEvent) -> Result<Change> {
        engine(self).record_change(push_op, event)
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

    /// Runs `job` on the writer thread and waits for its answer.
    pub fn ask<T: Send + 'static>(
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
    fn journal_push(&self, intent: Intent, submission: Submission) -> Result<Intent> {
        self.ask(move |e| e.journal_push(intent, &submission))
    }

    fn journal_pr(&self, intent: Intent, push_op: &OpId) -> Result<Intent> {
        let push_op = push_op.clone();
        self.ask(move |e| e.journal_pr(intent, &push_op))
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

    fn submission(&self, push_op: &OpId) -> Result<Option<Submission>> {
        let op = push_op.clone();
        self.ask(move |e| e.submission(&op))
    }

    fn submission_for_pr(&self, pr_op: &OpId) -> Result<Option<Submission>> {
        let op = pr_op.clone();
        self.ask(move |e| e.submission_for_pr(&op))
    }

    fn submissions(&self, launch: &LaunchId) -> Result<Vec<Submission>> {
        let launch = launch.clone();
        self.ask(move |e| e.submissions(&launch))
    }

    fn all_submissions(&self) -> Result<Vec<Submission>> {
        self.ask(|e| e.store().all_submissions())
    }

    fn change(&self, push_op: &OpId) -> Result<Option<Change>> {
        let op = push_op.clone();
        self.ask(move |e| e.store().change(&op))
    }

    fn record_change(&self, push_op: &OpId, event: &ChangeEvent) -> Result<Change> {
        let (op, event) = (push_op.clone(), event.clone());
        self.ask(move |e| e.record_change(&op, &event))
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
    /// The path and size rules a candidate must meet.
    pub policy: CandidatePolicy,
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
    policy: CandidatePolicy,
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

/// The step of a submission that failed for a reason inside the daemon. The
/// Launch is answered with the code only; the detail goes to the daemon log.
#[derive(Debug, Clone, Copy)]
enum Step {
    Import,
    FetchBase,
    Validate,
    ReadRemote,
    Journal,
    Push,
    Pr,
}

impl Step {
    fn code(self) -> &'static str {
        match self {
            Self::Import => "import-failed",
            Self::FetchBase => "base-unavailable",
            Self::Validate => "validation-failed",
            Self::ReadRemote => "remote-unavailable",
            Self::Journal => "journal-failed",
            Self::Push => "push-failed",
            Self::Pr => "pr-failed",
        }
    }
}

/// A submission that ended before its answer, by an internal failure.
struct Failed(Step, Error);

trait At<T> {
    fn at(self, step: Step) -> std::result::Result<T, Failed>;
}

impl<T> At<T> for Result<T> {
    fn at(self, step: Step) -> std::result::Result<T, Failed> {
        self.map_err(|err| Failed(step, err))
    }
}

/// Where the Launch's earlier submissions leave a new one.
enum Prior {
    /// None was pushed: the branch must be absent.
    Nothing,
    /// One push is not settled yet.
    Unresolved(OpId),
    /// This submission was pushed.
    Pushed(Submission),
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
            &config.remote,
            config.forge.token.clone(),
        )?;
        Ok(Self {
            locks: OpLocks::open(&config.home.join("ops"))?,
            repo: config.forge.repo.clone(),
            forge: GitHub::new(config.forge)?,
            home: config.home,
            remote: config.remote,
            base_branch: config.base_branch,
            policy: config.policy,
            push_timeout: config.push_timeout,
            quiescence_wait: config.quiescence_wait,
            trusted,
            log,
            fences,
            unknown: Mutex::default(),
        })
    }

    /// The forge client.
    pub fn forge(&self) -> &GitHub {
        &self.forge
    }

    /// The trusted repository.
    pub fn trusted(&self) -> &TrustedRepo {
        &self.trusted
    }

    /// The branch daemon policy pushes `launch`'s candidates to.
    pub fn branch_for(launch: &LaunchId) -> Result<BranchName> {
        Ok(BranchName::new(format!("tomte/{launch}"))?)
    }

    fn submit(&self, gate: &Gate<'_>, candidate: &Oid) -> std::result::Result<Reply, Failed> {
        let launch = gate.launch();
        match self.prior(launch).at(Step::Journal)? {
            Prior::Nothing => {}
            Prior::Unresolved(op) => {
                return Ok(Reply::Unknown(format!("push={op} outcome unknown")));
            }
            // The same candidate again resumes at the PR step, so an applied
            // push whose PR was never created is not stranded.
            Prior::Pushed(submission) if &submission.candidate == candidate => {
                return self.open_pr(gate, &submission);
            }
            Prior::Pushed(_) => return Ok(Reply::Error("candidate-already-submitted".into())),
        }
        let branch = Self::branch_for(launch).at(Step::Validate)?;
        let push_op = ids::new_op_id().at(Step::Journal)?;
        let (head_pin, base_pin) = pins(&push_op).at(Step::Journal)?;
        let prepared = self.prepare(launch, &push_op, candidate, &head_pin, &base_pin, &branch);
        // The submission row keeps the base; only the candidate object must
        // stay pinned until it is pushed.
        let _ = self.trusted.unpin(&base_pin);
        let submission = match prepared {
            Ok(Ok(submission)) => submission,
            Ok(Err(code)) => {
                let _ = self.trusted.unpin(&head_pin);
                return Ok(Reply::Error(code.into()));
            }
            Err(failed) => {
                let _ = self.trusted.unpin(&head_pin);
                return Err(failed);
            }
        };
        let intent = Intent::new(
            push_op,
            IntentTarget::RemotePush {
                remote: self.remote.clone(),
                repo: self.repo.clone(),
                branch,
                expected_remote_old: RefValue::Absent,
                candidate: candidate.clone(),
            },
            None,
        );
        let push = match self.log.journal_push(intent, submission.clone()) {
            Ok(push) => push,
            Err(err) => {
                let _ = self.trusted.unpin(&head_pin);
                return Err(Failed(Step::Journal, err));
            }
        };
        let push = match self.dispatch_push(gate, &push).at(Step::Push)? {
            Effect::Refused(refusal) => return Ok(Reply::Refused(refusal)),
            Effect::Ran(push) => *push,
        };
        match push.state().outcome() {
            Some(OwnerDecision::Applied) => self.open_pr(gate, &submission),
            Some(OwnerDecision::NotApplied) => {
                Ok(Reply::Error(format!("push={} rejected", push.op_id())))
            }
            None => Ok(Reply::Unknown(format!(
                "push={} outcome unknown",
                push.op_id()
            ))),
        }
    }

    /// The Launch's latest submission that was not settled as not pushed.
    fn prior(&self, launch: &LaunchId) -> Result<Prior> {
        for submission in self.log.submissions(launch)? {
            let push = self
                .log
                .intent(&submission.push_op)?
                .ok_or_else(|| Error::NotFound(submission.push_op.to_string()))?;
            match push.state().outcome() {
                None => return Ok(Prior::Unresolved(submission.push_op)),
                Some(OwnerDecision::Applied) => return Ok(Prior::Pushed(submission)),
                Some(OwnerDecision::NotApplied) => {}
            }
        }
        Ok(Prior::Nothing)
    }

    /// Pre-dispatch work: import and pin the candidate, fetch and pin the
    /// trusted base, validate, and require the Launch's branch to be absent
    /// on the remote. The inner error is the code the Launch is answered.
    fn prepare(
        &self,
        launch: &LaunchId,
        push_op: &OpId,
        candidate: &Oid,
        head_pin: &RefName,
        base_pin: &RefName,
        branch: &BranchName,
    ) -> std::result::Result<std::result::Result<Submission, &'static str>, Failed> {
        let work = LaunchDirs::new(&self.home.join(LAUNCHES_DIR), launch).work;
        let staging = self
            .home
            .join(BROKER_DIR)
            .join("staging")
            .join(push_op.as_str());
        self.trusted
            .import(&work, &staging, candidate, head_pin)
            .at(Step::Import)?;
        let base = self
            .trusted
            .fetch_base(&self.remote, &self.base_branch, base_pin)
            .at(Step::FetchBase)?;
        let valid = match self
            .trusted
            .validate(candidate, &base, &self.policy)
            .at(Step::Validate)?
        {
            Ok(valid) => valid,
            Err(rejection) => return Ok(Err(rejection.code())),
        };
        // Never lease over a ref this broker did not create: a branch that
        // exists already is someone else's.
        if self
            .trusted
            .ls_remote(&self.remote, branch)
            .at(Step::ReadRemote)?
            != RefValue::Absent
        {
            return Ok(Err("branch-exists"));
        }
        Ok(Ok(Submission {
            push_op: push_op.clone(),
            launch: launch.clone(),
            candidate: valid.commit,
            tree: valid.tree,
            target_ref: target_ref(&self.base_branch).at(Step::Validate)?,
            target_base: valid.base,
            forge_origin: self.forge.origin().at(Step::Validate)?,
            pr_op: None,
        }))
    }

    /// The PR step of a pushed submission: answers from its PR intent when
    /// one is applied or unresolved; otherwise journals a new one
    /// (superseding a PR intent settled as not applied) and creates it.
    fn open_pr(
        &self,
        gate: &Gate<'_>,
        submission: &Submission,
    ) -> std::result::Result<Reply, Failed> {
        let push = &submission.push_op;
        // The PR goes where the submission was validated for, or nowhere.
        let origin = self.forge.origin().at(Step::Pr)?;
        let target = target_ref(&self.base_branch).at(Step::Pr)?;
        if submission.forge_origin != origin || submission.target_ref != target {
            return Ok(Reply::Error("submission-target-changed".into()));
        }
        let mut supersedes = None;
        if let Some(pr_op) = &submission.pr_op {
            let pr = self
                .log
                .intent(pr_op)
                .at(Step::Journal)?
                .ok_or_else(|| Failed(Step::Journal, Error::NotFound(pr_op.to_string())))?;
            match pr.state().outcome() {
                Some(OwnerDecision::NotApplied) => supersedes = Some(pr_op.clone()),
                Some(OwnerDecision::Applied) | None => return Ok(pr_reply(push, &pr)),
            }
        }
        let branch = Self::branch_for(&submission.launch).at(Step::Pr)?;
        let intent = Intent::new(
            ids::new_op_id().at(Step::Journal)?,
            IntentTarget::PrCreate {
                repo: self.repo.clone(),
                head_branch: branch,
                base_branch: self.base_branch.clone(),
                candidate: submission.candidate.clone(),
            },
            supersedes,
        );
        let pr = match self.log.journal_pr(intent, push) {
            Ok(pr) => pr,
            Err(err) => return self.linked_elsewhere(submission, err),
        };
        let pr = match self.dispatch_pr(gate, &pr).at(Step::Pr)? {
            Effect::Refused(refusal) => return Ok(Reply::Refused(refusal)),
            Effect::Ran(pr) => *pr,
        };
        Ok(pr_reply(push, &pr))
    }

    /// A PR intent that failed to journal, most likely because a concurrent
    /// call linked its own first (the link is compare-and-set): answers from
    /// that one, never journaling over it.
    fn linked_elsewhere(
        &self,
        submission: &Submission,
        err: Error,
    ) -> std::result::Result<Reply, Failed> {
        let now = self
            .log
            .submission(&submission.push_op)
            .at(Step::Journal)?
            .and_then(|s| s.pr_op);
        match now.filter(|op| Some(op) != submission.pr_op.as_ref()) {
            Some(op) => {
                let pr = self.load(&op).at(Step::Journal)?;
                Ok(pr_reply(&submission.push_op, &pr))
            }
            None => Err(Failed(Step::Journal, err)),
        }
    }

    /// The ordering point for `op`. `Crossing` is journaled first, so the
    /// gate decision is the last step before the effect: refused, the
    /// refusal is journaled (`FencedBeforeDispatch`); admitted, the caller
    /// starts the effect at once and journals `Executing` after.
    fn cross(&self, gate: &Gate<'_>, op: &OpId) -> Result<Result<Crossed, GateRefusal>> {
        self.log.record(op, &IntentEvent::CrossingJournaled)?;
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
            Ok(crossed) => Ok(Ok(crossed)),
        }
    }

    /// Journals `Executing` for a dispatched effect. On failure the intent
    /// stays `Crossing` (a restart makes its outcome unknown) and the ticket
    /// is left unsettled.
    fn admitted(
        &self,
        launch: &LaunchId,
        crossed: Crossed,
        op: &OpId,
    ) -> Result<(Intent, Crossed)> {
        match self
            .log
            .record(op, &IntentEvent::Dispatch(Admission::Admitted))
        {
            Ok(intent) => Ok((intent, crossed)),
            Err(err) => {
                self.leave_unknown(launch, crossed, op);
                Err(err)
            }
        }
    }

    /// Settles the fence ticket when the intent is settled; otherwise leaves
    /// the effect listed as unknown until [`Self::reconcile`].
    fn finish(&self, launch: &LaunchId, crossed: Crossed, intent: &Intent) -> Result<()> {
        if intent.state().is_terminal() {
            crossed.settled();
            self.settled(intent)
        } else {
            self.leave_unknown(launch, crossed, intent.op_id());
            Ok(())
        }
    }

    fn leave_unknown(&self, launch: &LaunchId, crossed: Crossed, op: &OpId) {
        self.unknown_ops().insert(op.clone(), launch.clone());
        drop(crossed);
    }

    /// Releases what a settled intent held: its op lock and, for a push,
    /// the candidate pin. The pin is housekeeping only (the evidence is in
    /// SQLite), so failing to drop it does not fail the call.
    fn settled(&self, intent: &Intent) -> Result<()> {
        if matches!(intent.target(), IntentTarget::RemotePush { .. }) {
            let (head_pin, _) = pins(intent.op_id())?;
            if let Err(err) = self.trusted.unpin(&head_pin) {
                crate::daemon::log(&format!("broker: keeping pin {head_pin}: {err}"));
            }
        }
        self.locks.release(intent.op_id())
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
        let crossed = match self.cross(gate, op)? {
            Err(refusal) => {
                drop((lock, child_stdin));
                self.settled(&self.load(op)?)?;
                return Ok(Effect::Refused(refusal));
            }
            Ok(crossed) => crossed,
        };
        let spawned =
            self.trusted
                .spawn_push(remote, branch, candidate, expected_remote_old, child_stdin);
        let (_, crossed) = match self.admitted(gate.launch(), crossed, op) {
            Ok(admitted) => admitted,
            Err(err) => {
                // The push may be running: let it end under the lock.
                if let Ok(child) = spawned {
                    let _ = trusted::wait_push(child, branch, self.push_timeout);
                }
                return Err(err);
            }
        };
        let (exit, leader) = match spawned {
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
            ..
        } = intent.target()
        else {
            return Err(Error::Invalid("not a PR intent".into()));
        };
        let op = intent.op_id();
        let (title, body) = pr_text(op, intent.target())?;
        let crossed = match self.cross(gate, op)? {
            Err(refusal) => return Ok(Effect::Refused(refusal)),
            Ok(crossed) => crossed,
        };
        let created = self
            .forge
            .create_pr(head_branch, base_branch, &title, &body);
        let (executing, crossed) = self.admitted(gate.launch(), crossed, op)?;
        let after = match created {
            Ok(pr) => {
                // Credited only when the answer is this intent's PR: repo,
                // head and base branch and head object (checked by the core).
                let success = IntentEvent::AuthoritativeSuccess(SuccessEvidence::PrCreated {
                    pr: pr.number,
                    repo: pr.repo,
                    head_branch: pr.head_branch,
                    base_branch: pr.base_branch,
                    head: pr.head,
                });
                if executing.apply(&success).is_ok() {
                    self.log.record(op, &success)?
                } else {
                    self.log.record(op, &IntentEvent::AmbiguousError)?;
                    self.reconcile(op)?
                }
            }
            Err(ForgeError::Transport(_) | ForgeError::Malformed(_)) => {
                self.log.record(op, &IntentEvent::AmbiguousError)?;
                self.reconcile(op)?
            }
            Err(ForgeError::Status(status)) => {
                let rejection =
                    IntentEvent::AuthoritativeRejection(RejectionEvidence::ForgeStatus(status));
                match executing.apply(&rejection) {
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

    fn load(&self, op: &OpId) -> Result<Intent> {
        self.log
            .intent(op)?
            .ok_or_else(|| Error::NotFound(op.to_string()))
    }

    /// One reconcile probe of a broker intent in `OutcomeUnknown`: a push is
    /// observed with `git ls-remote` once its local child is quiescent, a PR
    /// by lookup. A held observation is committed at once. Settled, parked
    /// and other intents are returned unchanged. An intent journaled for
    /// another remote or repository than the configured one is refused
    /// before any network request, so no credential goes to a target the
    /// owner has since replaced.
    pub fn reconcile(&self, op: &OpId) -> Result<Intent> {
        self.reconcile_with(op, None)
    }

    fn reconcile_with(&self, op: &OpId, leader: Option<u32>) -> Result<Intent> {
        let intent = self.load(op)?;
        if !probing(&intent) {
            return Ok(intent);
        }
        let observation = match intent.target() {
            IntentTarget::RemotePush {
                remote,
                repo,
                branch,
                ..
            } => {
                if remote != &self.remote || repo != &self.repo {
                    return Err(Error::Invalid(format!(
                        "{op} was journaled for {remote} ({repo}), not the configured {} ({})",
                        self.remote, self.repo
                    )));
                }
                if self.push_quiescence(op, leader)? == Quiescence::NotConfirmed {
                    return Ok(intent);
                }
                match self.trusted.ls_remote(&self.remote, branch) {
                    Ok(value) => Observation::Ref {
                        value,
                        local_child: Quiescence::Confirmed,
                    },
                    Err(_) => Observation::ProbeFailed,
                }
            }
            IntentTarget::PrCreate {
                repo,
                head_branch,
                base_branch,
                ..
            } => {
                let origin = self.forge.origin()?;
                let recorded = self.log.submission_for_pr(op)?.map(|s| s.forge_origin);
                if repo != &self.repo || recorded.as_deref() != Some(origin.as_str()) {
                    return Err(Error::Invalid(format!(
                        "{op} was journaled for {repo} on {}, not the configured {} on {origin}",
                        recorded.as_deref().unwrap_or("an unrecorded forge"),
                        self.repo
                    )));
                }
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
            self.settled(&after)?;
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

    /// Removes every candidate pin in the trusted repository that no
    /// unsettled push needs: base pins (dropped right after validation),
    /// and head pins of submissions that were never journaled (a crash
    /// between import and journaling) or whose push is settled. Run at
    /// startup, before any submission can be in progress. Returns the pins
    /// removed.
    pub fn sweep_pins(&self) -> Result<Vec<RefName>> {
        let mut removed = Vec::new();
        for pin in self.trusted.refs(CANDIDATE_PINS)? {
            let tail = pin
                .as_str()
                .strip_prefix(CANDIDATE_PINS)
                .and_then(|t| t.split_once('/'));
            let needed = match tail {
                Some((op, "head")) => match OpId::new(op) {
                    Ok(op) => {
                        self.log.submission(&op)?.is_some()
                            && self
                                .log
                                .intent(&op)?
                                .is_some_and(|i| !i.state().is_terminal())
                    }
                    Err(_) => false,
                },
                Some(_) | None => false,
            };
            if !needed {
                self.trusted.unpin(&pin)?;
                removed.push(pin);
            }
        }
        Ok(removed)
    }

    /// Reconciles every unresolved push and PR intent once, as at startup.
    /// Returns each one's result: the intent as it stands afterwards, or why
    /// it was not probed.
    pub fn reconcile_unresolved(&self) -> Result<Vec<Result<Intent>>> {
        let mut out = Vec::new();
        for intent in self.log.unresolved()? {
            match intent.target() {
                IntentTarget::RemotePush { .. } | IntentTarget::PrCreate { .. } => {
                    out.push(self.reconcile(intent.op_id()));
                }
                IntentTarget::GitRef { .. } => {}
            }
        }
        Ok(out)
    }

    /// Starts tracking the Change of every submission (of `launch`, or all)
    /// whose push and PR are applied and that has no Change yet, with
    /// `PrCreated`. Idempotent; run when a `try` session ends and at daemon
    /// start after reconciliation, so a PR whose session was cut off, or
    /// whose creation was only recovered by reconciliation, is still
    /// observed. Returns the push ops newly tracked.
    pub fn track_changes(&self, launch: Option<&LaunchId>) -> Result<Vec<OpId>> {
        let submissions = match launch {
            Some(launch) => self.log.submissions(launch)?,
            None => self.log.all_submissions()?,
        };
        let mut tracked = Vec::new();
        for submission in submissions {
            let push = submission.push_op;
            if submission.pr_op.is_none() || self.log.change(&push)?.is_some() {
                continue;
            }
            // Not both applied (yet): nothing to track.
            let Ok(evaluated) = self.candidate_evaluated(&push) else {
                continue;
            };
            self.log
                .record_change(&push, &ChangeEvent::PrCreated(evaluated))?;
            tracked.push(push);
        }
        Ok(tracked)
    }

    /// The immutable evaluated candidate of a submission whose push and PR
    /// intents are applied, for the Change's `PrCreated`. Everything comes
    /// from SQLite: the submission (candidate, tree, target ref and base)
    /// and its linked PR intent, which must name the same repository,
    /// branch, base and candidate. The metadata hash digests the PR title
    /// and body.
    pub fn candidate_evaluated(&self, push_op: &OpId) -> Result<CandidateEvaluated> {
        let submission = self
            .log
            .submission(push_op)?
            .ok_or_else(|| Error::NotFound(push_op.to_string()))?;
        let pr_op = submission
            .pr_op
            .as_ref()
            .ok_or_else(|| Error::Invalid(format!("{push_op} has no PR intent")))?;
        let (push, pr) = (self.load(push_op)?, self.load(pr_op)?);
        let applied = |i: &Intent| i.state().outcome() == Some(OwnerDecision::Applied);
        let (
            IntentTarget::RemotePush {
                repo: push_repo,
                branch,
                candidate,
                ..
            },
            IntentTarget::PrCreate {
                repo,
                head_branch,
                base_branch,
                candidate: pr_candidate,
            },
        ) = (push.target(), pr.target())
        else {
            return Err(Error::Invalid("expected a push and a PR intent".into()));
        };
        let same = candidate == pr_candidate
            && candidate == &submission.candidate
            && push_repo == repo
            && branch == head_branch
            && target_ref(base_branch)? == submission.target_ref;
        let number = pr
            .applied_pr()
            .filter(|_| same && applied(&push) && applied(&pr));
        let Some(pr_number) = number else {
            return Err(Error::Invalid(format!(
                "{push_op} and {pr_op} are not both applied for one candidate, branch and base"
            )));
        };
        let (title, body) = pr_text(pr_op, pr.target())?;
        Ok(CandidateEvaluated {
            repo: repo.clone(),
            pr_number,
            pr_head_oid: submission.candidate,
            tree_oid: submission.tree,
            target_ref: submission.target_ref,
            target_base_oid: submission.target_base,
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
            return Reply::Error("unknown-verb".into());
        };
        let Ok(candidate) = Oid::parse(hex) else {
            return Reply::Error("bad-object-id".into());
        };
        self.submit(gate, &candidate)
            .unwrap_or_else(|Failed(step, err)| {
                crate::daemon::log(&format!(
                    "broker {} submit {candidate}: {}: {err}",
                    gate.launch(),
                    step.code()
                ));
                Reply::Error(step.code().into())
            })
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
        | IntentState::Crossing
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
        RefName::new(format!("{CANDIDATE_PINS}{push}/head"))?,
        RefName::new(format!("{CANDIDATE_PINS}{push}/base"))?,
    ))
}

/// Where submissions pin objects in the trusted repository.
const CANDIDATE_PINS: &str = "refs/tomte/candidates/";

/// The ref a PR into `base` lands on.
fn target_ref(base: &BranchName) -> Result<RefName> {
    Ok(RefName::new(format!("refs/heads/{base}"))?)
}

/// The answer for a submission whose PR intent is `pr`.
fn pr_reply(push: &OpId, pr: &Intent) -> Reply {
    let ops = format!("push={push} pr={}", pr.op_id());
    match (pr.state().outcome(), pr.applied_pr()) {
        (Some(OwnerDecision::Applied), Some(number)) => {
            Reply::Ok(format!("{ops} number={}", number.0))
        }
        (Some(OwnerDecision::Applied | OwnerDecision::NotApplied), _) => {
            Reply::Error(format!("{ops} not-created"))
        }
        (None, _) => Reply::Unknown(format!("{ops} outcome unknown")),
    }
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
