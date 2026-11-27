# Tomte S1 Explicit State Machines

**Rule:** No implicit state machines. Every S1 lifecycle below is implemented in `tomte-core` as a Rust `enum` with exhaustive `match` transition functions. Every non-terminal state names its **accountable consumer** and **wake condition / deadline** (or explicit park reason).

**Implementation:** `crates/tomte-core/src/{intent,launch,attempt,change,fence,why}.rs`. Transition matches list every event; `tomte-core` denies `clippy::wildcard_enum_match_arm`, so a new state or event cannot fall through a `_` arm. A refused event returns a typed refusal and changes nothing. Guards are evaluated in the core from typed evidence and from the owned entities' real states, never from a caller's claimed outcome or flag. No evidence type carries agent text, so an agent claim cannot satisfy any settlement guard.

Visible task status (`Inbox`, `Ready`, `Active`, `Parked`, `Done`) is a **derived projection**, never an authoritative machine.

---

## 1. `Intent` (External & Cross-Boundary Effect Lifecycle)

**TLA+ Obligation (Required before S1 persistence code):** [docs/spec/tla/IntentJournal.tla](tla/IntentJournal.tla) + [IntentJournal.cfg](tla/IntentJournal.cfg)
**Check:** [`docs/spec/tla/check-tlc.sh`](tla/check-tlc.sh) (positive TLC run + mutation checks; results in [tla/README.md](tla/README.md))
**Rust check:** `crates/tomte-core/tests/intent.rs` drives the Rust machine from a simulated world running every TLA action in any order and asserts the TLA safety invariants after each step.

**Targets:** `GitRef` (local CAS: `ref_name`, `expected_old`, `expected_new`), `RemotePush` (`remote`, `branch`, `expected_remote_old`, `candidate`), `PrCreate` (`repo`, `head_branch`, `base_branch`, `candidate`; discovered by the `<!-- tomte:intent=<op_id> -->` marker).

**Per-ref rule (`check_journal_admission`):** At most one non-terminal `Intent` per serialization key (local ref; remote + branch; repo + PR head branch). Terminal intents are immutable; any authorized retry creates a new `Intent` with `supersedes_op_id`, which must name a terminal intent for the same key. Op ids are unique. A `GitRef` target with `expected_old == expected_new` is refused (recovery could not tell applied from not applied).

| State | Terminal? | Accountable Consumer | Wake Condition / Deadline |
|---|---|---|---|
| `Pending` | No | Outbox Executor | Dispatch gate (immediate dispatch or backoff timer) |
| `Executing` | No | Outbox Executor / Startup Reconciler | Authoritative response, timeout, or daemon restart |
| `OutcomeUnknown` (`Probing`) | No | Authoritative Reconciler | Next probe; the 3rd inconclusive probe parks it |
| `OutcomeUnknown` (`ParkedDivergence`) | No | Owner | `OwnerResolved` only (divergence recorded, never auto-settled) |
| `OutcomeUnknown` (`ParkedProbeBudget`) | No | Owner | `OwnerResolved`, or a late conclusive observation |
| `ObservedApplied` | Yes | Owning Attempt / Change | — (authoritative observer confirmed intended target state; basis recorded) |
| `ObservedNotApplied` | Yes | Owning Attempt / Change | — (quiescence confirmed + authoritative negative evidence, or fenced before dispatch) |
| `ResolvedByOwner` | Yes | Owning Attempt / Change | — (manual resolution with recorded rationale + the resolved unknown state as evidence) |

### Settlement evidence

| Basis | Valid for | Meaning |
|---|---|---|
| `Applied(LocalCasExitedOk)` | `GitRef` | Local CAS subprocess exited 0 while `Executing` (TLA `SettleOk`) |
| `Applied(RefObservedAtNew)` | `GitRef` | Ref observed at `expected_new` after quiescence |
| `Applied(PushReportedOk)` | `RemotePush` | Push subprocess exited 0 reporting the branch updated |
| `Applied(RemoteObservedAtCandidate)` | `RemotePush` | Remote branch observed at `candidate` after quiescence |
| `Applied(PrCreatedResponse)` | `PrCreate` | Forge response names the PR and its head equals `candidate` |
| `Applied(PrDiscovered)` | `PrCreate` | Exactly one PR matches repo + head + base + marker, head equals `candidate` |
| `NotApplied(FencedBeforeDispatch)` | any | The fence refused dispatch at the ordering point; nothing left the daemon |
| `NotApplied(RefObservedAtOld)` | `GitRef` | Ref observed at `expected_old` after quiescence |
| `NotApplied(RemoteRejectedPush)` | `RemotePush` | Remote explicitly rejected the push; subprocess exited |
| `NotApplied(ForgeRejected(s))` | `PrCreate` | Forge answered `s ∈ {400, 401, 403, 404, 422}` |

