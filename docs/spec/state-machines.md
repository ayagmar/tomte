# Tomte Explicit State Machines

**Rule:** No implicit state machines. Every lifecycle below is implemented in `tomte-core` as a Rust `enum` with exhaustive `match` transition functions. Every non-terminal state names its **accountable consumer** and **wake condition / deadline** (or explicit park reason).

**Implementation:** `crates/tomte-core/src/{intent,launch,attempt,change,fence,evidence,review,schedule,why}.rs`. Transition matches list every event; `tomte-core` denies `clippy::wildcard_enum_match_arm`, so a new state or event cannot fall through a `_` arm. A refused event returns a typed refusal and changes nothing. Guards are evaluated in the core from typed evidence and from the owned entities' real states, never from a caller's claimed outcome or flag. No evidence type carries agent text, so an agent claim cannot satisfy any settlement guard.

Visible task status (`Inbox`, `Ready`, `Active`, `Parked`, `Done`) is a **derived projection**, never an authoritative machine.

---

## 1. `Intent` (External & Cross-Boundary Effect Lifecycle)

**TLA+ Obligation (Required before S1 persistence code):** [docs/spec/tla/IntentJournal.tla](tla/IntentJournal.tla) + [IntentJournal.cfg](tla/IntentJournal.cfg)
**Check:** [`docs/spec/tla/check-tlc.sh`](tla/check-tlc.sh) (positive TLC run + mutation checks; results in [tla/README.md](tla/README.md))
**Rust check:** `crates/tomte-core/tests/intent.rs` drives the Rust machine from a simulated world running every TLA action in any order and asserts the TLA safety invariants after each step.
**Persistence:** `tomted` journals events, not states, and rebuilds each intent by replaying them through `Intent::apply` ([store.md](store.md)). At startup a durable `Pending` intent receives `Dispatch(Refused(NotAuthorized))` (a restarted fence admits nothing), and `Crossing`/`Executing`/`OutcomeUnknown` intents receive `DaemonRestarted`.

**Dispatch and reconciliation:** `GitRef` intents by the engine ([store.md](store.md)); `RemotePush` and `PrCreate` intents by the broker, each crossing the fence's ordering point on its own ([broker.md](broker.md)). The broker journals `CrossingJournaled` before the gate and `Dispatch` after it, so no durable write separates the gate from the effect (ADR-0002 §4): a stop that lands during that write still refuses the effect.

**Targets:** `GitRef` (local CAS: `ref_name`, `expected_old`, `expected_new`), `RemotePush` (`remote`, `repo`, `branch`, `expected_remote_old`, `candidate`; `repo` is the forge repository behind `remote`, resolved by `tomted` from trusted configuration, never from agent output), `PrCreate` (`repo`, `head_branch`, `base_branch`, `candidate`; discovered by the `<!-- tomte:intent=<op_id> -->` marker).

**Per-ref rule (`check_journal_admission`):** At most one non-terminal `Intent` per serialization key (local ref; remote + branch; repo + PR head branch). Terminal intents are immutable; any authorized retry creates a new `Intent` with `supersedes_op_id`, which must name a terminal intent for the same key. Op ids are unique. A no-op target is refused (`NoOpTarget`): a `GitRef` with `expected_old == expected_new`, or a `RemotePush` with `expected_remote_old == candidate`. Recovery could not tell applied from not applied for either.

**Object ids:** `Oid::parse` refuses the all-zero id (`ZeroSentinel`), which Git reads as "delete the ref". Ref absence is only `RefValue::Absent`; deletion is a `Tombstone` operation (ADR-0001 §2).

**Two-step reconcile (TLA `ObserveRefForReconcile` + `CommitObservedSettlement`):** `ObservationTaken { probe, observation }` validates the observation (target kind, quiescence) and holds it in the state (`Reconcile::Holding`); `ObservationCommitted` settles from the held value. While an observation is held, `AuthoritativeSuccess` and `AuthoritativeRejection` are refused (`ObservationHeld`), so a held divergence cannot be dropped by a late CAS exit status (TLA `SettleOk` requires `observedRef = none`). A second take while holding is refused (`ObservationHeld`); a commit with nothing held is refused (`NoObservationHeld`). `DaemonRestarted` drops a held observation (TLA `DaemonCrash`); `TimedOut` and `AmbiguousError` keep it, so it is committed from `OutcomeUnknown`. `OwnerResolved` is refused while an observation is held (`ObservationHeld`): the commit may settle the intent or park it on a divergence.

**Probe dedup:** `probe` is a `ProbeSeq` assigned by `tomted`, strictly increasing per intent (the first is `ProbeSeq(1)`). A take with `probe <= last_probe` is refused (`StaleProbe`), so a redelivered probe never spends the inconclusive-probe budget twice.

| State | Terminal? | Accountable Consumer | Wake Condition / Deadline |
|---|---|---|---|
| `Pending` | No | Outbox Executor | Dispatch gate (immediate dispatch or backoff timer) |
| `Crossing` | No | Outbox Executor | Dispatch gate decision (the effect starts right after admission), or daemon restart |
| `Executing(Idle)` | No | Outbox Executor / Startup Reconciler | Authoritative response, timeout, or daemon restart |
| `Executing(Holding)` / `OutcomeUnknown(…, Holding)` | No | Authoritative Reconciler | `ObservationCommitted` (or `DaemonRestarted`, which drops it) |
| `OutcomeUnknown` (`Probing`) | No | Authoritative Reconciler | Next probe; the 3rd inconclusive probe parks it. For `GitRef` and `RemotePush`, ref observations are refused until the local mutation subprocess exits |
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
| `Applied(PrCreatedResponse)` | `PrCreate` | Forge response names the PR with this intent's repo, head branch and base branch, and its head equals `candidate` |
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
| `Pending` | `CrossingJournaled` | — | `Crossing` | Journaled before the gate; the gate decision follows with no durable write in between |
| `Crossing` | `Dispatch(Admitted)` | Admitted at the ordering point (journaled after the effect started) | `Executing(Idle)` | — |
| `Crossing` | `Dispatch(Refused(r))` | Fence refused | `ObservedNotApplied(FencedBeforeDispatch)` | Zero dispatch |
| `Crossing` | `DaemonRestarted` | — | `OutcomeUnknown(Probing 0, Idle)` (`DaemonRestarted`) | The gate may have admitted an effect: never settled as not applied |
| `Crossing` | any other event | — | **Refused** (`NotValidInState`) | Outcomes need `Executing` first |
| `Executing(Idle)` | `AuthoritativeSuccess(e)` | `e` valid for the target (table above) | `ObservedApplied` | Mismatched evidence refused (`EvidenceMismatch`) |
| `Executing(Idle)` | `AuthoritativeRejection(e)` | `e` valid for the target | `ObservedNotApplied` | HTTP 5xx / 408 / 429 refused (`NotAuthoritativeRejection`: report `AmbiguousError`); `GitRef` refused (`RejectionNeedsRefObservation`: a CAS failure is not a rejection, observe the ref) |
| `Executing(Holding)` | `AuthoritativeSuccess` / `AuthoritativeRejection` | — | **Refused** (`ObservationHeld`) | TLA `SettleOk` guard `observedRef = none`; commit the held observation first |
| `Executing(r)` | `TimedOut` / `AmbiguousError` | — | `OutcomeUnknown(Probing 0, r)` | **Never transitions to `ObservedNotApplied`**; a held observation is kept and committed from `OutcomeUnknown` |
| `Executing(_)` | `DaemonRestarted` | — | `OutcomeUnknown(Probing 0, Idle)` | A held observation is lost with the process (TLA `DaemonCrash`) |
| `Executing(Idle)` / `OutcomeUnknown(Probing \| ParkedProbeBudget, Idle)` | `ObservationTaken { probe, o }` | `probe > last_probe` (else `StaleProbe`); `o` valid for the target, ref observations quiescent (else `LocalChildNotQuiescent`) | same state, `Holding(o)` | Records `last_probe = probe` |
| `Executing(Holding)` / `OutcomeUnknown(…, Holding)` | `ObservationTaken` | — | **Refused** (`ObservationHeld`) | One observation at a time |
| `Executing(Holding(o))` | `ObservationCommitted` | Classification | Applied → `ObservedApplied`; NotApplied → `ObservedNotApplied`; Divergence → `OutcomeUnknown(ParkedDivergence)`; Inconclusive → `Executing(Idle)` | TLA allows reconcile observation from `Executing`; an inconclusive probe never shadows the dispatch response that follows and spends no budget |
| `OutcomeUnknown(Probing n, Holding(o))` | `ObservationCommitted` | Classification | Applied / NotApplied → terminal (`ReconciledApplied` / `ReconciledNotApplied`); Divergence → `ParkedDivergence` (`UnexpectedDivergence`); Inconclusive → `Probing n+1, Idle`, or `ParkedProbeBudget(Idle)` when `n+1 ≥ 3` (`ProbeBudgetExhausted`, derived, no separate event) | Records discovery evidence |
| `OutcomeUnknown(ParkedProbeBudget, Holding(o))` | `ObservationCommitted` | Classification | Applied / NotApplied → terminal; Divergence → `ParkedDivergence`; Inconclusive → `ParkedProbeBudget(Idle)` | Polling stops; a late authoritative observation still settles |
| `Executing(Idle)` / `OutcomeUnknown(…, Idle)` | `ObservationCommitted` | — | **Refused** (`NoObservationHeld`) | A duplicated commit changes nothing |
| `OutcomeUnknown(ParkedDivergence)` | `ObservationTaken` / `ObservationCommitted` | — | **Refused** (`DivergenceParked`) | **Refuses overwrite**; even an observation back at `old`/`new` does not auto-settle |
| `OutcomeUnknown(ParkedDivergence \| ParkedProbeBudget(Idle))` | `OwnerResolved { decision, rationale, local_child, evidence }` | Non-blank `Rationale` that passes `record::check_structured_text` (type-enforced) AND `local_child` quiescent (else `LocalChildNotQuiescent`) AND evidence fits (below) | `ResolvedByOwner` | Only manual settlement path. Owner authentication is checked by `tomted` |
| `OutcomeUnknown(ParkedProbeBudget(Holding))` | `OwnerResolved` | — | **Refused** (`ObservationHeld`) | Commit the held observation first |
| `OutcomeUnknown(Probing)` | `OwnerResolved` | — | **Refused** (`NotParkedForOwner`) | The owner resolves only parked intents, so it never races the reconciler |
| `OutcomeUnknown` | `DaemonRestarted` | — | unchanged phase, `Idle` | Probe count and divergence survive restarts; a held observation does not |
| `OutcomeUnknown` | `Dispatch` / `AuthoritativeSuccess` / `AuthoritativeRejection` / `TimedOut` / `AmbiguousError` | — | **Refused** | A late response after timeout/restart is not trusted; reconcile via observation |
| Any terminal | Any event | — | **Refused** (`Terminal`) | Immutable once settled |

