-- Frozen v11 DDL and representative pre-shift state.
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;
CREATE TABLE intents (
    op_id      TEXT PRIMARY KEY,
    serial_key TEXT NOT NULL,
    target     TEXT NOT NULL,
    supersedes TEXT REFERENCES intents(op_id),
    state      TEXT NOT NULL,
    terminal   INTEGER NOT NULL CHECK (terminal IN (0, 1)),
    created_at INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX intents_one_unresolved_per_key
    ON intents (serial_key) WHERE terminal = 0;
CREATE TABLE intent_events (
    op_id       TEXT NOT NULL REFERENCES intents(op_id),
    seq         INTEGER NOT NULL CHECK (seq >= 1),
    event       TEXT NOT NULL,
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY (op_id, seq)
) STRICT;
CREATE TABLE divergences (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    op_id        TEXT NOT NULL REFERENCES intents(op_id),
    ref_name     TEXT NOT NULL,
    expected_old TEXT,
    expected_new TEXT NOT NULL,
    observed     TEXT,
    recorded_at  INTEGER NOT NULL
) STRICT;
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
CREATE TABLE task_aliases (
    alias   INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL UNIQUE
) STRICT;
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
CREATE TABLE replay_capsules (
    capsule_id     INTEGER PRIMARY KEY AUTOINCREMENT,
    subject        TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    body           TEXT NOT NULL,
    sealed_at      INTEGER NOT NULL,
    UNIQUE (subject, body)
) STRICT;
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
, repo TEXT CHECK (length(repo) BETWEEN 1 AND 256), head_branch TEXT
    CHECK (length(head_branch) BETWEEN 1 AND 256), pr_title TEXT CHECK
    (length(pr_title) BETWEEN 1 AND 256 OR pr_title = 'tomte: ' || head_branch), pr_body TEXT
    CHECK (length(CAST(pr_body AS BLOB)) <= 1024)) STRICT;
CREATE INDEX submissions_by_launch ON submissions (launch_id, created_at);
CREATE TABLE attempts (
    attempt_id   TEXT PRIMARY KEY,
    task_id      TEXT NOT NULL,
    setup_failed TEXT,
    created_at   INTEGER NOT NULL
, admission TEXT NOT NULL DEFAULT 'owner' CHECK(admission IN ('owner','scheduler'))) STRICT;
CREATE INDEX attempts_by_task ON attempts (task_id, created_at);
CREATE INDEX launches_by_attempt ON launches (attempt_id);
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
CREATE TABLE "recording_gaps" (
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
    record TEXT NOT NULL, rework_cause TEXT CHECK(rework_cause IN ('required_leaf','workflow_gate','review_findings')),
    PRIMARY KEY (attempt_id, epoch)
) STRICT;
CREATE UNIQUE INDEX launches_by_scope ON launches (launch_id, generation);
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
CREATE TRIGGER submissions_pr_required_insert BEFORE INSERT ON submissions
WHEN NEW.repo IS NULL OR NEW.head_branch IS NULL OR NEW.pr_title IS NULL OR NEW.pr_body IS NULL
BEGIN SELECT RAISE(ABORT, 'submission PR repository, branch, title and body are required'); END;
CREATE TRIGGER submissions_pr_required_update
BEFORE UPDATE OF repo, head_branch, pr_title, pr_body ON submissions
WHEN NEW.repo IS NULL OR NEW.head_branch IS NULL OR NEW.pr_title IS NULL OR NEW.pr_body IS NULL
BEGIN SELECT RAISE(ABORT, 'submission PR repository, branch, title and body are required'); END;
CREATE INDEX resource_permits_unprobed ON resource_permits(awaiting_probe) WHERE awaiting_probe = 1;
CREATE TABLE push_children (
    op_id TEXT PRIMARY KEY REFERENCES submissions(push_op),
    boot_id TEXT,
    pid_namespace INTEGER,
    pgid INTEGER,
    CHECK ((boot_id IS NULL AND pid_namespace IS NULL AND pgid IS NULL) OR
           (boot_id IS NOT NULL AND pid_namespace IS NOT NULL AND pid_namespace > 0
             AND pgid IS NOT NULL AND pgid BETWEEN 1 AND 2147483647))
) STRICT;
CREATE TABLE push_boot_witnesses (
    op_id TEXT PRIMARY KEY REFERENCES submissions(push_op),
    machine_id TEXT NOT NULL,
    boot_id TEXT NOT NULL
) STRICT;
CREATE TABLE active_launch_artifacts (
    attempt_id TEXT PRIMARY KEY,
    launch_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    role TEXT NOT NULL CHECK(role IN ('builder','reviewer')),
    FOREIGN KEY (launch_id,generation) REFERENCES launches(launch_id,generation)
) STRICT;
CREATE TABLE terminal_scope_absences (launch_id TEXT PRIMARY KEY REFERENCES launches(launch_id)) STRICT;
CREATE VIEW confirmed_launch_absence AS
 SELECT launch_id FROM terminal_scope_absences
 UNION ALL SELECT launch_id FROM resource_permits WHERE state='gone'
 UNION ALL SELECT launch_id FROM launch_events WHERE event IN ('ScopeReaped','ScopeConfirmedGone');
INSERT INTO task_specs VALUES ('task-a','Fixture','body','["test"]','[]',NULL,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',1);
INSERT INTO task_aliases VALUES (4,'task-a');
INSERT INTO attempts VALUES ('attempt-a','task-a',NULL,123,'scheduler');
INSERT INTO attempts VALUES ('attempt-earlier','task-a',NULL,100,'owner');
INSERT INTO attempt_events VALUES ('attempt-earlier',1,'{"kind":"budget_limits","max_launches":3,"max_rework_rounds":1}',NULL,NULL,100);
INSERT INTO launches VALUES ('launch-earlier','attempt-earlier',3,'tomte-earlier.scope','[]','Preparing',0,105);
INSERT INTO resource_permits VALUES ('launch-earlier',3,1,0,'reserved',0);
INSERT INTO active_launch_artifacts VALUES ('attempt-earlier','launch-earlier',3,'builder');
PRAGMA user_version=11;