### Observation classification (three-way rule, ADR-0001 §4)

Ref observations carry the mutation subprocess's quiescence; any ref observation without confirmed quiescence is **refused** (`LocalChildNotQuiescent`), matching the TLA quiescence guard on `ObserveRefForReconcile`.

| Target | Observed | Classified |
|---|---|---|
| `GitRef` | `expected_new` | Applied |
| `GitRef` | `expected_old` | NotApplied |
| `GitRef` | anything else (incl. absent) | Divergence (`UnexpectedRefDivergence`) |
| `RemotePush` | `candidate` | Applied |
| `RemotePush` | `expected_remote_old` | Inconclusive (unchanged remote after timeout never settles) |
| `RemotePush` | anything else | Divergence |
| `PrCreate` | one match, ours, head = `candidate` | Applied |
| `PrCreate` | one match, ours, head ≠ `candidate` | Divergence |
| `PrCreate` | no match, ambiguous, or a match failing repo/head/base/marker | Inconclusive |
| any | probe failed | Inconclusive |

### Transitions

| From | Event | Guard | To | Refused / Notes |
|---|---|---|---|---|
| `Pending` | `Dispatch(Admitted)` (`DispatchAdmitted`) | Generation unfenced at atomic ordering point | `Executing` | — |
| `Pending` | `Dispatch(Refused(r))` | Fence refused (`NotAuthorized`, `Fenced`, `StaleGeneration`) | `ObservedNotApplied(FencedBeforeDispatch)` | Zero dispatch |
| `Pending` | `DaemonRestarted` | — | `Pending` | Nothing crossed the ordering point |
| `Executing` | `AuthoritativeSuccess(e)` | `e` valid for the target (table above) | `ObservedApplied` | Mismatched evidence refused (`EvidenceMismatch`) |
| `Executing` | `AuthoritativeRejection(e)` | `e` valid for the target | `ObservedNotApplied` | HTTP 5xx / 408 / 429 refused (`NotAuthoritativeRejection`: report `AmbiguousError`); `GitRef` refused (`RejectionNeedsRefObservation`: a CAS failure is not a rejection, observe the ref) |
| `Executing` | `TimedOut` / `AmbiguousError` / `DaemonRestarted` | — | `OutcomeUnknown(Probing 0)` | **Never transitions to `ObservedNotApplied`** |
| `Executing` | `Observed(o)` | Classification | Applied → `ObservedApplied`; NotApplied → `ObservedNotApplied`; Divergence → `OutcomeUnknown(ParkedDivergence)`; Inconclusive → unchanged `Executing` | TLA allows reconcile observation from `Executing`; an inconclusive probe never shadows the dispatch response that follows |
| `OutcomeUnknown(Probing n)` | `Observed(o)` | Classification | Applied / NotApplied → terminal (`ReconciledApplied` / `ReconciledNotApplied`); Divergence → `ParkedDivergence` (`UnexpectedDivergence`); Inconclusive → `Probing n+1`, or `ParkedProbeBudget` when `n+1 ≥ 3` (`ProbeBudgetExhausted`, derived, no separate event) | Records discovery evidence |
| `OutcomeUnknown(ParkedProbeBudget)` | `Observed(o)` | Classification | Applied / NotApplied → terminal; Divergence → `ParkedDivergence`; Inconclusive → unchanged | Polling stops; a late authoritative observation still settles |
| `OutcomeUnknown(ParkedDivergence)` | `Observed(_)` | — | **Refused** (`DivergenceParked`) | **Refuses overwrite**; even an observation back at `old`/`new` does not auto-settle |
| `OutcomeUnknown(Parked*)` | `OwnerResolved(applied \| not_applied, rationale)` | Non-blank `Rationale` (type-enforced) AND local child quiescent | `ResolvedByOwner` | Only manual settlement path. Owner authentication is checked by `tomted` |
| `OutcomeUnknown(Probing)` | `OwnerResolved` | — | **Refused** (`NotParkedForOwner`) | The owner resolves only parked intents, so it never races the reconciler |
| `OutcomeUnknown` | `DaemonRestarted` | — | unchanged | Probe count and divergence survive restarts |
| `OutcomeUnknown` | `Dispatch` / `AuthoritativeSuccess` / `AuthoritativeRejection` / `TimedOut` / `AmbiguousError` | — | **Refused** | A late response after timeout/restart is not trusted; reconcile via observation |
| Any terminal | Any event | — | **Refused** (`Terminal`) | Immutable once settled |

