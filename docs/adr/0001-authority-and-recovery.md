# ADR-0001: Single Authority Per Fact, Git-Native Tasks, and Crash Recovery

- **Status:** Accepted (S1 Day-0, post `sol 6.2` + `astra 6.2` challenge)
- **Date:** 2026-11-26
- **Scope:** S1 durability, task storage, SQLite WAL, outbox/intent recovery, backup, data minimization, and independent supervisor stop.

## Context

Tomte coordinates three independent storage systems:
1. A Git repository holding native task definitions (`refs/tomte/tasks/<id>`) and code branches.
2. A local SQLite WAL database holding daemon execution state, attempts, launches, intents, and the replay journal.
3. External systems (GitHub forge, and later foreign trackers).

Git ref updates, SQLite transactions, and Forge HTTP calls cannot participate in an atomic multi-system transaction. Furthermore, a daemon crash does not automatically terminate an already-spawned Git subprocess or cancel an in-flight Forge HTTP request.

## Decision

### 1. Single Authority Per Fact
Every fact has exactly one authoritative store:

| Fact | Single Authority | Writer |
|---|---|---|
| Native task specification, acceptance criteria, dependencies, tombstones | Git ref `refs/tomte/tasks/<id>` | `tomted` (single writer in S1) |
| Execution state (`Attempt`, `Launch`, `Intent`, `Change` tracking, replay journal, display aliases) | SQLite WAL (single writer thread) | `tomted` |
| PR existence, head SHA, CI check runs, merge state | Forge (GitHub) | External / Forge |
| Dashboard & CLI task status views (`Inbox`, `Ready`, `Active`, ...) | Derived projection in SQLite | Rebuildable via `tomte tasks reindex` |

### 2. Native Git Task Store & Per-Ref Admission (S1)
- Each native task is stored as an append-only log of versioned JSON operation objects committed under `refs/tomte/tasks/<task_id>` (outside the working tree — zero working-tree conflicts across agent branches).
- Stable internal IDs (`tm-<short-ulid>`); display aliases (`#42`) live in SQLite projection metadata (not rebuilt from Git refs unless stored in an explicit alias table).
- Deletion is an explicit `Tombstone` operation (never bare `git update-ref -d`).
- **Per-ref serialization:** At most **one unresolved mutation `Intent`** (`Pending`, `Executing`, or `OutcomeUnknown`) may exist per Git ref at any time. An unresolved intent blocks further mutations to that ref/task — it does **not** block unrelated tasks or daemon startup.
- **No automatic ref sync in S1.** `refs/tomte/*` is local-only unless explicitly backed up/exported.
- **Projection rebuild:** `tomte tasks reindex` reconstructs task specification tables from `refs/tomte/tasks/*` (preserving SQLite-owned execution state and display aliases separately) and fails loudly on incompatible schema versions or corrupt Git objects.

### 3. Failure Model & Git/SQLite Durability Boundary
- **Supported S1 failure model:** Daemon process crash (`SIGKILL`), transient I/O/network failures, and clean host reboot. *(Full power-loss filesystem durability requires host `fsync` guarantees; Tomte enables SQLite `synchronous = FULL` and `git config core.fsync all` on its managed repo, and states this boundary honestly.)*
- **Unreferenced object retention:** Before journaling a ref mutation, `tomted` writes the new Git commit object and pins it temporarily under `refs/tomte/staging/<op_id>` (or keeps GC disabled during S1) until the intent settles, ensuring `expected_new_oid` cannot be garbage-collected mid-recovery.
- **Backup & Restore:** `tomte backup` captures a consistent SQLite online backup **plus** a Git bundle of `refs/tomte/tasks/*` and reachable objects, so `tomte restore` into an empty home fixture always has matching commits and reconciles cleanly.

### 4. Cross-Boundary Protocol & Canonical Intent Outcomes
All files use **one canonical `Intent` vocabulary**:
- Non-terminal: `Pending`, `Executing`, `OutcomeUnknown`.
- Terminal (immutable once settled; any retry creates a **new** `Intent` linked via `supersedes_op_id`):
  - `ObservedApplied` — authoritative observer confirmed the intended target state after local quiescence.
  - `ObservedNotApplied` — authoritative observer confirmed target state was **not** applied **and** prior local/external dispatch is known quiescent/rejected.
  - `ResolvedByOwner` — explicit owner manual resolution (with recorded rationale and observed evidence) when automatic reconciliation cannot settle `OutcomeUnknown`.

**What `ObservedApplied` / `ObservedNotApplied` assert (no false historical certainty):**
- Git CAS protects the ref at the instant of update, not against all intervening owner edits.
- For local Git ref mutations:
  1. **Quiescence first:** Before using any negative Git ref observation to settle `ObservedNotApplied`, `tomted` MUST confirm the local Git mutation subprocess/scope has exited (tracked by subprocess scope/PID).
  2. **Three-way observation after quiescence:**
     - `current == expected_new_oid` → `ObservedApplied` (current authoritative target state matches intended outcome).
     - `current == expected_old_oid` → `ObservedNotApplied` (only when local child is confirmed quiescent; note: if an owner manually reverted `Oid1 → Oid0` during a crash window, Tomte reports `ObservedNotApplied (current ref matches expected_old_oid)` without claiming historical impossibility).
     - `current` matches **neither** `expected_old_oid` nor `expected_new_oid` → stay `OutcomeUnknown` and record a durable `UnexpectedRefDivergence` divergence record. **Never overwrite or auto-"repair" the owner's ref.**
- For Forge mutations (both **remote branch push** and **PR creation** are separate journaled `Intent`s):
  - Remote branch push records `(remote_url, target_branch, expected_remote_old_oid, candidate_oid)`.
  - PR creation records `(repo, head_branch, candidate_oid, base_branch, op_id)` with body marker `<!-- tomte:intent=<op_id> -->`. Discovery requires **all** of: expected repo + head/base match + unambiguous match (marker + OID).
  - **Absent Forge result after timeout is inconclusive:** A missing PR or unchanged remote branch immediately after a timeout stays `OutcomeUnknown` (never auto-settled as `ObservedNotApplied` and never blindly retried) until authoritative rejection or owner resolution.

### 5. SQLite Settings, Measurable Data Minimization & Independent Stop
- **SQLite settings:** `journal_mode = WAL`, `synchronous = FULL`, `foreign_keys = ON`, `wal_autocheckpoint = 1000` pages, periodic `PASSIVE` checkpointing (WAL target soft limit 64 MB; hard disk-pressure incident if free space < 512 MB).
- **Measurable Data Minimization (from S1):**
  1. *Structured operational events & replay capsules:* Always retained; contain IDs, state transitions, OIDs, and provenance metadata **only** — **never raw prompts, raw diffs, or raw terminal output**.
  2. *Sanitized diagnostic excerpts:* Scrubbed before persistence, hard cap **64 KB per Launch** / **10 MB per project**, 14-day retention.
  3. *Raw prompts & terminal casts:* **Disabled by default** in S1; opt-in only, hard cap **10 MB per Launch**.
- **Independent Supervisor Stop Path:** See [ADR-0002](0002-launch-and-stop-boundary.md) §4 — the supervisor stop controller runs on its own control channel and in-memory fencing table so stopping agents never waits on the SQLite writer or disk space.

## Consequences
- **Positive:** Eliminates conflicting terminal vocabularies, prevents settling in-flight subprocesses/requests as rejected, protects owner ref edits, and ensures backups are self-consistent.
- **Negative:** Every ref and forge mutation is explicitly journaled and reconciled; ambiguous forge timeouts require explicit reconciliation or owner resolution rather than blind auto-retry.
