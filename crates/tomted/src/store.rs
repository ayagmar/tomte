//! The SQLite WAL store: intent journal, task spec projection, display
//! aliases, divergence records (ADR-0001 §1, §5) and the Launch registry
//! (ADR-0002 §1).
//!
//! One `Store` owns the only connection, and the engine holds the state
//! home's writer lock, so there is a single writer. Every write is one
//! `BEGIN IMMEDIATE` transaction. The journal is event-sourced: an intent's
//! state is never stored as truth, only replayed from its events through the
//! core machine; the `state` column is a derived label for queries.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use tomte_core::ids::OpId;
use tomte_core::intent::{Intent, IntentEvent, JournalRefusal, SerialKey, check_journal_admission};
use tomte_core::record::RawRecording;

use crate::codec;
use crate::error::{Error, Result};
use crate::task::TaskSpec;

mod admission;
mod attempt_events;
mod changes;
mod cordons;
pub use cordons::ActiveCordon;
pub(crate) mod control_room;
mod evidence_records;
mod launches;
mod permits;
mod push_children;
mod recording;
mod review_rounds;
pub mod seats;
mod shift;
mod shift_run;
pub(crate) mod submissions;
mod waits;

pub use attempt_events::AttemptRecord;
pub use changes::label as change_label;
pub use evidence_records::ReviewIngestion;
pub use launches::{LaunchClaims, state_label};
pub use permits::{PermitCapacity, PermitOp};
pub use recording::{
    Excerpt, ExcerptSize, GapRecord, JournalRows, RawRecord, Recorded, gap_class_text,
    gap_reason_text, guard_structured, guard_text, guard_value,
};
pub use review_rounds::RoundInput;
pub use submissions::Submission;
pub use waits::WaitEvent;

