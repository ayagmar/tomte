# S1 Runtime Adapter, `try` and the CLI Surface (S1-10)

Code: `crates/tomted/src/` (`claude.rs`, `config.rs`, `session.rs`,
`observer.rs`, `status.rs`, `helper.rs`, `daemon.rs`) and
`crates/tomte/src/` (`init.rs`, `run.rs`, `main.rs`). Integrated test:
`crates/tomted/tests/tier1/closure.rs`.

## Settings and the Confidentiality Disclosure

`tomte init` writes `<home>/tomte.toml` (mode `0600`). The settings live in
the state home, never in the managed repository, because a candidate must
not be able to change the policy that judges it.

`init` runs, in order: the Tier-1 host probe (`--skip-probe` skips it; every
Launch still probes and fails closed), the Confidentiality Disclosure, and
its acceptance (`--accept-disclosure`, or `yes` typed on a terminal). Without
acceptance it exits 3 and writes nothing. The disclosure names the provider
(Anthropic) and what reaches it: source code from the Launch's clone, the
task prompt, and the output of the agent's tools. It is transparency, not
enforcement. `tomte.toml` records the accepted provider and disclosure
version; `try` and `serve` refuse a missing or older acceptance.

| Section | Keys |
|---|---|
| top level | `repo` |
| `[runtime]` | `claude_bin`, `model`, `api_key_file` |
| `[disclosure]` | `provider`, `version` |
| `[forge]` | `remote`, `repo`, `base_branch`, `api`, `token_file`, `observe_interval_secs` |
| `[recording]` | `raw` (class 3, off by default) |

## The Claude adapter

The adapter describes a builder Launch; the supervisor runs it under the
Tier-1 manifest like any other Launch. The rendered manifest is journaled in
SQLite and visible in the host process table, so nothing task-specific or
secret goes on the command line:

| What | How it reaches the Launch |
|---|---|
| Claude Code binary | read-only bind at `/run/tomte-runtime/claude` (a single-file build; Landlock adds `/run/tomte-runtime` read-only) |
| Task prompt | `/run/tomte/prompt.md`; the command only names the file |
| API key (optional) | `/run/tomte/anthropic-api-key`, read by Claude Code's `apiKeyHelper`; removed when the Launch ends or the session fails, and swept from every Launch at daemon start |
| Broker token | `TOMTE_BROKER_TOKEN`, set by the in-sandbox helper from `/run/tomte/token` just before exec |
| `TOMTE_BROKER_SOCKET`, `TOMTE_LAUNCH_ID`, `TOMTE_TASK_ID` | manifest environment |
| Claude Code state | `CLAUDE_CONFIG_DIR=/tmp/claude`, outside the workspace and any candidate |

The command is `claude --print "Read /run/tomte/prompt.md ..."
--dangerously-skip-permissions [--model M] [--settings {apiKeyHelper}]`.
The prompt tells the agent to commit in `/work` and submit once with
`/run/tomte-helper/tomted submit HEAD`. That client is the helper binary
itself (`/run/tomte-helper` is a read-only Landlock root): it resolves the
revision with `git rev-parse`, sends `submit:<oid>` with a fresh op id over
the broker socket, prints the reply and exits 0 only on `ok`. The broker
then validates and pushes exactly that object ([broker.md](broker.md)).

The manifest refuses extra environment that overrides its own variables
(`PATH`, `HOME`, `TERM`, `LANG`) or names `TOMTE_BROKER_TOKEN`, and runtime
file names that are not plain file names.

## `try`

```text
begin Attempt (task active; its latest Attempt Parked, Succeeded or Exhausted)
  -> runtime plan -> prepare (probe, manifest, clone, token, broker socket)
  -> prompt/key files into the socket directory -> spawn
     (any failure before registration: the Attempt records it and ends)
PTY output -> bounded tap (256 items + 1 MiB held) -> terminal text (escapes dropped)
           -> ExcerptSanitizer -> excerpts (class 2, 64 KiB/Launch + gap markers)
           -> raw record (class 3 when enabled; else a raw_disabled gap marker)
exit -> reaped -> drain (5 s) -> ReportConsumed (Completed) -> key file removed
     -> each submission with push and PR applied: Change PrCreated
     -> capsules sealed: the Launch, then each submission's settled intents
```

