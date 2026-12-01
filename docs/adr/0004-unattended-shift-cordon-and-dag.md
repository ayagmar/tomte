# ADR-0004: Unattended Shift Safety — Reconciled DAG, Reservation Disjointness, `Decision`/`Incident`/`HostCordon`, Dual-Seat Review & Control Room

- **Status:** Accepted (S3, post `sol 6.2` + `astra 6.2` dual-model challenge)
- **Date:** 2026-12-01
- **Scope:** S3 reconciled task DAG, component-based reservation disjointness + broker write-path validation, linearized admission, boot-scoped monotonic time for `Decision`/`HostCordon`, independently keyed cordon causes, `Incident` & unresolved-hazard invariants, dual-seat review (`Primary` + `Secondary`), `OutcomeReceipt`, `tomte shift rehearse`, and authenticated Control Room cursor SSE + steering protocol.
- **Amends / Extends:** [ADR-0001](0001-authority-and-recovery.md), [ADR-0002](0002-launch-and-stop-boundary.md), [ADR-0003](0003-evidence-compiler-and-parallel-lanes.md)

## Context

Slice 2 proved a single-host parallel review + Draft CI engine with durable pinned-CAS rework and Finish-First scheduling. Running an **unattended overnight shift** over multiple interdependent tasks introduces five authority, durability, and security boundaries:
1. **Unresolved launch hazards vs operator actions:** Operator acknowledgement or manual cordon clear must never override an unconfirmed scope reap (`ReapUnconfirmed`) or unresolved external mutation (`OutcomeUnknown`).
2. **Reservation disjointness vs change authorization:** Scheduler write-path checks over declared paths are cooperative scheduling, not filesystem confinement; actual changes must also be validated by the trusted broker before accepting a candidate.
3. **Git task-ref authority vs SQLite DAG index:** A stale SQLite index or unmerged PR must never authorize a dependent task on the wrong spec revision or missing prerequisite commits.
4. **Clock discontinuities & overlapping cordon causes:** Wall-clock rollbacks or reboots can falsify deadlines/cooldowns and telemetry freshness; a single mutable cordon state can erase a second concurrent hazard.
5. **Control Room mutation & SSE watermark boundary:** Browser writes require CSRF protection, entity-version CAS, and idempotency keys; SSE gap recovery requires a single consistent `(snapshot, high_water_cursor)` WAL read.

## Decision

### 1. Reconciled Task DAG, Reservation Disjointness & Linearized Admission (`ShiftSafety.tla`)
- **Single authority & pinned snapshots:** Task specs (`depends_on`, canonical component-based `write_paths`, `lane: Product | Maintenance`, `review_seats: Single | Dual`) live authoritatively in Git refs (`refs/tomte/tasks/*`). SQLite `task_deps` is a rebuildable projection tagged with each task's authoritative `spec_oid`. Admission pins an immutable snapshot of reconciled `(task_id, spec_oid)` revisions and refuses missing, stale, cyclic, or unindexed inputs. Edits supersede future admissions without mutating active grants.
- **Authoritative dependency `Done`:** A dependency is `Done` iff the forge observer has confirmed **human landing** of its intended candidate on the target branch, and the dependent builder's base commit contains that landed prerequisite. An open or green-but-unmerged PR never satisfies `depends_on`.
- **Two distinct write-path guarantees:**
  1. **Reservation disjointness (scheduler):** Canonical repo-relative component paths (rejecting `..`, empty/non-canonical segments, and unsupported symlink aliases; undeclared `write_paths` conflicts with all). Two tasks conflict if any path component list is equal to or a component-prefix of the other. FIFO conflict tickets order **only eligible** contenders (so an ineligible dependent never deadlocks its prerequisite) and persist durably across restarts.
  2. **Change authorization (trusted broker):** Before accepting any builder candidate, the daemon-owned bare repo broker validates the full-tree diff (including both source and destination of renames) against the admitted write-path set, refusing out-of-scope edits.
- **Linearized single-transaction admission:** In one SQLite `IMMEDIATE` transaction, `tomted` verifies all execution guards (DAG readiness, write-path reservations, capability cordons, `ResourcePermitTable`, `AttemptBudget`, and zero unresolved launch hazards), acquires the whole path set + monotonic `lane_leases` prefix + budget reservation, and persists the durable launch intent. Reservations are released only on confirmed scope reap/absence — never merely because an Attempt is parked.
- **TLA+ gate (S3-01):** `docs/spec/tla/ShiftSafety.tla` must verify `DagReadinessSafety`, `WritePathDisjointness`, `AcceptedChangesWithinAuthorizedWriteSet`, `UnresolvedLaunchHazardSafety`, `CordonAdmissionSafety`, `DecisionDeadlineSafety`, `DecisionTerminalOutcomeUnique`, `DualSeatJoinSafety`, `BudgetConservation`, and `RestartRecoverySafety` (plus negative guard mutations) in TLC before S3 runtime code lands.