**Owner evidence (`OwnerEvidence`):** a `PrCreate` resolved as applied must name the PR (`Pr(number)`), because the Attempt binds the PR intent to its Change by number; every other resolution carries `None`. A mismatch is refused (`OwnerEvidenceMismatch`). `Intent::applied_pr()` returns the PR from `PrCreatedResponse`, `PrDiscovered` or this evidence. The broker starts a Change only from a forge-confirmed PR (`ObservedApplied`), never from this evidence ([broker.md](broker.md)).

**Difference from the TLA model:** TLA `OwnerResolve` requires `divergence = TRUE`; the model has no probe budget. Rust also lets the owner resolve `ParkedProbeBudget`, and keeps the quiescence guard. TLA safety invariants allow `ResolvedByOwner` in every case, so this does not weaken them. `ProbeSeq` dedup and the probe budget have no TLA counterpart; they only refuse events. Committing a divergent observation moves the intent to `OutcomeUnknown` in both: TLA sets `divergence = TRUE`, Rust parks in `ParkedDivergence`; both then refuse every settlement but the owner's. TLA has no timeout or ambiguous-error action; Rust keeps a held observation across them, which only adds states where the same commit guard applies.

---

## 2. `Launch` (Isolated Process / Session Lifecycle)

**TLA+ Obligation (S2):** [LaunchFencing.tla](tla/LaunchFencing.tla) + [LaunchFencing.cfg](tla/LaunchFencing.cfg). The positive and negative mutation results are recorded in [tla/README.md](tla/README.md). Rust tests in `crates/tomte-core/tests/s2.rs` cover replacement uniqueness, stale evidence, unknown outcome exclusion, pinned CAS, stop-before-replace, permits and restart fencing. S1 enforces single-launch fencing via ADR-0002.

The `generation` is fixed at registration (`Launch::registered`); no event changes it. Transitions return ordered **effects** for the supervisor: `Authorize(gen)`, `Revoke(gen)`, `SignalScope` (SIGTERM → 10 s grace → SIGKILL), `ReapDescendants`, `RaiseIncident(ScopeUnconfirmed)`. Whenever an effect list contains `SignalScope` or `ReapDescendants`, `Revoke` comes first.

A **heartbeat timeout never changes the lifecycle**: `Running` stalls end through `ProgressTimeout`, and `Unreachable` ends only on a deterministic scope probe result or its deadline.

**Persistence and restart (S1-08):** `tomted` registers a Launch in SQLite (`Preparing`) before spawning it and journals every accepted event; at startup each non-terminal Launch receives `DaemonRestarted` and is probed by its scope unit. A live scope gets `ScopeConfirmedLive`, a missing one `ScopeConfirmedGone`; any other probe answer applies no event, and only `ProbeDeadlineExpired` ends it. Owner reauthorization (`OwnerReauthorized`) has no command in S1-08, so `AwaitingReauthorization` ends by stop, scope exit or `ReauthorizationDeadlineExpired`. Details: [fencing-and-stop.md](fencing-and-stop.md).

| State | Terminal? | Accountable Consumer | Wake Condition / Deadline |
|---|---|---|---|
| `Preparing` | No | Launch Supervisor | Host capability probe & private workspace setup (timeout 30 s) |
| `Running` | No | Launch Supervisor | Leader exit, progress deadline, or stop command |
| `Unreachable(origin)` | No | Startup Reconciler / Owner | Deterministic scope probe (live / gone); deadline 30 s → `Failed(ReapUnconfirmed)` + incident |
| `AwaitingReauthorization(origin)` | No | Owner | `OwnerReauthorized`; deadline 30 s → fenced and stopped (`Failed(NotReauthorized)`); owner stop |
| `Reaping(exit_kind)` | No | Independent Stop Supervisor | Scope confirmed empty (SIGTERM → 10 s grace → SIGKILL → 15 s escalate) |
| `ExitedReportPending(record)` | No | Owning Attempt | Report ingested or ack deadline (60 s → `Failed(ReportMissing)`) |
| `Completed` | Yes | Owning Attempt | — (fenced + scope reaped + `report_consumed = true`) |
| `Failed` | Yes | Owning Attempt | — (reason: `IsolationUnsupported`, `SetupTimeout`, `Stopped`, `ReapUnconfirmed`, `ReportMissing`, `ReportInvalid`, `ProgressTimeout`, `NotReauthorized`, `Crash`) |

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
| `Unreachable` | `ScopeConfirmedLive` | Deterministic scope verified live | `AwaitingReauthorization(origin)` | **No `Authorize`**: a live scope is not an authorized one. A stop recorded only in memory before the restart leaves SQLite saying `Running`, so liveness cannot prove the Launch may still act (ADR-0002 §4) |
| `AwaitingReauthorization` | `OwnerReauthorized` | Positive authorization proof checked by `tomted` (absence of a stop record is not proof) | `Running` | `Authorize(gen)` (same generation); the only re-grant after a restart |
| `AwaitingReauthorization` | `ReauthorizationDeadlineExpired` / `StopRequested` | — | `Reaping(Forced(NotReauthorized \| StopRequested))` | `Revoke(gen)`, `SignalScope` |
| `AwaitingReauthorization(RestartWhilePreparing)` | `ScopeConfirmedGone` | — | `Failed(Crash)` | — |
| `AwaitingReauthorization(RestartWhileRunning)` | `ScopeConfirmedGone` | — | `ExitedReportPending(ScopeGone)` | `Revoke(gen)` |
| `AwaitingReauthorization` | `DaemonRestarted` | — | `Unreachable(origin)` | Probe again after the next restart |
| `AwaitingReauthorization` | `HeartbeatTimedOut` / `ScopeConfirmedLive` | — | unchanged | — |
| `Unreachable(RestartWhilePreparing)` | `ScopeConfirmedGone` | Deterministic scope confirmed absent | `Failed(Crash)` | — |
| `Unreachable(RestartWhileRunning)` | `ScopeConfirmedGone` | Deterministic scope confirmed absent | `ExitedReportPending(ScopeGone)` | `Revoke(gen)`; independent of external intent settlement |
| `Unreachable` | `StopRequested` | — | `Reaping(Forced(StopRequested))` | `Revoke(gen)`, `SignalScope` |
| `Unreachable` | `ProbeDeadlineExpired` | Scope unidentifiable / unconfirmable | `Failed(ReapUnconfirmed)` | `Revoke(gen)`, `RaiseIncident`; **never auto-redispatches** |
| `Unreachable` | `HeartbeatTimedOut` / `DaemonRestarted` | — | unchanged | **Never declared dead on a heartbeat timeout alone** |
| `Reaping(Normal(code))` | `ScopeReaped` | All descendants gone | `ExitedReportPending(Exited(code))` | Capability already revoked; report ingestion is separate |
| `Reaping(Forced(StopRequested))` | `ScopeReaped` | All descendants gone | `Failed(Stopped)` | External intents remain independently tracked |
| `Reaping(Forced(ProgressTimeout))` | `ScopeReaped` | All descendants gone | `Failed(ProgressTimeout)` | — |
| `Reaping(Forced(NotReauthorized))` | `ScopeReaped` | All descendants gone | `Failed(NotReauthorized)` | — |
| `Reaping` | `ReapDeadlineExpired` / `DaemonRestarted` | Scope cannot be confirmed empty | `Failed(ReapUnconfirmed)` | `RaiseIncident`; blocks automatic successor. Terminal for the machine, but the supervisor keeps it in the stop registry across restarts so an owner stop still fences and reaps its scope |
| `Reaping` | `StopRequested` | — | unchanged | Already fenced; a repeated stop is idempotent |
| `ExitedReportPending` | `ReportConsumed` | Valid report ingested by owning Attempt | `Completed` | Prevents invisible finished helpers |
| `ExitedReportPending` | `ReportMissing` / `AckDeadlineExpired` | — | `Failed(ReportMissing)` | Surfaces loudly in `tomte why` |
| `ExitedReportPending` | `ReportInvalid` | — | `Failed(ReportInvalid)` | — |
| `ExitedReportPending` | `StopRequested` / `DaemonRestarted` | — | unchanged | Scope already gone |
| Non-terminal | any other event | — | **Refused** (`NotValidInState`) | — |
| Any terminal | Any event | — | **Refused** (`Terminal`) | — |

