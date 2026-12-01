//! The `tomted` engine: the single writer of `refs/tomte/tasks/*` and of the
//! state database, with the journal-before-CAS protocol and restart
//! reconciliation of ADR-0001 §2-§4.
//!
//! A ref mutation runs in this order:
//! 1. write the operation commit and pin it under `refs/tomte/staging/<op>`;
//! 2. journal the intent and its admitted dispatch (`Executing`) in one
//!    SQLite transaction, after the per-ref admission rule;
//! 3. lock the op's quiescence file and spawn `git update-ref <ref> <new>
//!    <old>` with that lock as its stdin;
//! 4. settle from the child's exit (`LocalCasExitedOk`), or from a ref
//!    observation once the child is gone, in a second transaction that also
//!    updates the task projection.
//!
//! Opening the engine is a daemon start: every unresolved intent receives
//! `DaemonRestarted` and is reconciled from the ref once its child is
//! quiescent. A divergent ref is recorded and never overwritten.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use tomte_core::change::{Change, ChangeEvent};
use tomte_core::fence::{Admission, FenceRefusal};
use tomte_core::ids::{AttemptId, LaunchId, Oid, OpId, ProbeSeq, Quiescence, RefName, RefValue};
use tomte_core::intent::{
    Divergence, Intent, IntentEvent, IntentState, IntentTarget, Observation, OwnerDecision,
    Reconcile, SerialKey, SuccessEvidence, Unknown, UnknownPhase,
};
use tomte_core::launch::{Launch, LaunchEvent};
use tomte_core::record::{GapClass, GapReason, RawRecording, StorageLimits, WriteKind};
use tomte_core::schedule::{Resource, ScopeId};

use crate::supervisor::may_have_scope;

use crate::codec::ref_value_out;
use crate::error::{Error, Result, io_at};
use crate::git::Git;
use crate::ids::{self, now_ms};
use crate::quiescence::{OpLocks, probe_file};
use crate::store::{self, DivergenceRecord, PermitCapacity, Store, StoreOptions};
use crate::task::{self, TASK_PREFIX, TaskOp, TaskSpec, task_ref};

/// Retention refs pinning an unsettled intent's new commit.
pub const STAGING_PREFIX: &str = "refs/tomte/staging/";
/// The state database file inside the home.
pub const DB_FILE: &str = "tomte.db";
const LOCK_FILE: &str = "tomted.lock";
const OPS_DIR: &str = "ops";
const META_REPO: &str = "repo_git_dir";
/// Present while a restore is installing refs and the database.
pub(crate) const RESTORE_MARKER: &str = "restore-in-progress";
const REPO_LOCK_FILE: &str = "tomte.lock";
/// Inherited by restore's `git fetch` child, as an op lock is by a CAS. It
/// lives beside the repository lock, so it guards the repository for every
/// state home.
pub(crate) const RESTORE_FETCH_LOCK: &str = "tomte-restore-fetch.lock";
const REPO_OWNER_FILE: &str = "tomte-owner";

/// Engine settings.
#[derive(Debug, Clone)]
pub struct Config {
    /// The state home (database, locks).
    pub home: PathBuf,
    /// The managed Git repository.
    pub repo: PathBuf,
    /// How long recovery waits for a surviving mutation child to exit.
    pub quiescence_wait: Duration,
    /// How long a CAS child may run before the dispatch counts as timed out.
    pub cas_timeout: Duration,
    /// Whether raw prompts and PTY output are recorded (class 3).
    pub raw_recording: RawRecording,
    /// The WAL target and free-space floor.
    pub storage: StorageLimits,
    /// Concurrent `heavy`/`browser` Launch scopes allowed.
    pub permits: PermitCapacity,
}

impl Config {
    /// Defaults: wait 10 s for quiescence, time a CAS out after 30 s, no
    /// raw recording, ADR-0001 storage limits, one `heavy` and one
    /// `browser` scope at a time.
    pub fn new(home: PathBuf, repo: PathBuf) -> Self {
        Self {
            home,
            repo,
            quiescence_wait: Duration::from_secs(10),
            cas_timeout: Duration::from_secs(30),
            raw_recording: RawRecording::Disabled,
            storage: StorageLimits::default(),
            permits: PermitCapacity::DEFAULT,
        }
    }
}

/// What recovery did with one unresolved intent at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryNote {
    /// The intent.
    pub op: OpId,
    /// Its state name after recovery.
    pub state: &'static str,
    /// Whether its local child was still running, so no ref observation
    /// could count.
    pub awaiting_local_child: bool,
}

/// A new task's specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    /// One-line title.
    pub title: String,
    /// Description.
    pub body: String,
    /// Acceptance criteria.
    pub acceptance: Vec<String>,
    /// Task ids or aliases this task depends on.
    pub deps: Vec<String>,
    pub policy: task::TaskPolicy,
}

/// The result of one journaled task ref mutation.
#[derive(Debug, Clone)]
pub struct Mutation {
    /// The task.
    pub task_id: String,
    /// The intent, in its state when the call returned.
    pub intent: Intent,
}

impl Mutation {
    /// Whether the intended ref value was authoritatively applied.
    pub fn applied(&self) -> bool {
        self.intent.state().outcome() == Some(OwnerDecision::Applied)
    }
}

/// A projected task with its SQLite-owned alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskView {
    /// The spec, as folded from its ref.
    pub spec: TaskSpec,
    /// The display alias, `#N`.
    pub alias: Option<u64>,
}

