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
engine reconciles every unresolved intent before running the command.
`tomted serve` (S1-08) is the long-running daemon: it holds the same lock for
its lifetime, so task commands that write fail while it runs, and serves the
owner control sockets ([fencing-and-stop.md](fencing-and-stop.md)). While
it answers on its stop socket, `status`, `why` and `task show` read the
database read-only instead ([runtime.md](runtime.md)).

A repository belongs to one state home. The engine also locks
`<git-common-dir>/tomte.lock` and records its home in
`<git-common-dir>/tomte-owner`; another home is refused before recovery or
any sweep, so two journals never cover the same refs. Linked worktrees share
the common directory. `tomte restore` takes the repository over.

`<git-common-dir>/tomte-restore-fetch.lock` is the quiescence lock of a
restore's `git fetch` child (below). Because it belongs to the repository,
while a fetch child that outlived its restore holds it, every state home is
refused, for open and for restore alike, after waiting up to
`--quiescence-wait-ms`.

## State home

| Path | Content |
|---|---|
| `tomte.db` | SQLite database (WAL) |
| `tomted.lock` | Single-writer lock |
| `ops/<op_id>.lock` | Quiescence lock of one Git CAS or broker push child |
| `broker/trusted.git` | The broker's daemon-owned bare repository ([broker.md](broker.md)) |
| `broker/staging/<op_id>.git` | Object copy of one submission, removed after the import |
| `restore-in-progress` | JSON restore marker, present only during a restore |
| `launches/<id>/` | A Launch's private workspace (`work/`) and socket directory (`sock/`: broker socket, token) |
| `attach/<id>.sock` | Owner attach socket of a running Launch |
| `control/stop.sock`, `control/owner.sock` | `tomted serve` owner sockets |
| `tomte.toml` | Owner settings written by `tomte init` ([runtime.md](runtime.md)) |

The home is created with mode `0700`. The database records the repository's
common Git directory and refuses to open against another repository. That
check runs before the repository's ownership record is touched, so a refused
open leaves another repository's owner as it was.

## SQLite

Schema 13 stores the last accepted host sample key and acceptance time in `host_sample_key`. It stores the consecutive infrastructure failure count and any unconsumed streak in `infra_streak`. Neither table restores healthy telemetry. Older binaries refuse a schema 13 database. Before upgrading, let any active aggregate (`auto:thermal`) or index-only (`auto:thermal:N`) cause recover on the old build. Neither recorded the sensor type, so the new build preserves the block rather than guessing which sensor can clear it.

