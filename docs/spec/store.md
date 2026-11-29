# S1 Store: SQLite Journal, Git Task Refs and Backup

Implements [ADR-0001](../adr/0001-authority-and-recovery.md) §2-§5 for S1-05.
Code: `crates/tomted/src/` (`engine.rs`, `store.rs`, `git.rs`, `task.rs`,
`quiescence.rs`, `codec.rs`, `backup.rs`). Acceptance tests:
`crates/tomte/tests/store.rs` (scenarios 1, 2, 3, 4, 12a, 12b).

## Process model (S1-05)

The engine is the `tomted` library. The `tomte` CLI runs it in-process: each
command takes an exclusive `flock` on `<home>/tomted.lock` for its whole run,
so there is one writer at a time, and a second process fails with "another
tomted process holds the writer lock". Taking the lock is a daemon start: the
engine reconciles every unresolved intent before running the command. The
long-running daemon and control socket arrive with S1-08/S1-10.

## State home

| Path | Content |
|---|---|
| `tomte.db` | SQLite database (WAL) |
| `tomted.lock` | Single-writer lock |
| `ops/<op_id>.lock` | Quiescence lock of one Git CAS child |

The home is created with mode `0700`. The database records the repository's
absolute Git directory and refuses to open against another repository.

## SQLite

Settings are applied and read back on every open: `journal_mode = WAL`,
`synchronous = FULL`, `foreign_keys = ON`, `wal_autocheckpoint = 1000`,
`busy_timeout = 5 s`. A `PASSIVE` checkpoint runs when the engine closes and
before a backup. Every write is one `BEGIN IMMEDIATE` transaction.

Schema migrations are an append-only list in `store.rs`, tracked by
`PRAGMA user_version`; a database with a newer version is refused.

| Table | Owner | Content |
|---|---|---|
| `intents` | SQLite | One row per intent: target, `supersedes`, derived `state`/`terminal` labels |
| `intent_events` | SQLite | The journal: every accepted event, in order |
| `divergences` | SQLite | Durable `UnexpectedRefDivergence` records |
| `task_aliases` | SQLite | Display aliases `#N`, never reused, never rebuilt from Git |
| `task_specs` | Git (projection) | Folded task specs; rebuilt by `tomte tasks reindex` |

The journal is event-sourced. Loading an intent replays its events through
`tomte_core::intent::Intent::apply`; an event the core refuses on replay is a
corrupt journal and fails loudly. An event is appended only after the core
accepted it, in the same transaction as its effects. A partial unique index
allows one non-terminal intent per serialization key, below the core's
`check_journal_admission`.

## Task refs

`refs/tomte/tasks/<task_id>` (`tm-` plus 16 lowercase Crockford base32
characters) is a linear commit log. Each commit's tree holds only `op.json`:

```json
{ "schema": 1, "op": { "kind": "create", "task_id": "tm-…", "title": "…",
  "body": "…", "acceptance": ["…"], "deps": ["tm-…"] } }
```

The root commit is `create`; a later `tombstone` (`{"kind":"tombstone",
"task_id":"…","reason":"…"}`) ends the log. Task refs are never deleted.
Folding fails on a non-linear history, extra files, an unknown `schema`, a
task id that does not match the ref, or an operation that does not fit.

Git runs with `core.hooksPath=/dev/null`, `core.fsync=all`, `gc.auto=0`,
`maintenance.auto=false`, system and global config ignored, and `GIT_DIR`-style
variables removed.

## Mutation protocol

1. Write the operation commit; pin it as `refs/tomte/staging/<op_id>`.
2. Transaction 1: admission check, then insert the intent with
   `Dispatch(Admitted)`, so `Executing` is durable before the CAS.
3. Create and `flock` `ops/<op_id>.lock`, then spawn
   `git update-ref <ref> <new> <old>` (`<old>` is the zero id when the ref
   must be absent) with that open file as its stdin.
4. Transaction 2: exit 0 settles `ObservedApplied(LocalCasExitedOk)`. Any
   other exit, or a failed spawn, reads the ref and journals
   `ObservationTaken` then `ObservationCommitted`. After 30 s the dispatch is
   `TimedOut`: the child is killed and reaped, then the ref is observed.
   Settling applied also upserts the task projection and its alias.
5. A settled intent drops its staging pin and lock file.

## Quiescence

`flock` belongs to the open file description, which the child shares through
its stdin, so the lock stays held while the child lives, even after the
engine is killed. Recovery takes the lock non-blocking, retrying for
`--quiescence-wait-ms` (default 10 s). If it cannot, the child may still
apply the CAS: no ref observation is journaled and the intent stays
`OutcomeUnknown` (`tomte why` shows it waiting for the local child). A missing
lock file means no child was spawned, because the file is created before
the spawn.

## Recovery at startup

For each unresolved intent, oldest first:

- `Pending` (never journaled alone by this build): `Dispatch(Refused(NotAuthorized))`,
  because a restarted fence admits nothing and nothing was dispatched.
- `Executing`: `DaemonRestarted`, giving `OutcomeUnknown(Probing)`.
- `OutcomeUnknown`: `DaemonRestarted` only if it changes the state (it drops a
  held observation).
- Then, for a `GitRef` intent probing with nothing held: once quiescent, read
  the ref and journal one take + commit. `expected_new` settles applied and
  refreshes the projection; `expected_old` settles not applied; anything else
  parks in `ParkedDivergence`, writes one `divergences` row and leaves the ref
  alone. Later restarts do not probe a parked intent again.

Staging pins and lock files of settled intents, or of ops with no journaled
intent, are then removed.

## Reindex

`tomte tasks reindex` folds every `refs/tomte/tasks/*` ref first and then
replaces all `task_specs` rows in one transaction, so a ref that fails to fold
leaves the old projection in place. Intents, events, divergences and aliases
are not touched; a task without an alias gets the next one.

## Backup and restore

`tomte backup <dir>` (the directory must not exist) writes, under the writer
lock:

| File | Content |
|---|---|
| `tomte.db` | SQLite online backup |
| `refs.bundle` | `git bundle` of every `refs/tomte/*` ref (tasks and staging pins); omitted when there are none |
| `backup.json` | `{"format":1,"tomte_version":…,"database":…,"bundle":…,"refs":[{"name","oid"}]}` |

`tomte restore <dir>` requires a state home without a database and a
repository without `refs/tomte/*`. It verifies and fetches the bundle, checks
the fetched refs against the manifest, copies the database, rebinds it to the
new repository, opens the engine (which reconciles) and fails unless every
task projection matches its ref.

## Not in S1-05

- Owner resolution of a parked intent (`OwnerResolved`) has no CLI yet.
- Only `GitRef` intents are dispatched and reconciled; push and PR intents
  arrive with S1-09.