/// The engine. Dropping it checkpoints the WAL and releases the writer lock.
#[derive(Debug)]
pub struct Engine {
    pub(crate) config: Config,
    pub(crate) store: Store,
    pub(crate) git: Git,
    pub(crate) locks: OpLocks,
    pub(crate) monitor: crate::telemetry::Monitor,
    pub(crate) admission_target: Option<(tomte_core::ids::Repo, tomte_core::ids::RefName)>,
    pub(crate) runtime_capability: Option<&'static str>,
    recovery: Vec<RecoveryNote>,
    // Held for the engine's lifetime: the single-writer locks on the state
    // home and on the repository.
    _writer: File,
    _repo_lock: File,
}

/// The single-writer locks an engine needs before it touches the store or
/// the refs.
pub(crate) struct Locks {
    pub(crate) writer: File,
    pub(crate) repo: File,
    pub(crate) git: Git,
}

impl Engine {
    /// Takes the writer lock, opens the store and reconciles every
    /// unresolved intent.
    pub fn open(config: Config) -> Result<Self> {
        let locks = take_locks(&config)?;
        let marker = config.home.join(RESTORE_MARKER);
        if marker.exists() {
            return Err(Error::Backup(format!(
                "an interrupted restore left {}; rerun `tomte restore`",
                marker.display()
            )));
        }
        Self::open_locked(config, locks, false)
    }

    pub(crate) fn open_locked(config: Config, locks: Locks, rebind: bool) -> Result<Self> {
        let Locks { writer, repo, git } = locks;
        let common = git.common_dir()?;
        let mut store = Store::open_with(
            &config.home.join(DB_FILE),
            StoreOptions {
                wal_target_bytes: config.storage.wal_target_bytes,
                raw: config.raw_recording,
            },
        )?;
        let git_dir = common.to_string_lossy().into_owned();
        // Check this home's binding before touching the repository's
        // ownership record, so a refused open leaves the repository as it was.
        let bound = store.meta(META_REPO)?;
        if let Some(bound) = &bound
            && bound != &git_dir
            && !rebind
        {
            return Err(Error::RepoMismatch {
                bound: bound.clone(),
                given: git_dir,
            });
        }
        claim_repo(&common, &config.home, rebind)?;
        if bound.as_deref() != Some(git_dir.as_str()) {
            store.set_meta(META_REPO, &git_dir)?;
        }
        let locks = OpLocks::open(&config.home.join(OPS_DIR))?;
        let monitor = crate::telemetry::Monitor::restore(&store)?;
        let mut engine = Self {
            config,
            store,
            git,
            locks,
            monitor,
            admission_target: None,
            runtime_capability: None,
            recovery: Vec::new(),
            _writer: writer,
            _repo_lock: repo,
        };
        // Recovery is admitted under disk pressure (`record::admit_write`):
        // it writes a few rows and settles intents that block their refs.
        engine.recover()?;
        // Retention frees space, so it runs whatever the pressure.
        engine.store.prune_expired(now_ms())?;
        Ok(engine)
    }

    /// What startup recovery did.
    pub fn recovery(&self) -> &[RecoveryNote] {
        &self.recovery
    }

    fn local_quiescence(&self, intent: &Intent, wait: Duration) -> Result<Quiescence> {
        let op = intent.op_id();
        match intent.target() {
            IntentTarget::RemotePush { .. } => {
                self.locks.probe_push(op, self.store.push_proof(op)?, wait)
            }
            IntentTarget::GitRef { .. } => self.locks.probe(op, wait),
            IntentTarget::PrCreate { .. } => Ok(Quiescence::Confirmed),
        }
    }

    /// Refuses whole-store operations while a mutation child from before the
    /// restart may still move a ref.
    pub(crate) fn require_quiescent(&self, what: &str) -> Result<()> {
        for intent in self.store.unresolved()? {
            let op = intent.op_id();
            if self.local_quiescence(&intent, Duration::ZERO)? == Quiescence::NotConfirmed {
                return Err(Error::Invalid(format!(
                    "cannot {what}: cannot rule out a git child or process group still running for {op}; see `tomte why {op}`"
                )));
            }
        }
        Ok(())
    }

    /// Creates a task: one journaled CAS from absent to its `create` commit.
    pub fn add_task(&mut self, new: NewTask) -> Result<Mutation> {
        self.require_admitted(WriteKind::Mutation)?;
        let title = new.title.trim().to_owned();
        if title.is_empty() {
            return Err(Error::Invalid("task title must not be blank".into()));
        }
        let mut deps = Vec::with_capacity(new.deps.len());
        for dep in &new.deps {
            let id = self.resolve_task(dep)?;
            let view = self.show(&id)?;
            if view.spec.tombstone.is_some() {
                return Err(Error::Invalid(format!("dependency {id} is tombstoned")));
            }
            if deps.contains(&id) {
                return Err(Error::Invalid(format!("dependency {id} listed twice")));
            }
            deps.push(id);
        }
        let task_id = ids::new_task_id()?;
        let op = TaskOp::Create {
            task_id: task_id.clone(),
            title,
            body: new.body,
            acceptance: new.acceptance,
            policy: new.policy,
            deps,
        };
        let commit = task::write_op_commit(&self.git, &op, None)?;
        let intent = self.mutate_ref(task_ref(&task_id)?, RefValue::Absent, commit)?;
        Ok(Mutation { task_id, intent })
    }