### 2. Unresolved Hazards, `Decision`, `Incident` & Independently Keyed `HostCordon`
- **Unresolved launch hazard invariant:** `ReapUnconfirmed` scopes and `OutcomeUnknown` intents are independently admission-blocking hazards. `Incident::Acknowledged` records operator awareness **only** — neither acknowledgement, cooldown expiry, restart, nor manual cordon clear may release conflicting reservations or unblock affected admissions. Only authoritative scope reap / observer settlement resolves them.
- **Boot-scoped monotonic time (`tomted` -> `tomte-core`):** `tomted` supplies `(boot_id, elapsed_ms)` and telemetry sample sequence IDs to pure `tomte-core`. After reboot/continuity loss, unverifiable `Decision` deadlines default safely to `ExpiredDefaulted(ParkAttempt)` rather than extending silently, and telemetry capabilities enter `Unknown (admission blocked)` until a fresh healthy sample arrives.
- **`Decision` (Question Deadlines):** States `Open { deadline, default: SafeDefault::ParkAttempt }` -> `Answered { choice, rationale }` | `ExpiredDefaulted(ParkAttempt)` | `Cancelled`. At `now >= deadline`, even the answer handler transitions to `ExpiredDefaulted` atomically with the park effect; unparking requires a separate guarded `tomte attempt resume --ack`.
- **`Incident`:** States `Open { severity, kind, entity }` -> `Acknowledged { note }` -> `Resolved { resolution }` (resolving a `ReapUnconfirmed` incident requires authoritative reap proof).
- **`HostCordon` (independently keyed causes):** Keyed by `(host_id, Capability, CauseKey)` where `Capability ∈ { Heavy, Browser, Forge, RuntimeClaude, RuntimePi, All }` and `CauseKey` identifies each distinct hazard (thermal, disk, RAM, repeated infra fault, stale telemetry, unconfirmed reap). Effective admission requires **every** required capability (and the `All` overlay) to have zero active causes. Clearing one cause never erases another; missing/stale telemetry blocks admission without burning task retry budgets; cooldown recovery requires fresh healthy observations, not elapsed time alone.

### 3. Exhaustive Dual-Seat Independent Review (`Primary` + `Secondary`)
- High-risk tasks (`ReviewSeatPolicy::Dual`) freeze both seat identities (`SeatId::Primary`, `SeatId::Secondary`) at round admission. Each seat runs in its own isolated Tier-1 workspace with supervisor-authenticated `(launch_id, generation)` provenance.
- **Exhaustive round reducer:** `compile_join` requires Draft CI + **every** frozen seat to pass on the exact `(head_oid, base_oid, epoch)`. A substantive change request from either seat defeats approval; an infrastructure/launch failure is recorded distinctly from a code verdict and never counts as a pass; missing evidence never passes.
- Each seat result and budget debit is persisted idempotently against its causal operation ID. Rework still admits at most **one** operation per epoch and drains all obsolete reviewer seats before spawning rework.

### 4. Shift Rehearsal & `OutcomeReceipt`
- **`tomte shift rehearse`:** Read-only preflight validating Tier-1 host capabilities, forge auth, fresh healthy host telemetry, reconciled acyclic DAG, **zero unresolved admission-blocking hazards** (`ReapUnconfirmed`, `OutcomeUnknown`, active `HostCordon` causes — regardless of acknowledgement), and explicit shift duration/launch caps. Unattended shifts refuse to start if rehearsal fails.
- **`OutcomeReceipt`:** Immutable structured summary persisted in SQLite on every terminal Attempt or shift-end park (task ID, `spec_oid`, final state, PR/commit OIDs, evidence verdicts, budget spent, open decisions/incidents, `why` summary) for 10-second morning triage.

### 5. Control Room Authenticated Write Protocol, Typed Steering & Watermark SSE (S3-06)
- **Loopback-only (`127.0.0.1`) authenticated mutation boundary:**
  - Owner-authenticated `HttpOnly; SameSite=Strict` cookie session (`POST /auth/session` with `Referrer-Policy: same-origin`), `POST`-only mutations, exact loopback `Host` + exact same-origin `Origin` (rejecting missing or `null` `Origin`), session-bound CSRF token (`X-Tomte-CSRF`), explicit action allowlist, expected entity version CAS, and idempotency key — invoking the exact same `tomte-core` guards as the CLI.
  - Distinct guarded transitions (`acknowledge`, `resolve`, `clear-cause`, `answer-decision`, `steer`) — never a generic override/clear.
- **Next-turn steering boundary:** Prefers typed steering choices; any optional prose note is Class-2 sanitized, labeled untrusted data, bound to one `(attempt_id, next_generation)`, durably marked consumed once delivered, expired on supersession, and never widens Launch manifests or overrides path/evidence/landing rules. Zero browser PTY in S3.
- **Snapshot + watermark SSE:** State mutations and cursor events commit in the same SQLite transaction. Initial snapshot + high-water `(epoch, cursor)` read from one consistent WAL snapshot; SSE replays strictly after the watermark and resets cleanly on wrong epoch, pruned/future cursor, or continuity loss.

## Consequences
- **Positive:** Closes every critical concurrency, clock-discontinuity, write-path, and CSRF gap before S3 code is written; keeps unattended shifts fail-closed and auditable.
- **Trade-offs:** Adds SQLite schema v12 and `ShiftSafety.tla`; remote Tailscale pairing and Web Push remain parked to S3b/S4 so S3 stays strictly loopback-only.
