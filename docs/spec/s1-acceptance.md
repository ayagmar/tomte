# S1 Acceptance Contract (Failure-Oriented)

Slice 1 is complete only when **every empirical probe is recorded** and **all 12 acceptance scenarios pass** on a disposable synthetic Git fixture repository (and a real GitHub test repo for forge probes), including a final end-to-end run of all 12 scenarios against the integrated S1 binary.

---

## Part A: Week-1 Empirical Probes (Run Before Engine Code)

| Probe | Question Answered | Pass / Record Criterion |
|---|---|---|
| **P1: GitHub Merge Queue** | Can GitHub require a Tomte check on the actual `merge_group` candidate under branch rulesets? | Recorded in `docs/spec/probes/merge-queue.md`. `unavailable` is recorded separately from `passed`. *(Informational for S5; does not block S1 human landing.)* |
| **P2: Draft CI Behavior** | What checks actually trigger on draft PRs vs ready PRs? | Recorded in `docs/spec/probes/draft-ci.md`. Confirm *"not configured"* is never treated as *"passed"*. |
| **P3: 2-Launch Linux Isolation** | Does `bwrap` (`--unshare-user --unshare-pid --unshare-ipc --unshare-uts`) + Landlock + `systemd-run --scope` isolate two simultaneous launches + PTY on this kernel? | Recorded in `docs/spec/probes/isolation.md`. **Must pass on target Linux host** (an `unavailable` P3 fails closed and blocks S1 completion). Uses synthetic canaries proving Launch B *can* read its own canary before asserting Launch A is denied. |

---

## Part B: 12 S1 Failure & Crash Acceptance Scenarios

| # | Scenario | Expected Observable Outcome |
|---|---|---|
| **1** | **Create & retrieve native task** | `tomte task add` writes `refs/tomte/tasks/<id>` via journaled CAS (with per-ref serialization); `tomte task show` returns exact spec. |
| **2** | **Crash before Git CAS (with quiescence)** | Kill `tomted` after SQLite `Executing` commit, before Git CAS writes `new_oid` (and test both dead child and surviving child!). Recovery waits for subprocess quiescence; settles `ObservedNotApplied` only when child is gone and `current == old_oid`; `tomte why` explains cleanly. |
| **3** | **Crash after Git CAS, before SQLite settle** | Kill `tomted` after `git update-ref` writes `new_oid`, before SQLite tx 2. Restart reconciles `current == new_oid` → `ObservedApplied`; projection updated; zero duplicate op. |
| **4** | **Unexpected external ref edit** | Owner manually edits `refs/tomte/tasks/<id>` to `OidExt` while intent is `Executing`/`OutcomeUnknown`. Restart detects neither `old` nor `new` → records `UnexpectedRefDivergence`, stays `OutcomeUnknown`, **refuses to overwrite `OidExt`**; `tomte why` explains why. |
| **5** | **Two simultaneous isolated launches** | Launch A and Launch B run concurrently with synthetic canaries. First prove Launch B can read its own worktree/canary/socket; then prove Launch A cannot read `~/.ssh`, `~/.config/gh`, `_tomte` DB, owner stop/attach sockets, or Launch B's worktree/canary/socket/PIDs, and cannot use Launch B's broker token. |
| **6** | **Trusted Git broker & TOCTOU-free push** | Builder commits in its private workspace containing malicious `.git/config`, hooks, and filters, then requests broker submission of `candidate_oid` and immediately moves its local branch ref. Broker ignores all candidate config/hooks/filters, validates and pushes **only the exact `candidate_oid`** from its daemon-owned trusted repo, and journals both remote push and PR creation. |
| **7** | **Lost HTTP response on push & PR creation** | (a) Inject timeout after remote push succeeds, before daemon records response → reconciles remote branch OID (`ObservedApplied`). (b) Inject timeout after GitHub creates PR → `OutcomeUnknown`, then reconciles via repo + head/base + unambiguous marker match (`ObservedApplied`, no duplicate PR); absent/ambiguous lookup stays `OutcomeUnknown` (no blind retry). |
| **8** | **Daemon restart during Launch creation & steady state** | Kill and restart `tomted` (a) between SQLite registration and scope spawn, and (b) during steady-state execution. Assert distinct outcomes for verified-live scope, verified-gone scope, and unidentifiable scope; never adopt an unidentified PID; never declare `Unreachable` dead solely on heartbeat timeout. |
| **9** | **Recognize human-landed PR (matching vs modified head)** | (a) Human merges exact prepared head → `LandingObserved` matches `candidate.pr_head_oid` → `Change = LandedMatchingCandidate`, `Attempt = Succeeded`. (b) Head changes and human merges before next poll → `Change = LandedModifiedExternally`, `Attempt = Parked` (never credits stale candidate). |
| **10** | **Linearized stop & generation fencing** | Test both races at the atomic ordering point: (a) fence wins → queued broker call refused, zero dispatch; (b) dispatch wins → stop still reaps local scope and reports fenced, stopped, and external `OutcomeUnknown` separately. Normal exit also revokes mutation capability and reaps descendants. |
| **11** | **Stop with full disk / wedged SQLite + restart** | Lock SQLite writer (or fill state volume) and run `tomte stop`. Independent supervisor stop path fences tokens and reaps scopes without SQLite append. Then restart `tomted`: old pre-stop token remains **denied** by default. |
| **12** | **Projection rebuild, backup/restore & fail-closed probe** | (a) Delete SQLite task spec projection rows and run `tomte tasks reindex` → exact spec reconstruction while preserving SQLite-owned execution state and aliases. (b) Run `tomte backup`, restore into an empty fixture, and reconcile cleanly. (c) Simulate missing Landlock/namespace support → `tomted` fails closed before spawning. |