### Generation fencing decision rule (`FenceTable`)

The pure value behind `tomted`'s atomic ordering point (ADR-0002 §4). `tomted::fence::FenceTable` holds it behind one mutex together with the per-Launch broker tokens and the listed dispatches; the broker's ordering point (`cross`) and the stop's fence are single critical sections on it ([fencing-and-stop.md](fencing-and-stop.md)). A listed dispatch has a `DispatchPhase`: `cross` lists it `Dispatching`; an authoritative outcome (`Applied`, `Rejected`) unlists it; an ambiguous end (timeout, lost response) moves it to `OutcomeUnknown`, which only `settle` unlists. Each Launch's launcher process is a `Launcher` in the supervisor: `NotSpawned` → `Running(pidfd)`, allowed only under the Launch's lock while the Launch is `Preparing`; `Running` → `Exited` (pidfd closed) once the exit is seen or the launcher reaped. A stop or restart probe treats the scope as possibly still being created while a `Running` launcher has not exited or anything holds the Launch's launcher lock.

| Operation | Rule |
|---|---|
| `at_startup()` | Empty table: every dispatch refused (`NotAuthorized`) until the Launch machine emits `Authorize`, which after a restart happens only on `OwnerReauthorized` |
| `authorize(launch, gen)` | Allowed when absent; idempotent for the same generation; refused for another generation (`StaleGeneration`) or once fenced (`Fenced`): fencing is sticky for the table's lifetime |
| `fence(launch, gen)` | Records a fence (also for a never-authorized Launch) |
| `admit(launch, gen)` | `Admitted` only for the authorized, unfenced, exact generation |

---

## 3. `Attempt` (Bounded Effort on One Task)

**Invariant:** No `Attempt` may enter `Succeeded`, `Exhausted` or `Parked` while any owned `Launch` is non-terminal (including `Unreachable` and `ExitedReportPending`), and no `Attempt` may enter `Exhausted` while any owned intent is `Pending`/`Executing`/`OutcomeUnknown`.

Guards read `AttemptView` (the owned Launches, Intents and Change). The **current** push or PR intent is the one no other owned intent supersedes; "applied" means `ObservedApplied` or `ResolvedByOwner(applied)`. Entering `DrainingLaunch` emits `StopLaunch(id)` for each non-terminal owned Launch.

**Candidate binding (`prepared_candidate`):** the Attempt prepares only a candidate its broker submitted. It derives one `PreparedCandidate { candidate, branch, repo, pr }` and requires all of:
- exactly one current push intent and one current PR intent (else `Missing(kind)` / `Ambiguous(kind)`), each settled (else `Unsettled(kind)`) as applied (else `NotApplied(kind)`);
- the push `candidate` equals the PR `candidate`, the push `branch` equals the PR `head_branch`, and the push `repo` equals the PR `repo` (else `IntentsDisagree`);
- the PR intent names its PR number (`applied_pr()`, else `PrUnknown`);
- the Change is not `Drafting` (else `ChangeDrafting`), and its `CandidateEvaluated` has `pr_head_oid == candidate`, the same `repo` and the same `pr_number` (else `ChangeDisagrees`).

A failure refuses `CandidateSubmitted` (`CandidateNotBound(error)`). The bound candidate is stored in the state, `PreparedForHuman(PreparedCandidate)`; from then on the Change is judged against that stored candidate, not against a fresh binding of whatever the view holds.

| State | Terminal? | Accountable Consumer | Wake Condition / Deadline |
|---|---|---|---|
| `Active` | No | Scheduler / Supervisor | Candidate submitted, budget hit, or owner parks |
| `DrainingLaunch(target)` | No | Launch Supervisor | Owned Launches terminal (`Completed`/`Failed`); for `target = Exhausted` also every owned intent settled |
| `AwaitingReconciliation` | No | Reconciler | Zero non-terminal (`Pending`/`Executing`/`OutcomeUnknown`) intents remain AND every owned Launch terminal AND the Change records the PR; any arriving last wakes it |
| `PreparedForHuman(candidate)` | No | Owner / Forge Observer | Human lands matching candidate, closes PR, or requests rework/park |
| `Parked(reason)` | No | Owner | Explicit park reason recorded; wakes only on owner action acknowledging it |
| `Succeeded` | Yes | Task Projection | — (`LandingObserved` matched the prepared candidate) |
| `Exhausted` | Yes | Task Projection | — (Budget exhausted) |

Park reasons: `OwnerParked`, `Incident`, `ReconciledNotApplied`, `CandidateUnbound`, `LandedDifferentHead`, `PrClosedUnmerged`, `HeadMovedExternally`, `OwnerRequestedRework`, `ReviewRound(RoundParkReason)`.

**Persistence (S1-10):** the Attempt's state is not stored. `crates/tomted/src/status.rs` derives it on read by driving this machine from `Active` against its durable Launches, intents, Change and recorded setup failure, skipping refused events: `IncidentRaised` when a Launch ended `Failed(ReapUnconfirmed)`; then `IntentAmbiguous`, `CandidateSubmitted`, `IntentsSettled`, `ChangeObserved`, `ChangeObserved`; then, S1 budgeting one Launch per Attempt, `BudgetExhausted` when it is still `Active` with every Launch terminal (or setup failed before one registered), every intent settled and no prepared candidate waiting only for its Change. A task gets a new Attempt only once no earlier Attempt holds it: none has a live or `Failed(ReapUnconfirmed)` Launch, an unresolved intent or an open PR, and each is `Parked`, `Succeeded` or `Exhausted` ([runtime.md](runtime.md)).

**Persistence (S2-03):** a v6 Attempt has a journal in `attempt_events` (`crates/tomted/src/store/attempt_events.rs`) whose first row sets its budget limits; limits are accepted only before its first Launch is registered and before any setup failure, so the journal starts `Active`. Budget acceptances are replayed through `Attempt::accept_budget`. A lifecycle event is applied by the store inside one `BEGIN IMMEDIATE` transaction against the journaled Attempt and a view read from the durable facts in that transaction (Launches, push and PR intents, Change, current review round); callers pass only the event, so no caller snapshot or view authorizes a transition. Refused events write nothing. The row records the event and the state reached; replay refuses a row that is not an edge of the table below (shape only, since historical guard views are gone), a prepared candidate with PR 0, and a charge the replayed state refuses. `Attempt::restore` exists only for this replay. A journaled Attempt reports its journaled state (`journaled` in status); an Attempt without a journal keeps the S1 projection above and accepts no journal writes but its limits.

### Transitions