Settings are applied and read back on every open: `journal_mode = WAL`,
`synchronous = FULL`, `foreign_keys = ON`, `wal_autocheckpoint = 1000`,
`journal_size_limit` = the 64 MB WAL target, `busy_timeout = 5 s`. A
`PASSIVE` checkpoint runs when the engine closes, before a backup, and
before a write once the WAL passes its target; writes are refused below
512 MB free ([recording.md](recording.md#storage-pressure)). Every write, metadata included, is one `BEGIN IMMEDIATE`
transaction.

Schema migrations are an append-only list in `store.rs`, tracked by
`PRAGMA user_version`; a database with a newer version is refused. A
version-1 build therefore refuses a database written by S1-08 (version 2).

| Table | Owner | Content |
|---|---|---|
| `intents` | SQLite | One row per intent: target, `supersedes`, derived `state`/`terminal` labels |
| `intent_events` | SQLite | The journal: every accepted event, in order |
| `divergences` | SQLite | Durable `UnexpectedRefDivergence` records |
| `task_aliases` | SQLite | Display aliases `#N`, never reused, never rebuilt from Git |
| `task_specs` | Git (projection) | Folded task specs; rebuilt by `tomte tasks reindex` |
| `launches` | SQLite | One row per registered Launch: attempt, generation (at most `i64::MAX`; larger is refused, never clamped), scope unit (`tomte-launch-<id>-<home-hash>.scope`, used as recorded after a restart), manifest, derived `state`/`terminal` (schema version 2) |
| `launch_events` | SQLite | Every accepted Launch event, in order |
| `excerpts`, `raw_records`, `recording_gaps`, `replay_capsules` | SQLite | Recording classes 2 and 3, gap markers and sealed capsules (schema version 3, [recording.md](recording.md)) |
| `submissions` | SQLite | One row per broker submission, written with its push intent in one transaction: Launch, candidate, tree, target ref and target base, forge API origin, and the PR intent once journaled (linked compare-and-set) (schema version 4, [broker.md](broker.md)) |
| `attempts` | SQLite | The task each Attempt works on, and why it ended before its Launch registered, if it did; the Attempt's state is derived on read (schema version 5, [runtime.md](runtime.md)) |
| `changes`, `change_events` | SQLite | The Change of each submission, event-sourced, with derived `state`/`terminal` labels (schema version 5) |
| `attempt_events` | SQLite | Append-only Attempt transitions and budget acceptances. Each rework charge commits with the compare-and-set that closes its open review round. |
| `evidence_records`, `review_rounds` | SQLite | Historical evidence observations by binding and lane, and the review round for an Attempt and candidate epoch. CI replays observations in ingestion order rather than picking a historical pass. |
| `resource_permits` | SQLite | Heavy and browser reservations by Launch and generation. A restart does not free occupied slots. |
| `wait_ledger`, `wait_clock` | SQLite | Wait starts, reconciliation history and the scheduler clock survive duplicate reports, clock rollback and restart. |
| `push_children` | SQLite | Spawn evidence for a remote push: boot ID, PID namespace and PGID, or a recorded spawn failure. |
| `broker_poll_queue` | SQLite (derived) | Broker intents with a probe or observation commit due. Updated in the same transaction as the journal. |

Schema 6 also stores the repository, head branch, PR title and unmarked body for each submission. Migration fills these from v5 push records without dispatching a push or a PR. Before upgrading, take a backup if you need to return to v5: a v5 binary refuses a v6 database.

Schema 7 adds `push_children` and an index over permits awaiting a probe. It leaves existing pushes without a child record. Neither migration nor a missing lock proves a process group is gone. Back up before upgrading if you need to return to an older schema.

Schema 8 stores a `push_boot_witnesses` row (machine ID and kernel boot ID) in the same transaction as each new submission, before Git can start. For unresolved submissions already in the database, migration records the upgrade boot. Upgrade on the original host. This baseline is not evidence that Git started or stopped. If the child record is missing, a daemon restart alone cannot clear the guard. Reboot the same host after the baseline was recorded: with a free op lock, reconciliation can then check the remote, and a parked push can be resolved. This assumes the host has a stable, unique `/etc/machine-id` and exposes its real kernel boot ID. Moving the database to another machine is not proof of a reboot.

The journal is event-sourced. Loading an intent replays its events through
`tomte_core::intent::Intent::apply`; an event the core refuses on replay is a
corrupt journal and fails loudly. An event is appended only after the core
accepted it, in the same transaction as its effects. A partial unique index
allows one non-terminal intent per serialization key, below the core's
`check_journal_admission`.

Schema 9 adds `active_launch_artifacts`, one `(launch_id, generation, role)` per Attempt. It also records a terminal scope's independently confirmed absence when there is no permit or Launch event to carry that proof. Migration does not infer absence from a terminal state. Registration publishes this reference after staging both files. Migration does not invent artifacts for older Launches. A binary that supports only schema 8 refuses an upgraded database; restore a pre-upgrade backup to downgrade.

Schema 10 adds `review_rounds.rework_cause`. The admission transaction records the typed failure that authorized the repair along with its budget charge. Migration leaves older rows without a cause: they cannot launch a repair based on guessed findings. Binaries through schema 9 refuse a schema 10 database.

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
variables removed. Every `update-ref` uses `--no-deref`. Ref reads fail,
rather than report absence, on a symbolic ref under `refs/tomte/` or on any
warning from `for-each-ref` (such as a broken ref it skipped).

## Mutation protocol

1. Write the operation commit; pin it as `refs/tomte/staging/<op_id>`.
2. Transaction 1: admission check, then insert the intent with
   `Dispatch(Admitted)`, so `Executing` is durable before the CAS.
3. Create and `flock` `ops/<op_id>.lock`, then spawn
   `git update-ref <ref> <new> <old>` (`<old>` is the zero id when the ref
   must be absent) with that open file as its stdin.
4. Transaction 2: exit 0 settles `ObservedApplied(LocalCasExitedOk)`. On
   any other exit or a failed spawn, the engine drops its copy of the lock
   and observes the ref only once it can take the lock itself (`ObservationTaken`
   then `ObservationCommitted`); if something still holds it, it journals
   `AmbiguousError` and leaves the intent to recovery. After 30 s the
   dispatch is `TimedOut`: the child is killed and reaped, then the same
   lock check applies. Settling applied also upserts the task projection and
   its alias.
5. A settled intent drops its staging pin and lock file.

A mutation on a ref whose latest intent settled not applied journals the new
intent with `supersedes_op_id` naming it, as the retry of that intent.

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
leaves the old projection in place. It is refused while any unresolved
intent's op lock is still held, and when the task refs changed during the
fold. Intents, events, divergences and aliases are not touched; a task
without an alias gets the next one.

## Backup and restore

`tomte backup <dir>` (the directory must not exist; relative paths are
resolved against the working directory; it is created mode `0700` and its
files `0600`) is refused while any unresolved
intent's op lock is still held, or while a task projection does not match
its ref. It
writes, under the writer locks:

| File | Content |
|---|---|
| `tomte.db` | SQLite online backup |
| `refs.bundle` | `git bundle` of every `refs/tomte/*` ref (tasks and staging pins); omitted when there are none |
| `backup.json` | `{"format":1,"tomte_version":…,"database":…,"bundle":…,"refs":[{"name","oid"}]}` |

The refs are listed once; the projection is checked against that snapshot,
and the backup fails if the bundle's heads, or the refs after bundling, differ
from it.

`tomte restore <dir>` requires a state home without a database and a
repository without `refs/tomte/*`. Before writing anything it checks the
bundle's heads against the manifest and opens a staged copy of the database
(`tomte.db.restoring`), which rejects a newer schema or an invalid sealed
replay capsule ([recording.md](recording.md#replay-capsule)). It then claims the
repository for the home and writes the marker `restore-in-progress`:

```json
{ "format": 1, "manifest": "<blob id of backup.json>",
  "database": "<blob id of the backup database>",
  "repo": "<target common Git directory>", "phase": "fetching" }
```

It then fetches the bundle with the locked `tomte-restore-fetch.lock` as the
fetch child's stdin (as for a CAS), checks the refs again, renames the database
into place, sets `phase` to `installed`, rebinds the database, opens the
engine (which reconciles), checks every task projection against its ref and
only then removes the marker.

While the marker exists a normal open is refused. Rerunning the restore
resumes from any step, but only with the same backup (both blob ids) into
the same repository, only once the previous fetch child has released the
repository's fetch lock, and only if every
`refs/tomte/*` ref present is at its backed-up value. An `installed` marker
with no database, or an unreadable marker, is refused.

## Not in S1-05

- The full-disk stop path is S1-08 (stopping needs no SQLite write); the
  WAL target and free-space floor arrived with S1-06
  ([recording.md](recording.md#storage-pressure)).
- A SIGKILL inside Git's own ref transaction can leave
  `<ref>.lock` behind. Recovery still settles correctly from the ref, but
  later CAS attempts on that ref fail until the owner removes the stale lock.
  Tomte does not detect or remove Git lock files yet.
- `update-ref --no-deref` writes the named ref, but its old-value check does
  not assert the ref is direct: an owner who turns a task ref into a symbolic
  ref resolving to the expected old commit, between journaling and the CAS,
  has the symbolic ref replaced.
- A ref observation reads the ref's value, not its objects: a task ref
  pointing at a missing object is observed at that value. Reindex and
  folding still fail on the unreadable history.
- The CAS exit status is trusted as `LocalCasExitedOk` without checking the
  op lock; the engine spawns `git` directly and expects no descendant to
  outlive it.
- `tomte intent resolve` records `OwnerResolved` without changing the ref. Use `tomte tasks reindex` to refresh the task projection after a manual ref edit.
- The engine dispatches and reconciles `GitRef` intents; `RemotePush` and
  `PrCreate` intents are dispatched and reconciled by the broker
  ([broker.md](broker.md)). Engine recovery still settles a `Pending`
  broker intent as fenced and moves an `Executing` one to `OutcomeUnknown`.
