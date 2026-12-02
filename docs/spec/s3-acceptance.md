# Slice 3 night-shift acceptance

[S3-07](../plan/s3.md) tests [ADR-0004](../adr/0004-unattended-shift-cordon-and-dag.md) on a Linux Tier-1 host. The fixture uses a temporary state home, SQLite WAL, Git task refs, a bare remote, a scripted Pi inside each registered sandbox and an HTTP GitHub fixture. `tomte serve` runs the scheduler, supervisor, broker and forge observer. The test controls when CI reports a result and when a human lands a commit.

The shift fixture calls the writer's rehearsal and start path with a real host probe and a synthetic successful forge permission probe. It does not send a credential to an HTTP server or file remote. No live provider account, GitHub token or host reboot is needed. A restart kills and waits for the daemon process; the clock fault substitutes an earlier boot ID in the disposable database.

## Fixture and evidence map

Run the commands from the repository root after building the workspace so the `tomte` CLI is available alongside `tomted`.

| S3 case | Command (includes the exact test name) | What must hold |
| --- | --- | --- |
| 1. Acknowledgement is not reap proof | `cargo nextest run -p tomted --test tier1 -- --ignored night_shift::acknowledged_reap_still_blocks_an_overlapping_shift_builder_after_restart` | Hide a live builder from the probe until it records `Failed(ReapUnconfirmed)`. Read the daemon-created incident from the authenticated dashboard, verify its launch and generation, acknowledge it, clear a separate manual cause and restart. Even fresh samples cannot release its grant or resolve its incident. Stop confirms reap; only then can the incident resolve and the sibling acquire the same path. |
| 2. Both ends of a rename need authority | `cargo nextest run -p tomted --test tier1 night_shift::broker_refuses_writes_and_both_rename_endpoints_in_real_builder_scopes` | Submit an undeclared file, then rename with only the source or only the destination declared. Each real builder gets an open broker incident. No submission, candidate branch or PR appears and the target stays fixed. |
| 3. A green PR is not Done | `cargo nextest run -p tomted --test tier1 night_shift::bounded_shift_records_landing_and_parks_the_dependent_at_its_launch_cap` and `cargo nextest run -p tomted --test tier1 lanes::shift_registration_orders_only_ready_tasks_and_park_does_not_release_paths` | Verify the passing Draft CI record on the exact candidate binding, then wait for the durable scheduling clock to advance with the PR still open. The child still has neither an attempt nor a grant. A matching human landing and prerequisite ancestry unblock it. The registration fixture separately rejects a stale index and an already-staged builder base missing the prerequisite. |
| 4. Only eligible tasks enter the conflict FIFO | `cargo nextest run -p tomted --test tier1 night_shift::stale_projection_blocks_the_queue_and_only_eligible_paths_get_tickets` | The child sorts ahead of the parent and sibling; all claim `feature`. Corrupt its projected path before daemon startup and observe a stale refusal with zero tickets or grants. Restore the projection: the parent gets the grant, only the sibling has a ticket, and the dependent cannot deadlock either. |
| 5. Boot discontinuity | `cargo nextest run -p tomted --test tier1 night_shift::reboot_defaults_the_question_and_requires_a_new_healthy_sample` | Reopen the writer with a previous-boot deadline and telemetry checkpoint. Abort the receipt insert and wait for the restarted daemon's deadline worker to report the failure: both decision and attempt remain open/active. Remove the fault: the worker retries without an owner request, defaults the decision and parks the attempt despite its distant deadline. Shift start refuses unknown telemetry until a fresh healthy observation. |
| 6. Disagreement and causal charges | `cargo nextest run -p tomted --test tier1 night_shift::restarted_shift_charges_one_rework_for_disagreeing_seats` | Hold rework behind a cordon. Primary passes and Secondary requests changes in separate scopes. Restart with both results durable. Both obsolete scopes have absence proof before the cordon clears. Exactly four launches and one rework are charged, keyed to Secondary's frozen operation and the original epoch, even after another restart. |
| 7. Control Room writes and replay | `cargo nextest run -p tomted --test tier1 night_shift::control_room::acknowledge_a_broker_incident_from_its_snapshot_watermark` and `cargo nextest run -p tomted --test shift_store wal_snapshot_and_cursor_agree_even_if_another_writer_commits_during_read` | Read a real broker incident and acknowledge its version. A foreign CSRF token fails; a same-session retry returns the original response; another session using the same key gets a stale-version conflict. The snapshot reflects the acknowledgement. Resolve the incident, then replay every cursor from the prior snapshot through the acknowledgement watermark. The incident ID, status and version must match the acknowledged snapshot, not the newer resolved row; a wrong epoch resets. The WAL interleaving test commits between projection and watermark reads. |
| 8. Morning receipts | `cargo nextest run -p tomted --test tier1 night_shift::bounded_shift_records_landing_and_parks_the_dependent_at_its_launch_cap` | Rehearse a two-task DAG. Land the reviewed parent; the dependent takes the third and last launch. Verify terminal and shift-end receipts against task revisions, head, landing, PR, CI producer/workflow/run, reviewer launch/generation/workspace, binding, budgets and outstanding questions/incidents. Evidence order does not depend on which lane finished first. Updates fail and restart preserves receipt IDs and bytes. |

## Verification

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo deny --locked check
cargo deny --locked --manifest-path crates/tomte-core/Cargo.toml --config crates/tomte-core/deny.toml check bans
NEXTEST_TEST_THREADS=4 cargo nextest run --workspace --locked
NEXTEST_TEST_THREADS=4 cargo nextest run -p tomted --test tier1 --run-ignored all
typos
(cd site && pnpm build)
systemctl --user list-units --all --no-legend 'tomte-*'
```

The full Tier-1 command includes the dedicated unconfirmed-reap crash fixture, which the default workspace run skips. Each night-shift fixture checks `tomte stop --all` and looks up every registered launch in the user manager after its daemon exits. The final unit query must return no rows.

On the Linux acceptance host, the workspace run passed 330 tests, including 59 Tier-1 tests. The full Tier-1 run passed **60 of 60**. The user manager listed **0 `tomte-*` units** after both runs.
