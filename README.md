# Tomte

Tomte (`tomte`, alias `tm`) is an evidence-driven change authorization engine
that employs coding agents. It is pre-release: `0.0.1` is Slice 1, a durable,
sandboxed, crash-recoverable single-task flow that ends in a PR a human
lands. The [Slice 1 plan](docs/plan/s1.md) covers that flow. The
[Slice 2 plan](docs/plan/s2.md) adds independent review, draft CI and bounded
rework. See the [S2 engine acceptance results](docs/spec/s2-acceptance.md)
for the tested failure cases and [release notes](docs/release.md) for packaging.
The [S3 shift admission rules](docs/spec/state-machines.md#7-shift-admission-s3-02)
govern `tomte shift run`. The [synthetic night-shift suite](docs/spec/s3-acceptance.md) tests those rules through a human landing, a shift-end park and daemon restarts. If a reap cannot be confirmed, the daemon records an incident for that launch and generation. The Control Room exposes it; acknowledgement does not release the grant. Scheduler-owned launches require a running shift, including after restart. Outside a shift, use `tomte try` to start an attended attempt.

## Install

Linux only (x86_64 and aarch64). `install.sh` and the npm package install the
GitHub Release binaries `tomte`, `tomted` and the `tm` alias, and check the
release tarball against the release's `SHA256SUMS` before unpacking it.

```sh
# Static binaries into ~/.local/bin (override with TOMTE_INSTALL_DIR)
curl -fsSL https://raw.githubusercontent.com/ayagmar/tomte/main/install.sh | sh

# npm wrapper that downloads the same release binaries
npm install -g @ayagmar/tomte

# Build from source
cargo install --locked tomte tomted
```

`install.sh` reads `TOMTE_VERSION` (a tag such as `v0.0.1`; default: latest
release) and `TOMTE_INSTALL_DIR`. `cargo install` builds `tomte` and `tomted`
from the crates.io sources instead; it does not download or check the release
tarball, and it does not create the `tm` alias.

## Quickstart

```sh
cd my-repo
tomte init --remote git@github.com:me/my-repo.git --forge-repo me/my-repo \
  --forge-token-file ~/.config/tomte/gh-token --api-key-file ~/.config/tomte/anthropic-key
tomte task add --title "Add a --verbose flag" --accept="--verbose prints each step"
tomte try '#1'        # one Claude Code builder Launch, sandboxed, ending in a PR
tomte status          # tasks, Launches, PRs, unresolved intents, divergences
tomte why '#1'        # why the task and its latest Attempt are where they are
```

`tomte init` probes the host, shows the Confidentiality Disclosure and
writes `tomte.toml` into the state home only after you accept it
(interactively or with `--accept-disclosure`). The disclosure: Tomte runs
Claude Code, backed by a hosted LLM operated by Anthropic, which receives
source code from the Launch's clone, the task prompt and the output of the
agent's tools. Tomte isolates the agent from your home directory,
credentials and other Launches; it does not inspect what the agent sends to
its provider.

To use Pi instead of Claude, replace `--api-key-file` in the example with `--pi-bin /path/to/standalone/pi --model openai-codex/gpt-6.2-sol --thinking medium --credential-file /path/to/private/auth.json`. Use an owner-only credential file for the selected provider, not your host agent directory. `--reviewer-model` selects a different model for reviewer plans. See [runtime adapters](docs/spec/runtime.md) for the isolation contract.

A human lands the PR. Tomte notices the merge (`tomte serve` polls open PRs;
without it, `tomte status` checks once) and credits the task only if the
merged head is the exact candidate it prepared.

## Commands

State lives in the state home (`--home`, `TOMTE_HOME`, default
`$XDG_STATE_HOME/tomte`); the managed repository is the one in `tomte.toml` (before
`init`: `--repo`, else the current directory). A `--repo` naming another
repository than `tomte.toml` is refused.

| Command | What it does |
|---|---|
| `tomte init` | Host probe (`--skip-probe` to defer it to each Launch), Confidentiality Disclosure, then `tomte.toml`. Flags: `--accept-disclosure`, `--claude-bin` (default `claude` on `PATH`; a single-file build), `--model`, `--api-key-file`, `--remote`, `--forge-repo`, `--base-branch`, `--forge-api`, `--forge-token-file`, `--observe-interval-secs`, `--raw-recording`, `--force`. Exits 3 when the disclosure is not accepted. |
| `tomte serve [--dashboard [PORT]]` | The daemon in the foreground, from `tomte.toml`: Launch supervisor, broker, owner sockets, restart reconciliation, PR observer. The [loopback control room](docs/dashboard.md) is opt-in. It shows shift state and accepts guarded owner actions. |
| `tomte try <task>` | One builder Launch for the task, as a new Attempt. Refused while an earlier Attempt on the task is still running, has a Launch whose reap was never confirmed, an unresolved intent, or an open PR. Uses the serving daemon, or runs one in-process. Streams redacted terminal output, then prints this Attempt's Launch, push and PR intents and Change. Exits 0 when its PR is prepared for a human. `--json` for JSON lines. |
| `tomte attempt park ID [--reason TEXT]` | Stop and fence an active journaled Attempt's Launches, then park it. Offline park refuses a live scope. |
| `tomte attempt resume ID --ack TEXT` | Acknowledge the exact reason shown by `tomte status`. Unresolved outcomes prevent resume. The budget does not reset. |
| `tomte attempt rework ID` | Park a prepared Attempt for owner-requested rework once its Launches are terminal. |
| `tomte status` | Daemon reachability, each task's latest Attempt, Launches, submissions, PRs, unresolved intents and divergences. Journaled Attempts report remaining budget, review round, lane evidence, active permits and queue position. Polls open PRs when no daemon serves (`--offline` skips). `--json`. |
| `tomte intent resolve <op> --decision <applied\|not-applied> --rationale <text> [--pr <number>]` | Record what you found for a parked intent. Supply a PR number only for a PR creation resolved as applied. The decision is not a forge observation. For a push, both online and offline resolution require proof that its local process group is gone or was never started. If the group record is missing, reboot the original host after migration to schema 8 or later; restarting the daemon alone is not enough. |
| `tomte submission finish <push-op>` | Open the PR for an already-pushed submission, or report its existing PR. Never pushes the branch again. |
| `tomte why <task\|op>` | The `why` tree of an intent, or of a task's latest ref intent plus its Attempt, Launches, push and PR intents and Change. |
| `tomte stop <launch>` / `--all` | Fences the Launch's broker token and stops its scope through the daemon's stop socket, without touching the database; reports what was fenced, stopped, and still unknown (`--json` for the daemon's answer). If the daemon is dead it prints the `systemctl --user stop` command. |
| `tomte attach <launch> [--state-dir DIR]` | Attaches this terminal to a running Launch; `Ctrl-]` detaches without stopping it. `--state-dir` names the state home when it is not the default. |
| `tomte decision answer ID --choice CHOICE [--rationale TEXT]` | Answer before the deadline. A late answer or changed boot parks the attempt instead. |
| `tomte incident ack ID --note TEXT` / `incident resolve ID --resolution TEXT` | Acknowledgement does not clear a hazard. Resolution requires proof for an unconfirmed reap or unsettled intent. |
| `tomte shift rehearse --max-duration-secs N --max-launches N [--json]` | Check the running daemon's Tier-1 host, forge credentials, telemetry, task DAG, unresolved hazards and positive caps. A failed check exits nonzero. Does not start a shift. |
| `tomte why host` | Show the latest host sample and each active cordon, including thermal causes by zone and sensor type. Before upgrading, let any legacy `auto:thermal` or index-only `auto:thermal:N` cause recover; neither records the sensor type. See [store compatibility](docs/spec/store.md#sqlite). |
| `tomte cordon set CAPABILITY --cause KEY` / `cordon clear CAPABILITY --cause KEY` | Set or clear one manual cause. `--host` defaults to `local`. |
| `tomte shift run --max-duration-secs N --max-launches N [--json]` | Start a bounded shift on the serving daemon. Requires a passing rehearsal, a Pi runtime and trusted Draft CI. The daemon stops admitting launches at either limit and parks unfinished shift attempts. Run another shift explicitly to restart scheduling. |
| `tomte receipt list [--task ID]` / `receipt show ID` | Read immutable outcome receipts. Shift commands accept `--json` and use the owner socket when the daemon is serving. |
| `tomte task add` | `--title`, `--body`, `--accept` (repeatable), `--depends-on` (`--dep`, repeatable), `--lane product\|maintenance`, `--write-path` (repeatable), `--dual-review`. Stores the scheduling policy in Git. An empty path set denotes the whole tree; shift admission and dual-seat enforcement are S3-05. Writes `refs/tomte/tasks/<id>` through a journaled CAS. |
| `tomte task show <task>` | The task spec; `--json` for the exact spec. |
| `tomte task rm <task> --reason R` | Tombstones the task; refs are never deleted. |
| `tomte tasks reindex` | Rebuilds task specs from the refs, keeping intents and aliases. Run this after upgrading from schema v11 or earlier: v12 leaves existing tasks unindexed until it reads their Git refs. |
| `tomte capsule <task\|op>` | Seals and prints the replay capsule of an intent. |
| `tomte backup <dir>` / `tomte restore <dir>` | Database plus a bundle of `refs/tomte/*`; restore into an empty state home and repository. |

While a daemon serves the home, `status`, `why` and `task show` read the
database read-only; commands that write (`task add`, `task rm`, `tasks
reindex`, `capsule`, `backup`, `restore`) need it stopped. `tomted serve
--home H --repo R [--remote URL --forge-repo O/N ...]` remains the flag-driven
daemon entry point.

To collect draft CI evidence with the configured daemon, add a
`[forge.draft_ci]` table to `tomte.toml` with numeric `app_id` and `workflow_id`
values and a `required_leaves` list of exact job names. Use a trusted workflow
that runs on the PR's test merge commit. A green run on the head alone does
not prove which base it tested. See [the CI observer contract](docs/spec/broker.md#draft-ci-observation).

During a bounded shift, a daemon with Pi and draft CI configured admits fresh tasks once their dependencies have landed on the target and the builder base contains those commits. The scheduler gives due reconciliation one turn before yielding to other eligible work. Rework and second reviews come before first reviews, which come before fresh tasks. Within a priority band the longest wait wins. A review whose PR cannot be read does not block a fresh task. A fresh builder keeps its wait age until its Launch registers.

With Pi and draft CI configured, `tomte serve` runs an independent review of
new Attempts while it polls CI. A standard change gets at most one repair and
a scoped re-check. Set `low_risk_paths` under `[forge.draft_ci]` to exact paths
that get one review round and no automated repair. A repair pushes to the
existing PR only if its head still matches the commit admitted for rework.
Tomte does not merge the PR.

Specs: storage and crash recovery in [docs/spec/store.md](docs/spec/store.md),
recording and redaction in [docs/spec/recording.md](docs/spec/recording.md),
the broker in [docs/spec/broker.md](docs/spec/broker.md), stop and fencing in
[docs/spec/fencing-and-stop.md](docs/spec/fencing-and-stop.md), and the
runtime adapter, `try` and the CLI in [docs/spec/runtime.md](docs/spec/runtime.md).

## Host requirements

Each agent Launch runs in its own sandbox, and Tomte refuses to start one
unless the host has all of:

- Linux with Landlock ABI 6 or later (Linux 6.12+), which scopes abstract
  unix sockets and signals to the Launch
- unprivileged user namespaces and `bwrap` (bubblewrap)
- a systemd user manager (`systemd-run --user --scope`)
- util-linux `setsid` and `git`

A Launch sees only `/usr`, a few `/etc` files, its private clone at `/work`,
its socket directory at `/run/tomte`, the Tomte helper and the Claude Code
binary. It never
holds forge or SSH credentials: it submits a commit id over its broker
socket, and the daemon imports exactly that object into its own bare
repository, checks it, pushes it to `tomte/<launch-id>` and opens the PR.
None of the Launch's Git config, hooks or filters ever runs. A forge token is
only sent over HTTPS.

## License

Licensed under the MIT License. See [LICENSE](LICENSE).