| From | Event | Guard | To | Refused / Notes |
|---|---|---|---|---|
| `Active` | `CandidateSubmitted` | `prepared_candidate` binds AND all owned Launches terminal | `PreparedForHuman(bound)` | Refused (`CandidateNotBound(e)` / `LaunchesNotTerminal`); works identically after normal or recovered PR creation |
| `Active` | `IntentAmbiguous` | Any owned intent in `OutcomeUnknown` | `AwaitingReconciliation` | Blocks blind retry |
| `Active` | `BudgetExhausted` | All Launches terminal AND zero unresolved intents | `Exhausted` | — |
| `Active` | `BudgetExhausted` | Otherwise | `DrainingLaunch(Exhausted)` | Stops Launches first; waits for intents too |
| `AwaitingReconciliation`, `PreparedForHuman`, `DrainingLaunch` | `OwnerParked` (including decision default or shift end) | No live Launch / otherwise | `Parked(OwnerParked)` / `DrainingLaunch(Parked(OwnerParked))` | Does not resolve an intent or release a path grant. An existing park drain keeps its reason during a sweep. |
| `Active` | `OwnerParked` / `IncidentRaised` | All Launches terminal | `Parked(OwnerParked \| Incident)` | — |
| `Active` | `OwnerParked` / `IncidentRaised` | An owned Launch non-terminal | `DrainingLaunch(Parked(reason))` | Stops/fences Launch first; never leaves orphan active Launch |
| `DrainingLaunch(target)` | `AllLaunchesTerminal` / `IntentsSettled` | All Launches terminal (and, for `Exhausted`, zero unresolved intents) | `Exhausted` or `Parked(reason)` | Refused (`LaunchesNotTerminal` / `IntentsUnresolved`) otherwise; either dependency re-evaluates the joint guard, so arrival order cannot strand it |
| `DrainingLaunch(_)` | `IncidentRaised` | — | `DrainingLaunch(Parked(Incident))` | An incident outranks exhaustion and must reach the owner |
| `AwaitingReconciliation` | `IntentsSettled` / `AllLaunchesTerminal` / `ChangeObserved` | Zero unresolved intents AND all Launches terminal AND `prepared_candidate` binds | `PreparedForHuman(bound)` | (`IntentsSettledPrepared`) Any dependency arriving last re-evaluates the joint guard, including the Change recording the PR; refused (`IntentsUnresolved` / `LaunchesNotTerminal`) until both hold |
| `AwaitingReconciliation` | `IntentsSettled` / `AllLaunchesTerminal` / `ChangeObserved` | Both hold AND the binding fails with `Missing` or `NotApplied` | `Parked(ReconciledNotApplied)` | (`IntentsSettledNotApplied`) S1 parks cleanly for owner; no blind retry |
| `AwaitingReconciliation` | `IntentsSettled` / `AllLaunchesTerminal` / `ChangeObserved` | Both hold AND the Change is `Drafting` | **Refused** (`CandidateNotBound(ChangeDrafting)`) | `ChangeObserved` re-evaluates once the Change records the PR |
| `AwaitingReconciliation` | `IntentsSettled` / `AllLaunchesTerminal` / `ChangeObserved` | Both hold AND any other binding failure | `Parked(CandidateUnbound)` | Applied intents that do not bind to one candidate need the owner |
| `PreparedForHuman(bound)` | `ChangeObserved` | The Change has no candidate, or its candidate is not `bound` (`pr_head_oid`, `repo`, `pr_number`) | `Parked(CandidateUnbound)` | Checked first: a view that swaps in another candidate is never credited, even if that one landed matching |
| `PreparedForHuman(bound)` | `ChangeObserved` | `Change == LandedMatchingCandidate` | `Succeeded` | The Change proved `merged_pr_head_oid == candidate.pr_head_oid`, and the candidate is `bound` |
| `PreparedForHuman(bound)` | `ChangeObserved` | `Change == LandedModifiedExternally` | `Parked(LandedDifferentHead)` | Records external merge without falsely crediting stale candidate |
| `PreparedForHuman(bound)` | `ChangeObserved` | `Change == ClosedUnmerged` | `Parked(PrClosedUnmerged)` | — |
| `PreparedForHuman(bound)` | `ChangeObserved` | `Change == StaleSuperseded` | `Parked(HeadMovedExternally)` | S1 parks cleanly (`PARK (S2+)` automated rework) |
| `PreparedForHuman(bound)` | `ChangeObserved` | `Change == OpenPrepared` | **Refused** (`ChangeNotDecided`) | — |
| `PreparedForHuman(bound)` | `CandidateReplaced` | All owned Launches terminal, all intents settled, Change open at same repo/PR; current push names the bound branch, expected old head, new head and an accepted rework op; push is `ObservedApplied(PushReportedOk \| RemoteObservedAtCandidate)` | `PreparedForHuman(new_bound)` | Refused (`ReplacementNotBound`, `CandidateNotBound`, `LaunchesNotTerminal`, `IntentsUnresolved`); duplicate already-bound candidate unchanged. Owner resolution alone supplies no replacement proof |
| `Active` / `PreparedForHuman` | `ReviewRoundParked(reason)` | Owned round is parked with this reason and matches the Change binding (for `StaleAdmission`, same repo/PR/head and strictly older epoch); all Launches terminal | `Parked(ReviewRound(reason))` | Refused outside these states |
| `Active` / `PreparedForHuman` | `ReviewRoundParked(reason)` | Owned round is parked with this reason and matches the Change binding (for `StaleAdmission`, same repo/PR/head and strictly older epoch); any Launch non-terminal | `DrainingLaunch(Parked(ReviewRound(reason)))` | Stops owned live Launches |
| `Active` / `PreparedForHuman` | `ReviewRoundParked(reason)` | Missing, non-parked, foreign or mismatched round | refused | `ReviewRoundNotParked` |
| `PreparedForHuman(_)` | `OwnerRequestedRework` | All Launches terminal | `Parked(OwnerRequestedRework)` | S1 parks cleanly |
| `Parked(reason)` | `OwnerResumed(ack)` | `ack == reason` AND zero `OutcomeUnknown` intents AND all Launches terminal | `Active` | Refused if unresolved mutations remain or the reason is not acknowledged |
| Non-terminal | any other event | — | **Refused** (`NotValidInState`) | — |
| Any terminal | Any event | — | **Refused** (`Terminal`) | — |

---

## 4. `Change` (Candidate vs Landing Strictly Separated)

**TLA+ Obligation (S5):** `LandingAuthorization.tla`

- `CandidateEvaluated` is an **immutable value**: `(repo, pr_number, pr_head_oid, tree_oid, target_ref, target_base_oid, metadata_hash)`. The machine replaces this value on a confirmed replacement or base move. `CandidateEpoch(0)` is reserved for `Drafting`, starts at `1` on `PrCreated`, and advances on changed head, changed base or confirmed replacement. An epoch overflow refuses the event (`EpochExhausted`). Duplicate observations do not advance it.
- **Persistence (S1-10):** one Change per broker submission, event-sourced in `changes`/`change_events` and replayed through `Change::apply`; `PrCreated` is appended, idempotently, when a `try` Launch settles with push and PR applied and again at every daemon start for any such submission without a Change; the observer appends forge events.
- `LandingObserved` is a **separate event**: `(repo, pr_number, target_ref, merged_pr_head_oid, landed_sha, observed_at)`. *(Note: for squash/merge commits, `landed_sha` ≠ `merged_pr_head_oid`; Tomte checks `merged_pr_head_oid == candidate.pr_head_oid` to know whether the evaluated candidate actually landed!)* `observed_at` is read by `tomted` and passed in.

| State | Terminal? | Accountable Consumer | Wake Condition / Deadline |
|---|---|---|---|
| `Drafting` | No | Active Builder Launch | Brokered push + PR creation settles |
| `OpenPrepared` | No | Forge Observer / Owner | Forge poll detects merge, close, head or base move; confirmed replacement push |
| `StaleSuperseded` | No | Owning Attempt / Owner | Forge poll detects merge/close, or owner parks/replaces |
| `LandedMatchingCandidate` | Yes | Owning Attempt | — (`merged_pr_head_oid == candidate.pr_head_oid` and `target_ref == candidate.target_ref`) |
| `LandedModifiedExternally` | Yes | Owning Attempt | — (another head, or another target ref) |
| `ClosedUnmerged` | Yes | Owning Attempt | — |

### Transitions
- `Drafting` + `PrCreated(CandidateEvaluated)` → `OpenPrepared`
- `OpenPrepared` / `StaleSuperseded` + `PrCreated(same candidate)` → unchanged (duplicate delivery); a different candidate is **refused** (`CandidateImmutable`)
- `OpenPrepared` + `ForgeObservedHeadMoved(new_oid != candidate.pr_head_oid)` → `StaleSuperseded`; with `new_oid == candidate.pr_head_oid` → unchanged
- `StaleSuperseded` + `ForgeObservedHeadMoved(any)` → `StaleSuperseded` (records the latest observed head; external head motion stays stale)
- `OpenPrepared` / `StaleSuperseded` + `LandingObserved` (guard: `merged_pr_head_oid == candidate.pr_head_oid` and `target_ref == candidate.target_ref`) → `LandedMatchingCandidate`
- `OpenPrepared` / `StaleSuperseded` + `LandingObserved` (otherwise) → `LandedModifiedExternally` *(handles head-change-then-merge between polls, and a PR retargeted to another base)*. Landing classification is by head OID and target ref from both states, so the terminal states always mean what the table above says.
- `LandingObserved` for a different `repo` or `pr_number` → **refused** (`ForeignLanding`)
- `OpenPrepared` / `StaleSuperseded` + `ForgeObservedClosed` → `ClosedUnmerged`
- `Drafting` + any event other than `PrCreated` → **refused**
- `OpenPrepared` / `StaleSuperseded` + `ForgeObservedBaseMoved { new_base_oid }` → same state with new base binding; duplicate base unchanged. The head is not refreshed from this event.
- `OpenPrepared` + `CandidateReplaced { new_candidate, expected_old_oid }` → `OpenPrepared(new_candidate)` with advanced epoch. Requires pinned old OID equal to current PR head (`ExpectedOldMismatch`), unchanged repo/PR/target ref/base (`ForeignCandidate`), and new head different from old (`CandidateImmutable`). The event represents an authoritatively confirmed push, not admission or dispatch.
- `StaleSuperseded` + `CandidateReplaced` → `OpenPrepared` at the existing epoch only if the observed head equals the confirmed new candidate and the same old-head and unchanged-candidate guards hold. A different observed head is refused (`ExpectedOldMismatch`). The event must come from the confirmed admitted push, never a refreshed human head.
- Any terminal state refuses all further transitions.

The S1 Forge Observer is `tomted::forge::observe_change`: one poll of the PR, returned as `LandingObserved` (head at merge time), `ForgeObservedClosed`, `ForgeObservedHeadMoved`, or nothing ([broker.md](broker.md)).

---

## 5. S2 Evidence, Review Rounds and Admission

