# Tomte S1 Explicit State Machines

**Rule:** No implicit state machines. Every S1 lifecycle below is implemented in `tomte-core` as a Rust `enum` with exhaustive `match` transition functions. Every non-terminal state names its **accountable consumer** and **wake condition / deadline** (or explicit park reason).

Visible task status (`Inbox`, `Ready`, `Active`, `Parked`, `Done`) is a **derived projection**, never an authoritative machine.

---

## 1. `Intent` (External & Cross-Boundary Effect Lifecycle)

**TLA+ Obligation (Required before S1 persistence code):** [docs/spec/tla/IntentJournal.tla](tla/IntentJournal.tla) + [IntentJournal.cfg](tla/IntentJournal.cfg)
**Check:** [`docs/spec/tla/check-tlc.sh`](tla/check-tlc.sh) (positive TLC run + mutation checks; results in [tla/README.md](tla/README.md))
**Per-ref rule:** At most one non-terminal `Intent` per Git ref. Terminal intents are immutable; any authorized retry creates a new `Intent` with `supersedes_op_id`.

| State | Terminal? | Accountable Consumer | Wake Condition / Deadline |
|---|---|---|---|
| `Pending` | No | Outbox Executor | Immediate dispatch or backoff timer |
| `Executing` | No | Outbox Executor / Startup Reconciler | Authoritative response, timeout, or daemon restart |
| `OutcomeUnknown` | No | Authoritative Reconciler / Owner | Bounded probe interval (max 3 probes) → parked for owner resolution |
| `ObservedApplied` | Yes | Owning Attempt / Change | — (authoritative observer confirmed intended target state) |
| `ObservedNotApplied` | Yes | Owning Attempt / Change | — (local/external quiescence confirmed + authoritative negative observation) |
| `ResolvedByOwner` | Yes | Owning Attempt / Change | — (manual resolution with recorded rationale + observed evidence) |

### Transitions

| From | Event | Guard | To | Refused / Notes |
|---|---|---|---|---|
| `Pending` | `DispatchAdmitted` | Generation unfenced at atomic ordering point | `Executing` | Refused if fenced → `ObservedNotApplied` |
| `Executing` | `AuthoritativeSuccess` | Observer confirmed intended target state | `ObservedApplied` | Agent text never satisfies this guard |
| `Executing` | `AuthoritativeRejection` | Local child quiescent AND confirmed not applied | `ObservedNotApplied` | HTTP 500 or timeout alone does **not** satisfy this guard |
| `Executing` | `TimedOut` / `AmbiguousError` / `DaemonRestarted` | — | `OutcomeUnknown` | **Never transitions to `ObservedNotApplied`** |
| `OutcomeUnknown` | `ReconciledApplied` | Authoritative probe confirms target state (`expected_new_oid` or unambiguous Forge match) | `ObservedApplied` | Records discovery evidence |
| `OutcomeUnknown` | `ReconciledNotApplied` | Local child confirmed quiescent AND authoritative probe confirms `expected_old_oid` (Git) or confirmed rejection (Forge) | `ObservedNotApplied` | Absent Forge PR after timeout stays `OutcomeUnknown` |
| `OutcomeUnknown` | `UnexpectedDivergence` | Observed neither `old` nor `new` | `OutcomeUnknown` (parked, `divergence = true`) | **Refuses overwrite**; parks for owner |
| `OutcomeUnknown` | `ProbeBudgetExhausted` | Probe attempts ≥ cap | `OutcomeUnknown` (parked, awaiting owner) | Stops polling; surfaces in `tomte why` |
| `OutcomeUnknown` | `OwnerResolved(applied \| not_applied, rationale)` | Owner authenticated + explicit rationale recorded | `ResolvedByOwner` | Only valid manual settlement path |
| Any terminal | Any event | — | **Refused** | Immutable once settled |

---

## 2. `Launch` (Isolated Process / Session Lifecycle)

**TLA+ Obligation (S2):** `LaunchFencing.tla` (for multi-launch successor handoffs; S1 enforces single-launch fencing via `ADR-0002`).

| State | Terminal? | Accountable Consumer | Wake Condition / Deadline |
|---|---|---|---|
| `Preparing` | No | Launch Supervisor | Host capability probe & private workspace setup (timeout 30 s) |
| `Running` | No | Launch Supervisor | Leader exit, progress deadline, or stop command |
| `Unreachable` | No | Startup Reconciler / Owner | Deterministic scope probe deadline (30 s → park for owner) |
| `Reaping` | No | Independent Stop Supervisor | Scope confirmed empty (SIGTERM → 10 s grace → SIGKILL → 15 s escalate) |
| `ExitedReportPending` | No | Owning Attempt | Report ingested or ack deadline (60 s → escalate) |
| `Completed` | Yes | Owning Attempt | — (fenced + scope reaped + `report_consumed = true`) |
| `Failed` | Yes | Owning Attempt | — (reason: `IsolationUnsupported`, `SetupTimeout`, `Stopped`, `ReapUnconfirmed`, `ReportMissing`, `ReportInvalid`, `ProgressTimeout`, `Crash`) |