**Difference from the TLA model:** TLA `OwnerResolve` requires `divergence = TRUE`; the model has no probe budget. Rust also lets the owner resolve `ParkedProbeBudget`, and keeps the quiescence guard. TLA safety invariants allow `ResolvedByOwner` in every case, so this does not weaken them.

---

## 2. `Launch` (Isolated Process / Session Lifecycle)

**TLA+ Obligation (S2):** `LaunchFencing.tla` (for multi-launch successor handoffs; S1 enforces single-launch fencing via `ADR-0002`).

The `generation` is fixed at registration (`Launch::registered`); no event changes it. Transitions return ordered **effects** for the supervisor: `Authorize(gen)`, `Revoke(gen)`, `SignalScope` (SIGTERM → 10 s grace → SIGKILL), `ReapDescendants`, `RaiseIncident(ScopeUnconfirmed)`. Whenever an effect list contains `SignalScope` or `ReapDescendants`, `Revoke` comes first.

A **heartbeat timeout never changes the lifecycle**: `Running` stalls end through `ProgressTimeout`, and `Unreachable` ends only on a deterministic scope probe result or its deadline.

| State | Terminal? | Accountable Consumer | Wake Condition / Deadline |
|---|---|---|---|
| `Preparing` | No | Launch Supervisor | Host capability probe & private workspace setup (timeout 30 s) |
| `Running` | No | Launch Supervisor | Leader exit, progress deadline, or stop command |
| `Unreachable(origin)` | No | Startup Reconciler / Owner | Deterministic scope probe (live / gone); deadline 30 s → `Failed(ReapUnconfirmed)` + incident |
| `Reaping(exit_kind)` | No | Independent Stop Supervisor | Scope confirmed empty (SIGTERM → 10 s grace → SIGKILL → 15 s escalate) |
| `ExitedReportPending(record)` | No | Owning Attempt | Report ingested or ack deadline (60 s → `Failed(ReportMissing)`) |
| `Completed` | Yes | Owning Attempt | — (fenced + scope reaped + `report_consumed = true`) |
| `Failed` | Yes | Owning Attempt | — (reason: `IsolationUnsupported`, `SetupTimeout`, `Stopped`, `ReapUnconfirmed`, `ReportMissing`, `ReportInvalid`, `ProgressTimeout`, `Crash`) |

`origin` is `RestartWhilePreparing` or `RestartWhileRunning`. `record` is `Exited(code)` or `ScopeGone` (confirmed absent after restart, exit code unknown).

### Transitions