The PTY reader never waits for a consumer. While the recorder's queue is
full the tap holds output back, up to 1 MiB; beyond that it drops output and
queues a drop marker, recorded as a `backpressure` gap
([recording.md](recording.md)), with no text stitched across the hole. The
recorder joins queued chunks into writes of up to 64 KiB. Output still queued
or held by the tap when the drain deadline passes with the PTY open (a
process outside the reaped scope holds it) is counted into the same kind of
gap. Each attached terminal has its own bounded queue
and is disconnected when it falls behind (it can attach again and gets the
replay). The recorder never writes to the `try` client: messages go through a
bounded queue (1024 messages) to a writer thread, and a client that is gone
or lets the queue fill is disconnected and gets nothing more, so a slow or
vanished client holds neither the Launch nor its record.

`tomte try` sends `try {"task": ..}` to `control/owner.sock` when a daemon
serves the home and streams its JSON lines (`started`, `excerpt`, then
`outcome` or `error`). Without one it starts the same daemon in-process for
this Launch: stop socket, attach socket and broker, so `tomte stop` and
`tomte attach` work from another terminal. It prints the redacted excerpts
as they arrive, then its own Attempt's report (by Attempt id, never the
task's latest). It exits 0 only when that Attempt is `PreparedForHuman` or
`Succeeded`; otherwise it also prints the `why` trees.

## Attempt and Change persistence

Migration 5 adds `attempts` (attempt id -> task id, plus a setup failure),
`changes` and `change_events`. A Change belongs to one submission (its push
op) and is event-sourced like an intent: replayed through `Change::apply`,
with derived `state`/`terminal` labels for queries.

The Attempt's state is not stored. `status.rs` derives it on read by
driving the core `Attempt` machine from `Active` against the durable facts,
skipping each refused event:

1. `IncidentRaised` when a Launch ended `Failed(ReapUnconfirmed)` (its
   scope may still run): `Parked(Incident)`.
2. `IntentAmbiguous`, `CandidateSubmitted`, `IntentsSettled`,
   `ChangeObserved`, `ChangeObserved`: the push, the PR and the Change.
3. `BudgetExhausted` (S1 budgets one Launch per Attempt) when it is still
   `Active`, every Launch is terminal (or setup failed before one
   registered), every intent is settled, and no prepared candidate waits
   only for its Change to be recorded: `Exhausted`.

It is labelled "derived": it says where the facts put the Attempt now, not
how it got there. A task gets a new Attempt only when no earlier Attempt on
it holds it, judged on durable facts: none has a Launch that is live or
`Failed(ReapUnconfirmed)`, an unresolved intent, or an open PR (a Change not
terminal, or a created PR with no Change recorded yet), and each is
`Parked`, `Succeeded` or `Exhausted`. So a task has at most one Attempt that
can still act and at most one open PR.

## Recovery at daemon start

A `try` session cut off by a crash is finished by the next daemon start
(`tomte serve`, or the in-process daemon of the next `tomte try`), each step
idempotent. Steps 1 and 2 complete before the daemon admits any new
Attempt:

1. runtime credential files are removed from every Launch's socket
   directory (no `try` runs yet; a surviving Launch has lost its terminal
   and is reaped by restart reconciliation);
2. an Attempt with no Launch and no recorded failure is marked as
   interrupted before its Launch registered;
3. once restart reconciliation settles, an adopted `try` Launch that exited
   gets `ReportConsumed`;
4. the broker's unresolved intents are reconciled, then every submission
   with push and PR applied and no Change gets `PrCreated`;
5. each missing capsule is sealed on its own: every terminal `try` Launch
   without a Launch capsule, and every settled push or PR intent of their
   submissions without an intent capsule.

## Landing observer

`tomte serve` polls the PR of every open Change every
`observe_interval_secs` (default 60) with `forge::observe_change` and appends
the event. Without a daemon, `tomte status` runs one pass (`--offline`
skips it). A failed poll leaves the Change unchanged for the next pass.

## The managed repository

Every command but `init` uses the repository recorded in `tomte.toml`. An
explicit `--repo` must canonicalize to that same repository; any other is
refused, so `serve`, `try` and the read commands never act on, or silently
ignore, a repository the home does not manage. `init --force` replaces the
recorded one.

## Reads while the daemon serves

The daemon holds the writer lock. `status`, `why` and `task show` then open
the database read-only (no migration, no recovery): the daemon reconciled at
its own start. They do so only when the daemon answers on its stop socket;
any other lock holder, such as a `tomte` command mid-mutation, is still
refused, because its intents may be unsettled. Writes (`task add`, `rm`,
`reindex`, `backup`, `restore`, `capsule`) need the daemon stopped.

## Limits

- The agent's own provider traffic is not inspected or limited (disclosure).
- Claude Code must be a single-file executable; an npm install (a script
  plus `node_modules`) does not run from the read-only bind.
- One builder Launch per `try`; there is no retry or rework loop (S2).
- The live Claude Code CLI was not exercised by the tests; the integrated
  test uses a deterministic mock in its place.
