# ADR-0002: Registered Launch Boundary, Cross-Launch Isolation, Brokered Git, and Linearized Fencing

- **Status:** Accepted (S1 Day-0, post `sol 6.2` + `astra 6.2` challenge)
- **Date:** 2026-11-26
- **Scope:** S1 Linux process isolation, cross-launch boundary, trusted Git broker, linearized generation fencing, and independent supervisor stop.

## Context

Coding agents run untrusted code, compilers, and tests. Two distinct security boundaries matter in S1:
1. **Launch vs Host/Owner/Daemon:** An agent must not read `~/.ssh`, `~/.config/gh`, owner `$HOME`, `_tomte` DB/tokens, or execute arbitrary Git hooks/config under the daemon's privileges.
2. **Launch A vs Launch B:** Concurrent launches must not read or tamper with each other's worktrees, sockets, IPC, or processes.

Honest posture: **trusted-machine automation with per-launch OS isolation** (not a multi-tenant kernel-exploit sandbox; containers/microVMs are `PARK (S2+)`).

## Decision

### 1. Registered Launch Is the Only Spawn Path
- Every agent or helper process (`builder`, `reviewer`, `planner`, `investigator`, `verifier`) is spawned exclusively by `tomted`'s Launch supervisor. No name-prefix discovery or unmanaged background processes.
- **Crash-safe registration ordering:** Before untrusted execution begins, `tomted` persists `(launch_id, attempt_id, generation, deterministic_scope_name, isolation_manifest)` in SQLite (`Preparing`). Only after durable registration does the supervisor spawn the scope (`tomte-launch-<launch_id>-<state-home-hash>.scope`, unique per state home on the host). On restart, registered-but-unacknowledged launches are probed strictly by their deterministic scope name — never adopting an unidentified PID.
- Launch lifecycle separates **`process_exited`**, **`report_available`**, and **`report_consumed`**, and requires capability revocation + scope reaping on **normal exit** as well as forced stop.

### 2. Fail-Closed Isolation Manifest (Linux Tier 1)
Before spawning, `tomted` probes host capabilities (Landlock ABI, unprivileged user namespaces / `bwrap`, `systemd` transient scopes) and fails closed if any required capability is missing.

| Dimension | S1 Tier-1 Enforcement Mechanism |
|---|---|
| **Daemon vs Launch identity** | `tomted` runs with `0600` private state (`_tomte` service user or dedicated daemon home). Launches run under `bwrap --unshare-user --unshare-pid --unshare-ipc --unshare-uts` inside a per-launch `systemd-run --scope` (CPU, RAM, PIDs, IO caps) with a clean environment and **all inherited FDs closed** (`close_range` / `O_CLOEXEC`) except PTY stdio and the Launch's private broker socket FD. |
| **Filesystem reads & writes** | `bwrap` builds a fresh minimal mount namespace: read-only system toolchain (`/usr`, `/lib`, `/etc/ssl`, `/etc/resolv.conf`) + Launch's own **private standalone Git clone / workspace** (RW) + Launch's private `/tmp` and runtime cache (RW). Owner `$HOME`, `~/.ssh`, `~/.config/gh`, `_tomte` state/DB, owner stop/attach/systemd sockets, and **all sibling Launches' directories** are **never mounted** into the namespace. Landlock reinforces read/write roots inside the namespace. |
| **Private Git metadata (no shared `.git`)** | Each Launch gets its own private Git directory inside its mounted workspace (cloned from the daemon's local repo) — **never** a linked worktree pointing into a shared daemon `.git/` control directory. |
| **Socket boundary** | Each Launch receives a dedicated Unix socket bind-mounted into its private mount namespace (`--bind <launch-sock-dir> /run/tomte`) carrying only its revocable launch-scoped token. Launch A's mount namespace literally has no path to Launch B's socket or owner control sockets. |
| **Credentials** | Model API/CLI auth is injected explicitly into the Launch environment/mount; **zero GitHub/Linear/SSH credentials exist inside any Launch**. |
| **Network policy (Honest S1 Disclosure)** | In S1, outbound network access is **permitted and disclosed** (`tomte init` states which hosted LLM providers receive source/prompts); destination-level egress filtering is **not** enforced in S1 (`PARK (S2+)` egress proxy). Secret isolation (no forge/SSH keys in Launch) is enforced; source confidentiality against a malicious model/prompt exfiltrating over HTTPS is explicitly out of scope for Tier 1. |

### 3. Daemon-Brokered Git & Forge Writes (Trusted Context + Immutable OID)
- **Trusted daemon-owned Git repository:** The broker operates exclusively inside a **daemon-owned, trusted bare repository** (never executing Git commands with `cwd` or `GIT_DIR` inside the Launch's workspace) with a scrubbed environment (`env_clear` + `PATH`, `HOME=/nonexistent`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, trusted daemon `config`).
- **Validation & TOCTOU-free forwarding:**
  1. Launch requests submission of a specific `candidate_oid` over its broker socket.
  2. Broker fetches raw pack objects for `candidate_oid` into the daemon's trusted bare repo (using `git upload-pack` / object transfer with hooks & filters disabled in the daemon's trusted repo config).
  3. Broker validates **that exact immutable `candidate_oid`**: diff against the trusted `target_base_oid` (protected-path rules, size limits), branch name chosen solely by daemon policy.
  4. Broker journals a **remote branch push `Intent`** (`expected_remote_old_oid`, `candidate_oid`), pushes **that exact `candidate_oid`** (never re-reading a mutable Launch ref), settles the push `Intent`, then journals a **PR creation `Intent`** (`repo`, `head_branch`, `candidate_oid`, `base_branch`, `op_id`) and calls GitHub.

### 4. Linearized Generation Fencing & Independent Stop Supervisor
- **Single atomic ordering point:** `tomted` maintains an in-memory `FenceTable` (atomic per-launch `generation` state) shared directly by the **Stop Supervisor** and the **Broker Dispatch Gate** (checked immediately before spawning a Git push or Forge HTTP call, *after* any SQLite wait):
  - **Fence wins:** If `generation` is fenced at the ordering point, external dispatch is **refused immediately**.
  - **Dispatch wins:** If an external call already crossed the ordering point before fencing, stop still revokes future dispatch and reaps the local scope, while the in-flight `Intent` stays `Executing`/`OutcomeUnknown` for independent reconciliation. Stop reports separately: **(a) fenced**, **(b) scope reaped**, and **(c) external outcomes still unknown**.
- **Restart safety after memory-only stop:** On every `tomted` startup, **all prior Launch broker tokens are denied by default** (`FenceTable` starts empty/closed). A Launch token from before a restart is never accepted unless startup explicitly verifies the Launch is still authorized and live — so a stop performed while SQLite was full/wedged can never be undone by a restart.
- **Independent Stop Control Path:** The Stop Supervisor listens on a dedicated owner-only Unix control socket on its own Tokio runtime/thread with zero dependency on the SQLite writer thread or disk writes. Availability boundary: works while the `tomted` supervisor process itself is alive (or via `systemctl --user stop tomte-launch-<id>-<state-home-hash>.scope`, which `tomte stop` prints, if `tomted` is dead).

## Consequences
- **Positive:** Real cross-launch isolation (mount + PID + IPC + user namespaces + private Git dir + private socket), TOCTOU-free trusted Git broker, linearized fencing that survives DB lockups and restarts.
- **Negative:** Slightly higher disk cost per Launch (private clone with `--reference` or hardlinked objects instead of shared `.git` worktree); network egress filtering deferred to S2+.