| From | Event | Guard | To | Effects / Notes |
|---|---|---|---|---|
| `Preparing` | `CapabilityProbeFailed` | — | `Failed(IsolationUnsupported)` | Fail-closed; never spawns untrusted code |
| `Preparing` | `SetupTimeout` | — | `Failed(SetupTimeout)` | — |
| `Preparing` | `StopRequested` | — | `Failed(Stopped)` | — |
| `Preparing` | `DaemonRestarted` | — | `Unreachable(RestartWhilePreparing)` | Resolved by the scope probe below |
| `Preparing` | `ScopeSpawned` | Registered in SQLite + manifest valid + token issued (checked by `tomted`) | `Running` | `Authorize(gen)` |
| `Running` | `ProcessExited(code)` | Leader exited | `Reaping(Normal(code))` | `Revoke(gen)`, `ReapDescendants`: **revokes mutation capability before reaping descendants** |
| `Running` | `StopRequested` / `ProgressTimeout` | — | `Reaping(Forced(cause))` | `Revoke(gen)`, `SignalScope`: **revokes at the atomic ordering point before signaling the scope** |
| `Running` | `DaemonRestarted` | — | `Unreachable(RestartWhileRunning)` | Broker tokens denied by default on restart (fresh `FenceTable`) |
| `Running` | `HeartbeatTimedOut` | — | unchanged | Heartbeats never change the lifecycle |
| `Unreachable` | `ScopeConfirmedLive` | Deterministic scope verified live | `Running` | `Authorize(gen)` (same generation); never adopts an unidentified PID |
| `Unreachable(RestartWhilePreparing)` | `ScopeConfirmedGone` | Deterministic scope confirmed absent | `Failed(Crash)` | — |
| `Unreachable(RestartWhileRunning)` | `ScopeConfirmedGone` | Deterministic scope confirmed absent | `ExitedReportPending(ScopeGone)` | `Revoke(gen)`; independent of external intent settlement |
| `Unreachable` | `StopRequested` | — | `Reaping(Forced(StopRequested))` | `Revoke(gen)`, `SignalScope` |
| `Unreachable` | `ProbeDeadlineExpired` | Scope unidentifiable / unconfirmable | `Failed(ReapUnconfirmed)` | `Revoke(gen)`, `RaiseIncident`; **never auto-redispatches** |
| `Unreachable` | `HeartbeatTimedOut` / `DaemonRestarted` | — | unchanged | **Never declared dead on a heartbeat timeout alone** |
| `Reaping(Normal(code))` | `ScopeReaped` | All descendants gone | `ExitedReportPending(Exited(code))` | Capability already revoked; report ingestion is separate |
| `Reaping(Forced(StopRequested))` | `ScopeReaped` | All descendants gone | `Failed(Stopped)` | External intents remain independently tracked |
| `Reaping(Forced(ProgressTimeout))` | `ScopeReaped` | All descendants gone | `Failed(ProgressTimeout)` | — |
| `Reaping` | `ReapDeadlineExpired` / `DaemonRestarted` | Scope cannot be confirmed empty | `Failed(ReapUnconfirmed)` | `RaiseIncident`; blocks automatic successor |
| `Reaping` | `StopRequested` | — | unchanged | Already fenced; a repeated stop is idempotent |
| `ExitedReportPending` | `ReportConsumed` | Valid report ingested by owning Attempt | `Completed` | Prevents invisible finished helpers |
| `ExitedReportPending` | `ReportMissing` / `AckDeadlineExpired` | — | `Failed(ReportMissing)` | Surfaces loudly in `tomte why` |
| `ExitedReportPending` | `ReportInvalid` | — | `Failed(ReportInvalid)` | — |
| `ExitedReportPending` | `StopRequested` / `DaemonRestarted` | — | unchanged | Scope already gone |
| Non-terminal | any other event | — | **Refused** (`NotValidInState`) | — |
| Any terminal | Any event | — | **Refused** (`Terminal`) | — |

### Generation fencing decision rule (`FenceTable`)

The pure value behind `tomted`'s atomic ordering point (ADR-0002 §4); S1-08 wraps it in the daemon's synchronization.

| Operation | Rule |
|---|---|
| `at_startup()` | Empty table: every dispatch refused (`NotAuthorized`) until the Launch machine emits `Authorize` |
| `authorize(launch, gen)` | Allowed when absent; idempotent for the same generation; refused for another generation (`StaleGeneration`) or once fenced (`Fenced`): fencing is sticky for the table's lifetime |
| `fence(launch, gen)` | Records a fence (also for a never-authorized Launch) |
| `admit(launch, gen)` | `Admitted` only for the authorized, unfenced, exact generation |

---

## 3. `Attempt` (Bounded Effort on One Task — S1 Subset)

**Invariant:** No `Attempt` may enter `Succeeded`, `Exhausted` or `Parked` while any owned `Launch` is non-terminal (including `Unreachable` and `ExitedReportPending`), and no `Attempt` may enter `Exhausted` while any owned intent is `Pending`/`Executing`/`OutcomeUnknown`.