---

## Part C: Integrated S1 Closure (S1-10)

Every scenario runs against the final S1 binaries with
`cargo nextest run --workspace --locked`; hosts without Tier-1 isolation run
`-E 'not binary(tier1)'` and do not count as passing the `tier1` rows.

| # | Test (file: function) | Binary |
|---|---|---|
| 1 | `crates/tomte/tests/store.rs`: `scenario_1_add_writes_journaled_task_ref_and_show_returns_exact_spec` | host-independent |
| 2 | `crates/tomte/tests/store.rs`: `scenario_2_crash_before_cas_with_dead_child_settles_not_applied`, `scenario_2_crash_before_cas_with_surviving_child_waits_for_quiescence` | host-independent |
| 3 | `crates/tomte/tests/store.rs`: `scenario_3_crash_after_cas_before_settle_reconciles_applied_once` | host-independent |
| 4 | `crates/tomte/tests/store.rs`: `scenario_4_unexpected_ref_edit_is_recorded_and_never_overwritten` | host-independent |
| 5 | `crates/tomted/tests/tier1/main.rs`: `scenario_5_two_simultaneous_launches_are_isolated` | tier1 |
| 6 | `crates/tomted/tests/tier1/broker.rs`: `scenario_6_broker_ignores_candidate_config_and_pushes_exact_oid` | tier1 |
| 7 | `crates/tomted/tests/broker.rs`: `scenario_7a_*`, `scenario_7b_*` | host-independent |
| 8 | `crates/tomted/tests/tier1/restart.rs`: `scenario_8a_restart_between_registration_and_spawn`, `scenario_8b_restart_during_steady_state` | tier1 |
| 9 | `crates/tomted/tests/broker.rs`: `scenario_9_human_merge_of_matching_and_modified_head`; persisted and observed through the CLI in `tier1/closure.rs` | both |
| 10 | `crates/tomted/tests/tier1/fencing.rs`: `scenario_10a_*`, `scenario_10b_*`; `tier1/broker.rs`: `scenario_10a_full_broker_fence_wins`, `scenario_10b_full_broker_dispatch_wins` | tier1 |
| 11 | `crates/tomted/tests/tier1/restart.rs`: `scenario_11_stop_with_wedged_sqlite_then_restart` | tier1 |
| 12 | `crates/tomte/tests/store.rs`: `scenario_12a_*`, `scenario_12b_*`; `crates/tomted/tests/fail_closed.rs`: `scenario_12c_*` | host-independent |
| E2E | `crates/tomted/tests/tier1/closure.rs`: `s1_closure_init_try_status_why_and_human_merge` (init refused then accepted, task add, try with a mock `claude` in the real sandbox submitting through the broker, trusted push, mock GitHub PR, redacted excerpts capped at 64 KiB with a gap marker, sealed Launch and intent capsules, API key removed, a second Attempt refused while the PR is open, a cut-off session's Change and capsules recovered at the next daemon start, status, why, human merge observed by `status` and by `tomte serve`) | tier1 |
