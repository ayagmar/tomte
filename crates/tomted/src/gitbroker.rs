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
//!
//! Two owner commands settle what recovery cannot (S2-03):
//! [`GitBroker::resolve`] journals `OwnerResolved` on a parked push or PR
//! intent and nothing else, so a manual settlement never adds evidence or
//! starts an effect; [`GitBroker::finish_submission`] creates the PR of a
//! pushed submission whose PR step did not finish (its Launch was stopped),
//! after reading the remote branch at the candidate, and never pushes.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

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
use crate::control::Resolution;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::fence::{Crossed, FenceTable, GateRefusal};
use crate::forge::{self, ForgeConfig, ForgeError, GitHub};
use crate::ids;
use crate::manifest::LaunchDirs;
use crate::quiescence::{OpLocks, PushChild, PushProof};
use crate::store::Submission;
use crate::supervisor::{EngineJob, JournalEntry, LAUNCHES_DIR};
use crate::trusted::{self, CandidatePolicy, PushExit, TrustedRepo};

/// The broker's directory inside the state home.
pub const BROKER_DIR: &str = "broker";
/// The verb prefix of a candidate submission.
pub const SUBMIT: &str = "submit:";

/// The pinned write set and (for a shift) the checked-out builder base.
#[derive(Debug, Clone)]
pub struct BuilderScope {
    pub paths: tomte_core::write_paths::WritePathSet,
    pub base: Option<Oid>,
}

/// Where intents and submissions are journaled. The daemon routes every
/// call to its single writer thread ([`WriterLog`]); tests may use an engine
/// directly.
pub trait IntentLog: Send + Sync + fmt::Debug {
    /// Write authority frozen before this builder started. Missing grants fail closed.
    fn admitted_paths(&self, launch: &LaunchId) -> Result<BuilderScope>;

    /// Persist policy refusals before returning them to the builder.
    fn outside_grant(&self, launch: &LaunchId, op: &OpId) -> Result<()>;

    /// Resolve a rework builder's assignment from the durable round. A log
    /// without a coordinator cannot authorize a replacement.
    fn replacement(
        &self,
        _launch: &LaunchId,
    ) -> Result<Option<(OpId, tomte_core::review::ReplacementAdmission)>> {
        Ok(None)
    }
    /// Journals a new `Pending` push intent with its submission, atomically.
    fn journal_push(&self, intent: Intent, submission: Submission) -> Result<Intent>;
    /// Journals a new `Pending` PR intent linked to the submission of
    /// `push_op`, atomically.
    fn journal_pr(&self, intent: Intent, push_op: &OpId) -> Result<Intent>;
    /// Record the process group immediately after spawn (or positive spawn failure).
    fn record_push_child(&self, op: &OpId, child: PushChild) -> Result<()>;
    fn push_proof(&self, op: &OpId) -> Result<PushProof>;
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
    fn outside_grant(&self, launch: &LaunchId, op: &OpId) -> Result<()> {
        engine(self).store.outside_grant(launch, op)
    }
    fn admitted_paths(&self, launch: &LaunchId) -> Result<BuilderScope> {
        engine(self).store.admitted_paths(launch)
    }
    fn replacement(
        &self,
        launch: &LaunchId,
    ) -> Result<Option<(OpId, tomte_core::review::ReplacementAdmission)>> {
        crate::lanes::replacement(&engine(self), launch)
    }
    fn record_push_child(&self, op: &OpId, child: PushChild) -> Result<()> {
        engine(self).store.record_push_child(op, &child)
    }
    fn push_proof(&self, op: &OpId) -> Result<PushProof> {
        engine(self).store.push_proof(op)
    }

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
    fn outside_grant(&self, launch: &LaunchId, op: &OpId) -> Result<()> {
        let (launch, op) = (launch.clone(), op.clone());
        self.ask(move |e| e.store.outside_grant(&launch, &op))
    }
    fn admitted_paths(&self, launch: &LaunchId) -> Result<BuilderScope> {
        let id = launch.clone();
        self.ask(move |e| e.store.admitted_paths(&id))
    }
    fn replacement(
        &self,
        launch: &LaunchId,
    ) -> Result<Option<(OpId, tomte_core::review::ReplacementAdmission)>> {
        let id = launch.clone();
        self.ask(move |e| crate::lanes::replacement(e, &id))
    }
    fn record_push_child(&self, op: &OpId, child: PushChild) -> Result<()> {
        let op = op.clone();
        self.ask(move |e| e.store.record_push_child(&op, &child))
    }
    fn push_proof(&self, op: &OpId) -> Result<PushProof> {
        let op = op.clone();
        self.ask(move |e| e.store.push_proof(&op))
    }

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
    // A network lookup and its two journal writes are one observer's turn.
    turns: Mutex<BTreeMap<OpId, std::sync::Weak<Mutex<()>>>>,
}