/// The schema, one migration per version. Version N is `MIGRATIONS[N-1]`;
/// applied migrations are never edited, only appended to.
const MIGRATIONS: &[&str] = &[
    r"
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;

-- One row per journaled intent. `state` and `terminal` are derived from the
-- replayed events and kept for queries only.
CREATE TABLE intents (
    op_id      TEXT PRIMARY KEY,
    serial_key TEXT NOT NULL,
    target     TEXT NOT NULL,
    supersedes TEXT REFERENCES intents(op_id),
    state      TEXT NOT NULL,
    terminal   INTEGER NOT NULL CHECK (terminal IN (0, 1)),
    created_at INTEGER NOT NULL
) STRICT;

-- Per-ref serialization, enforced again below the core admission check.
CREATE UNIQUE INDEX intents_one_unresolved_per_key
    ON intents (serial_key) WHERE terminal = 0;

CREATE TABLE intent_events (
    op_id       TEXT NOT NULL REFERENCES intents(op_id),
    seq         INTEGER NOT NULL CHECK (seq >= 1),
    event       TEXT NOT NULL,
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (op_id, seq)
) STRICT;

-- Durable UnexpectedRefDivergence records (S1's minimal incident).
CREATE TABLE divergences (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    op_id        TEXT NOT NULL REFERENCES intents(op_id),
    ref_name     TEXT NOT NULL,
    expected_old TEXT,
    expected_new TEXT NOT NULL,
    observed     TEXT,
    recorded_at  INTEGER NOT NULL
) STRICT;

-- Derived from refs/tomte/tasks/*; `tomte tasks reindex` rebuilds it.
CREATE TABLE task_specs (
    task_id    TEXT PRIMARY KEY,
    title      TEXT NOT NULL,
    body       TEXT NOT NULL,
    acceptance TEXT NOT NULL,
    deps       TEXT NOT NULL,
    tombstone  TEXT,
    head_oid   TEXT NOT NULL,
    op_count   INTEGER NOT NULL
) STRICT;

-- SQLite-owned display aliases (#N). Never rebuilt from Git, never reused.
CREATE TABLE task_aliases (
    alias   INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL UNIQUE
) STRICT;
",
    r"
-- One row per registered Launch, written before its scope is spawned
-- (ADR-0002 §1). `state` and `terminal` are derived from the replayed events.
CREATE TABLE launches (
    launch_id  TEXT PRIMARY KEY,
    attempt_id TEXT NOT NULL,
    generation INTEGER NOT NULL CHECK (generation >= 0),
    scope_unit TEXT NOT NULL UNIQUE,
    manifest   TEXT NOT NULL,
    state      TEXT NOT NULL,
    terminal   INTEGER NOT NULL CHECK (terminal IN (0, 1)),
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE launch_events (
    launch_id   TEXT NOT NULL REFERENCES launches(launch_id),
    seq         INTEGER NOT NULL CHECK (seq >= 1),
    event       TEXT NOT NULL,
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (launch_id, seq)
) STRICT;
",
    r"
-- S1-06 data minimization (ADR-0001 §5). Class 1 (structured) stays in
-- the journal tables above and in replay_capsules; classes 2 and 3 below
-- are capped per Launch here as well as in tomte_core::record.

-- Class 2: excerpts, redacted before insert.
CREATE TABLE excerpts (
    launch_id   TEXT NOT NULL,
    seq         INTEGER NOT NULL CHECK (seq >= 1),
    text        TEXT NOT NULL,
    bytes       INTEGER NOT NULL CHECK (bytes = length(CAST(text AS BLOB))),
    redactions  INTEGER NOT NULL CHECK (redactions >= 0),
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (launch_id, seq)
) STRICT;

CREATE TRIGGER excerpts_cap BEFORE INSERT ON excerpts
WHEN (SELECT coalesce(sum(bytes), 0) FROM excerpts WHERE launch_id = NEW.launch_id)
       + NEW.bytes > 65536
  OR (SELECT coalesce(sum(bytes), 0) FROM excerpts) + NEW.bytes > 10485760
BEGIN SELECT RAISE(ABORT, 'excerpt cap exceeded'); END;

-- Class 3: raw prompts and PTY output, written only when enabled.
CREATE TABLE raw_records (
    launch_id   TEXT NOT NULL,
    seq         INTEGER NOT NULL CHECK (seq >= 1),
    kind        TEXT NOT NULL CHECK (kind IN ('prompt', 'pty')),
    data        BLOB NOT NULL,
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (launch_id, seq)
) STRICT;

CREATE TRIGGER raw_records_cap BEFORE INSERT ON raw_records
WHEN (SELECT coalesce(sum(length(data)), 0) FROM raw_records WHERE launch_id = NEW.launch_id)
       + length(NEW.data) > 10485760
BEGIN SELECT RAISE(ABORT, 'raw cap exceeded'); END;

-- Gap markers: what a cap, the raw policy, disk pressure or retention kept
-- out. `after_seq` is the last record stored before the gap began (0 for
-- none), a truncated record included; drops with the same reason and
-- nothing stored in between share a row. `expired` rows (after_seq 0) say
-- excerpts 1..through_seq were pruned.
CREATE TABLE recording_gaps (
    launch_id      TEXT NOT NULL,
    class          TEXT NOT NULL CHECK (class IN ('excerpt', 'raw')),
    reason         TEXT NOT NULL CHECK (reason IN
        ('launch_cap', 'project_cap', 'raw_disabled', 'disk_pressure', 'expired')),
    after_seq      INTEGER NOT NULL CHECK (after_seq >= 0),
    through_seq    INTEGER CHECK ((reason = 'expired') = (through_seq IS NOT NULL)),
    dropped_bytes  INTEGER NOT NULL CHECK (dropped_bytes > 0),
    dropped_chunks INTEGER NOT NULL CHECK (dropped_chunks > 0),
    first_at       INTEGER NOT NULL,
    last_at        INTEGER NOT NULL,
    PRIMARY KEY (launch_id, class, reason, after_seq)
) STRICT;

-- Sealed replay capsules: canonical JSON, validated before insert.
CREATE TABLE replay_capsules (
    capsule_id     INTEGER PRIMARY KEY AUTOINCREMENT,
    subject        TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    body           TEXT NOT NULL,
    sealed_at      INTEGER NOT NULL,
    UNIQUE (subject, body)
) STRICT;
",
    r"
-- S1-09: one row per broker submission, written in the transaction that
-- journals its push intent. It keeps the evidence the Change's evaluated
-- candidate needs (tree, target ref and base), so nothing depends on
-- trusted-repository refs, the forge API origin its PR is created on and
-- recovered from, and it links the push to its PR intent.
CREATE TABLE submissions (
    push_op     TEXT PRIMARY KEY REFERENCES intents(op_id),
    launch_id   TEXT NOT NULL,
    candidate   TEXT NOT NULL,
    tree_oid    TEXT NOT NULL,
    target_ref  TEXT NOT NULL,
    target_base TEXT NOT NULL,
    forge_origin TEXT NOT NULL,
    pr_op       TEXT UNIQUE REFERENCES intents(op_id),
    created_at  INTEGER NOT NULL
) STRICT;

CREATE INDEX submissions_by_launch ON submissions (launch_id, created_at);
",
    r"
-- S1-10: the task each Attempt works on. The Attempt's state is derived on
-- read from its Launches, intents and Change, never stored. `setup_failed`
-- says why an Attempt ended before its Launch was registered.
CREATE TABLE attempts (
    attempt_id   TEXT PRIMARY KEY,
    task_id      TEXT NOT NULL,
    setup_failed TEXT,
    created_at   INTEGER NOT NULL
) STRICT;

CREATE INDEX attempts_by_task ON attempts (task_id, created_at);
CREATE INDEX launches_by_attempt ON launches (attempt_id);

-- The Change of one submission, event-sourced like intents. `state` and
-- `terminal` are derived from the replayed events and kept for queries.
CREATE TABLE changes (
    push_op  TEXT PRIMARY KEY REFERENCES submissions(push_op),
    state    TEXT NOT NULL,
    terminal INTEGER NOT NULL CHECK (terminal IN (0, 1))
) STRICT;

CREATE TABLE change_events (
    push_op     TEXT NOT NULL REFERENCES changes(push_op),
    seq         INTEGER NOT NULL CHECK (seq >= 1),
    event       TEXT NOT NULL,
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (push_op, seq)
) STRICT;

-- Gap reason `backpressure`: SQLite cannot change a CHECK in place, so the
-- table is rebuilt with its rows.
CREATE TABLE recording_gaps_v5 (
    launch_id      TEXT NOT NULL,
    class          TEXT NOT NULL CHECK (class IN ('excerpt', 'raw')),
    reason         TEXT NOT NULL CHECK (reason IN
        ('launch_cap', 'project_cap', 'raw_disabled', 'disk_pressure', 'expired',
         'backpressure')),
    after_seq      INTEGER NOT NULL CHECK (after_seq >= 0),
    through_seq    INTEGER CHECK ((reason = 'expired') = (through_seq IS NOT NULL)),
    dropped_bytes  INTEGER NOT NULL CHECK (dropped_bytes > 0),
    dropped_chunks INTEGER NOT NULL CHECK (dropped_chunks > 0),
    first_at       INTEGER NOT NULL,
    last_at        INTEGER NOT NULL,
    PRIMARY KEY (launch_id, class, reason, after_seq)
) STRICT;
INSERT INTO recording_gaps_v5 SELECT * FROM recording_gaps;
DROP TABLE recording_gaps;
ALTER TABLE recording_gaps_v5 RENAME TO recording_gaps;
",
    r"
-- Derived from the intent journal in the same transaction as each event.
CREATE TABLE broker_poll_queue (op_id TEXT PRIMARY KEY REFERENCES intents(op_id)) STRICT;
CREATE TABLE attempt_events (
    attempt_id TEXT NOT NULL REFERENCES attempts(attempt_id),
    seq INTEGER NOT NULL CHECK (seq >= 1),
    event TEXT NOT NULL,
    acceptance_id TEXT,
    epoch INTEGER CHECK (epoch >= 0),
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (attempt_id, seq),
    UNIQUE (attempt_id, acceptance_id),
    UNIQUE (attempt_id, epoch)
) STRICT;
CREATE TRIGGER attempt_events_no_update BEFORE UPDATE ON attempt_events
BEGIN SELECT RAISE(ABORT, 'attempt events are append-only'); END;
CREATE TRIGGER attempt_events_no_delete BEFORE DELETE ON attempt_events
BEGIN SELECT RAISE(ABORT, 'attempt events are append-only'); END;

CREATE TABLE evidence_records (
    id INTEGER PRIMARY KEY,
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL CHECK (pr_number > 0),
    head_oid TEXT NOT NULL,
    base_oid TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK (epoch >= 0),
    lane TEXT NOT NULL CHECK (lane IN ('ci', 'review')),
    run_number INTEGER CHECK (run_number > 0),
    run_attempt INTEGER CHECK (run_attempt > 0),
    record TEXT NOT NULL,
    recorded_at INTEGER NOT NULL
) STRICT;
CREATE INDEX evidence_by_binding ON evidence_records
    (repo, pr_number, head_oid, base_oid, epoch, lane, id);

CREATE TABLE review_rounds (
    attempt_id TEXT NOT NULL REFERENCES attempts(attempt_id),
    epoch INTEGER NOT NULL CHECK (epoch >= 0),
    state TEXT NOT NULL CHECK (state IN ('open', 'replacement_admitted', 'passed', 'parked')),
    record TEXT NOT NULL,
    PRIMARY KEY (attempt_id, epoch)
) STRICT;

CREATE UNIQUE INDEX launches_by_scope ON launches (launch_id, generation);
-- One reservation per Launch scope, written before spawn (ADR-0003 §4).
-- Rows are never deleted: release is the confirmed `gone`, which is final.
-- `awaiting_probe` is set by a daemon restart until the scope is confirmed.
CREATE TABLE resource_permits (
    launch_id TEXT NOT NULL,
    generation INTEGER NOT NULL CHECK (generation >= 0),
    heavy INTEGER NOT NULL CHECK (heavy IN (0, 1)),
    browser INTEGER NOT NULL CHECK (browser IN (0, 1)),
    state TEXT NOT NULL CHECK (state IN ('reserved', 'live', 'adopted', 'reap_unconfirmed', 'gone')),
    awaiting_probe INTEGER NOT NULL CHECK (awaiting_probe IN (0, 1)),
    CHECK (awaiting_probe = 0 OR state IN ('adopted', 'reap_unconfirmed')),
    PRIMARY KEY (launch_id, generation),
    FOREIGN KEY (launch_id, generation) REFERENCES launches(launch_id, generation)
) STRICT;
CREATE INDEX resource_permits_occupied ON resource_permits (state) WHERE state != 'gone';
CREATE TRIGGER resource_permits_no_delete BEFORE DELETE ON resource_permits
BEGIN SELECT RAISE(ABORT, 'resource permits are released only by confirmed gone'); END;
CREATE TRIGGER resource_permits_forward BEFORE UPDATE ON resource_permits
WHEN OLD.state = 'gone'
  OR NEW.launch_id IS NOT OLD.launch_id OR NEW.generation IS NOT OLD.generation
  OR NEW.heavy IS NOT OLD.heavy OR NEW.browser IS NOT OLD.browser
  OR (NEW.state = 'reserved' AND OLD.state != 'reserved')
  OR (NEW.state = 'live' AND OLD.state NOT IN ('reserved', 'live'))
BEGIN SELECT RAISE(ABORT, 'resource permit transition refused'); END;

-- The Wait Ledger: an eligible item's immutable wait start and each
-- reconciliation's logical tick (kept after eligibility ends), plus one
-- clock row. Neither the high-water mark nor a logical tick moves back.
CREATE TABLE wait_ledger (
    attempt_id TEXT NOT NULL REFERENCES attempts(attempt_id),
    class TEXT NOT NULL CHECK (class IN ('reconcile', 'rework', 'scoped_recheck', 'round_one_review', 'ready')),
    wait_started_at INTEGER CHECK (wait_started_at >= 0),
    last_reconcile_tick INTEGER CHECK (last_reconcile_tick >= 0),
    PRIMARY KEY (attempt_id, class),
    CHECK (wait_started_at IS NOT NULL OR last_reconcile_tick IS NOT NULL),
    CHECK (last_reconcile_tick IS NULL OR class = 'reconcile')
) STRICT;
CREATE TRIGGER wait_ledger_monotonic BEFORE UPDATE ON wait_ledger
WHEN NEW.attempt_id IS NOT OLD.attempt_id OR NEW.class IS NOT OLD.class
  OR (OLD.wait_started_at IS NOT NULL AND NEW.wait_started_at IS NOT NULL
      AND NEW.wait_started_at != OLD.wait_started_at)
  OR (OLD.last_reconcile_tick IS NOT NULL
      AND (NEW.last_reconcile_tick IS NULL OR NEW.last_reconcile_tick < OLD.last_reconcile_tick))
BEGIN SELECT RAISE(ABORT, 'wait start is immutable and reconcile ticks only advance'); END;
CREATE TRIGGER wait_ledger_keeps_history BEFORE DELETE ON wait_ledger
WHEN OLD.last_reconcile_tick IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'reconciliation history is kept'); END;

CREATE TABLE wait_clock (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    high_water INTEGER NOT NULL CHECK (high_water >= 0),
    last_tick INTEGER CHECK (last_tick >= 0 AND last_tick <= high_water),
    logical_tick INTEGER NOT NULL CHECK (logical_tick >= 0),
    turn TEXT NOT NULL CHECK (turn IN ('due', 'yield_to_work')),
    CHECK (last_tick IS NOT NULL OR (high_water = 0 AND logical_tick = 0 AND turn = 'due'))
) STRICT;
CREATE TRIGGER wait_clock_monotonic BEFORE UPDATE ON wait_clock
WHEN NEW.high_water < OLD.high_water OR NEW.logical_tick < OLD.logical_tick
  OR (OLD.last_tick IS NOT NULL AND NEW.last_tick IS NULL)
BEGIN SELECT RAISE(ABORT, 'the wait clock only advances'); END;
CREATE TRIGGER wait_clock_kept BEFORE DELETE ON wait_clock
BEGIN SELECT RAISE(ABORT, 'the wait clock is kept'); END;

-- S2-03: each submission keeps its PR's repository, head branch, title and
-- body (without the intent marker, which is composed per PR intent), so an
-- owner finish or recovery never re-derives them. v5 rows are backfilled
-- from their push intent with the text v5 composed, so their PR bodies and
-- metadata digests are unchanged. Added in place rather than rebuilt:
-- `changes` refers to this table. New rows must carry all four.
ALTER TABLE submissions ADD COLUMN repo TEXT CHECK (length(repo) BETWEEN 1 AND 256);
ALTER TABLE submissions ADD COLUMN head_branch TEXT
    CHECK (length(head_branch) BETWEEN 1 AND 256);
-- A v5 generated title could include a 255-byte branch after its prefix.
-- Preserve that historic payload even when a new custom title would be refused.
ALTER TABLE submissions ADD COLUMN pr_title TEXT CHECK
    (length(pr_title) BETWEEN 1 AND 256 OR pr_title = 'tomte: ' || head_branch);
ALTER TABLE submissions ADD COLUMN pr_body TEXT
    CHECK (length(CAST(pr_body AS BLOB)) <= 1024);
UPDATE submissions SET
    repo = (SELECT json_extract(target, '$.repo') FROM intents WHERE op_id = push_op),
    head_branch = (SELECT json_extract(target, '$.branch') FROM intents WHERE op_id = push_op);
UPDATE submissions SET
    pr_title = 'tomte: ' || head_branch,
    pr_body = 'Candidate ' || candidate || ', prepared by Tomte for a human to land.';
CREATE TRIGGER submissions_pr_required_insert BEFORE INSERT ON submissions
WHEN NEW.repo IS NULL OR NEW.head_branch IS NULL OR NEW.pr_title IS NULL OR NEW.pr_body IS NULL
BEGIN SELECT RAISE(ABORT, 'submission PR repository, branch, title and body are required'); END;
CREATE TRIGGER submissions_pr_required_update
BEFORE UPDATE OF repo, head_branch, pr_title, pr_body ON submissions
WHEN NEW.repo IS NULL OR NEW.head_branch IS NULL OR NEW.pr_title IS NULL OR NEW.pr_body IS NULL
BEGIN SELECT RAISE(ABORT, 'submission PR repository, branch, title and body are required'); END;
",
    r"
CREATE INDEX resource_permits_unprobed ON resource_permits(awaiting_probe) WHERE awaiting_probe = 1;
-- No row is NOT evidence of absence (v6 push, or crash at spawn).
CREATE TABLE push_children (
    op_id TEXT PRIMARY KEY REFERENCES submissions(push_op),
    boot_id TEXT,
    pid_namespace INTEGER,
    pgid INTEGER,
    CHECK ((boot_id IS NULL AND pid_namespace IS NULL AND pgid IS NULL) OR
           (boot_id IS NOT NULL AND pid_namespace IS NOT NULL AND pid_namespace > 0
             AND pgid IS NOT NULL AND pgid BETWEEN 1 AND 2147483647))
) STRICT;
",
    r"
CREATE TABLE push_boot_witnesses (
    op_id TEXT PRIMARY KEY REFERENCES submissions(push_op),
    machine_id TEXT NOT NULL,
    boot_id TEXT NOT NULL
) STRICT;
",
    r"
CREATE TABLE active_launch_artifacts (
    attempt_id TEXT PRIMARY KEY,
    launch_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    role TEXT NOT NULL CHECK(role IN ('builder','reviewer')),
    FOREIGN KEY (launch_id,generation) REFERENCES launches(launch_id,generation)
) STRICT;
-- Terminal Launches without a permit cannot accept a new Launch event.
CREATE TABLE terminal_scope_absences (launch_id TEXT PRIMARY KEY REFERENCES launches(launch_id)) STRICT;
CREATE VIEW confirmed_launch_absence AS
 SELECT launch_id FROM terminal_scope_absences
 UNION ALL SELECT launch_id FROM resource_permits WHERE state='gone'
 UNION ALL SELECT launch_id FROM launch_events WHERE event IN ('ScopeReaped','ScopeConfirmedGone');
",
    "ALTER TABLE review_rounds ADD COLUMN rework_cause TEXT CHECK(rework_cause IN ('required_leaf','workflow_gate','review_findings'));",
    "ALTER TABLE attempts ADD COLUMN admission TEXT NOT NULL DEFAULT 'owner' CHECK(admission IN ('owner','scheduler'));",
    include_str!("store/schema-v12.sql"),
    include_str!("store/schema-v13.sql"),
    include_str!("store/schema-v14.sql"),
    include_str!("store/schema-v15.sql"),
    include_str!("store/schema-v16.sql"),
    include_str!("store/schema-v17.sql"),
];

/// The newest schema version this build knows.
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// The state database.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
    path: PathBuf,
    raw: RawRecording,
}

/// How a store is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StoreOptions {
    /// WAL target (`journal_size_limit`).
    pub wal_target_bytes: u64,
    /// The class 3 policy every raw write follows.
    pub raw: RawRecording,
}

/// What one `PASSIVE` checkpoint did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint {
    /// Frames in the WAL.
    pub log_frames: u64,
    /// Frames copied into the database.
    pub checkpointed_frames: u64,
}

impl Checkpoint {
    /// Whether every frame was copied, so the next write restarts the WAL.
    /// A reader holding an older snapshot leaves it incomplete; the WAL
    /// then keeps growing until that reader ends and a later checkpoint
    /// completes, while the free-space floor still refuses writes.
    pub fn complete(&self) -> bool {
        self.checkpointed_frames >= self.log_frames
    }
}

/// A recorded `UnexpectedRefDivergence`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DivergenceRecord {
    /// The intent.
    pub op_id: String,
    /// The ref.
    pub ref_name: String,
    /// Expected old value (`None` is absent).
    pub expected_old: Option<String>,
    /// Expected new value.
    pub expected_new: String,
    /// What was observed (`None` is absent).
    pub observed: Option<String>,
    /// When, in ms since the epoch.
    pub recorded_at: u64,
}

/// What a projection rebuild kept and wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReindexCounts {
    /// Task specs written.
    pub tasks: u64,
    /// Intents left untouched.
    pub intents: u64,
    /// Aliases left untouched (plus any assigned to unaliased tasks).
    pub aliases: u64,
}

impl Store {
    /// Opens (creating if needed) the database at `path`, applies the
    /// durability settings and migrates the schema. The WAL is truncated
    /// back to the default 64 MB target after each checkpoint.
    /// Raw recording is disabled.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(
            path,
            StoreOptions {
                wal_target_bytes: tomte_core::record::WAL_TARGET_BYTES,
                raw: RawRecording::Disabled,
            },
        )
    }

    /// [`Self::open`] with explicit options.
    pub fn open_with(path: &Path, options: StoreOptions) -> Result<Self> {
        let mut conn = Connection::open(path)?;
        configure(&conn, int(options.wal_target_bytes))?;
        migrate(&mut conn)?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            raw: options.raw,
        })
    }

    /// Opens the database read-only: no writer lock, no migration, no
    /// recovery. For reading while `tomted` serves the home (it reconciled
    /// at its own start). Refuses a database at another schema version.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(Error::NotFound(format!(
                "state database {}",
                path.display()
            )));
        }
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let found: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if found > SCHEMA_VERSION {
            return Err(Error::NewerSchema {
                found,
                supported: SCHEMA_VERSION,
            });
        }
        if found < SCHEMA_VERSION {
            return Err(Error::Invalid(format!(
                "state database is at schema {found}; a write command (or tomted) migrates it to {SCHEMA_VERSION}"
            )));
        }
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            raw: RawRecording::Disabled,
        })
    }

    /// The task id behind a task id or `#alias`.
    pub fn resolve_task(&self, task: &str) -> Result<String> {
        let digits = task.strip_prefix('#').unwrap_or(task);
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let alias: u64 = digits
                .parse()
                .map_err(|_| Error::Invalid(format!("alias {task} is out of range")))?;
            return self
                .task_for_alias(alias)?
                .ok_or_else(|| Error::NotFound(format!("alias #{alias}")));
        }
        if crate::ids::is_task_id(task) {
            Ok(task.to_owned())
        } else {
            Err(Error::Invalid(format!(
                "{task:?} is neither a task id (tm-...) nor an alias (#N)"
            )))
        }
    }

    /// The projected task behind an id or `#alias`.
    pub fn task_view(&self, task: &str) -> Result<crate::engine::TaskView> {
        let task_id = self.resolve_task(task)?;
        let (spec, alias) = self
            .task(&task_id)?
            .ok_or_else(|| Error::NotFound(format!("task {task_id}")))?;
        Ok(crate::engine::TaskView { spec, alias })
    }

    /// The intent behind an op id, or the latest intent on a task's ref.
    pub fn intent_for(&self, target: &str) -> Result<Intent> {
        if crate::ids::is_op_id(target) {
            return self
                .intent(&OpId::new(target)?)?
                .ok_or_else(|| Error::NotFound(format!("intent {target}")));
        }
        let task_id = self.resolve_task(target)?;
        self.latest_for(&SerialKey::LocalRef(crate::task::task_ref(&task_id)?))?
            .ok_or_else(|| Error::NotFound(format!("intent on task {task_id}")))
    }

    /// The database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A metadata value.
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    /// Sets a metadata value.
    pub fn set_meta(&mut self, key: &str, value: &str) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Loads one intent by replaying its journal.
    pub fn intent(&self, op: &OpId) -> Result<Option<Intent>> {
        load_intent(&self.conn, op)
    }

    /// Every unresolved intent, oldest first.
    pub fn unresolved(&self) -> Result<Vec<Intent>> {
        let ops = op_ids(
            &self.conn,
            "SELECT op_id FROM intents WHERE terminal = 0 ORDER BY rowid",
            [],
        )?;
        replay_all(&self.conn, ops)
    }

    /// One unknown broker intent after the poll cursor, in stable key order.
    /// Parked history does not consume poll slots.
    pub(crate) fn next_broker_unknown(&self, after: &str) -> Result<Option<OpId>> {
        self.cursor_op(
            "SELECT q.op_id FROM broker_poll_queue q WHERE q.op_id > ?1 AND NOT EXISTS (
                SELECT 1 FROM submissions s JOIN launches l ON l.launch_id=s.launch_id
                JOIN attempts a ON a.attempt_id=l.attempt_id JOIN task_specs t ON t.task_id=a.task_id
                WHERE q.op_id IN (s.push_op,s.pr_op)) ORDER BY q.op_id LIMIT 1",
            after,
        )
    }

    /// Materialize a Change even if an earlier post-settlement write failed.
    pub(crate) fn next_untracked(&self, after: &str) -> Result<Option<OpId>> {
        self.cursor_op(
            "SELECT s.push_op FROM submissions s JOIN intents pr ON pr.op_id=s.pr_op
            WHERE s.push_op > ?1 AND pr.state='ObservedApplied' AND NOT EXISTS
            (SELECT 1 FROM changes c WHERE c.push_op=s.push_op) ORDER BY s.push_op LIMIT 1",
            after,
        )
    }

    fn cursor_op(&self, sql: &str, after: &str) -> Result<Option<OpId>> {
        let find = |key: &str| -> Result<Option<OpId>> {
            let id: Option<String> = self
                .conn
                .query_row(sql, [key], |row| row.get(0))
                .optional()?;
            Ok(id.map(OpId::new).transpose()?)
        };
        match find(after)? {
            None if !after.is_empty() => find(""),
            next => Ok(next),
        }
    }

    /// The most recent intent on `key`.
    pub fn latest_for(&self, key: &SerialKey) -> Result<Option<Intent>> {
        let ops = op_ids(
            &self.conn,
            "SELECT op_id FROM intents WHERE serial_key = ?1
             ORDER BY rowid DESC LIMIT 1",
            [serial_key_text(key)],
        )?;
        Ok(replay_all(&self.conn, ops)?.into_iter().next())
    }

    /// Journals `intent` and its first `events` in one transaction, after
    /// the core journal admission rule (per-ref serialization) accepts it.
    pub fn journal(&mut self, intent: Intent, events: &[IntentEvent], now: u64) -> Result<Intent> {
        self.journal_with(intent, events, now, |_| Ok(()))
    }

    /// [`Self::journal`], running `effects` in the same transaction after the
    /// intent is inserted.
    pub fn journal_with<F>(
        &mut self,
        intent: Intent,
        events: &[IntentEvent],
        now: u64,
        effects: F,
    ) -> Result<Intent>
    where
        F: FnOnce(&Connection) -> Result<()>,
    {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let key = serial_key_text(&intent.target().serial_key());
        let related = op_ids(
            &tx,
            "SELECT op_id FROM intents
             WHERE (serial_key = ?1 AND terminal = 0) OR op_id = ?2 OR op_id = ?3",
            params![
                key,
                intent.op_id().as_str(),
                intent.supersedes().map(OpId::as_str)
            ],
        )?;
        let journal = replay_all(&tx, related)?;
        check_journal_admission(&journal, &intent).map_err(|refusal| match refusal {
            JournalRefusal::RefBusy(op) => Error::RefBusy {
                ref_name: key.clone(),
                op,
            },
            JournalRefusal::NotPending
            | JournalRefusal::NoOpTarget
            | JournalRefusal::DuplicateOpId
            | JournalRefusal::SupersededUnknown
            | JournalRefusal::SupersededNotTerminal
            | JournalRefusal::SupersededOtherRef => Error::Admission(format!("{refusal:?}")),
        })?;
        let target = codec::encode_target(intent.target());
        guard_structured("intent target", &target)?;
        guard_text("op id", intent.op_id().as_str())?;
        guard_text("serial key", &key)?;
        if let Some(supersedes) = intent.supersedes() {
            guard_text("supersedes", supersedes.as_str())?;
        }
        tx.execute(
            "INSERT INTO intents (op_id, serial_key, target, supersedes, state, terminal, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
            params![
                intent.op_id().as_str(),
                key,
                target,
                intent.supersedes().map(OpId::as_str),
                intent.why().state,
                int(now)
            ],
        )?;
        let mut current = intent;
        let mut seq = 0u64;
        for event in events {
            current = append(&tx, &current, seq, event, now)?;
            seq = seq.saturating_add(1);
        }
        effects(&tx)?;
        tx.commit()?;
        Ok(current)
    }

    /// Applies `event` to the journaled intent `op` and appends it, running
    /// `effects(tx, before, after)` in the same transaction. A refused event
    /// writes nothing.
    pub fn record<F>(
        &mut self,
        op: &OpId,
        event: &IntentEvent,
        now: u64,
        effects: F,
    ) -> Result<Intent>
    where
        F: FnOnce(&Connection, &Intent, &Intent) -> Result<()>,
    {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = load_intent(&tx, op)?.ok_or_else(|| Error::NotFound(op.to_string()))?;
        let seq = event_count(&tx, op)?;
        let after = append(&tx, &before, seq, event, now)?;
        effects(&tx, &before, &after)?;
        tx.commit()?;
        Ok(after)
    }

    /// The divergence records of `op`, oldest first.
    pub fn divergences(&self, op: &OpId) -> Result<Vec<DivergenceRecord>> {
        self.divergences_where("WHERE op_id = ?1", &[op.as_str()])
    }

    /// Every divergence record, oldest first.
    pub fn all_divergences(&self) -> Result<Vec<DivergenceRecord>> {
        self.divergences_where("", &[])
    }

    fn divergences_where(&self, filter: &str, args: &[&str]) -> Result<Vec<DivergenceRecord>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT op_id, ref_name, expected_old, expected_new, observed, recorded_at
             FROM divergences {filter} ORDER BY id"
        ))?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), |r| {
            Ok(DivergenceRecord {
                op_id: r.get(0)?,
                ref_name: r.get(1)?,
                expected_old: r.get(2)?,
                expected_new: r.get(3)?,
                observed: r.get(4)?,
                recorded_at: uint(r.get(5)?),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The projected spec and alias of `task_id`.
    pub fn task(&self, task_id: &str) -> Result<Option<(TaskSpec, Option<u64>)>> {
        let row = self
            .conn
            .query_row(
                "SELECT s.task_id, s.title, s.body, s.acceptance, d.depends_on, s.tombstone,
                        s.head_oid, s.op_count, a.alias, json_object('lane',d.lane,'write_paths',json(d.write_paths),'review_seats',CASE d.dual_review WHEN 1 THEN 'dual' ELSE 'single' END)
                 FROM task_specs s JOIN task_deps d ON d.task_id=s.task_id AND d.spec_oid=s.head_oid LEFT JOIN task_aliases a USING (task_id)
                 WHERE s.task_id = ?1",
                [task_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, u32>(7)?,
                        r.get::<_, Option<i64>>(8)?.map(uint),
                        r.get::<_, String>(9)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            task_id,
            title,
            body,
            acceptance,
            deps,
            tombstone,
            head_oid,
            op_count,
            alias,
            policy,
        )) = row
        else {
            return Ok(None);
        };
        let list = |json: &str| {
            serde_json::from_str::<Vec<String>>(json).map_err(|e| Error::CorruptTask {
                ref_name: task_id.clone(),
                detail: format!("projection row: {e}"),
            })
        };
        let spec = TaskSpec {
            acceptance: list(&acceptance)?,
            deps: list(&deps)?,
            policy: serde_json::from_str(&policy).map_err(|e| Error::Invalid(e.to_string()))?,
            task_id: task_id.clone(),
            title,
            body,
            tombstone,
            head_oid,
            op_count,
        };
        Ok(Some((spec, alias)))
    }

    /// The task id behind display alias `#alias`.
    pub fn task_for_alias(&self, alias: u64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT task_id FROM task_aliases WHERE alias = ?1",
                [int(alias)],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Replaces every task spec row with `specs` in one transaction, leaving
    /// intents, events, divergences and aliases as they are.
    pub fn reindex(&mut self, specs: &[TaskSpec]) -> Result<ReindexCounts> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM task_specs", [])?;
        for spec in specs {
            upsert_task(&tx, spec)?;
            ensure_alias(&tx, &spec.task_id)?;
        }
        let count = |sql: &str| tx.query_row(sql, [], |r| r.get::<_, i64>(0).map(uint));
        let counts = ReindexCounts {
            tasks: count("SELECT count(*) FROM task_specs")?,
            intents: count("SELECT count(*) FROM intents")?,
            aliases: count("SELECT count(*) FROM task_aliases")?,
        };
        tx.commit()?;
        Ok(counts)
    }

    /// Every projected task id with its head, sorted.
    pub fn task_heads(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT t.task_id,t.head_oid FROM task_specs t JOIN task_deps d ON d.task_id=t.task_id AND d.spec_oid=t.head_oid ORDER BY t.task_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Writes a consistent online backup of the database to `dest`.
    pub fn backup_to(&self, dest: &Path) -> Result<()> {
        self.conn.backup(
            rusqlite::MAIN_DB,
            dest,
            None::<fn(rusqlite::backup::Progress)>,
        )?;
        Ok(())
    }

    /// A `PASSIVE` WAL checkpoint (ADR-0001 §5); never blocks readers.
    /// After it, the next write restarts the WAL and truncates it to the
    /// target (`journal_size_limit`).
    pub fn checkpoint(&self) -> Result<Checkpoint> {
        // Columns: busy (always 0 for PASSIVE), WAL frames, frames copied;
        // -1 when the database is not in WAL mode.
        let (log, done): (i64, i64) =
            self.conn
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                    Ok((r.get(1)?, r.get(2)?))
                })?;
        Ok(Checkpoint {
            log_frames: uint(log),
            checkpointed_frames: uint(done),
        })
    }

    /// The WAL file's current size in bytes (0 when there is none).
    pub fn wal_bytes(&self) -> Result<u64> {
        let mut wal = self.path.clone().into_os_string();
        wal.push("-wal");
        match std::fs::metadata(&wal) {
            Ok(meta) => Ok(meta.len()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(e) => Err(crate::error::io_at(Path::new(&wal))(e)),
        }
    }
}

/// Upserts a projected task spec.
pub fn upsert_task(conn: &Connection, spec: &TaskSpec) -> Result<()> {
    let list = |v: &Vec<String>| serde_json::to_string(v).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "INSERT INTO task_specs (task_id, title, body, acceptance, deps, tombstone, head_oid, op_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (task_id) DO UPDATE SET
            title = excluded.title, body = excluded.body, acceptance = excluded.acceptance,
            deps = excluded.deps, tombstone = excluded.tombstone,
            head_oid = excluded.head_oid, op_count = excluded.op_count",
        params![
            spec.task_id,
            spec.title,
            spec.body,
            list(&spec.acceptance),
            list(&spec.deps),
            spec.tombstone,
            spec.head_oid,
            spec.op_count
        ],
    )?;
    let policy = serde_json::to_string(&spec.policy).map_err(|e| Error::Invalid(e.to_string()))?;
    conn.execute("INSERT INTO task_deps(task_id,spec_oid,depends_on,lane,write_paths,dual_review,version)
         VALUES(?1,?2,?3,json_extract(?4,'$.lane'),json_extract(?4,'$.write_paths'),
                json_extract(?4,'$.review_seats')='dual',coalesce((SELECT seq FROM sqlite_sequence WHERE name='sse_events'),0)+1)
         ON CONFLICT(task_id) DO UPDATE SET spec_oid=excluded.spec_oid,depends_on=excluded.depends_on,
            lane=excluded.lane,write_paths=excluded.write_paths,dual_review=excluded.dual_review,version=excluded.version", params![spec.task_id,spec.head_oid,list(&spec.deps),policy])?;
    Ok(())
}

/// Gives `task_id` the next display alias if it has none.
pub fn ensure_alias(conn: &Connection, task_id: &str) -> Result<()> {
    conn.execute(
        // An upsert would burn an AUTOINCREMENT value on conflict, so aliases
        // would skip numbers; insert only when the task has none.
        "INSERT INTO task_aliases (task_id)
         SELECT ?1 WHERE NOT EXISTS (SELECT 1 FROM task_aliases WHERE task_id = ?1)",
        [task_id],
    )?;
    Ok(())
}

/// Records an `UnexpectedRefDivergence`.
pub fn record_divergence(conn: &Connection, record: &DivergenceRecord) -> Result<()> {
    for (what, value) in [
        ("divergence op id", Some(record.op_id.as_str())),
        ("divergence ref", Some(record.ref_name.as_str())),
        ("divergence expected old", record.expected_old.as_deref()),
        (
            "divergence expected new",
            Some(record.expected_new.as_str()),
        ),
        ("divergence observed", record.observed.as_deref()),
    ] {
        if let Some(value) = value {
            guard_text(what, value)?;
        }
    }
    conn.execute(
        "INSERT INTO divergences (op_id, ref_name, expected_old, expected_new, observed, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            record.op_id,
            record.ref_name,
            record.expected_old,
            record.expected_new,
            record.observed,
            int(record.recorded_at)
        ],
    )?;
    Ok(())
}

/// The stored form of a serialization key.
pub fn serial_key_text(key: &SerialKey) -> String {
    let parts: Vec<&str> = match key {
        SerialKey::LocalRef(name) => vec!["local-ref", name.as_str()],
        SerialKey::RemoteBranch(remote, branch) => {
            vec!["remote-branch", remote.as_str(), branch.as_str()]
        }
        SerialKey::PullRequest(repo, branch) => {
            vec!["pull-request", repo.as_str(), branch.as_str()]
        }
    };
    serde_json::to_string(&parts).unwrap_or_default()
}

fn configure(conn: &Connection, journal_size_limit: i64) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    let mode: String = conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(Error::Invalid(format!(
            "state database refused WAL mode (journal_mode = {mode})"
        )));
    }
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "wal_autocheckpoint", 1000)?;
    conn.pragma_update(None, "journal_size_limit", journal_size_limit)?;
    let read = |name: &str| conn.pragma_query_value(None, name, |r| r.get::<_, i64>(0));
    let applied = [
        ("synchronous", read("synchronous")?, 2),
        ("foreign_keys", read("foreign_keys")?, 1),
        ("wal_autocheckpoint", read("wal_autocheckpoint")?, 1000),
        (
            "journal_size_limit",
            read("journal_size_limit")?,
            journal_size_limit,
        ),
        ("busy_timeout", read("busy_timeout")?, 5000),
    ];
    if let Some((name, got, want)) = applied.iter().find(|(_, got, want)| got != want) {
        return Err(Error::Invalid(format!(
            "state database setting {name} is {got}, expected {want}"
        )));
    }
    Ok(())
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let found: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if found > SCHEMA_VERSION {
        return Err(Error::NewerSchema {
            found,
            supported: SCHEMA_VERSION,
        });
    }
    let start = usize::try_from(found).unwrap_or(0);
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(start) {
        tx.execute_batch(sql)?;
        if index == 5 {
            for op in op_ids(&tx, "SELECT op_id FROM intents WHERE terminal=0", [])? {
                if load_intent(&tx, &op)?.is_some_and(|i| crate::gitbroker::pollable(&i)) {
                    tx.execute("INSERT INTO broker_poll_queue VALUES (?1)", [op.as_str()])?;
                }
            }
        }
        if index == 11 {
            shift::install_cursor_triggers(&tx)?;
        }
        if index == 15 {
            shift::cursor_triggers(&tx, &["steering"])?;
        }
        if index == 14 {
            shift::cursor_triggers(&tx, &["steering", "host_sample_key", "infra_streak"])?;
        }
        if index == 13 {
            shift::cursor_triggers(
                &tx,
                &[
                    "attempt_specs",
                    "conflict_tickets",
                    "receipt_evidence",
                    "builder_grants",
                    "dag_snapshots",
                    "shifts",
                    "shift_attempts",
                    "review_seats",
                ],
            )?;
        }
        if index == 7 {
            let pending = op_ids(
                &tx,
                "SELECT s.push_op FROM submissions s JOIN intents i ON i.op_id=s.push_op WHERE i.terminal=0",
                [],
            )?;
            if !pending.is_empty() {
                let witness = crate::quiescence::BootWitness::current()?;
                for op in pending {
                    push_children::insert_witness(&tx, &op, &witness)?;
                }
            }
        }
        tx.pragma_update(
            None,
            "user_version",
            i64::try_from(index.saturating_add(1)).unwrap_or(i64::MAX),
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn append(
    tx: &Transaction<'_>,
    current: &Intent,
    seq_before: u64,
    event: &IntentEvent,
    now: u64,
) -> Result<Intent> {
    let next = current.apply(event).map_err(|refusal| {
        Error::Invalid(format!(
            "intent {} refused {event:?}: {refusal:?}",
            current.op_id()
        ))
    })?;
    let encoded = codec::encode_event(event);
    guard_structured("intent event", &encoded)?;
    guard_text("intent state", next.why().state)?;
    tx.execute(
        "INSERT INTO intent_events (op_id, seq, event, recorded_at) VALUES (?1, ?2, ?3, ?4)",
        params![
            current.op_id().as_str(),
            int(seq_before.saturating_add(1)),
            encoded,
            int(now)
        ],
    )?;
    tx.execute(
        "UPDATE intents SET state = ?2, terminal = ?3 WHERE op_id = ?1",
        params![
            current.op_id().as_str(),
            next.why().state,
            next.state().is_terminal()
        ],
    )?;
    let was_due = crate::gitbroker::pollable(current);
    let due = crate::gitbroker::pollable(&next);
    if was_due != due {
        let sql = if due {
            "INSERT INTO broker_poll_queue VALUES (?1)"
        } else {
            "DELETE FROM broker_poll_queue WHERE op_id=?1"
        };
        tx.execute(sql, [next.op_id().as_str()])?;
    }
    Ok(next)
}

fn event_count(conn: &Connection, op: &OpId) -> Result<u64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM intent_events WHERE op_id = ?1",
        [op.as_str()],
        |r| r.get::<_, i64>(0).map(uint),
    )?)
}

fn op_ids<P: rusqlite::Params>(conn: &Connection, sql: &str, params: P) -> Result<Vec<OpId>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, |r| r.get::<_, String>(0))?;
    let mut ops = Vec::new();
    for row in rows {
        ops.push(OpId::new(row?)?);
    }
    ops.dedup();
    Ok(ops)
}

fn replay_all(conn: &Connection, ops: Vec<OpId>) -> Result<Vec<Intent>> {
    ops.iter()
        .map(|op| load_intent(conn, op)?.ok_or_else(|| Error::NotFound(op.to_string())))
        .collect()
}

fn load_intent(conn: &Connection, op: &OpId) -> Result<Option<Intent>> {
    let corrupt = |detail: String| Error::CorruptJournal {
        op: op.clone(),
        detail,
    };
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT target, supersedes FROM intents WHERE op_id = ?1",
            [op.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((target, supersedes)) = row else {
        return Ok(None);
    };
    let target = codec::decode_target(&target).map_err(corrupt)?;
    let supersedes = supersedes
        .map(OpId::new)
        .transpose()
        .map_err(|e| corrupt(format!("supersedes: {e:?}")))?;
    let mut intent = Intent::new(op.clone(), target, supersedes);
    let mut stmt =
        conn.prepare("SELECT seq, event FROM intent_events WHERE op_id = ?1 ORDER BY seq")?;
    let rows = stmt.query_map([op.as_str()], |r| {
        Ok((uint(r.get::<_, i64>(0)?), r.get::<_, String>(1)?))
    })?;
    let mut expected_seq = 1u64;
    for row in rows {
        let (seq, json) = row?;
        if seq != expected_seq {
            return Err(corrupt(format!(
                "event {seq} where {expected_seq} was expected"
            )));
        }
        expected_seq = expected_seq.saturating_add(1);
        let event = codec::decode_event(&json).map_err(|e| corrupt(format!("event {seq}: {e}")))?;
        intent = intent
            .apply(&event)
            .map_err(|refusal| corrupt(format!("event {seq} refused on replay: {refusal:?}")))?;
    }
    Ok(Some(intent))
}

/// SQLite integers are signed; Tomte's counters and times fit in `i64`.
fn int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn uint(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use tomte_core::fence::Admission;
    use tomte_core::ids::{Oid, RefName, RefValue};
    use tomte_core::intent::IntentTarget;

    use super::*;

    fn intent(op: &str, new: char) -> Intent {
        Intent::new(
            OpId::new(op).unwrap(),
            IntentTarget::GitRef {
                ref_name: RefName::new("refs/tomte/tasks/tm-0000000000000001").unwrap(),
                expected_old: RefValue::Absent,
                expected_new: Oid::parse(&new.to_string().repeat(40)).unwrap(),
            },
            None,
        )
    }

    /// Catches per-ref serialization depending on the CLI's early check: the
    /// store refuses a second unresolved intent on the same ref and writes
    /// nothing for it, and the partial unique index refuses it even when the
    /// core admission check is bypassed.
    #[test]
    fn one_unresolved_intent_per_ref_is_enforced_twice() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        let dispatch = [IntentEvent::Dispatch(Admission::Admitted)];
        store.journal(intent("op-a", 'a'), &dispatch, 1).unwrap();

        let refused = store.journal(intent("op-b", 'b'), &dispatch, 2);
        assert!(matches!(refused, Err(Error::RefBusy { ref op, .. }) if op.as_str() == "op-a"));
        assert!(store.intent(&OpId::new("op-b").unwrap()).unwrap().is_none());
        assert_eq!(
            event_count(&store.conn, &OpId::new("op-b").unwrap()).unwrap(),
            0
        );

        let key = serial_key_text(&intent("op-c", 'c').target().serial_key());
        let raw = store.conn.execute(
            "INSERT INTO intents (op_id, serial_key, target, state, terminal, created_at)
             VALUES ('op-c', ?1, '{}', 'Executing', 0, 3)",
            [key],
        );
        assert!(raw.is_err(), "the partial unique index must refuse it");
    }

    /// The SQL triggers repeat the core caps; this keeps the two in step and
    /// proves an insert that skips the planner still cannot pass the cap.
    #[test]
    fn cap_triggers_match_the_core_caps() {
        use tomte_core::record::{EXCERPT_CAP_PER_LAUNCH, RAW_CAP_PER_LAUNCH};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let excerpt = |seq: i64, len: u64| {
            let text = "x".repeat(usize::try_from(len).unwrap());
            store.conn.execute(
                "INSERT INTO excerpts (launch_id, seq, text, bytes, redactions, recorded_at)
                 VALUES ('l', ?1, ?2, ?3, 0, 0)",
                params![seq, text, int(len)],
            )
        };
        excerpt(1, EXCERPT_CAP_PER_LAUNCH - 1).unwrap();
        excerpt(2, 1).unwrap();
        assert!(excerpt(3, 1).is_err(), "one byte over the excerpt cap");
        let raw = |seq: i64, len: u64| {
            store.conn.execute(
                "INSERT INTO raw_records (launch_id, seq, kind, data, recorded_at)
                 VALUES ('l', ?1, 'pty', zeroblob(?2), 0)",
                params![seq, int(len)],
            )
        };
        raw(1, RAW_CAP_PER_LAUNCH).unwrap();
        assert!(raw(2, 1).is_err(), "one byte over the raw cap");
    }

    /// A state home written by the S1-08 build (schema 2) opens with its
    /// journal intact and gains the recording tables (schema 3). The reverse
    /// is refused by the `NewerSchema` check: an S1-08 build does not open
    /// schema 3.
    #[test]
    fn schema_2_database_migrates_in_place() {
        assert_eq!(SCHEMA_VERSION, 17);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        {
            let conn = Connection::open(&path).unwrap();
            for migration in &MIGRATIONS[..2] {
                conn.execute_batch(migration).unwrap();
            }
            conn.pragma_update(None, "user_version", 2).unwrap();
            conn.execute(
                "INSERT INTO task_aliases (task_id) VALUES ('tm-0000000000000001')",
                [],
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let version: i64 = store
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(
            store.task_for_alias(1).unwrap().as_deref(),
            Some("tm-0000000000000001")
        );
        assert!(
            store
                .gaps(&tomte_core::ids::LaunchId::new("l").unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn schema_5_preserves_applied_push_without_pr() {
        use tomte_core::fence::Admission;
        use tomte_core::ids::{BranchName, LaunchId, Oid, RefName, RefValue, Remote, Repo};
        use tomte_core::intent::{IntentTarget, OwnerDecision, SuccessEvidence};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let conn = Connection::open(&path).unwrap();
        for migration in &MIGRATIONS[..5] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 5).unwrap();
        let mut old = Store {
            conn,
            path: path.clone(),
            raw: RawRecording::Disabled,
        };
        let branch = BranchName::new("tomte/launch-1").unwrap();
        let candidate = Oid::parse(&"c".repeat(40)).unwrap();
        let (pr_title, pr_body) = crate::gitbroker::pr_defaults(&branch, &candidate);
        let submission = Submission {
            push_op: OpId::new("op-push").unwrap(),
            launch: LaunchId::new("launch-1").unwrap(),
            candidate,
            tree: Oid::parse(&"a".repeat(40)).unwrap(),
            target_ref: RefName::new("refs/heads/main").unwrap(),
            target_base: Oid::parse(&"b".repeat(40)).unwrap(),
            forge_origin: "https://api.github.com".into(),
            repo: Repo::new("acme/widgets").unwrap(),
            branch,
            pr_title,
            pr_body,
            pr_op: None,
        };
        let intent = Intent::new(
            submission.push_op.clone(),
            IntentTarget::RemotePush {
                remote: Remote::new("origin").unwrap(),
                repo: submission.repo.clone(),
                branch: submission.branch.clone(),
                expected_remote_old: RefValue::Absent,
                candidate: submission.candidate.clone(),
            },
            None,
        );
        let applied = old
            .journal_with(
                intent,
                &[
                    IntentEvent::Dispatch(Admission::Admitted),
                    IntentEvent::AuthoritativeSuccess(SuccessEvidence::PushExitedOk),
                ],
                1,
                // The v5 row shape: no PR repository, branch or text yet.
                |conn| {
                    conn.execute(
                        "INSERT INTO submissions (push_op, launch_id, candidate, tree_oid,
                             target_ref, target_base, forge_origin, pr_op, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 1)",
                        params![
                            submission.push_op.as_str(),
                            submission.launch.as_str(),
                            submission.candidate.as_str(),
                            submission.tree.as_str(),
                            submission.target_ref.as_str(),
                            submission.target_base.as_str(),
                            submission.forge_origin,
                        ],
                    )?;
                    Ok(())
                },
            )
            .unwrap();
        // A Change row refers to the submission the migration rebuilds.
        old.conn
            .execute(
                "INSERT INTO changes (push_op, state, terminal) VALUES (?1, 'drafting', 0)",
                [submission.push_op.as_str()],
            )
            .unwrap();
        drop(old);
        let migrated = Store::open(&path).unwrap();
        assert_eq!(
            migrated.submission(&submission.push_op).unwrap(),
            Some(submission.clone()),
            "backfilled with the text v5 sent, so marker bodies and digests match"
        );
        let changes: i64 = migrated
            .conn
            .query_row("SELECT count(*) FROM changes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(changes, 1);
        let dangling = migrated
            .conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |_| Ok(()))
            .unwrap()
            .count();
        assert_eq!(dangling, 0);
        let recovered = migrated.intent(&submission.push_op).unwrap().unwrap();
        assert_eq!(recovered.state(), applied.state());
        assert_eq!(recovered.state().outcome(), Some(OwnerDecision::Applied));
    }

    fn launch(n: usize) -> tomte_core::ids::LaunchId {
        tomte_core::ids::LaunchId::new(format!("launch-{n}")).unwrap()
    }

    /// Retention is what frees the 10 MiB project budget: a full project
    /// refuses new excerpts (a `project_cap` gap), and once the old ones
    /// pass 14 days they are pruned into one `expired` marker per Launch,
    /// the space is reused, and numbering continues after the pruned seqs.
    #[test]
    fn retention_reclaims_project_capacity() {
        use tomte_core::record::{
            EXCERPT_CAP_PER_LAUNCH, EXCERPT_CAP_PER_PROJECT, EXCERPT_RETENTION_MS, GapReason,
            redact,
        };
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        let full = redact(&"x".repeat(usize::try_from(EXCERPT_CAP_PER_LAUNCH).unwrap()));
        let launches = usize::try_from(EXCERPT_CAP_PER_PROJECT / EXCERPT_CAP_PER_LAUNCH).unwrap();
        let t0 = 1_000;
        for n in 0..launches {
            assert_eq!(
                store.record_excerpt(&launch(n), &full, t0).unwrap().seq,
                Some(1)
            );
        }
        let late = launch(launches);
        let refused = store.record_excerpt(&late, &redact("new"), t0 + 1).unwrap();
        assert_eq!(refused.seq, None);
        assert_eq!(store.gaps(&late).unwrap()[0].reason, GapReason::ProjectCap);

        let later = t0 + EXCERPT_RETENTION_MS + 1;
        let kept = store.record_excerpt(&late, &redact("new"), later).unwrap();
        assert_eq!(kept.seq, Some(1));
        let gaps = store.gaps(&launch(0)).unwrap();
        assert_eq!(gaps.len(), 1);
        assert_eq!(
            (gaps[0].reason, gaps[0].through_seq, gaps[0].dropped_bytes),
            (GapReason::Expired, Some(1), EXCERPT_CAP_PER_LAUNCH)
        );
        assert!(store.excerpts(&launch(0)).unwrap().is_empty());
        let next = store
            .record_excerpt(&launch(0), &redact("again"), later)
            .unwrap();
        assert_eq!(next.seq, Some(2));
        assert_eq!(store.prune_expired(later).unwrap(), 0);
    }

    /// Gap markers keep their position: two disk-pressure drops separated
    /// by a stored excerpt are two markers, and back-to-back drops are one.
    #[test]
    fn gaps_coalesce_only_when_contiguous() {
        use tomte_core::record::{GapClass, GapReason, redact};
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        let l = launch(0);
        let drop = |store: &mut Store, len| {
            store
                .record_dropped(&l, GapClass::Excerpt, len, GapReason::DiskPressure, 1)
                .unwrap();
        };
        drop(&mut store, 3);
        drop(&mut store, 4);
        store.record_excerpt(&l, &redact("kept"), 2).unwrap();
        drop(&mut store, 5);
        let gaps: Vec<_> = store
            .gaps(&l)
            .unwrap()
            .into_iter()
            .map(|g| (g.after_seq, g.dropped_bytes, g.dropped_chunks))
            .collect();
        assert_eq!(gaps, [(0, 7, 2), (1, 5, 1)]);
    }

    /// A reader on an older snapshot keeps a checkpoint from copying every
    /// frame; the result says so instead of claiming the WAL was reset.
    #[test]
    fn checkpoint_reports_an_active_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let mut store = Store::open(&path).unwrap();
        store.set_meta("a", "1").unwrap();
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT count(*) FROM meta", [], |r| r.get(0))
            .unwrap();
        store.set_meta("b", "2").unwrap();
        assert!(!store.checkpoint().unwrap().complete());
        reader.execute_batch("COMMIT").unwrap();
        assert!(store.checkpoint().unwrap().complete());
    }
}