### Transitions

| From | Event | Guard | To | Refused / Notes |
|---|---|---|---|---|
| `Preparing` | `CapabilityProbeFailed` / `SetupTimeout` / `StopRequested` | — | `Failed` | Fail-closed; never spawns untrusted code |
| `Preparing` | `DaemonRestarted` | Deterministic scope not found | `Failed` (`Crash`) | If scope found live → `Running` |
| `Preparing` | `ScopeSpawned` | Registered in SQLite + manifest valid + token issued | `Running` | Records immutable `generation` |
| `Running` | `ProcessExited(code)` | Leader exited | `Reaping` (`exit_kind = Normal(code)`) | **Revokes mutation capability immediately before reaping descendants** |
| `Running` | `StopRequested` / `ProgressTimeout` | — | `Reaping` (`exit_kind = Forced`) | **Revokes token/generation at atomic ordering point before signaling scope** |
| `Running` | `DaemonRestarted` | Scope status not yet confirmed | `Unreachable` | Broker token denied by default on restart |
| `Unreachable` | `ScopeConfirmedLive` | Deterministic scope verified live + reauthorized | `Running` | Never adopts unidentified PID |
| `Unreachable` | `ScopeConfirmedGone` | Deterministic scope confirmed absent | `ExitedReportPending` | Independent of external intent settlement |
| `Unreachable` | `StopRequested` | — | `Reaping` (`exit_kind = Forced`) | Revokes + attempts scope kill |
| `Unreachable` | `ProbeDeadlineExpired` | Scope unidentifiable / unconfirmable | `Failed` (`ReapUnconfirmed`) | Escalates to owner; **never auto-redispatches** |
| `Reaping` | `ScopeReaped` | `exit_kind == Normal(_)` AND all descendants gone | `ExitedReportPending` | Mutation capability already revoked; report ingestion is separate |
| `Reaping` | `ScopeReaped` | `exit_kind == Forced` AND all descendants gone | `Failed` (`Stopped`) | External intents remain independently tracked |
| `Reaping` | `ReapDeadlineExpired` / `DaemonRestarted` | Scope cannot be confirmed empty | `Failed` (`ReapUnconfirmed`) | Raises Incident; blocks automatic successor |
| `ExitedReportPending` | `ReportConsumed` | Valid report ingested by owning Attempt | `Completed` | Prevents invisible finished helpers |
| `ExitedReportPending` | `ReportMissing` / `ReportInvalid` / `AckDeadlineExpired` | — | `Failed` | Surfaces loudly in `tomte why` |
| Any terminal | Any event | — | **Refused** | — |

---

## 3. `Attempt` (Bounded Effort on One Task — S1 Subset)

**Invariant:** No `Attempt` may enter a terminal state (`Succeeded`, `Exhausted`) or `Parked` while any owned `Launch` is still `Preparing`/`Running`/`Reaping`.

| State | Terminal? | Accountable Consumer | Wake Condition / Deadline |
|---|---|---|---|
| `Active` | No | Scheduler / Supervisor | Active Launch finishes, budget hit, or owner parks |
| `DrainingLaunch` | No | Launch Supervisor | Owned Launch reaches terminal state (`Completed`/`Failed`) |
| `AwaitingReconciliation` | No | Reconciler | Zero non-terminal (`Pending`/`Executing`/`OutcomeUnknown`) intents remain |
| `PreparedForHuman` | No | Owner / Forge Observer | Human lands matching candidate, closes PR, or requests rework/park |
| `Parked` | No | Owner | Explicit park reason recorded; wakes only on owner action |
| `Succeeded` | Yes | Task Projection | — (`LandingObserved` matched the prepared candidate) |
| `Exhausted` | Yes | Task Projection | — (Budget exhausted or PR closed unmerged without rework) |

### Transitions

