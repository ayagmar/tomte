# Tomte

Tomte (`tomte`, alias `tm`) is an evidence-driven change authorization engine
that employs coding agents. It is pre-release: `0.0.1` ships the CLI and daemon
skeletons while the Slice 1 core lands. See [docs/plan/s1.md](docs/plan/s1.md);
releases are described in [docs/release.md](docs/release.md).

## Install

Linux only (x86_64 and aarch64). `install.sh` and the npm package install the
GitHub Release binaries `tomte`, `tomted` and the `tm` alias, and check the
release tarball against the release's `SHA256SUMS` before unpacking it.

```sh
# Static binaries into ~/.local/bin (override with TOMTE_INSTALL_DIR)
curl -fsSL https://raw.githubusercontent.com/ayagmar/tomte/main/install.sh | sh

# npm wrapper that downloads the same release binaries
npm install -g tomte

# Build from source
cargo install --locked tomte tomted
```

`install.sh` reads `TOMTE_VERSION` (a tag such as `v0.0.1`; default: latest
release) and `TOMTE_INSTALL_DIR`. `cargo install` builds `tomte` and `tomted`
from the crates.io sources instead; it does not download or check the release
tarball, and it does not create the `tm` alias.

## Native tasks

Tasks live in the managed Git repository under `refs/tomte/tasks/<id>`;
execution state lives in a SQLite database in the state home
(`--home`, `TOMTE_HOME`, default `$XDG_STATE_HOME/tomte`). Run the commands
from the repository or pass `--repo`.

```sh
tomte task add --title "Write the store" --accept "WAL is on" --dep '#1'
tomte task show '#2'            # or the task id; --json for the exact spec
tomte task rm '#2' --reason "superseded"   # tombstone; refs are never deleted
tomte why '#2'                  # why the task's latest intent is in its state
tomte capsule '#2'              # the intent's replay capsule, as JSON
tomte tasks reindex             # rebuild task specs from the refs
tomte backup ./tomte-backup     # database + bundle of refs/tomte/*
tomte restore ./tomte-backup    # into an empty state home and repository
```

The storage layout and crash recovery are described in
[docs/spec/store.md](docs/spec/store.md); what is recorded, redacted and
capped is in [docs/spec/recording.md](docs/spec/recording.md). Raw prompts
and terminal output are not recorded.

## Host requirements

`tomted` runs each agent Launch in its own sandbox and refuses to start one
unless the host has all of:

- Linux with Landlock ABI 6 or later (Linux 6.12+), which scopes abstract
  unix sockets and signals to the Launch
- unprivileged user namespaces and `bwrap` (bubblewrap)
- a systemd user manager (`systemd-run --user --scope`)
- util-linux `setsid` and `git`

`tomted serve --home <home> --repo <repo>` runs the daemon. Attach to a
running Launch's terminal with `tomte attach <launch-id> --state-dir <home>`;
`Ctrl-]` detaches without stopping it. `tomte stop <launch-id>` (or `--all`)
fences the Launch's broker token and stops its scope without touching the
state database, and reports what was fenced, what stopped, and which
external outcomes are still unknown. If `tomted` itself is dead, `tomte stop`
prints the exact `systemctl --user stop` command for the Launch's scope.

With `--remote <url> --forge-repo <owner/name>` (and optionally
`--base-branch`, `--forge-api`, `--forge-token-file`, and the candidate rules
`--forbid-path`, `--max-changed-files`, `--max-diff-bytes`), `tomted serve`
also runs the trusted Git broker: a Launch submits a commit id over its
broker socket, and the daemon imports exactly that object into its own bare
repository, checks it against the rules, pushes it to the new branch
`tomte/<launch-id>` and opens a PR against the base branch. A token is only
sent over HTTPS. The Launch never holds forge or SSH credentials, and none of its Git
config, hooks or filters ever runs. See [docs/spec/broker.md](docs/spec/broker.md).

## License

Licensed under the MIT License. See [LICENSE](LICENSE).
