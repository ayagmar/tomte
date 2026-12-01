-- Schema snapshot from 03012d2, before S2-03. No v6 migrations.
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
) STRICT;
CREATE INDEX submissions_by_launch ON submissions (launch_id, created_at);
CREATE TABLE attempts (
    attempt_id   TEXT PRIMARY KEY,
    task_id      TEXT NOT NULL,
    setup_failed TEXT,
    created_at   INTEGER NOT NULL
) STRICT;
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
PRAGMA user_version = 5;