Guards read `AttemptView` (the owned Launches, Intents and Change). The **current** push or PR intent is the one no other owned intent supersedes; "applied" means `ObservedApplied` or `ResolvedByOwner(applied)`. Entering `DrainingLaunch` emits `StopLaunch(id)` for each non-terminal owned Launch.

| State | Terminal? | Accountable Consumer | Wake Condition / Deadline |
|---|---|---|---|
| `Active` | No | Scheduler / Supervisor | Candidate submitted, budget hit, or owner parks |
| `DrainingLaunch(target)` | No | Launch Supervisor | Owned Launches terminal (`Completed`/`Failed`); for `target = Exhausted` also every owned intent settled |
| `AwaitingReconciliation` | No | Reconciler | Zero non-terminal (`Pending`/`Executing`/`OutcomeUnknown`) intents remain |
| `PreparedForHuman` | No | Owner / Forge Observer | Human lands matching candidate, closes PR, or requests rework/park |
| `Parked(reason)` | No | Owner | Explicit park reason recorded; wakes only on owner action acknowledging it |
| `Succeeded` | Yes | Task Projection | — (`LandingObserved` matched the prepared candidate) |
| `Exhausted` | Yes | Task Projection | — (Budget exhausted) |

Park reasons: `OwnerParked`, `Incident`, `ReconciledNotApplied`, `LandedDifferentHead`, `PrClosedUnmerged`, `HeadMovedExternally`, `OwnerRequestedRework`.

### Transitions

| From | Event | Guard | To | Refused / Notes |
|---|---|---|---|---|
| `Active` | `CandidateSubmitted` | Current push + PR intents both applied AND all owned Launches terminal | `PreparedForHuman` | Works identically after normal or recovered PR creation |
| `Active` | `IntentAmbiguous` | Any owned intent in `OutcomeUnknown` | `AwaitingReconciliation` | Blocks blind retry |
| `Active` | `BudgetExhausted` | All Launches terminal AND zero unresolved intents | `Exhausted` | — |
| `Active` | `BudgetExhausted` | Otherwise | `DrainingLaunch(Exhausted)` | Stops Launches first; waits for intents too |
| `Active` | `OwnerParked` / `IncidentRaised` | All Launches terminal | `Parked(OwnerParked \| Incident)` | — |
| `Active` | `OwnerParked` / `IncidentRaised` | An owned Launch non-terminal | `DrainingLaunch(Parked(reason))` | Stops/fences Launch first; never leaves orphan active Launch |
| `DrainingLaunch(target)` | `AllLaunchesTerminal` | All Launches terminal (and, for `Exhausted`, zero unresolved intents) | `Exhausted` or `Parked(reason)` | Refused (`LaunchesNotTerminal` / `IntentsUnresolved`) otherwise; re-send when the wake fires |
| `DrainingLaunch(_)` | `IncidentRaised` | — | `DrainingLaunch(Parked(Incident))` | An incident outranks exhaustion and must reach the owner |
| `AwaitingReconciliation` | `IntentsSettled` | Zero unresolved intents AND all Launches terminal AND current push + PR applied | `PreparedForHuman` | (`IntentsSettledPrepared`) |
| `AwaitingReconciliation` | `IntentsSettled` | Zero unresolved intents AND all Launches terminal AND push or PR not applied (or absent) | `Parked(ReconciledNotApplied)` | (`IntentsSettledNotApplied`) S1 parks cleanly for owner; no blind retry |
| `PreparedForHuman` | `ChangeObserved` | `Change == LandedMatchingCandidate` | `Succeeded` | Only credits matching prepared head |
| `PreparedForHuman` | `ChangeObserved` | `Change == LandedModifiedExternally` | `Parked(LandedDifferentHead)` | Records external merge without falsely crediting stale candidate |
| `PreparedForHuman` | `ChangeObserved` | `Change == ClosedUnmerged` | `Parked(PrClosedUnmerged)` | — |
| `PreparedForHuman` | `ChangeObserved` | `Change == StaleSuperseded` | `Parked(HeadMovedExternally)` | S1 parks cleanly (`PARK (S2+)` automated rework) |
| `PreparedForHuman` | `ChangeObserved` | `Change` is `Drafting`/`OpenPrepared` | **Refused** (`ChangeNotDecided`) | — |
| `PreparedForHuman` | `OwnerRequestedRework` | All Launches terminal | `Parked(OwnerRequestedRework)` | S1 parks cleanly |
| `Parked(reason)` | `OwnerResumed(ack)` | `ack == reason` AND zero `OutcomeUnknown` intents AND all Launches terminal | `Active` | Refused if unresolved mutations remain or the reason is not acknowledged |
| Non-terminal | any other event | — | **Refused** (`NotValidInState`) | — |
| Any terminal | Any event | — | **Refused** (`Terminal`) | — |