/// Where an effect's ordering point is.
#[derive(Clone, Copy)]
enum Origin<'g, 'a> {
    /// A Launch's call: the fence gate admits or refuses it.
    Launch(&'g Gate<'a>),
    /// An owner command: no Launch generation authorizes it, so there is no
    /// fence entry to cross or to leave unknown.
    Owner,
}

/// A crossed ordering point.
enum Ticket {
    /// The fence ticket of the Launch the effect was made for.
    Launch(LaunchId, Crossed),
    /// An owner command's effect.
    Owner,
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
    /// Manual settlement stopped automated submissions for this Launch.
    OwnerSettled,
    /// This submission was pushed.
    Pushed(Box<Submission>),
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
            turns: Mutex::default(),
        })
    }

    /// The forge client.
    pub fn forge(&self) -> &GitHub {
        &self.forge
    }

    /// A base-only move may name an object not present in any previous submission.
    /// Fetching the base for checkout never changes the admitted push lease.
    pub(crate) fn ensure_lane_base(&self, base: &Oid) -> Result<()> {
        if self
            .trusted
            .resolve(&format!("{base}^{{commit}}"))
            .as_ref()
            .ok()
            == Some(base)
        {
            return Ok(());
        }
        let (_, pin) = pins(&ids::new_op_id()?)?;
        let fetched = self
            .trusted
            .fetch_base(&self.remote, &self.base_branch, &pin)?;
        self.trusted.unpin(&pin)?;
        if &fetched != base {
            return Err(Error::Admission("base moved before checkout".into()));
        }
        Ok(())
    }

    /// Never poll or push a recovered Change using a different forge or remote.
    pub(crate) fn lane_source(&self, original: &OpId) -> Result<Submission> {
        let prior = self.load(original)?;
        let sub = self
            .log
            .submission(original)?
            .ok_or_else(|| Error::NotFound(original.to_string()))?;
        let same = matches!(prior.target(),IntentTarget::RemotePush{remote,repo,branch,candidate,..} if remote==&self.remote && repo==&self.repo && branch==&sub.branch && candidate==&sub.candidate);
        if !same
            || sub.repo != self.repo
            || sub.forge_origin != self.forge.origin()?
            || sub.target_ref != target_ref(&self.base_branch)?
        {
            return Err(Error::Admission(
                "lane source changed since PR creation".into(),
            ));
        }
        Ok(sub)
    }

    pub(crate) fn risk_policy(
        &self,
        binding: &tomte_core::evidence::EvidenceBinding,
        paths: &[String],
    ) -> Result<tomte_core::review::RiskPolicy> {
        Ok(tomte_core::review::RiskPolicy::classify(
            self.trusted.low_risk(binding, paths, &self.policy)?,
            0,
        ))
    }

    pub(crate) fn replacement_head(&self, branch: &BranchName) -> Result<RefValue> {
        self.trusted.ls_remote(&self.remote, branch)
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
        let assignment = self.log.replacement(launch).at(Step::Journal)?;
        // Serialise concurrent submissions using the SAME admitted operation/pins.
        let admission_turn = assignment.as_ref().map(|(_, a)| self.turn(&a.op_id));
        let _admission = match &admission_turn {
            Some(t) => match t.try_lock() {
                Ok(guard) => Some(guard),
                Err(_) => return Ok(Reply::Error("replacement-busy".into())),
            },
            None => None,
        };
        if let Some((original, a)) = &assignment {
            let prior = self.lane_source(original).at(Step::Journal)?;
            if prior.repo != a.binding.repo
                || prior.branch != a.branch
                || prior.candidate != a.expected_remote_old
            {
                return Ok(Reply::Error("replacement-target-changed".into()));
            }
        }
        if let Some((_, a)) = &assignment
            && self.log.intent(&a.op_id).at(Step::Journal)?.is_some()
        {
            return Ok(Reply::Error("replacement-already-journaled".into()));
        }
        match self.prior(launch).at(Step::Journal)? {
            Prior::Nothing => {}
            Prior::OwnerSettled => return Ok(Reply::Error("submission-resolved-by-owner".into())),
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
        let (branch, push_op, expected, supersedes) = match &assignment {
            Some((original, a)) => (
                a.branch.clone(),
                a.op_id.clone(),
                RefValue::At(a.expected_remote_old.clone()),
                Some(original.clone()),
            ),
            None => (
                Self::branch_for(launch).at(Step::Validate)?,
                ids::new_op_id().at(Step::Journal)?,
                RefValue::Absent,
                None,
            ),
        };
        let (head_pin, base_pin) = pins(&push_op).at(Step::Journal)?;
        let prepared = self.prepare(
            launch,
            &push_op,
            candidate,
            (&head_pin, &base_pin),
            &branch,
            &expected,
        );
        // The submission row keeps the base; only the candidate object must
        // stay pinned until it is pushed.
        let _ = self.trusted.unpin(&base_pin);
        let submission = match prepared {
            Ok(Ok(submission)) => submission,
            Ok(Err(code)) => {
                let _ = self.trusted.unpin(&head_pin);
                if code == crate::trusted::Rejection::OutsideGrant.code() {
                    self.log.outside_grant(launch, &push_op).at(Step::Journal)?;
                }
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
                expected_remote_old: expected,
                candidate: candidate.clone(),
            },
            supersedes,
        );
        let push = match self.log.journal_push(intent, submission.clone()) {
            Ok(push) => push,
            Err(err) => {
                let _ = self.trusted.unpin(&head_pin);
                return Err(Failed(Step::Journal, err));
            }
        };
        drop(_admission);
        let push = match self.dispatch_push(gate, &push).at(Step::Push)? {
            Effect::Refused(refusal) => return Ok(Reply::Refused(refusal)),
            Effect::Ran(push) => *push,
        };
        match push.state().outcome() {
            Some(OwnerDecision::Applied) if assignment.is_some() => {
                Ok(Reply::Ok(format!("push={}", push.op_id())))
            }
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
            if matches!(push.state(), IntentState::ResolvedByOwner(_)) {
                return Ok(Prior::OwnerSettled);
            }
            match push.state().outcome() {
                None => return Ok(Prior::Unresolved(submission.push_op)),
                Some(OwnerDecision::Applied) => return Ok(Prior::Pushed(Box::new(submission))),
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
        pins: (&RefName, &RefName),
        branch: &BranchName,
        expected: &RefValue,
    ) -> std::result::Result<std::result::Result<Submission, &'static str>, Failed> {
        let (head_pin, base_pin) = pins;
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
        let scope = self.log.admitted_paths(launch).at(Step::Validate)?;
        if let Some(pinned) = scope.base
            && pinned != base
            && let Err(rejection) = self
                .trusted
                .validate_paths(candidate, &pinned, &self.policy, &scope.paths)
                .at(Step::Validate)?
        {
            return Ok(Err(rejection.code()));
        }
        let valid = match self
            .trusted
            .validate_paths(candidate, &base, &self.policy, &scope.paths)
            .at(Step::Validate)?
        {
            Ok(valid) => valid,
            Err(rejection) => return Ok(Err(rejection.code())),
        };
        if let RefValue::At(old) = expected
            && let Err(rejection) = self
                .trusted
                .validate_paths(candidate, old, &self.policy, &scope.paths)
                .at(Step::Validate)?
        {
            return Ok(Err(
                if rejection == crate::trusted::Rejection::OutsideGrant {
                    rejection.code()
                } else {
                    "replacement-not-descendant"
                },
            ));
        }
        // First submissions require absence. Rework always journals and dispatches
        // the original lease, even if an intervening push will cause rejection.
        if expected == &RefValue::Absent
            && self
                .trusted
                .ls_remote(&self.remote, branch)
                .at(Step::ReadRemote)?
                != RefValue::Absent
        {
            return Ok(Err("branch-exists"));
        }
        let (pr_title, pr_body) = pr_defaults(branch, &valid.commit);
        Ok(Ok(Submission {
            push_op: push_op.clone(),
            launch: launch.clone(),
            candidate: valid.commit,
            tree: valid.tree,
            target_ref: target_ref(&self.base_branch).at(Step::Validate)?,
            target_base: valid.base,
            forge_origin: self.forge.origin().at(Step::Validate)?,
            repo: self.repo.clone(),
            branch: branch.clone(),
            pr_title,
            pr_body,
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
        if submission.forge_origin != origin
            || submission.target_ref != target
            || submission.repo != self.repo
        {
            return Ok(Reply::Error("submission-target-changed".into()));
        }
        let mut supersedes = None;
        if let Some(pr_op) = &submission.pr_op {
            let pr = self
                .log
                .intent(pr_op)
                .at(Step::Journal)?
                .ok_or_else(|| Failed(Step::Journal, Error::NotFound(pr_op.to_string())))?;
            if matches!(pr.state(), IntentState::ResolvedByOwner(_)) {
                return Ok(Reply::Error("submission-resolved-by-owner".into()));
            }
            match pr.state().outcome() {
                Some(OwnerDecision::NotApplied) => supersedes = Some(pr_op.clone()),
                Some(OwnerDecision::Applied) | None => return Ok(pr_reply(push, &pr)),
            }
        }
        let intent = Intent::new(
            ids::new_op_id().at(Step::Journal)?,
            pr_target(submission, &self.base_branch),
            supersedes,
        );
        let pr = match self.log.journal_pr(intent, push) {
            Ok(pr) => pr,
            Err(err) => return self.linked_elsewhere(submission, err),
        };
        let pr = match self
            .dispatch_pr(Origin::Launch(gate), &pr, submission)
            .at(Step::Pr)?
        {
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
    fn admitted(&self, ticket: Ticket, op: &OpId) -> Result<(Intent, Ticket)> {
        match self
            .log
            .record(op, &IntentEvent::Dispatch(Admission::Admitted))
        {
            Ok(intent) => Ok((intent, ticket)),
            Err(err) => {
                self.leave_unknown(ticket, op);
                Err(err)
            }
        }
    }

    /// Settles the fence ticket when the intent is settled; otherwise leaves
    /// the effect listed as unknown until [`Self::reconcile`].
    fn finish(&self, ticket: Ticket, intent: &Intent) -> Result<()> {
        if intent.state().is_terminal() {
            if let Ticket::Launch(_, crossed) = ticket {
                crossed.settled();
            }
            self.settled(intent)
        } else {
            self.leave_unknown(ticket, intent.op_id());
            Ok(())
        }
    }

    fn leave_unknown(&self, ticket: Ticket, op: &OpId) {
        match ticket {
            Ticket::Launch(launch, crossed) => {
                self.unknown_ops().insert(op.clone(), launch);
                drop(crossed);
            }
            Ticket::Owner => {}
        }
    }

    /// Removes a settled intent's fence entry, if its ticket was left
    /// unknown, and releases what it held.
    fn release_settled(&self, intent: &Intent) -> Result<()> {
        if let Some(launch) = self.unknown_ops().remove(intent.op_id()) {
            self.fences.settle(&launch, intent.op_id());
        }
        self.settled(intent)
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

    fn turn(&self, op: &OpId) -> Arc<Mutex<()>> {
        let mut active = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(turn) = active.get(op).and_then(std::sync::Weak::upgrade) {
            return turn;
        }
        active.retain(|_, turn| turn.strong_count() != 0);
        let turn = Arc::new(Mutex::new(()));
        active.insert(op.clone(), Arc::downgrade(&turn));
        turn
    }

    fn dispatch_push(&self, gate: &Gate<'_>, intent: &Intent) -> Result<Effect> {
        let turn = self.turn(intent.op_id());
        let _dispatch = turn.lock().unwrap_or_else(PoisonError::into_inner);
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
        let ticket = Ticket::Launch(gate.launch().clone(), crossed);
        let child_record = match &spawned {
            Ok(child) => PushChild::spawned(child.id()),
            Err(_) => Ok(PushChild::NotSpawned),
        };
        if let Err(err) = child_record.and_then(|child| self.log.record_push_child(op, child)) {
            self.leave_unknown(ticket, op);
            if let Ok(child) = spawned {
                let _ = trusted::wait_push(child, branch, self.push_timeout);
            }
            return Err(err);
        }
        let (_, ticket) = match self.admitted(ticket, op) {
            Ok(admitted) => admitted,
            Err(err) => {
                // The push may be running: let it end under the lock.
                if let Ok(child) = spawned {
                    let _ = trusted::wait_push(child, branch, self.push_timeout);
                }
                return Err(err);
            }
        };
        let exit = match spawned {
            Ok(child) => trusted::wait_push(child, branch, self.push_timeout),
            Err(err) => PushExit::Ambiguous(format!("push not started: {err}")),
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
                self.reconcile_locked(op)?
            }
            PushExit::TimedOut => {
                self.log.record(op, &IntentEvent::TimedOut)?;
                self.reconcile_locked(op)?
            }
        };
        self.finish(ticket, &after)?;
        Ok(Effect::Ran(Box::new(after)))
    }

    fn dispatch_pr(
        &self,
        origin: Origin<'_, '_>,
        intent: &Intent,
        submission: &Submission,
    ) -> Result<Effect> {
        let turn = self.turn(intent.op_id());
        let _dispatch = turn.lock().unwrap_or_else(PoisonError::into_inner);
        let IntentTarget::PrCreate {
            head_branch,
            base_branch,
            ..
        } = intent.target()
        else {
            return Err(Error::Invalid("not a PR intent".into()));
        };
        let op = intent.op_id();
        let (title, body) = pr_text(op, intent.target(), submission)?;
        let ticket = match origin {
            Origin::Launch(gate) => match self.cross(gate, op)? {
                Err(refusal) => return Ok(Effect::Refused(refusal)),
                Ok(crossed) => Ticket::Launch(gate.launch().clone(), crossed),
            },
            Origin::Owner => {
                self.log.record(op, &IntentEvent::CrossingJournaled)?;
                Ticket::Owner
            }
        };
        let created = self
            .forge
            .create_pr(head_branch, base_branch, &title, &body);
        let (executing, ticket) = self.admitted(ticket, op)?;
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
                    self.reconcile_locked(op)?
                }
            }
            Err(ForgeError::Transport(_) | ForgeError::Malformed(_)) => {
                self.log.record(op, &IntentEvent::AmbiguousError)?;
                self.reconcile_locked(op)?
            }
            Err(ForgeError::Status(status)) => {
                let rejection =
                    IntentEvent::AuthoritativeRejection(RejectionEvidence::ForgeStatus(status));
                match executing.apply(&rejection) {
                    Ok(_) => self.log.record(op, &rejection)?,
                    // 5xx, 408, 429: the request may have applied.
                    Err(IntentRefusal::NotAuthoritativeRejection) | Err(_) => {
                        self.log.record(op, &IntentEvent::AmbiguousError)?;
                        self.reconcile_locked(op)?
                    }
                }
            }
            Err(ForgeError::TimedOut) => {
                self.log.record(op, &IntentEvent::TimedOut)?;
                self.reconcile_locked(op)?
            }
        };
        self.finish(ticket, &after)?;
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
        let turn = self.turn(op);
        let _observe = turn.lock().unwrap_or_else(PoisonError::into_inner);
        self.reconcile_locked(op)
    }

    /// One periodic observation. Do not poll parked records, or take a push
    /// observation while the dispatcher still owns the child and its ticket.
    pub fn poll_unknown(&self, op: &OpId) -> Result<()> {
        let turn = self.turn(op);
        let Ok(_observe) = turn.try_lock() else {
            return Ok(());
        };
        let intent = self.load(op)?;
        if !pollable(&intent) {
            return Ok(());
        }
        self.reconcile_locked(op)?;
        Ok(())
    }

    fn reconcile_locked(&self, op: &OpId) -> Result<Intent> {
        let intent = self.load(op)?;
        if !probing(&intent) {
            return Ok(intent);
        }
        if matches!(intent.target(), IntentTarget::RemotePush { .. })
            && self.push_quiescence(op)? == Quiescence::NotConfirmed
        {
            return Ok(intent);
        }
        if holds_observation(&intent) {
            return self.commit_probe(op);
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
        self.commit_probe(op)
    }

    fn commit_probe(&self, op: &OpId) -> Result<Intent> {
        let after = self.log.record(op, &IntentEvent::ObservationCommitted)?;
        if after.state().is_terminal() {
            if let Some(launch) = self.unknown_ops().remove(op) {
                self.fences.settle(&launch, op);
            }
            self.settled(&after)?;
        }
        Ok(after)
    }

    fn push_quiescence(&self, op: &OpId) -> Result<Quiescence> {
        self.locks
            .probe_push(op, self.log.push_proof(op)?, self.quiescence_wait)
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
                    let op = intent.op_id();
                    let turn = self.turn(op);
                    let Ok(_probe) = turn.try_lock() else {
                        continue;
                    };
                    out.push(self.load(op).and_then(|current| {
                        if pollable(&current) {
                            self.reconcile_locked(op)
                        } else {
                            Ok(current)
                        }
                    }));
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
            if self.log.change(&submission.push_op)?.is_some() {
                continue;
            }
            if self.track_change(&submission)?.is_some() {
                tracked.push(submission.push_op);
            }
        }
        Ok(tracked)
    }

    pub(crate) fn track_submission(&self, push: &OpId) -> Result<Option<Change>> {
        let submission = self
            .log
            .submission(push)?
            .ok_or_else(|| Error::NotFound(push.to_string()))?;
        self.track_change(&submission)
    }

    /// The Change of `submission`: the recorded one, or a new one started
    /// with `PrCreated` once it is eligible ([`Self::candidate_evaluated`]).
    /// `None` while it is not eligible; an error is operational. Two callers
    /// may both find it missing: the Change refuses the second `PrCreated`,
    /// and that caller answers with the Change the first recorded.
    fn track_change(&self, submission: &Submission) -> Result<Option<Change>> {
        let push = &submission.push_op;
        if let Some(change) = self.log.change(push)? {
            return Ok(Some(change));
        }
        let Some(evaluated) = self.evaluate(push)? else {
            return Ok(None);
        };
        match self
            .log
            .record_change(push, &ChangeEvent::PrCreated(evaluated))
        {
            Ok(change) => Ok(Some(change)),
            Err(err) => match self.log.change(push)? {
                Some(change) => Ok(Some(change)),
                None => Err(err),
            },
        }
    }

    /// The immutable evaluated candidate of a submission whose push is
    /// applied and whose PR the forge confirmed (`ObservedApplied`: created
    /// or discovered by marker), for the Change's `PrCreated`. A PR the
    /// owner resolved as applied is not proof of the PR, so it starts no
    /// Change. Everything comes from SQLite: the submission (candidate,
    /// tree, target ref and base, repository, branch, PR title and body)
    /// and its linked PR intent, which must name the same repository,
    /// branch, base and candidate. The metadata hash digests the PR title
    /// and body as sent.
    pub fn candidate_evaluated(&self, push_op: &OpId) -> Result<CandidateEvaluated> {
        self.evaluate(push_op)?.ok_or_else(|| {
            Error::Invalid(format!(
                "{push_op} has no applied push and forge-confirmed PR \
                 for one candidate, branch and base"
            ))
        })
    }

    /// [`Self::candidate_evaluated`], with `None` when the submission is not
    /// eligible (no PR intent yet, or not an applied push and forge-confirmed
    /// PR for one candidate, branch and base). Errors are operational: a
    /// missing submission or intent, a corrupt target, a failed read.
    fn evaluate(&self, push_op: &OpId) -> Result<Option<CandidateEvaluated>> {
        let submission = self
            .log
            .submission(push_op)?
            .ok_or_else(|| Error::NotFound(push_op.to_string()))?;
        let Some(pr_op) = submission.pr_op.as_ref() else {
            return Ok(None);
        };
        let (push, pr) = (self.load(push_op)?, self.load(pr_op)?);
        let pushed = push.state().outcome() == Some(OwnerDecision::Applied);
        let observed = matches!(pr.state(), IntentState::ObservedApplied(_));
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
            && repo == &submission.repo
            && branch == head_branch
            && branch == &submission.branch
            && target_ref(base_branch)? == submission.target_ref;
        let number = pr.applied_pr().filter(|_| same && pushed && observed);
        let Some(pr_number) = number else {
            return Ok(None);
        };
        let (title, body) = pr_text(pr_op, pr.target(), &submission)?;
        Ok(Some(CandidateEvaluated {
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
        }))
    }
}

impl GitBroker {
    /// The owner settles a parked push or PR intent (`OwnerResolved`,
    /// `docs/spec/state-machines.md` §1). The core refuses anything but a
    /// parked intent (`ParkedDivergence`, or `ParkedProbeBudget` holding no
    /// observation), a rationale that is blank or not structured text, and
    /// evidence that does not fit (`--pr` exactly for a PR resolved as
    /// applied). A push is quiescent once no process holds its op lock; a PR
    /// request has no local child, and its dispatcher journals nothing
    /// unsettled before the request returns.
    ///
    /// Only `OwnerResolved` is journaled: no observation, no forge request,
    /// no follow-up effect, so a manual settlement adds no evidence. Task-ref
    /// (`GitRef`) intents are the engine's and are refused here. A settled
    /// intent's fence entry is removed and its op lock and candidate pin are
    /// released.
    pub fn resolve(&self, op: &OpId, resolution: &Resolution) -> Result<Intent> {
        let turn = self.turn(op);
        let _settle = turn.lock().unwrap_or_else(PoisonError::into_inner);
        let intent = self.load(op)?;
        let local_child = match intent.target() {
            IntentTarget::RemotePush { .. } => self.push_quiescence(op)?,
            IntentTarget::PrCreate { .. } => Quiescence::Confirmed,
            IntentTarget::GitRef { .. } => {
                return Err(Error::Invalid(format!(
                    "{op} is a task ref intent, resolved by the engine"
                )));
            }
        };
        let event = resolution.event(local_child)?;
        let after = self.log.record(op, &event)?;
        if after.state().is_terminal() {
            self.release_settled(&after)?;
        }
        Ok(after)
    }

    /// The owner finishes the submission `push_op` (`tomte submission
    /// finish`): creates its PR when the push is applied and no PR intent is
    /// applied or unresolved, and starts its Change once the forge confirms
    /// the PR. Never pushes. Returns the submission's PR intent: the applied
    /// one already linked (nothing sent), the one a concurrent call linked
    /// first, or the new one as it stands after dispatch (applied, rejected,
    /// or `OutcomeUnknown` after the immediate lookup).
    ///
    /// Refused with `Error::Invalid` naming the code before any request:
    /// `submission-target-changed` (its remote, repository, forge origin or
    /// target ref is not the configured one), `push-outcome-unknown`,
    /// `push-not-applied`, `pr-outcome-unknown` (reconcile or resolve the PR
    /// intent first) and `branch-not-at-candidate`: the remote branch is
    /// read now and must hold the candidate, so an owner resolution of the
    /// push alone never sends a PR request. The PR's repository, branch,
    /// title and body come from the submission; the new PR intent
    /// supersedes a not-applied one and links compare-and-set, so a
    /// concurrent `submit` or `finish` of the same submission creates at
    /// most one PR. No Launch authorizes it, so it takes no fence ticket.
    pub fn finish_submission(&self, push_op: &OpId) -> Result<Intent> {
        let refused = |code: &str| Error::Invalid(format!("submission {push_op}: {code}"));
        let submission = self
            .log
            .submission(push_op)?
            .ok_or_else(|| Error::NotFound(format!("submission {push_op}")))?;
        let push = self.load(push_op)?;
        if matches!(
            push.target(),
            IntentTarget::RemotePush {
                expected_remote_old: RefValue::At(_),
                ..
            }
        ) {
            return Err(refused("replacement-already-has-pr"));
        }
        let IntentTarget::RemotePush {
            remote,
            repo,
            branch,
            candidate,
            ..
        } = push.target()
        else {
            return Err(Error::Invalid(format!("{push_op} is not a push intent")));
        };
        if remote != &self.remote
            || repo != &self.repo
            || &submission.repo != repo
            || &submission.branch != branch
            || &submission.candidate != candidate
            || submission.forge_origin != self.forge.origin()?
            || submission.target_ref != target_ref(&self.base_branch)?
        {
            return Err(refused("submission-target-changed"));
        }
        match push.state().outcome() {
            Some(OwnerDecision::Applied) => {}
            Some(OwnerDecision::NotApplied) => return Err(refused("push-not-applied")),
            None => return Err(refused("push-outcome-unknown")),
        }
        let mut supersedes = None;
        if let Some(pr_op) = &submission.pr_op {
            let pr = self.load(pr_op)?;
            match pr.state().outcome() {
                Some(OwnerDecision::Applied) => {
                    self.track_change(&submission)?;
                    return Ok(pr);
                }
                Some(OwnerDecision::NotApplied) => supersedes = Some(pr_op.clone()),
                None => return Err(refused(&format!("pr-outcome-unknown ({pr_op})"))),
            }
        }
        let at = self.trusted.ls_remote(&self.remote, branch)?;
        if at != RefValue::At(candidate.clone()) {
            return Err(refused(&format!("branch-not-at-candidate ({at:?})")));
        }
        let intent = Intent::new(
            ids::new_op_id()?,
            pr_target(&submission, &self.base_branch),
            supersedes,
        );
        let pr = match self.log.journal_pr(intent, push_op) {
            Ok(pr) => pr,
            Err(err) => {
                let now = self.log.submission(push_op)?.and_then(|s| s.pr_op);
                return match now.filter(|op| Some(op) != submission.pr_op.as_ref()) {
                    Some(op) => self.load(&op),
                    None => Err(err),
                };
            }
        };
        let pr = match self.dispatch_pr(Origin::Owner, &pr, &submission)? {
            Effect::Ran(pr) => *pr,
            Effect::Refused(refusal) => {
                return Err(Error::Invalid(format!(
                    "owner PR dispatch refused: {}",
                    refusal.as_str()
                )));
            }
        };
        if pr.state().outcome() == Some(OwnerDecision::Applied) {
            let linked = self
                .log
                .submission(push_op)?
                .ok_or_else(|| Error::NotFound(format!("submission {push_op}")))?;
            self.track_change(&linked)?;
        }
        Ok(pr)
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

fn holds_observation(intent: &Intent) -> bool {
    use tomte_core::intent::Reconcile::Holding;
    matches!(
        intent.state(),
        IntentState::OutcomeUnknown(Unknown {
            phase: UnknownPhase::Probing {
                reconcile: Holding(_),
                ..
            } | UnknownPhase::ParkedProbeBudget(Holding(_)),
            ..
        })
    )
}

pub(crate) fn pollable(intent: &Intent) -> bool {
    !matches!(intent.target(), IntentTarget::GitRef { .. })
        && (matches!(
            intent.state(),
            IntentState::OutcomeUnknown(Unknown {
                phase: UnknownPhase::Probing { .. },
                ..
            })
        ) || holds_observation(intent))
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
pub(crate) fn pins(push: &OpId) -> Result<(RefName, RefName)> {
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

/// The PR title and body (without the marker) daemon policy gives a new
/// submission. The v6 migration backfills v5 submissions with this text.
pub(crate) fn pr_defaults(branch: &BranchName, candidate: &Oid) -> (String, String) {
    (
        format!("tomte: {branch}"),
        format!("Candidate {candidate}, prepared by Tomte for a human to land."),
    )
}

/// The PR a submission asks for, into `base`: its stored repository and
/// branch and its candidate.
fn pr_target(submission: &Submission, base: &BranchName) -> IntentTarget {
    IntentTarget::PrCreate {
        repo: submission.repo.clone(),
        head_branch: submission.branch.clone(),
        base_branch: base.clone(),
        candidate: submission.candidate.clone(),
    }
}

/// The PR title and body as sent for the PR intent `op`: the submission's
/// stored title, and its stored body after the intent's marker, so recovery
/// and the metadata digest recompute them exactly.
fn pr_text(op: &OpId, target: &IntentTarget, submission: &Submission) -> Result<(String, String)> {
    let marker =
        forge::intent_marker(op, target).ok_or_else(|| Error::Invalid("not a PR intent".into()))?;
    Ok((
        submission.pr_title.clone(),
        format!("{marker}\n\n{}", submission.pr_body),
    ))
}