    /// Retires a task with a `tombstone` commit. Task refs are never deleted.
    pub fn tombstone_task(&mut self, task: &str, reason: &str) -> Result<Mutation> {
        self.require_admitted(WriteKind::Mutation)?;
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(Error::Invalid("tombstone reason must not be blank".into()));
        }
        let task_id = self.resolve_task(task)?;
        let ref_name = task_ref(&task_id)?;
        // The journal admission below is the authority; this only gives a
        // clear error before reading a ref that may be mid-mutation.
        if let Some(busy) = self
            .store
            .latest_for(&SerialKey::LocalRef(ref_name.clone()))?
            && !busy.state().is_terminal()
        {
            return Err(Error::RefBusy {
                ref_name: ref_name.to_string(),
                op: busy.op_id().clone(),
            });
        }
        let RefValue::At(head) = self.git.read_ref(&ref_name)? else {
            return Err(Error::NotFound(format!("task ref {ref_name}")));
        };
        let spec = task::fold(&self.git, &ref_name, &head)?;
        if spec.tombstone.is_some() {
            return Err(Error::Invalid(format!("{task_id} is already tombstoned")));
        }
        let op = TaskOp::Tombstone {
            task_id: task_id.clone(),
            reason: reason.to_owned(),
        };
        let commit = task::write_op_commit(&self.git, &op, Some(&head))?;
        let intent = self.mutate_ref(ref_name, RefValue::At(head), commit)?;
        Ok(Mutation { task_id, intent })
    }

    /// The projected task behind an id or `#alias`.
    pub fn show(&self, task: &str) -> Result<TaskView> {
        self.store.task_view(task)
    }

    /// The intent behind an op id, or the latest intent on a task's ref.
    pub fn intent_for(&self, target: &str) -> Result<Intent> {
        self.store.intent_for(target)
    }

    pub(crate) fn finish_drain(&mut self, id: &AttemptId) -> Result<()> {
        let r = crate::status::attempt_report(&self.store, id.clone())?;
        if matches!(
            r.attempt.state(),
            tomte_core::attempt::AttemptState::DrainingLaunch(_)
        ) && self.undrained(&r.launches)?.is_empty()
        {
            self.store.apply_attempt_event(
                id,
                tomte_core::attempt::AttemptEvent::AllLaunchesTerminal,
                now_ms(),
            )?;
        }
        Ok(())
    }

    pub(crate) fn undrained<'a>(&self, launches: &'a [Launch]) -> Result<Vec<&'a Launch>> {
        let mut scopes = Vec::new();
        for l in launches {
            if !l.state().is_terminal()
                || (!crate::lanes::reaped(l) && !self.store.scope_absent(l.id())?)
            {
                scopes.push(l);
            }
        }
        Ok(scopes)
    }

    pub fn attempt_offline(
        &mut self,
        id: &AttemptId,
        command: crate::control::AttemptCommand,
    ) -> Result<()> {
        self.owner_attempt(id, command, None).map(|_| ())
    }

    /// Apply an owner request under the writer lock. Only the live daemon can
    /// fence scopes and carry out the stop effects of a draining transition.
    pub(crate) fn owner_attempt(
        &mut self,
        id: &AttemptId,
        command: crate::control::AttemptCommand,
        supervisor: Option<&crate::supervisor::Supervisor>,
    ) -> Result<Vec<tomte_core::ids::LaunchId>> {
        use crate::control::AttemptCommand;
        use tomte_core::attempt::{AttemptEffect, AttemptEvent, AttemptState};
        let report = crate::status::attempt_report(&self.store, id.clone())?;
        let undrained = self.undrained(&report.launches)?;
        let (event, note) = match command {
            AttemptCommand::Park { reason } => {
                if let Some(note) = &reason {
                    crate::store::guard_text("park reason", note)?;
                    if note.trim().is_empty() {
                        return Err(Error::Admission("empty park reason".into()));
                    }
                }
                (AttemptEvent::OwnerParked, reason)
            }
            AttemptCommand::Resume { ack } => {
                let AttemptState::Parked(reason) = report.attempt.state() else {
                    return Err(Error::Admission("attempt is not parked".into()));
                };
                if !self.store.is_latest_attempt(id)? {
                    return Err(Error::Admission("a newer attempt owns this task".into()));
                }
                if ack != report.park_ack(&self.store)?.unwrap_or_default() {
                    return Err(Error::Admission("park reason not acknowledged".into()));
                }
                (AttemptEvent::OwnerResumed(*reason), None)
            }
            AttemptCommand::Rework => (AttemptEvent::OwnerRequestedRework, None),
        };
        if !undrained.is_empty()
            && (supervisor.is_none()
                || event != AttemptEvent::OwnerParked
                || undrained.iter().any(|l| l.state().is_terminal()))
        {
            return Err(Error::Admission(
                "owned launch scope not confirmed gone; stop it through tomted".into(),
            ));
        }
        let step = self.store.apply_with_note(id, event, note, now_ms())?;
        if let Some(sup) = supervisor {
            let scopes: Vec<_> = undrained
                .into_iter()
                .map(|l| ScopeId {
                    launch: l.id().clone(),
                    generation: l.generation(),
                })
                .collect();
            sup.fences().revoke_scopes(&scopes);
        }
        Ok(step
            .effects
            .into_iter()
            .map(|AttemptEffect::StopLaunch(id)| id)
            .collect())
    }

    /// Starts an Attempt on an active task. Refused while any earlier
    /// Attempt on it still holds it (`status::task_hold`): at most one
    /// Attempt that can act, and at most one open PR, per task.
    pub fn begin_attempt(&mut self, task: &str) -> Result<(AttemptId, TaskView)> {
        if self.store.running_shift()?.is_some() {
            return Err(Error::Admission(
                "owner launch refused during unattended shift".into(),
            ));
        }
        let view = self.show(task)?;
        if let Some(reason) = &view.spec.tombstone {
            return Err(Error::Invalid(format!(
                "{} is tombstoned ({reason})",
                view.spec.task_id
            )));
        }
        for earlier in self.store.attempts(&view.spec.task_id)? {
            let report = crate::status::attempt_report(&self.store, earlier)?;
            if let Some(why) = crate::status::task_hold(&report) {
                return Err(Error::Invalid(format!(
                    "{} already has attempt {} ({why}); see `tomte why {}`",
                    view.spec.task_id, report.id, view.spec.task_id
                )));
            }
        }
        let attempt = ids::new_attempt_id()?;
        self.store
            .insert_attempt(&attempt, &view.spec.task_id, now_ms())?;
        Ok((attempt, view))
    }

    /// Appends a Change event for the submission `push_op`.
    pub fn record_change(&mut self, push_op: &OpId, event: &ChangeEvent) -> Result<Change> {
        self.store.record_change(push_op, event, now_ms())
    }

    /// Marks every Attempt that has no Launch and no recorded setup
    /// failure: at daemon start no `try` is running, so a crash cut it off.
    pub fn close_orphan_attempts(&mut self) -> Result<usize> {
        self.store
            .close_orphan_attempts("interrupted before its Launch was registered", now_ms())
    }

    /// Marks an Attempt whose Launch setup failed before registration.
    pub fn mark_setup_failed(&mut self, attempt: &AttemptId, why: &str) -> Result<()> {
        self.store.mark_setup_failed(attempt, why, now_ms())
    }

    /// Records output the recorder could not take as `backpressure` gaps:
    /// excerpt, and raw when raw recording is enabled.
    pub fn record_backpressure(&mut self, launch: &LaunchId, bytes: usize) -> Result<()> {
        let now = now_ms();
        self.store.record_dropped(
            launch,
            GapClass::Excerpt,
            bytes,
            GapReason::Backpressure,
            now,
        )?;
        if self.config.raw_recording == RawRecording::Enabled {
            self.store.record_dropped(
                launch,
                GapClass::Raw,
                bytes,
                GapReason::Backpressure,
                now,
            )?;
        }
        Ok(())
    }

    /// Seals `launch`'s capsule, then those of its submissions' settled
    /// intents. Idempotent: sealing the same facts returns the same rows.
    pub fn seal_launch(&mut self, launch: &LaunchId) -> Result<Vec<u64>> {
        let mut sealed = vec![
            self.seal_capsule(&crate::capsule::Subject::launch(launch))?
                .id,
        ];
        let mut ops: Vec<OpId> = Vec::new();
        for submission in self.submissions(launch)? {
            ops.push(submission.push_op);
            ops.extend(submission.pr_op);
        }
        for op in ops {
            if self
                .store
                .intent(&op)?
                .is_some_and(|i| i.state().is_terminal())
            {
                sealed.push(self.seal_capsule(&crate::capsule::Subject::intent(&op))?.id);
            }
        }
        Ok(sealed)
    }

    /// Seals what a cut-off `try` session left unsealed: each terminal
    /// `try` Launch without a Launch capsule and each settled push or PR
    /// intent of their submissions without an intent capsule, independently.
    /// Returns the subjects sealed; a second call seals nothing.
    pub fn seal_unsealed(&mut self) -> Result<Vec<String>> {
        let (launches, ops) = self.store.unsealed_try_subjects()?;
        let mut sealed = Vec::new();
        for launch in &launches {
            self.seal_capsule(&crate::capsule::Subject::launch(launch))?;
            sealed.push(format!("launch:{launch}"));
        }
        for op in &ops {
            self.seal_capsule(&crate::capsule::Subject::intent(op))?;
            sealed.push(format!("intent:{op}"));
        }
        Ok(sealed)
    }

    /// Open Changes, by their submission's push op.
    pub fn open_changes(&self) -> Result<Vec<(OpId, Change)>> {
        self.store.open_changes()
    }

    /// The state database, for reads.
    pub fn store(&self) -> &Store {
        &self.store
    }

    pub(crate) fn lane_slot_available(&self, prior: &[ScopeId]) -> Result<bool> {
        let table = self.store.permits(self.config.permits)?;
        Ok(table.drained(prior) && table.reserved(Resource::Heavy) < self.config.permits.heavy)
    }

    /// The divergence records of `op`.
    pub fn divergences(&self, op: &OpId) -> Result<Vec<DivergenceRecord>> {
        self.store.divergences(op)
    }

    /// Rebuilds the task spec projection from `refs/tomte/tasks/*`, keeping
    /// intents and aliases. Fails without writing anything if any ref does
    /// not fold, or with [`Error::DiskPressure`] under low disk.
    pub fn reindex(&mut self) -> Result<store::ReindexCounts> {
        self.require_quiescent("reindex")?;
        self.require_admitted(WriteKind::Reindex)?;
        let refs = self.git.list_refs(TASK_PREFIX)?;
        let specs = refs
            .iter()
            .map(|(name, oid)| task::fold(&self.git, name, oid))
            .collect::<Result<Vec<_>>>()?;
        if self.git.list_refs(TASK_PREFIX)? != refs {
            return Err(Error::Invalid(
                "task refs changed during reindex; nothing was written, retry".into(),
            ));
        }
        self.store.reindex(&specs)
    }

    /// Task refs whose projection is missing or at another commit, and
    /// projected tasks without a ref. Refs with an unresolved intent are
    /// skipped: their projection is settled by reconciliation.
    pub fn projection_mismatches(&self) -> Result<Vec<String>> {
        let refs = self.git.list_refs(TASK_PREFIX)?;
        self.mismatches_against(&refs)
    }

    /// [`Self::projection_mismatches`] against an already captured ref set.
    pub(crate) fn mismatches_against(&self, refs: &[(RefName, Oid)]) -> Result<Vec<String>> {
        let mut mismatches = Vec::new();
        let projected = self.store.task_heads()?;
        for (name, oid) in refs {
            if !name.as_str().starts_with(TASK_PREFIX) {
                continue;
            }
            let task_id = name.as_str().strip_prefix(TASK_PREFIX).unwrap_or_default();
            let unresolved = self
                .store
                .latest_for(&SerialKey::LocalRef(name.clone()))?
                .is_some_and(|i| !i.state().is_terminal());
            let head = projected
                .iter()
                .find(|(id, _)| id == task_id)
                .map(|(_, h)| h);
            if !unresolved && head != Some(&oid.to_string()) {
                mismatches.push(format!(
                    "{name} is at {oid}, projection has {}",
                    head.map_or("nothing", String::as_str)
                ));
            }
        }
        for (task_id, head) in &projected {
            let ref_name = task_ref(task_id)?;
            if !refs.iter().any(|(name, _)| name == &ref_name) {
                mismatches.push(format!("projected task {task_id} ({head}) has no ref"));
            }
        }
        Ok(mismatches)
    }

    fn resolve_task(&self, task: &str) -> Result<String> {
        self.store.resolve_task(task)
    }

    /// The journal-before-CAS protocol for one task ref (module docs).
    fn mutate_ref(
        &mut self,
        ref_name: RefName,
        expected_old: RefValue,
        new: Oid,
    ) -> Result<Intent> {
        let op = ids::new_op_id()?;
        let staging = RefName::new(format!("{STAGING_PREFIX}{op}"))?;
        self.git
            .create_ref(&staging, &new, &format!("tomte pin {op}"))?;
        let target = IntentTarget::GitRef {
            ref_name: ref_name.clone(),
            expected_old: expected_old.clone(),
            expected_new: new.clone(),
        };
        // A mutation after a settled-not-applied one on the same ref is its
        // retry, linked through `supersedes_op_id`.
        let supersedes = self
            .store
            .latest_for(&SerialKey::LocalRef(ref_name.clone()))?
            .filter(|prior| prior.state().outcome() == Some(OwnerDecision::NotApplied))
            .map(|prior| prior.op_id().clone());
        let journaled = self.store.journal(
            Intent::new(op.clone(), target, supersedes),
            &[IntentEvent::Dispatch(Admission::Admitted)],
            now_ms(),
        );
        if let Err(refused) = journaled {
            // Nothing was journaled, so the pin is ours to drop.
            let _ = self.git.delete_retention_ref(&staging, &new);
            return Err(refused);
        }
        // `Executing` is durable: from here on a crash is reconciled.
        let lock = self.locks.acquire(&op)?;
        let child_stdin = lock.try_clone().map_err(io_at(&self.config.home))?;
        let exit = match self.git.spawn_cas(
            &ref_name,
            &expected_old,
            &new,
            &format!("tomte {op}"),
            child_stdin,
        ) {
            Ok(child) => wait_child(child, self.config.cas_timeout),
            // Nothing started, so nothing can still apply the CAS.
            Err(_) => ChildExit::NotStarted,
        };
        // The child has exited or is being stopped: from here on only the
        // lock tells whether anything still holds the CAS (a descendant could).
        drop(lock);
        let intent = match exit {
            ChildExit::Exited(status) if status.success() => self.record(
                &op,
                &IntentEvent::AuthoritativeSuccess(SuccessEvidence::LocalCasExitedOk),
            )?,
            ChildExit::Exited(_) | ChildExit::NotStarted => {
                self.observe_if_quiescent(&op, Some(&IntentEvent::AmbiguousError))?
            }
            ChildExit::TimedOut(mut child) => {
                self.record(&op, &IntentEvent::TimedOut)?;
                let _ = child.kill();
                let _ = child.wait();
                self.observe_if_quiescent(&op, None)?
            }
        };
        self.cleanup_if_settled(&intent)?;
        Ok(intent)
    }

    /// Observes the ref once no process holds the op's lock; otherwise
    /// records `unconfirmed` (if any) and leaves the outcome to recovery.
    fn observe_if_quiescent(
        &mut self,
        op: &OpId,
        unconfirmed: Option<&IntentEvent>,
    ) -> Result<Intent> {
        match self.locks.probe(op, self.config.quiescence_wait)? {
            Quiescence::Confirmed => self.observe_and_commit(op),
            Quiescence::NotConfirmed => match unconfirmed {
                Some(event) => self.record(op, event),
                None => self
                    .store
                    .intent(op)?
                    .ok_or_else(|| Error::NotFound(op.to_string())),
            },
        }
    }

    /// Takes and commits one ref observation with the child confirmed
    /// quiescent (TLA `ObserveRefForReconcile` + `CommitObservedSettlement`).
    fn observe_and_commit(&mut self, op: &OpId) -> Result<Intent> {
        let intent = self
            .store
            .intent(op)?
            .ok_or_else(|| Error::NotFound(op.to_string()))?;
        let IntentTarget::GitRef { ref_name, .. } = intent.target() else {
            return Ok(intent);
        };
        let observation = match self.git.read_ref(ref_name) {
            Ok(value) => Observation::Ref {
                value,
                local_child: Quiescence::Confirmed,
            },
            Err(_) => Observation::ProbeFailed,
        };
        let probe = ProbeSeq(intent.last_probe().0.saturating_add(1));
        self.record(op, &IntentEvent::ObservationTaken { probe, observation })?;
        self.record(op, &IntentEvent::ObservationCommitted)
    }

    /// Records `event` with the settlement effects in the same transaction:
    /// an applied task ref refreshes its projection and alias, and a new ref
    /// divergence is recorded durably.
    fn record(&mut self, op: &OpId, event: &IntentEvent) -> Result<Intent> {
        let git = &self.git;
        let now = now_ms();
        self.store.record(op, event, now, |conn, before, after| {
            settlement_effects(git, conn, before, after, now)
        })
    }

    fn cleanup_if_settled(&self, intent: &Intent) -> Result<()> {
        if !intent.state().is_terminal() {
            return Ok(());
        }
        let staging = RefName::new(format!("{STAGING_PREFIX}{}", intent.op_id()))?;
        if let RefValue::At(pinned) = self.git.read_ref(&staging)? {
            self.git.delete_retention_ref(&staging, &pinned)?;
        }
        self.locks.release(intent.op_id())
    }

    /// Startup reconciliation (module docs).
    fn recover(&mut self) -> Result<()> {
        for intent in self.store.unresolved()? {
            let op = intent.op_id().clone();
            let mut intent = match intent.state() {
                // Never journaled alone by this build; nothing crossed the
                // ordering point, and a restarted fence admits nothing.
                IntentState::Pending => self.record(
                    &op,
                    &IntentEvent::Dispatch(Admission::Refused(FenceRefusal::NotAuthorized)),
                )?,
                IntentState::Crossing
                | IntentState::Executing(_)
                | IntentState::OutcomeUnknown(_) => {
                    let restarted = intent.apply(&IntentEvent::DaemonRestarted);
                    match restarted {
                        Ok(next) if next.state() != intent.state() => {
                            self.record(&op, &IntentEvent::DaemonRestarted)?
                        }
                        Ok(_) | Err(_) => intent,
                    }
                }
                IntentState::ObservedApplied(_)
                | IntentState::ObservedNotApplied(_)
                | IntentState::ResolvedByOwner(_) => intent,
            };
            let mut awaiting_local_child = false;
            if matches!(intent.target(), IntentTarget::GitRef { .. }) && probing_idle(&intent) {
                match self.locks.probe(&op, self.config.quiescence_wait)? {
                    Quiescence::Confirmed => intent = self.observe_and_commit(&op)?,
                    Quiescence::NotConfirmed => awaiting_local_child = true,
                }
            }
            self.cleanup_if_settled(&intent)?;
            self.recovery.push(RecoveryNote {
                op,
                state: intent.why().state,
                awaiting_local_child,
            });
        }
        self.sweep_retention()
    }

    /// Drops staging pins and lock files that no unresolved intent needs.
    fn sweep_retention(&self) -> Result<()> {
        let unresolved = |op: &OpId| -> Result<bool> {
            Ok(self
                .store
                .intent(op)?
                .is_some_and(|i| !i.state().is_terminal()))
        };
        for (name, oid) in self.git.list_refs(STAGING_PREFIX)? {
            let op = OpId::new(
                name.as_str()
                    .strip_prefix(STAGING_PREFIX)
                    .unwrap_or_default(),
            )?;
            if !unresolved(&op)? {
                self.git.delete_retention_ref(&name, &oid)?;
            }
        }
        for op in self.locks.list()? {
            // An op without a journaled intent never spawned a child: the
            // lock is taken only after the journal commit.
            if !unresolved(&op)? {
                self.locks.release(&op)?;
            }
        }
        Ok(())
    }

    /// Journals a broker push intent (`Pending`) together with its
    /// submission, in one transaction, after the per-key admission rule.
    /// Refused under disk pressure, like any new mutation.
    pub fn journal_push(
        &mut self,
        intent: Intent,
        submission: &store::Submission,
    ) -> Result<Intent> {
        self.require_admitted(WriteKind::Mutation)?;
        if submission.push_op != *intent.op_id() {
            return Err(Error::Invalid(
                "submission names another push intent".into(),
            ));
        }
        if let Some((original, a)) = crate::lanes::replacement(self, &submission.launch)? {
            let launch = self
                .store
                .launch(&submission.launch)?
                .ok_or_else(|| Error::Admission("unregistered replacement builder".into()))?;
            let report = crate::status::attempt_report(&self.store, launch.attempt().clone())?;
            if intent.supersedes() != Some(&original)
                || submission.target_base != a.binding.base_oid
                || !a.can_dispatch(
                    report.view().change,
                    &intent,
                    &self.store.permits(self.config.permits)?,
                    report.view().intents,
                )
            {
                return Err(Error::Admission("stale replacement admission".into()));
            }
        } else if !matches!(
            intent.target(),
            IntentTarget::RemotePush {
                expected_remote_old: tomte_core::ids::RefValue::Absent,
                ..
            }
        ) {
            return Err(Error::Admission(
                "only an admitted replacement may lease an existing head".into(),
            ));
        }
        let now = now_ms();
        self.store.journal_with(intent, &[], now, |conn| {
            store::submissions::insert(conn, submission, now)
        })
    }

    /// Journals a broker PR intent (`Pending`), linking it to the submission
    /// of `push_op` in the same transaction, compare-and-set on the PR
    /// intent it supersedes ([`store::submissions::link_pr`]).
    pub fn journal_pr(&mut self, intent: Intent, push_op: &OpId) -> Result<Intent> {
        self.require_admitted(WriteKind::Mutation)?;
        let (pr_op, previous) = (intent.op_id().clone(), intent.supersedes().cloned());
        self.store.journal_with(intent, &[], now_ms(), |conn| {
            store::submissions::link_pr(conn, push_op, previous.as_ref(), &pr_op)
        })
    }

    /// The submission behind the push intent `push_op`.
    pub fn submission(&self, push_op: &OpId) -> Result<Option<store::Submission>> {
        self.store.submission(push_op)
    }

    /// The submission the PR intent `pr_op` is linked to.
    pub fn submission_for_pr(&self, pr_op: &OpId) -> Result<Option<store::Submission>> {
        self.store.submission_for_pr(pr_op)
    }

    /// `launch`'s submissions, newest first.
    pub fn submissions(&self, launch: &LaunchId) -> Result<Vec<store::Submission>> {
        self.store.submissions(launch)
    }

    /// Appends `event` to the journaled intent `op`; a refused event writes
    /// nothing.
    pub fn record_intent(&mut self, op: &OpId, event: &IntentEvent) -> Result<Intent> {
        self.record(op, event)
    }

    /// Settle a parked intent on the single writer without asserting a Git or forge observation.
    pub fn owner_resolve(
        &mut self,
        op: &OpId,
        resolution: &crate::control::Resolution,
    ) -> Result<Intent> {
        let intent = self
            .intent(op)?
            .ok_or_else(|| Error::NotFound(op.to_string()))?;
        let child = self.local_quiescence(&intent, self.config.quiescence_wait)?;
        let after = self
            .store
            .record(op, &resolution.event(child)?, now_ms(), |_, _, _| Ok(()))?;
        if let IntentTarget::RemotePush { remote, .. } = after.target() {
            let dir = self
                .home()
                .join(crate::gitbroker::BROKER_DIR)
                .join("trusted.git");
            if dir.exists() {
                let cleanup = crate::trusted::TrustedRepo::open(
                    Path::new("/usr/bin/git"),
                    &dir,
                    remote,
                    None,
                )
                .and_then(|repo| repo.unpin(&crate::gitbroker::pins(op)?.0));
                if let Err(err) = cleanup {
                    crate::daemon::log(&format!("keeping candidate pin for {op}: {err}"));
                }
            }
        }
        self.cleanup_if_settled(&after)?;
        Ok(after)
    }

    /// One intent, replayed from the journal.
    pub fn intent(&self, op: &OpId) -> Result<Option<Intent>> {
        self.store.intent(op)
    }

    /// Every unresolved intent, oldest first.
    pub fn unresolved_intents(&self) -> Result<Vec<Intent>> {
        self.store.unresolved()
    }

    /// The most recent intent on `key`.
    pub fn latest_intent(&self, key: &SerialKey) -> Result<Option<Intent>> {
        self.store.latest_for(key)
    }

    /// The state home.
    pub fn home(&self) -> &Path {
        &self.config.home
    }

    /// Registers a Launch in `Preparing` before its scope is spawned, in
    /// one transaction with its `resources` permit (judged against
    /// [`Config::permits`]) and, when `artifacts_staged`, the publication
    /// of its generation artifacts.
    pub fn register_launch(
        &mut self,
        launch: &Launch,
        scope_unit: &str,
        manifest: &[String],
        resources: &BTreeSet<Resource>,
        artifact_role: Option<tomte_core::evidence::ReviewRole>,
    ) -> Result<()> {
        let manifest =
            serde_json::to_string(manifest).map_err(|e| Error::Invalid(e.to_string()))?;
        let claims = store::LaunchClaims {
            resources: resources.clone(),
            capacity: self.config.permits,
            artifact_role,
        };
        self.store
            .register_guarded(launch, scope_unit, &manifest, &claims, now_ms(), || {
                crate::lanes::check_registration(self, launch, artifact_role)?;
                self.guard_task_launch(launch, &claims)
            })
    }

    /// Releases the resource permit of a scope the supervisor confirmed gone
    /// outside a journaled `ScopeReaped`/`ScopeConfirmedGone` (a setup
    /// failure or a stop that ended a `Preparing` Launch). A scope without a
    /// permit is left as it is.
    pub fn confirm_scope_gone(&mut self, scope: ScopeId) -> Result<()> {
        self.store
            .confirm_terminal_permit(&store::PermitOp::ConfirmGone(scope))
    }

    /// Appends an event the in-memory Launch accepted.
    pub fn record_launch_event(&mut self, launch: &LaunchId, event: LaunchEvent) -> Result<Launch> {
        self.store.record_launch_event(launch, event, now_ms())
    }

    /// One registered Launch, replayed from SQLite.
    pub fn launch(&self, launch: &LaunchId) -> Result<Option<Launch>> {
        self.store.launch(launch)
    }

    /// The restart step for Launches: every non-terminal Launch receives
    /// `DaemonRestarted`, durably. Each Launch that may still have a scope
    /// (non-terminal, or `Failed(ReapUnconfirmed)`, including one a crash
    /// during `Reaping` just produced) is returned with its recorded scope
    /// unit for the supervisor to adopt.
    pub fn restart_launches(&mut self) -> Result<Vec<(Launch, String)>> {
        self.store.restart_permits()?;
        let stoppable = self.store.stoppable_launches()?;
        let mut restarted = Vec::with_capacity(stoppable.len());
        for (launch, unit) in stoppable {
            let after = if launch.state().is_terminal() {
                launch
            } else {
                self.record_launch_event(launch.id(), LaunchEvent::DaemonRestarted)?
            };
            if may_have_scope(after.state()) {
                restarted.push((after, unit));
            }
        }
        Ok(restarted)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Best effort: a failed checkpoint leaves the WAL for the next one.
        let _ = self.store.checkpoint();
    }
}