The authority rules are in [ADR-0003](../adr/0003-evidence-compiler-and-parallel-lanes.md). This section specifies the pure S2-02 values and transitions. Schema 6 persists the facts below. Attempts without a v6 journal still use the S1 projection. Runtime dispatch and evidence ingestion by the supervisor follow in S2-04 and S2-05.

### Evidence compiler (`evidence.rs`)

`EvidenceBinding` contains repo, PR number, head OID, base OID and candidate epoch. `EvidenceBinding::current` exists only for `OpenPrepared`. Each `EvidenceRecord` has a private compiled verdict, source and binding. `Current` records can become `Superseded` when any binding component changes or the Change stops being open. Supersession is sticky; retain the record for history. A join independently compares the exact binding, even if invalidation has not yet been recorded.

| Observation | Guards | Compiled verdict |
|---|---|---|
| Draft CI | Trusted forge observer; exact tested pair or observer-verified merge parents; matching non-empty policy producer/workflow; nonzero workflow run number and run attempt; nonempty required-leaf set with every required leaf terminal | `Unknown` if any proof missing or mismatched |
| Draft CI with all guards satisfied | Any required leaf failed | `LeafFailure` |
| Draft CI with all required leaves passed | Gate passed / draft-policy refusal / gate failure / pending | `Pass` / `DraftPolicyRefused` / `GateFailure` / `Unknown` |
| Review | Authenticated sender is the builder Launch | `BuilderClaim` |
| Review | Authenticated sender Launch/generation selects exactly one registered assignment; report exactly matches it (binding, generation, reviewer role, seat, workspace); builder assignment has the identical candidate binding; isolated nonempty workspace distinct from builder's; authorized exact generation at report ingestion | Reported `Pass` or `Findings`, otherwise `Unknown` or untrusted claim |
| Builder claim | No authorization role | `BuilderClaim` (diagnostic only) |

The observer and registered assignments are trusted inputs from the daemon, not fields parsed from agent claims. CI provenance retains producer/workflow/run number/run attempt; review provenance retains Launch/generation/seat. Review evidence accepted before a fence may remain history, but a new report after fencing is untrusted.

`CiLane` holds the authoritative current CI projection for one binding and policy. Higher workflow run numbers supersede lower ones; within a run, higher attempts supersede lower ones. Late older observations cannot restore a pass. A verified failure for the same run and attempt cannot be replaced by a pass. A matching trusted observation without a run number or attempt records `Unknown` without losing the last ordered key. Recovery requires an ordered observation strictly newer than that key (or any ordered observation if none was known). Persist and replay this projection in S2-03, not a selected historical CI record.

`compile_join` applies these guards in order: any owned `OutcomeUnknown` intent (`UnknownOutcomeExclusion`), unknown resource occupancy (`OccupancyUnknown`), replacement admitted or mutation pending (`ReplacementPending`), round parked (`RoundParked`, owner investigation), stale binding or superseded evidence (`StaleEvidenceExclusion`). A current verified failure on either lane suffices for `CiBlocked(LeafFailure or GateFailure)` or `ReviewBlocked(Findings)` even if the other lane is missing. Missing evidence is `MissingEvidence`; unverified evidence blocks its lane. Only positive independent review plus `Pass` or `DraftPolicyRefused` CI on the current binding yields `Ready`. A draft-policy refusal is positive required-leaf evidence, not general CI success. The join wakes on new authoritative observations, report ingestion, reconciliation, confirmed scope occupancy or owner action as appropriate.

### Review round (`review.rs`)

One durable `ReviewRound` per current Attempt and candidate epoch. Start with `First` and `Open`. `LowRiskPolicyMatched` requires an explicit policy match and zero vetoed paths and permits one review round; `Standard` permits two. The second is always `ScopedRecheck`. The caller must replay the stored round, not construct another `First` for an existing Attempt. With Pi and draft CI configured, the daemon allocates four Launches and one rework charge across the whole Attempt. The low-risk path allowlist matches exact paths; every changed path must match and none may be vetoed. A base refresh on the same head does not reset the kind or budget. A head change is not a refresh.

| State | Consumer | Wake |
|---|---|---|
| `Open` | Owning Attempt | Verified CI/review observation or base movement |
| `ReplacementAdmitted` | Stop Supervisor / Scheduler / Reconciler | Every obsolete scope gone, all prior mutations settled, confirmed replacement push or rejection |
| `Passed` | Forge Observer | Base/head movement or landing |
| `Parked(reason)` | Owner | Owner investigation / acknowledged park; no automatic new review round |

| From | Event | Guard | To / refusal |
|---|---|---|---|
| `Open` | `admit_rework(op_id)` | Current binding, genuinely failed lane, all intents terminal, occupancy known, prepared Attempt bound to candidate, all Launches owned, remaining round and rework budget | `ReplacementAdmitted`; reserve one rework op, pin branch and expected old head, close join and fence every owned obsolete Launch at the ordering point |
| `Open` | `admit_rework` | Same guards but no remaining review round | `Parked(RoundBudgetExhausted)` |
| `Open` | `admit_rework` | Guard fails | `StaleCandidate`, `UnresolvedIntent`, `OccupancyUnknown`, `NotFailed`, `AttemptNotActive`, `ForeignLaunch`, `WrongOperation` (previously accepted/journaled id), or `Budget` |
| `ReplacementAdmitted` | `admit_rework` | Same op and charged Attempt | Unchanged (replay); fence again. Other op refused (`Closed`) |
| `ReplacementAdmitted` | `can_dispatch` | Proposed pending push matches admitted op, repo, branch and pinned expected old OID; exact admission binding still current, all obsolete scopes confirmed `Gone`, all prior intents terminal, no intent already journaled for the admitted op, occupancy known | Successor eligible; false otherwise. A reserved scope, adopted scope or unconfirmed reap blocks the successor, even if its Launch is terminal |
| `ReplacementAdmitted` | `replaced` | Same admitted op, authoritative `ObservedApplied` push on pinned repo/branch/old OID and new candidate, old binding still current or matching head poll advanced the epoch exactly once with unchanged base and old candidate, obsolete scopes gone | Apply `CandidateReplaced`, advance to `ScopedRecheck(Open)` if within scope; otherwise `Parked(ScopeExpanded or VetoedPathTouched)` on the new binding. No inherited pass |
| `ReplacementAdmitted` | `replaced` | Guard fails | `WrongOperation`, `StaleCandidate`, `ObsoleteNotDrained`, `ReplacementNotConfirmed`, or `Replacement(ChangeRefusal)` |
| `ReplacementAdmitted` | `ReplacementRejected` | Same op, `ObservedNotApplied` | `Parked(ReplacementRejected)`; otherwise `WrongOperation` or `ReplacementNotConfirmed` |
| `ReplacementAdmitted` | `ReplacementOwnerResolved` | Same op, `ResolvedByOwner` | `Parked(ReplacementOwnerResolved)`; otherwise `WrongOperation` or `ReplacementNotConfirmed`. No candidate replacement proof |
| `Open` | `JoinPassed` | `compile_join == Ready` | `Passed`; otherwise `NotReady` |
| `Open` / `Passed` | `BaseMoved` | Same repo, PR, head and higher epoch | `Open` with refreshed binding, unchanged kind; otherwise `StaleCandidate` |
| `ReplacementAdmitted` | `BaseMoved` | Same retained repo, PR, head and higher epoch; if stale from a head poll, base also differs or the epoch has advanced by more than one (including base ABA); all owned intents terminal (including authoritative absence of dispatch) | `Parked(StaleAdmission)` without repinning; unresolved intents refuse with `UnresolvedIntent` |
| Otherwise | Any other round event | | Refused (`Closed` or `WrongOperation`) |

Admission returns the closed round and charged Attempt together and fences the obsolete Launches. S2-03 must compare-and-swap the stored round from `Open` at the same Attempt and epoch and commit the charged budget in the same transaction before dispatch. An obsolete `Open` snapshot cannot admit a second operation; a failed commit never permits a successor. The expected head is never refreshed on retry. Unknown/rejected push outcomes cannot emit `CandidateReplaced`; manual resolution stops automation without inventing proof. If the base moves while a replacement is admitted, the admission cannot be repinned or reopened. Reconcile the outstanding intent and park for the owner if the old binding no longer matches. The supervisor sends `ReviewRoundParked` to the Attempt whenever a round parks, draining live Launches first.

A pass is current only while the join stays ready. When another CI observation on the same binding changes the join, the observation and `Passed → Open` commit together. The open round consumes the new verdict without charging another reviewer. An observed PR retarget records the new base ref and SHA and advances the epoch even if the SHA is unchanged.

A confirmed reaped reviewer without a usable verdict parks an open round (`ReviewerWithoutVerdict`). A confirmed reaped repair builder without its admitted push parks the admission (`BuilderWithoutPush`). Neither event refunds the budget. If the admitted push was applied but the branch no longer points to its candidate, the remote tip observation and `ReplacementSuperseded` park commit together. No scoped re-check starts on that evidence.

