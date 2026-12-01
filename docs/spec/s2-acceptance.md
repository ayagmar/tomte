# Slice 2 engine acceptance

[S2-07](../plan/s2.md) tests the engine through the replacement push, independent review, draft CI and owner intervention. It does not cover the optional S2b dashboard. [ADR-0003](../adr/0003-evidence-compiler-and-parallel-lanes.md) defines which observations can authorize a replacement or a pass.

## Fixture and evidence map

The names below are Rust test names in `crates/tomted/tests/tier1/` (module `lanes` is `lanes.rs`). The lane fixture drives the daemon one observer pass at a time. It uses SQLite, a bare Git remote, the registered Launch path, the `tomted` helper in the sandbox, a scripted Pi and an HTTP GitHub fixture. File barriers and receive hooks place the competing events on the intended sides of dispatch. No live provider account or GitHub credentials are needed. `closure::s1_closure_init_try_status_why_and_human_merge` exercises the mock Claude builder through the real CLI in the same suite.

| S2 case | Executable evidence | What must hold |
| --- | --- | --- |
| 1. Replacement push vs. human push | `lanes::intervening_human_push_before_and_after_dispatch_preserves_remote`; `lanes::human_head_after_lost_push_ack_parks_reconciliation_without_replacement`; `lanes::restart_after_remote_cas_recovers_without_redispatch` | Move the remote head before releasing the builder or while receive-pack is paused. Both CAS attempts leave the human head untouched and the Change journal contains no `CandidateReplaced`. In the crash fixture the push lands but SQLite refuses the success write. If the human moves the head before recovery, the intent parks on divergence. Otherwise recovery records one replacement. The post-receive hook counts just one push. |
| 2. Unknown replacement | `lanes::restart_after_remote_cas_recovers_without_redispatch`; `lanes::human_head_after_lost_push_ack_parks_reconciliation_without_replacement` | Reopening the interrupted writer yields `OutcomeUnknown`, the old candidate and no passed round. Only observation of the candidate on the remote permits the scoped recheck. A divergent tip never starts it. |
| 3. Competing failures | `lanes::simultaneous_failures_and_delayed_review_cannot_fork_rework_or_pass_round_two` | Fail CI while the first reviewer is still running, then release its findings. One replacement is admitted: two submissions and four Launches in total, with no rework budget left. |
| 4. Late review | `lanes::simultaneous_failures_and_delayed_review_cannot_fork_rework_or_pass_round_two` | Deliver a saved, authenticated first-round pass at the ingestion boundary after replacement. It survives as `Superseded` history. With green CI, round two still waits for its own reviewer. |
| 5. Base-only move | `lanes::base_only_movement_invalidates_review_and_ci_after_ready` | Move `main` after both lanes pass. The head stays fixed; the epoch changes. Both old evidence records are superseded and fresh CI alone cannot restore the pass. |
| 6. Unverified green CI | `lanes::incomplete_forge_proof_revokes_a_joined_pass`; `draft_ci_requires_verified_parents_workflow_and_complete_jobs` in `crates/tomted/tests/broker.rs` | Remove merge-parent proof, workflow identity, required-job identity or the run number from otherwise green responses. Each fault changes the persisted lane to `Unknown` and revokes the joined pass. A later complete run restores it. The broker test also substitutes the wrong parents, a different workflow and an empty job list. |
| 7. Restart with occupied permits | `permits::restart_preserves_occupancy_until_each_scope_is_confirmed_gone` | Kill `tomted` with `heavy` and `browser` occupied. Hide one live scope from the next daemon. `ReapUnconfirmed` keeps its reservation and blocks admission. A new probe can establish occupancy, but only confirmed absence frees capacity. |
| 8. Failed artifact staging | `artifacts::failed_stage_and_live_predecessor_never_publish_a_successor` | Collide with a successor report. Its contents and the active predecessor reference survive; there is no registration, scope or spawn marker for the failed stage. A separately staged successor cannot start before predecessor reap. |
| 9. Pi isolation | `pi::pi_launch_keeps_credentials_from_workspace_commands`; `pi::independent_reviewer_returns_a_typed_report_without_builder_authority`; `sandbox_init_failure_is_not_running` | Hostile project settings and extensions stay out of the agent's working directory. Workspace shells cannot read the selected credential. Giving the group read permission on that credential refuses the next review before registration. A failed sandbox setup never runs the payload. |
| 10. Injected review excerpt | `lanes::review_findings_replace_exact_head_and_require_scoped_recheck` | The rework builder sees the literal hostile instruction in a labeled diagnostic, not as a command. Its registered argv matches the first builder's after normalizing Launch and artifact identities. The mutation stays in the original repo, target and PR branch. `main` stays fixed, no command marker appears and one rework exhausts the allowance. |
| 11. Finish-First and durable budget | `lanes::finish_first_dispatches_open_change_work_ahead_of_fresh_tasks`; `lanes::unreadable_review_pr_does_not_starve_an_unrelated_builder`; `lanes::owner_cli_reopens_a_reviewed_attempt_without_refilling_its_budget` | With eligible work waiting, the first observer pass drains a real scope. Rework and scoped recheck each beat another readable round-one PR and a fresh task; round one beats fresh work. An unreadable PR does not prevent unrelated registration. Restart `tomted` on a reviewed Attempt, issue `tomte attempt rework`, `resume`, `park` and `resume`, and inspect `status` and `why`. The two charged Launches stay charged after the daemon exits. |

## Verification

Run on a Linux Tier-1 host with a user systemd manager. Excluding the `tier1` binary does not satisfy this gate.

```sh
docs/spec/tla/check-tlc.sh
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo deny --locked check
cargo deny --locked --manifest-path crates/tomte-core/Cargo.toml --config crates/tomte-core/deny.toml check bans
NEXTEST_TEST_THREADS=4 cargo nextest run --workspace --locked
systemctl --user list-units --all --no-legend 'tomte-*'
```

Observed on x86_64 Arch Linux, kernel `7.3.4-arch1-2`: formatting, Clippy and both dependency checks passed. The workspace ran **273 tests: 273 passed**, including all 47 Tier-1 tests. Nextest lists one skipped entry: `lanes::prepare_reviewed_attempt_for_restart` runs as a subprocess of the owner CLI test rather than as a standalone test. The final user-manager query returned **0 `tomte-*` units**.

`LaunchFencing.tla` with the committed `LaunchFencing.cfg`: 367,570 states generated, 50,473 distinct, none left on the queue, no invariant violation. All 15 guard mutations failed with their expected invariant. The four isolation checks also passed.