/// Takes the state home's and the repository's single-writer locks.
pub(crate) fn take_locks(config: &Config) -> Result<Locks> {
    let writer = take_writer_lock(&config.home)?;
    let git = Git::open(&config.repo)?;
    let common = git.common_dir()?;
    let repo = try_lock_file(&common.join(REPO_LOCK_FILE), &common)?;
    // A restore's fetch child that outlived its process may still be writing
    // `refs/tomte/*`; no home may open or restore this repository until it
    // has exited.
    if probe_file(&common.join(RESTORE_FETCH_LOCK), config.quiescence_wait)?
        == Quiescence::NotConfirmed
    {
        return Err(Error::Backup(format!(
            "a restore's git fetch into {} is still running; retry when it exits",
            common.display()
        )));
    }
    Ok(Locks { writer, repo, git })
}

/// Binds the repository to one state home, recorded in its common Git
/// directory, so two homes never journal the same refs. `rebind` (restore)
/// takes the repository over.
pub(crate) fn claim_repo(common: &Path, home: &Path, rebind: bool) -> Result<()> {
    let home = fs::canonicalize(home).map_err(io_at(home))?;
    let marker = common.join(REPO_OWNER_FILE);
    match fs::read(&marker) {
        Ok(owner) if !rebind && owner != home.as_os_str().as_encoded_bytes() => {
            return Err(Error::RepoOwned {
                owner: String::from_utf8_lossy(&owner).into_owned(),
                marker,
            });
        }
        Ok(_) if !rebind => return Ok(()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_at(&marker)(e)),
    }
    let tmp = common.join(format!("{REPO_OWNER_FILE}.tmp"));
    fs::write(&tmp, home.as_os_str().as_encoded_bytes())
        .and_then(|()| File::open(&tmp)?.sync_all())
        .and_then(|()| fs::rename(&tmp, &marker))
        .map_err(io_at(&marker))
}