---

## 4. `Change` (S1 Subset — Candidate vs Landing Strictly Separated)

**TLA+ Obligation (S5):** `LandingAuthorization.tla`

- `CandidateEvaluated` is an **immutable value**: `(repo, pr_number, pr_head_oid, tree_oid, target_base_oid, metadata_hash)`. It never mutates.
- `LandingObserved` is a **separate event**: `(repo, pr_number, target_ref, merged_pr_head_oid, landed_sha, observed_at)`. *(Note: for squash/merge commits, `landed_sha` ≠ `merged_pr_head_oid`; Tomte checks `merged_pr_head_oid == candidate.pr_head_oid` to know whether the evaluated candidate actually landed!)* `observed_at` is read by `tomted` and passed in.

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
- `OpenPrepared` / `StaleSuperseded` + `PrCreated(same candidate)` → unchanged (duplicate delivery); a different candidate is **refused** (`CandidateImmutable`)
- `OpenPrepared` + `ForgeObservedHeadMoved(new_oid != candidate.pr_head_oid)` → `StaleSuperseded`; with `new_oid == candidate.pr_head_oid` → unchanged
- `StaleSuperseded` + `ForgeObservedHeadMoved(any)` → `StaleSuperseded` (records the latest observed head; S1 has no rework, so it stays stale)
- `OpenPrepared` / `StaleSuperseded` + `LandingObserved` (guard: `merged_pr_head_oid == candidate.pr_head_oid`) → `LandedMatchingCandidate`
- `OpenPrepared` / `StaleSuperseded` + `LandingObserved` (guard: `merged_pr_head_oid != candidate.pr_head_oid`) → `LandedModifiedExternally` *(handles head-change-then-merge between polls!)*. Landing classification is by head OID from both states, so the terminal states always mean what the table above says.
- `LandingObserved` for a different `repo` or `pr_number` → **refused** (`ForeignLanding`)
- `OpenPrepared` / `StaleSuperseded` + `ForgeObservedClosed` → `ClosedUnmerged`
- `Drafting` + any event other than `PrCreated` → **refused**
- `StaleSuperseded` + `CandidateReplaced(new_candidate)` → `OpenPrepared` is S2+ rework ([parking](../parking.md)); S1 has no such event.
- Any terminal state refuses all further transitions.

---

## 5. `why` Explanation Tree

`tomte why` renders `tomte_core::why::Why`, computed once in `crates/tomte-core/src/why.rs` (all wording lives there). Each node holds:

| Field | Meaning |
|---|---|
| `entity` | `Intent(op_id)`, `Launch(id)`, `Attempt(id)` or `Change(pr)` |
| `state` | The state name used in this document |
| `reason` | Structured reason code with its evidence (e.g. `UnexpectedDivergence(observed oid)`, `LaunchUnreachable(origin)`) |
| `consumer` | The accountable consumer from the tables above |
| `wake` | Wake conditions, deadlines (with the fixed budgets above) and owner actions; **empty exactly when the state is terminal** |
| `blocked_by` | Child nodes for the owned entities blocking it, ordered by entity id |

Attempt children: `DrainingLaunch` lists non-terminal Launches (and unresolved intents for `Exhausted`); `AwaitingReconciliation` lists unresolved intents then non-terminal Launches; `PreparedForHuman` lists the Change while it is undecided (once decided, the wake is the Attempt recording it); `Parked` lists `OutcomeUnknown` intents and non-terminal Launches that block `OwnerResumed`. The tree is deterministic: the same inputs give the same tree, and nothing reads a clock.
