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
| API key (optional) | `/run/tomte/anthropic-api-key`, read by Claude Code's `apiKeyHelper`; removed when the Launch ends |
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
begin Attempt (row: attempt -> task; task must not be tombstoned)
  -> runtime plan -> prepare (probe, manifest, clone, token, broker socket)
  -> prompt/key files into the socket directory -> spawn
PTY output -> terminal text (escapes and control bytes dropped)
           -> ExcerptSanitizer -> excerpts (class 2, 64 KiB/Launch + gap markers)
           -> raw record (class 3 when enabled; else a raw_disabled gap marker)
exit -> reaped -> ReportConsumed (Completed) -> key file removed
     -> each submission with push and PR applied: Change PrCreated
     -> capsules sealed: the Launch, then each submission's push and PR intents
```

`tomte try` sends `try {"task": ..}` to `control/owner.sock` when a daemon
serves the home and streams its JSON lines (`started`, `excerpt`, then
`outcome` or `error`). Without one it starts the same daemon in-process for
this Launch: stop socket, attach socket and broker, so `tomte stop` and
`tomte attach` work from another terminal. It prints the redacted excerpts
as they arrive, then the task report. It exits 0 only when the Attempt is
`PreparedForHuman` or `Succeeded`; otherwise it also prints the `why` trees.

## Attempt and Change persistence

Migration 5 adds `attempts` (attempt id -> task id), `changes` and
`change_events`. A Change belongs to one submission (its push op) and is
event-sourced like an intent: replayed through `Change::apply`, with derived
`state`/`terminal` labels for queries.

The Attempt's state is not stored. `status.rs` derives it on read by driving
the core `Attempt` machine from `Active` against the durable facts (its
Launches, its push and PR intents, its Change) with the events
`IntentAmbiguous`, `CandidateSubmitted`, `IntentsSettled`, `ChangeObserved`,
`ChangeObserved`, skipping each refused event. It is labelled "derived":
it says where the facts put the Attempt now, not how it got there.

## Landing observer

`tomte serve` polls the PR of every open Change every
`observe_interval_secs` (default 60) with `forge::observe_change` and appends
the event. Without a daemon, `tomte status` runs one pass (`--offline`
skips it). A failed poll leaves the Change unchanged for the next pass.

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