/// Creates the home (mode 0700) and takes its single-writer lock.
pub(crate) fn take_writer_lock(home: &Path) -> Result<File> {
    fs::create_dir_all(home).map_err(io_at(home))?;
    fs::set_permissions(home, fs::Permissions::from_mode(0o700)).map_err(io_at(home))?;
    try_lock_file(&home.join(LOCK_FILE), home)
}

fn try_lock_file(path: &Path, owner: &Path) -> Result<File> {
    let path = path.to_path_buf();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(io_at(&path))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(Error::WriterBusy(owner.to_path_buf())),
        Err(TryLockError::Error(e)) => Err(io_at(&path)(e)),
    }
}

fn probing_idle(intent: &Intent) -> bool {
    matches!(
        intent.state(),
        IntentState::OutcomeUnknown(Unknown {
            phase: UnknownPhase::Probing {
                reconcile: Reconcile::Idle,
                ..
            },
            ..
        })
    )
}

fn settlement_effects(
    git: &Git,
    conn: &Connection,
    before: &Intent,
    after: &Intent,
    now: u64,
) -> Result<()> {
    let IntentTarget::GitRef {
        ref_name,
        expected_old,
        expected_new,
    } = after.target()
    else {
        return Ok(());
    };
    let is_task = ref_name.as_str().starts_with(TASK_PREFIX);
    let newly_terminal = after.state().is_terminal() && !before.state().is_terminal();
    if is_task && newly_terminal && after.state().outcome() == Some(OwnerDecision::Applied) {
        // An owner resolution settles an intent, not the contents of its ref.
        // Project the observed tip even when it differs from the CAS target.
        match git.read_ref(ref_name)? {
            RefValue::At(tip) => {
                let spec = task::fold(git, ref_name, &tip)?;
                store::upsert_task(conn, &spec)?;
                store::ensure_alias(conn, &spec.task_id)?;
            }
            RefValue::Absent => {
                conn.execute(
                    "DELETE FROM task_specs WHERE task_id=?1",
                    [ref_name.as_str().trim_start_matches(TASK_PREFIX)],
                )?;
            }
        }
    }
    let parked = |intent: &Intent| match intent.state() {
        IntentState::OutcomeUnknown(Unknown {
            phase: UnknownPhase::ParkedDivergence(divergence),
            ..
        }) => Some(divergence.clone()),
        IntentState::Pending
        | IntentState::Crossing
        | IntentState::Executing(_)
        | IntentState::OutcomeUnknown(_)
        | IntentState::ObservedApplied(_)
        | IntentState::ObservedNotApplied(_)
        | IntentState::ResolvedByOwner(_) => None,
    };
    if let (None, Some(Divergence::Ref { observed })) = (parked(before), parked(after)) {
        store::record_divergence(
            conn,
            &DivergenceRecord {
                op_id: after.op_id().to_string(),
                ref_name: ref_name.to_string(),
                expected_old: ref_value_out(expected_old),
                expected_new: expected_new.to_string(),
                observed: ref_value_out(&observed),
                recorded_at: now,
            },
        )?;
    }
    Ok(())
}

enum ChildExit {
    Exited(ExitStatus),
    NotStarted,
    TimedOut(Child),
}

fn wait_child(mut child: Child, timeout: Duration) -> ChildExit {
    let deadline = Instant::now().checked_add(timeout);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return ChildExit::Exited(status),
            Ok(None) => {}
            // The child's state is unknown: treat it as still running.
            Err(_) => return ChildExit::TimedOut(child),
        }
        if deadline.is_none_or(|d| Instant::now() >= d) {
            return ChildExit::TimedOut(child);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