| From | Event | Guard | To | Refused / Notes |
|---|---|---|---|---|
| `Active` | `CandidateSubmitted` | Push + PR intents both `ObservedApplied` (or `ResolvedByOwner(applied)`) AND Launch terminal | `PreparedForHuman` | Works identically after normal or recovered PR creation |
| `Active` | `IntentAmbiguous` | Any owned intent in `OutcomeUnknown` | `AwaitingReconciliation` | Blocks blind retry |
| `Active` | `BudgetExhausted` / `OwnerParked` / `IncidentRaised` | Owned Launch still active | `DrainingLaunch` (`target_after_drain`) | Stops/fences Launch first; never leaves orphan active Launch |
| `Active` | `BudgetExhausted` | Zero active Launches AND zero unresolved intents | `Exhausted` | — |
| `Active` | `OwnerParked` / `IncidentRaised` | Zero active Launches | `Parked` | — |
| `DrainingLaunch` | `AllLaunchesTerminal` | Zero active Launches | `target_after_drain` (`Exhausted` or `Parked`) | Deterministic target |
| `AwaitingReconciliation` | `IntentsSettledPrepared` | Zero `Pending`/`Executing`/`OutcomeUnknown` intents AND PR intent applied AND Launch terminal | `PreparedForHuman` | Deterministic destination |
| `AwaitingReconciliation` | `IntentsSettledNotApplied` | Zero `Pending`/`Executing`/`OutcomeUnknown` intents AND PR intent not applied | `Parked` (reason: `ReconciledNotApplied`) | S1 parks cleanly for owner; no blind retry |
| `PreparedForHuman` | `CandidateLandedMatching` | `Change == LandedMatchingCandidate` | `Succeeded` | Only credits matching prepared head |
| `PreparedForHuman` | `CandidateLandedModified` | `Change == LandedModifiedExternally` | `Parked` (reason: `LandedDifferentHead`) | Records external merge without falsely crediting stale candidate |
| `PreparedForHuman` | `PrClosedUnmerged` | `Change == ClosedUnmerged` | `Parked` (reason: `PrClosedUnmerged`) | — |
| `PreparedForHuman` | `HeadMovedExternally` / `OwnerRequestedRework` | — | `Parked` | S1 parks cleanly (`PARK (S2+)` automated rework) |
| `Parked` | `OwnerResumed` | Zero unresolved `OutcomeUnknown` intents AND zero active Launches AND park reason cleared | `Active` | Refused if unresolved mutations remain |
| Any terminal | Any event | — | **Refused** | — |

---

## 4. `Change` (S1 Subset — Candidate vs Landing Strictly Separated)

**TLA+ Obligation (S5):** `LandingAuthorization.tla`

- `CandidateEvaluated` is an **immutable value**: `(repo, pr_number, pr_head_oid, tree_oid, target_base_oid, metadata_hash)`. It never mutates.
- `LandingObserved` is a **separate event**: `(repo, pr_number, target_ref, merged_pr_head_oid, landed_sha, observed_at)`. *(Note: for squash/merge commits, `landed_sha` ≠ `merged_pr_head_oid`; Tomte checks `merged_pr_head_oid == candidate.pr_head_oid` to know whether the evaluated candidate actually landed!)*

| State | Terminal? | Accountable Consumer | Wake Condition / Deadline |
|---|---|---|---|
| `Drafting` | No | Active Builder Launch | Brokered push + PR creation settles |
| `OpenPrepared` | No | Forge Observer / Owner | Forge poll detects merge, close, or head move |
| `StaleSuperseded` | No | Owning Attempt / Owner | Forge poll detects merge/close, or owner parks/replaces |
| `LandedMatchingCandidate` | Yes | Owning Attempt | — (`merged_pr_head_oid == candidate.pr_head_oid`) |
| `LandedModifiedExternally` | Yes | Owning Attempt | — (`merged_pr_head_oid != candidate.pr_head_oid`) |
| `ClosedUnmerged` | Yes | Owning Attempt | — |

### Transitions
- `Drafting` + `PrCreated(CandidateEvaluated)` → `OpenPrepared`
- `OpenPrepared` + `ForgeObservedHeadMoved(new_oid != candidate.pr_head_oid)` → `StaleSuperseded`
- `OpenPrepared` + `LandingObserved` (guard: `merged_pr_head_oid == candidate.pr_head_oid`) → `LandedMatchingCandidate`
- `OpenPrepared` + `LandingObserved` (guard: `merged_pr_head_oid != candidate.pr_head_oid`) → `LandedModifiedExternally` *(handles head-change-then-merge between polls!)*
- `OpenPrepared` + `ForgeObservedClosed` → `ClosedUnmerged`
- `StaleSuperseded` + `LandingObserved` → `LandedModifiedExternally`
- `StaleSuperseded` + `ForgeObservedClosed` → `ClosedUnmerged`
- `StaleSuperseded` + `CandidateReplaced(new_candidate)` → `OpenPrepared` *(S2+ rework; S1 parks)*
- Any terminal state refuses all further transitions.