**Persistence (S2-03):** `review_rounds` holds one row per Attempt and candidate epoch; the latest epoch is the current round and older rows are history. Callers never hand the store a round: `start_review_round`, `apply_review_round` (`JoinPassed`, `ReplacementRejected`, `ReplacementOwnerResolved`, `BaseMoved`) and `admit_rework` each run the core transition in one `BEGIN IMMEDIATE` transaction against the stored current round and the durable facts read there (journaled Attempt, Launches, intents, Change, the CI projection under the caller's policy, the latest review on the current binding, and durable permit occupancy); the writer snapshots the fence rule for rework admission. The successor is written by compare-and-set from the stored record (same epoch) or as a new row (later epoch). Rework admission writes the admitted round and its `ReworkAccepted` charge in the same transaction. The writer publishes only the obsolete scopes' revocations, after commit and before it handles another journal entry. A failed admission leaves the live fences unchanged. A concurrent stop is not overwritten and never waits on SQLite. A round row whose `state` or `epoch` column disagrees with its record, that `ReviewRound::restore` refuses as unreachable, or whose admission has no charge in the journal is refused on read. `Store::finish_replacement` replays the admitted push and its owning Attempt. It commits the `CandidateReplaced` Change event, successor round and Attempt rebind in one SQLite transaction. The push must supersede the original push; an owner resolution is not proof of application.

`evidence_records` keeps every CI observation and review ingestion, keyed by binding, never a compiled verdict on its own. The CI projection is `CiLane` replayed over the binding's observations in arrival order; a review record is `ReviewObservation::compile` over the trusted inputs captured at ingestion (registered assignments for the sender, builder assignment, fence admission). Both are invalidated against the Attempt's stored Change on read, never a caller-held one.

### Attempt budgets (`schedule.rs`, `attempt.rs`)

`Attempt::with_budget` sets maximum launches and rework rounds. `Attempt::new` retains S1's externally managed launch budget and disables rework. `BudgetEvent::LaunchAccepted(LaunchId)` / `ReworkAccepted(CandidateEpoch, OpId)` journal acceptance before work begins. The budget keeps launch identifiers and a map from epoch to admitted rework op, not separate counters. Another op for the same epoch or a reused op for a different epoch is refused (`ReworkAlreadyAdmitted`). Replayed acceptance leaves the budget unchanged even on a parked or terminal Attempt. Fresh acceptance requires `Active` or `PreparedForHuman`; otherwise `Inactive`. Fresh acceptance at its corresponding cap is refused as `LaunchBudgetExhausted` or `ReworkBudgetExhausted`. Every lifecycle transition retains the budget, including replacement and park/resume. The owner or scheduler handles exhausted budgets through the existing drain/park states. No budget reset on candidate replacement.

### Resource permits (`schedule.rs`)

A reservation is bound to immutable `(LaunchId, Generation)` and a set of resource classes (`Heavy`, `Browser`); even a scope using neither resource has a reservation. Physical occupancy is separate from reservation state. Reserve before spawn; count reservations against capacity, including unspawned reservations and adopted/unconfirmed scopes. Rebuild reservations from durable records before restart reconciliation. A missing observation is not proof of absence.

**Persistence (S2-03):** SQLite is the only copy. `resource_permits` holds one row per scope (`reserved`, `live`, `adopted`, `reap_unconfirmed`, `gone`) and whether it still awaits its post-restart probe. `Store::apply_permit` loads the whole table inside its `BEGIN IMMEDIATE` transaction, applies the operation in the core and writes the scope's row, so capacity, unknown occupancy and replays are judged against committed rows and never against a caller's earlier snapshot; a refused operation or failed write commits nothing. Rows are never deleted and `gone` is final (SQLite triggers). At daemon start, before any admission, `Store::restart_permits` applies `restart` to the stored table; it needs no capacity, and the starting daemon's fences are already empty. `Store::record_launch_event` applies an accepted `ScopeConfirmedLive` (`confirm_live`) or `ScopeReaped` / `ScopeConfirmedGone` (`confirm_gone`) to the scope's existing permit row in the same transaction; a scope without a row, or a confirmation the core refuses, changes no permit, and no other event, deadline or timeout releases one. `Store::register_launch` refuses a new Launch while any stored scope still awaits its probe. A terminal Launch refuses further events. While serving, the daemon probes terminal reservations separately by their recorded scope unit and launcher lock. Confirmed absence releases the permit without changing the Launch. A live unit keeps its reservation; a failed probe is not proof of absence. Classification and reservation of new runtime jobs belong to S2-04.

**Launch lifecycle (S2-04):** a Launch asks for resource classes with `PreparedLaunch::with_resources` (default none). `Store::register_launch_with` inserts the Launch row and reserves its scope under the configured capacity (`[resources]` in `tomte.toml`, `tomted serve --heavy-permits` / `--browser-permits`, default 1 each) in one `BEGIN IMMEDIATE` transaction, and publishes its staged generation artifacts in the same transaction; a refusal (`OccupancyUnknown`, `Capacity`) rolls all of it back, so no Launch row exists without its permit and nothing is spawned. A Launch asking for no class writes no permit row unless its artifacts are staged; then it reserves an empty class set, which takes no capacity but records the scope's confirmed absence for its successor. The writer answers the waiting spawn over a rendezvous channel: if the spawn stopped waiting (`REGISTRATION_TIMEOUT`) before the writer committed a fresh registration, the handoff fails, and since that spawn never exposed the Launch to a stop or started a launcher, the writer records `SetupTimeout` and releases the permit (`confirm_gone`) so no orphan `Preparing` Launch or reservation remains; a failed registration (such as a duplicate Launch id) touches nothing. The active-generation reference such an abandoned registration published stays: it denotes the latest committed staged generation, whether or not that generation spawned. A supervisor without a journal refuses to spawn a Launch that asks for a permit or carries staged artifacts. The permit then follows accepted Launch events in the event's transaction: `ScopeSpawned` → `spawn` (`live`), `ScopeConfirmedLive` → `confirm_live`, `ScopeReaped` / `ScopeConfirmedGone` → `confirm_gone`; exits, stops, timeouts and deadlines leave it as it is. A dropped `RunningLaunch` settles through the same stop and reap as an explicit stop (`Failed(Stopped)` via `ScopeReaped`, or `Failed(ReapUnconfirmed)` keeping the permit), so the Launch never stays `Running` after its scope is gone. A setup failure or a stop that ends a `Preparing` Launch has no reap event, so once that terminal state is recorded the supervisor releases the permit itself (`JournalEntry::ScopeGone` → `confirm_gone`; the store refuses it for a non-terminal Launch) only after its own authoritative absence: a confirmed reap by the stop path, or, after a failed spawn, the unit not loaded and the launcher lock free. Without that proof the permit is kept until a probe confirms the scope gone.

| Operation | Guard / Transition | Refusal / Wake |
|---|---|---|
| `reserve` | All occupancy known; new scope and capacity for each requested resource; same reservation replay unchanged | `OccupancyUnknown`, `AlreadyReserved`, `NotSpawnable` (reused Launch identity), `Capacity`; wake on authoritative scope probe or reap |
| `spawn` | Occupancy known, reservation exists, no physical state yet | `Live`; refused `OccupancyUnknown`, `NoReservation`, `NotSpawnable` |
| `stop` | Reserved and not `Gone` | `ReapUnconfirmed`; retain permits. `NoReservation` / `NotSpawnable` otherwise |
| `restore(records)` | Load from durable records; duplicate scope or reused Launch identity refused (`AlreadyReserved` / `NotSpawnable`); a record awaiting its probe must be `Adopted` or `ReapUnconfirmed` (`OccupancyUnknown` otherwise) | Every non-`Gone` record keeps its reservation even above a lowered capacity, which only refuses new reservations until confirmed releases; records awaiting a probe are unknown |
| `restart` | All reservations reconstructed | Revoke all fences; mark reserved scopes unknown, `Live` / `Adopted` → `Adopted`, unspawned / `ReapUnconfirmed` → `ReapUnconfirmed`; retain permits; wake on scope probe |
| `confirm_live` | Unknown reserved scope authoritatively observed live | `Adopted` (known, not authorized); otherwise `NoReservation` / `NotSpawnable` |
| `confirm_gone` | Authoritative proof of reap or absence | `Gone`, release reservation and clear unknown; duplicate `Gone` unchanged; `NoReservation` if no scope registered |
| `drained` | Occupancy known and each named scope `Gone` | False until confirmed, regardless of Launch terminal state |

Scope observation and Launch fencing remain supervisor responsibilities. No resource reservation may be lost on timeout or restart. Adopted scopes may drain but may not regain mutation authority by virtue of liveness in S2.

### Wait Ledger and Finish-First (`schedule.rs`)

The serving daemon takes one admission per observer tick. Review lanes compete only after the observer validates their source and reads an unchanged PR on that tick. A builder in setup keeps its Ready wait but cannot take a second turn. Launch registration clears the wait in the same transaction that charges the budget; a crash during setup preserves the original wait start. With Pi and draft CI configured, an untouched, non-tombstoned task becomes eligible for its first builder when all dependencies have succeeded and a heavy slot is available. Schema 11 records whether the scheduler or an owner created the Attempt. Restart keeps unlaunched scheduler work queued instead of marking it as interrupted setup. Older binaries refuse schema 11. Explicit `tomte try` remains an owner request; it cannot take over a held task.

`tomte attempt park --reason` records an optional owner note with `OwnerParked`. The typed park reason remains `OwnerParked`; resume requires the exact note, or the typed reason name when there was no note. `tomte status` prints the acknowledgement. Resume acts only on the most recently inserted Attempt for the task, regardless of wall-clock order. The serving daemon revokes undrained generations before stopping their scopes. A terminal Launch with separately confirmed scope absence needs no second stop. Offline commands use the same journal guards but cannot stop a live Launch. Owner-requested rework parks a prepared Attempt; it does not itself authorize a replacement push.

`WaitLedger` records eligible work keyed by Attempt and class. `eligible(id, tick)` inserts an immutable wait start at the effective monotonic tick (max of observed tick and durable high-water mark). Duplicate reports retain the start; backward ticks cannot backdate new work. `ineligible` removes work but retains reconciliation history for that id. Non-reconciliation `dispatched` removes the work and releases the reconciliation yield. `dispatched` for eligible reconciliation and `reconciled` even after eligibility ends record a separate logical cadence tick without resetting wait start. Logical ticks accumulate forward deltas; rollback or a repeated saturated tick advances by one, so cadence does not freeze at a high-water mark. Ranking records the supplied tick as well.

**Persistence (S2-03):** SQLite is the only copy. `wait_ledger` holds each item's wait start and each reconciliation's logical tick; `wait_clock` holds the high-water mark, last observed tick, logical tick and turn. A read takes the clock and item rows from one SQLite snapshot. Each event or ranking loads the ledger through `WaitLedger::restore`, applies it in the core and writes the difference in one transaction. `restore` refuses a snapshot no event sequence produces: any history or clock value without an observed tick (so ledger rows with no clock row are refused, while an empty database is the initial ledger), a yield to work without any reconciliation, a wait start or observed tick above the high-water mark, a reconciliation tick above the logical tick, or reconciliation history on another class. Triggers refuse a moved wait start, a backward high-water mark or logical tick, and dropped reconciliation history. Values above `i64::MAX` are refused, never clamped.

`rank_finish_first` considers only ledger entries currently eligible, filtering reconciliation by the positive cadence and mandatory yield to other eligible work after one reconciliation dispatch. Priority bands are strict: wait age never promotes lower-priority work above a higher band. It sorts due reconciliation first (least recently reconciled first), then rework and scoped rechecks in the same priority band by oldest wait start, then first review, then fresh `Ready` work. Ties use Attempt id and class order. Recording a reconciliation dispatch before the next ranking prevents permanently unknown intents consuming every slot even when the next poll is already due. Scheduler wakes on dispatch, eligibility change or cadence tick; no wall clock is read in core.

---

## 6. `why` Explanation Tree

`tomte why` renders `tomte_core::why::Why`, computed once in `crates/tomte-core/src/why.rs` (all wording lives there). Each node holds:

| Field | Meaning |
|---|---|
| `entity` | `Intent(op_id)`, `Launch(id)`, `Attempt(id)` or `Change(pr)` |
| `state` | The state name used in this document |
| `reason` | Structured reason code with its evidence (e.g. `UnexpectedDivergence(observed oid)`, `LaunchUnreachable(origin)`) |
| `consumer` | The accountable consumer from the tables above |
| `wake` | Wake conditions, deadlines (with the fixed budgets above) and owner actions; **empty exactly when the state is terminal** |
| `blocked_by` | Child nodes for the owned entities blocking it, ordered by entity id |

Attempt children: `DrainingLaunch` lists non-terminal Launches (and unresolved intents for `Exhausted`); `AwaitingReconciliation` lists unresolved intents then non-terminal Launches; `PreparedForHuman` lists the Change while it is undecided (once decided, the wake is the Attempt recording it); `Parked` lists `OutcomeUnknown` intents and non-terminal Launches that block `OwnerResumed`. Wake conditions added for the rules above: an intent holding an observation wakes on `CommitObservation`; an `OutcomeUnknown` `GitRef` or `RemotePush` intent in `Probing` wakes first on `LocalChildExited` (ref observations are refused until then), then on the next probe; `ParkedProbeBudget` wakes on the owner or a late `ConclusiveObservation` (a match settles it, a divergence parks it for the owner); `AwaitingReconciliation` wakes on `IntentsSettled` and on `LaunchesTerminal`, plus `ChangeRecordsPr` while the Change is `Drafting`; `AwaitingReauthorization` wakes on `Owner(Reauthorize(id))`, its 30 s deadline, or an owner stop. Terminal `Failed` Launch reasons say whether capability was revoked and the scope reaped. The `Unreachable` deadline reads "scope probe deadline, then Failed(ReapUnconfirmed) with an incident for the owner".

The tree is deterministic: the same inputs give the same tree, and nothing reads a clock.

S2 adds structured `EvidenceJoin`, `ReviewRound`, `BudgetBlocked`, `PermitBlocked` and `FinishFirst` reasons. `Why` constructors consume the compiled verdict, round state or typed refusal, rather than recomputing their guards. Evidence wakes on observations, reconciliation or owner action; permit blocks wake on authoritative occupancy or capacity release; eligible work wakes on dispatch.

## 7. Shift admission

A shift starts `running` after rehearsal with a positive launch cap and same-boot deadline. Reaching either limit or losing boot continuity makes it `ended`. The sweep commits that transition with a park request for each unfinished member. A live member goes through its normal scope drain; the receipt records the resulting park rather than promising an unconfirmed stop. `ended` permits reconciliation, not new scheduler launches. `shift run` starts a new shift with new bounds. Every scheduler-owned launch needs a running shift at registration, even if its attempt was queued before restart. Outside a shift, owner-started attempts can still dispatch their review lanes. Each deadline tick retries pending drains from expired decisions and ended shifts until the stop is confirmed.

On upgrade to v14, an old scope with no proof of absence conflicts with all paths. No broker grant or historical receipt is inferred from a task's current spec for a pre-v14 attempt. A pre-v14 landing without a recorded merger identity cannot authorize a dependency.

[ShiftSafety](tla/ShiftSafety.tla) and its [TLC results](tla/README.md) cover the guards below. `tomte shift run` uses the live rehearsal before starting. Each unattended registration reads Git, the forge projection and host observations under the SQLite writer lock. The grant, quota, permits, budget and Preparing launch row commit together. A local `Ok` is not permission to spawn before that commit.

### DAG, paths and FIFO

| Event | Guard and result | Refusal and wake |
|---|---|---|
| Reconcile Git specs and index | Every key, OID, dependency and declaration agrees. Remove roots until the graph is empty. Keep the immutable Git snapshot. | Missing ref or dependency, unindexed task, stale row, or cycle: scheduler waits for a ref edit or rebuilt index. |
| Evaluate task against builder base | Each prerequisite's exact `(task, spec_oid)` has a `Succeeded` attempt with a human forge observation and `LandedMatchingCandidate` on this repo and target. A parked attempt cannot satisfy the dependency even if its PR lands. The resulting **landed SHA**, not necessarily the PR head, must be the base or its ancestor. No prerequisites means no landing guard. Reject a declared root below a symlink entry in the base's Git tree (`AliasedRoot`); wake on a corrected declaration or new base. | Missing task, any other Change state, automated/unknown actor, wrong target/base/revision or absent proof blocks. Wake on a new base, landing or reconciliation. |
| Rank a lane | From eligible waits, choose one Finish-First turn with a known Product or Maintenance lane and positive remaining quota for it. | Missing or full quota takes no turn. Recompute after each grant or quota change. |
| Reconcile tickets on eligibility change | Call `reconcile_eligible` with the full contender snapshot in arrival order, even when no grant is attempted. Remove absent, DAG-blocked, already held and superseded contenders; append newcomers after surviving tickets. | Persist the queue with each eligibility change. A task that loses eligibility and later returns starts at the back, including after restart. Sampling only on grant attempts cannot detect an intervening loss. |
| Consider a ticket | Refresh the queue from the admission snapshot before checking this task. A prior ticket blocks only conflicting paths. | `Ineligible`, `EarlierTicket(task)` or `Reserved(task)`. Scheduler wakes on eligibility, queue change or confirmed release. Persist the updated queue even when a contender must wait. |
| Grant | No earlier conflicting ticket, no held overlapping paths, no reuse of a held launch. Consume the ticket and reserve the whole set for the scope. Pin base and all task revisions. Later Git edits do not rewrite that grant. | Restore queue **and held grants** before ranking after restart. Re-evaluate eligibility; serialized queue entries alone prove nothing. |
| Release | Same launch and generation; permit table confirms the scope drained. | Missing, foreign or undrained scope: retain grant, including across park, acknowledgement and timeout. Stop supervisor wakes on confirmed absence. |
| Broker accepts full tree diff | Every changed entry, including source **and** destination of a rename, equals or descends from a declared root. Empty declarations cover the repository and conflict with every grant. | Any path outside the set refuses the whole diff. Wake on corrected candidate. The broker supplies Git tree components, never follows a worktree symlink or substitutes a builder list. Unrepresentable paths or aliases must fail before calling the checker. |

A root is a nonempty repo-relative path with no `.` or `..` components, empty components, NUL or backslash. `src` conflicts with `src/lib` but not `src2`. Checks apply when decoding paths from storage too.

### Decisions and incidents (`shift.rs`)

| From | Event and guard | Result / wake |
|---|---|---|
| No question | Open on a journaled, nonterminal Attempt | `Decision::Open`. Refuse if the Attempt has already reached `Succeeded` or `Exhausted`. |
| `Decision::Open` | Owning Attempt commits `Succeeded` or `Exhausted` first | Cancel all its open questions in the same transaction. A later answer cannot park a terminal Attempt. |
| `Decision::Open` | Answer(choice, rationale) or Cancel before the same-boot deadline, with continuity known | `Answered` or `Cancelled`. A timer tick here refuses `NotDue`; wait for owner action or deadline. |
| `Open` | **Any** event at or after deadline, boot mismatch, or no continuous clock reading | `ExpiredDefaulted(ParkAttempt)` **and** the park effect. Persist both in one transaction. Check expiry before validating answer text. Even a malformed late answer defaults and parks. Use the Attempt's guarded resume separately. |
| Answered, Cancelled, ExpiredDefaulted | Any event | `Terminal`; no repeated park or other effect. |
| `Incident::Open(severity, kind/entity)` | Acknowledge(note) | `Acknowledged` retains severity and affected entity. A direct resolve refuses `NotAcknowledged`. Owner wakes on notification. |
| `Acknowledged` | Resolve(resolution) | `ReapUnconfirmed(scope)` requires that exact scope drained. `OutcomeUnknown(op)` requires the same intent observed applied or observed not applied, not owner resolution. `Other(task)` needs no external proof. Missing proof refuses; wake on reap or authoritative settlement. A second ack refuses `NotOpen`. |
| `Resolved` | Any event | `Terminal`. No further wake. |

Both open and acknowledged hazards block affected admissions. Clearing a host cause does not resolve an incident. Resolving an incident does not itself release a path reservation.

### HostCordon (`shift.rs`)

One `HostCordon` owns one immutable host ID. Each `(capability, cause key)` has its own `CauseState`. `Clear` has no map entry. An event affects only its own key.

| From | Event | Next state / guard |
|---|---|---|
| Clear, Manual, Cooling | Assert manual | `Manual`. Wait for explicit clear or reassessment. |
| Clear, Manual | Assert cooldown | `Cooling`. Record the boot-scoped assertion instant, cooldown deadline and last delivered sample. |
| Cooling | Assert cooldown | Refuse a same-boot reassertion if either its assertion tick or its same-boot deadline moves backward. Keep the active cause and its sampling barrier unchanged. Otherwise record the new barrier; ticks from different boots are not ordered. |
| Clear | Clear | Refused; no active cause. |
| Manual | Clear | `Clear`. No sample needed; independent causes and incidents still block. |
| Cooling | Clear | `Clear` only on a fresh healthy sample **taken strictly after** the assertion instant and **at or after** the cooldown deadline on the same boot. Its tick and sequence must both exceed the last same-boot sample recorded at assertion. Delayed delivery or a larger sequence in the assertion tick proves nothing. Otherwise stay `Cooling` until a qualifying observation or reassessment. |

After reboot the monitor must reassess a cooldown and establish a new assertion instant and deadline; old elapsed times are incomparable.

Telemetry starts `Unknown`. Observe takes a healthy host sample with boot, elapsed time and sequence. A future or wrong-boot sample invalidates telemetry. Same-boot duplicate or older sequences and older elapsed times do not replace it. Restart, missing telemetry or continuity loss invalidates the observation, retaining causes and the last sample key. Admission checks freshness against the caller's current boot and maximum age. Missing, stale or discontinuous observations enter `Unknown` and block until a new healthy sample. Otherwise an unresolved affected hazard or any cause on `All` or a required capability blocks. None of these checks accepts a budget event. The monitor wakes on a new sample, cause change or hazard settlement, not simply the passage of cooldown time.

The local daemon samples every five seconds. Samples older than 15 seconds cannot authorize admission. At 85 °C, below 512 MiB available RAM, or below the configured free-space floor on either the state or launch-workspace volume, it asserts a separate `All` cause. A host without thermal zones reports no temperature; an unreadable advertised zone invalidates the sample. Load average is diagnostic. Each pressure cause needs a healthy reading for that metric at least 60 seconds after its last assertion. Thermal causes name both the zone index and the sensor type. A cool reading at a reused index cannot clear a cause for another type. A missing, unreadable or invalid type makes the sample `Unknown`. Collection runs outside the journal writer. On shutdown the daemon waits up to 200 ms for the sampler; a stalled sensor read can outlive that wait but cannot keep the writer alive or submit its result when it returns. The writer timestamps acceptance and commits the sample key with its cordon changes. A restart restores that key but not the readings. A clock reading before acceptance is `Unknown`, even if it follows collection. On a new boot the first observation starts a new cooldown. Three consecutive terminal isolation, setup-timeout or crash failures in terminal transition order latch a pending infrastructure cause. The sampler consumes it only when it writes the cordon; a later success before the poll cannot erase it. Reap causes name the exact generation and launch and require confirmed absence, not a healthy sample. Rehearsal reads the underlying hazards independently of the sampler.

### Frozen seat review (`seat_review.rs`)

| Event | Guard / transition | Refused or wake |
|---|---|---|
| Admit round | Open current Change; freeze Primary for Single, Primary and Secondary for Dual. Both assignments bind to the candidate, have reviewer roles and nonempty workspaces. Dual requires different launch IDs, seat numbers and workspaces. | Stale candidate or wrong assignments/policy. No policy change event exists on an admitted round. |
| Report to a waiting seat | Current compiled evidence matches frozen repo, PR, head, base, epoch, seat, launch, generation and isolated workspace. Compare the workspace from the unique supervisor assignment at compilation with the workspace frozen at admission. `Pass` records Pass; `Findings` records Changes. | Foreign, stale, builder or unknown evidence cannot fill a seat. Wake on authenticated report. |
| Supervisor reports launch failure | Exact assigned scope; record InfraFault, not Changes. | Wrong scope or seat refuses. Investigate launch; no rework debit. |
| Replay seat result | Same operation, seat and result is a no-op. | Different result or operation on a filled seat, or reuse of the operation by another seat, refuses. |
| Compile join | Stale Change blocks first. Any Changes blocks, including a Pass/Changes disagreement. Next, any InfraFault blocks. Otherwise every frozen seat and the current exact CI lane must pass. | Missing seat or CI waits. Superseded or wrong CI binding, unknown CI, gate or leaf failure and draft-policy refusal do not pass this shift join. Recompute on CI observation, report or Change movement; never reuse a cached pass on a new epoch. |
| Debit rework | Current candidate, frozen seat and the operation that actually recorded its Changes verdict. Apply the existing Attempt budget's epoch/op acceptance. | Other seats, ops, verdicts and candidates cannot debit. Identical replay spends nothing; a second op that epoch or exhausted budget refuses. Wake on guarded rework or owner park, not a second charge. |

Schema v14 freezes both Dual seat launch IDs and causal operation IDs in the round transaction. Registration permits these two reviewers to coexist, but not a builder with an obsolete reviewer. Rework drains obsolete scopes before dispatch. `OutcomeReceipt` is the serializable summary for a parked, succeeded or exhausted Attempt. Each receipt evidence entry retains the exact repo/PR/head/base/epoch binding, compiled verdict and source. New receipts order these entries by their serialized evidence, independent of which lane finished first. Existing receipts keep their original bytes. Accepted seat reports also name Primary or Secondary alongside the supervisor seat number, launch, generation and workspace; CI retains workflow and run provenance. These entries are historical summaries, not inputs to `compile_join`, evidence of landing or authority to resume. The S3-02 prototype's verdict-only receipt format is not accepted; it was not persisted by the daemon.

### Next-turn steering (S3-06)

| State | Event and guard | Result |
|---|---|---|
| Absent | Owner submits a typed choice for the observed attempt version and next generation, before the attempt is terminal | `Pending`, unique for this attempt and generation |
| Pending | Daemon prepares a private brief for the exact attempt and generation | Still `Pending`; bind the staged brief to its Launch ID. Failed preparation or refused registration does not consume the request. |
| Pending | The Launch with the staged brief registers | `Bound` to this Launch ID. A competing staged Launch cannot register the same steering. |
| Bound | Sandbox helper confirms that the runtime drained the entire private generation brief from its stdin pipe | `Consumed` once for the exact bound Launch. A successful exec, buffered but unread bytes, agent output and restart adoption are not delivery receipts. |
| Bound | Bound Launch terminates without a journaled dispatch receipt, or a later generation registers | `Expired`; no automatic replay |
| Pending or Bound | The Attempt becomes terminal | `Expired` in the terminal transition transaction, even without a successor Launch |
| Pending | A different brief registers for that generation, or a later generation registers | `Expired` in the registration transaction |
| Consumed or Expired | Another submission or delivery for that turn | Refused |

The brief labels the optional Class-2 note as untrusted owner data. The dashboard checks credentials against the final normalized note before submitting it to the writer. A crash between dispatch and recording its receipt does not prove delivery or authorize a duplicate; the binding remains until authoritative termination or supersession. Steering does not change admission, permits, the Launch manifest, evidence or landing. The dashboard's five write routes use version checks and durable session-scoped replay keys on the journal writer; replaying a successful request does not emit another transition.
