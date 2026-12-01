# S1 Fencing, Broker Sockets, Independent Stop and Launch Restart

Implements [ADR-0002](../adr/0002-launch-and-stop-boundary.md) §1 (durable
registration, restart probing) and §4 (linearized fencing, independent stop)
for S1-08. Code: `crates/tomted/src/` (`fence.rs`, `broker.rs`,
`supervisor.rs`, `reconcile.rs`, `daemon.rs`, `control.rs`,
`store/launches.rs`) and `crates/tomte/src/stop.rs`. Acceptance tests:
`crates/tomted/tests/tier1/` (Scenario 5 socket and token half in
`main.rs`, Scenario 10 in `fencing.rs`, Scenarios 8 and 11 in `restart.rs`).

## Fence table

`tomted::fence::FenceTable` holds, behind one mutex, the core
`FenceTable` rule (§2 of [state-machines.md](state-machines.md)), each
Launch's broker token, and the dispatches that crossed the ordering point and
have no authoritative outcome yet. The mutex is never held across I/O.

| Operation | Rule |
|---|---|
| `issue_token(launch, gen)` | 32 bytes from `getrandom`, bound to `(launch, gen)`; replaces any earlier token. Admits nothing until authorized. Compared only in constant time (`constant_time_eq_32`); the token type has no `PartialEq` |
| `authorize` / `fence` | The Launch machine's `Authorize(gen)` / `Revoke(gen)` effects. `fence` returns the listed calls: their outcomes are unknown |
| `check(launch, token)` | Early gate a broker runs before pre-dispatch work |
| `cross(launch, token, op)` | **The ordering point.** Checks the token and the rule and lists the call as `Dispatching` in one critical section |
| `Crossed::settled()` | The dispatcher knows the outcome (applied, or rejected before any effect): the call is unlisted |
| ticket dropped unsettled | Timeout, lost response, ambiguous error: the call stays listed as `OutcomeUnknown` |
| `settle(launch, op)` | An authoritative observer settled an `OutcomeUnknown` call: it is unlisted |

Refusals: `not-authorized` (no token or authorization from this daemon),
`fenced`, `stale-generation`, `bad-token` (another Launch's token, a token
replaced, or garbage). A fenced or unauthorized Launch reports its fence
state whatever token is presented.

Tokens exist only in memory and in the Launch's own token file. Every daemon
start builds an empty table, so a pre-restart token is never accepted.
Owner reauthorization of a live scope is not implemented in S1-08
([parking.md](../parking.md)); a scope found live after a restart can only be
stopped, by the owner or at the reauthorization deadline.

## Broker socket

`prepare` mints the token, writes it to `<launch>/sock/token` (`0600`) and
binds `<launch>/sock/broker.sock` (`0600`). The sandbox mounts only that
directory, read-only (`--ro-bind` and a read-only Landlock rule), at
`/run/tomte`: a Launch reaches no other Launch's socket or token, and can
connect to its own socket but cannot create, replace, rename, unlink or
chmod anything there. One call is one line, `<token-hex> <op-id> <verb>`,
answered `ok <detail>`, `refused <reason>`, `error <detail>` or `unknown
<detail>`:

1. `check` (refuse early);
2. `Dispatcher::serve`, which does the pre-dispatch work (validation,
   journaling, which may wait on SQLite) and then, immediately before
   **each** external effect, crosses the ordering point through its
   `Gate`: `cross` checks the token and the rule again and lists the effect
   under its own op id. Refused there, nothing is dispatched (fence wins);
   admitted, the effect runs (dispatch wins; a fence now reports it
   unknown). Only the `Crossed` ticket lets an effect run. The last
   durable write before an effect (the intent's `Crossing`) is made
   *before* `cross`, and the effect starts right after it: nothing that
   can wait on SQLite sits between the gate and the effect, so a stop
   that lands during any journal wait refuses the effect. An authoritative
   outcome settles the ticket; a timeout or lost answer drops it, leaving
   the effect `OutcomeUnknown` until `settle`.

One call can carry several effects, each crossing separately: a submission
pushes, then creates a PR, so a fence between the two refuses the PR even
though the push went out. The Git and forge broker
([broker.md](broker.md)) is the daemon's `Dispatcher` when `tomted serve`
runs with `--remote`; without it, `NoBrokerOps` answers every call `error`
before any ordering point.

Broker threads run in the daemon, outside the Launch's cgroup, so each
socket serves at most 4 connections at once; the acceptor answers further
ones `refused busy` and closes them without a thread. A socket is retired
(unbound and its file removed) as soon as its Launch is fenced or terminal.

## Independent stop

Each Launch's scope unit is `tomte-launch-<id>-<home>.scope`, where
`<home>` is 16 hex digits of an FNV-1a hash of the canonical state home, so
two daemons on one host never share or stop each other's units. The unit is
recorded at registration. After a restart a recorded unit is used only if it
is exactly this home's name for the Launch; any other (a database restored
from another home) is historical: the Launch is not adopted, and the unit is
never probed or stopped.

`Supervisor::stop` runs from any thread, using memory and `systemctl` only:

1. apply `StopRequested`; its `Revoke` fences under the Launch's lock and
   takes the snapshot of listed calls, before any scope I/O. A state whose
   stop has no `Revoke` (`Preparing`, `Reaping`, terminal) is fenced
   unconditionally instead, also before any scope I/O. The broker socket is
   retired;
2. `systemctl --user stop <unit>` (SIGTERM, 10 s, SIGKILL), repeated until
   the unit is gone **and** the launcher is quiescent. A Launch is in the
   stop registry from durable registration on, before its launcher starts;
   the launcher starts only while the Launch is still `Preparing`, under the
   same lock. Quiescent means the launcher this daemon spawned has exited
   (pidfd, `WNOWAIT`) and nothing holds the Launch's launcher lock (below).
   A launcher still running with no unit yet is SIGKILLed through its pidfd,
   so no scope can appear after the report;
3. add calls that ended ambiguously meanwhile to the snapshot.

The report lists, separately: `fenced` (the table holds `Fenced`), `scope`
(`reaped`; `already-gone` only when neither a unit nor a running launcher
existed; `unconfirmed`), and `outcomes_unknown` (op ids of calls that crossed
before the fence without an authoritative outcome). The applied events are
queued for the journal and never awaited.

The supervisor tracks each launcher as `NotSpawned → Running(pidfd) →
Exited`; the pidfd is closed as soon as the exit is seen or the launcher
reaped, so finished Launches keep no descriptor in a long-running daemon.
Before spawning, the supervisor creates `<launch>/launcher.lock` (outside
the sandbox mounts), takes an exclusive `flock` on it and hands that open
file to the launcher, closing its own copy (as S1-05 does for Git
children). The lock stays held by `setsid`, `systemd-run` and `bwrap` until
the sandbox closes inherited descriptors, by which time the unit exists, and
it survives a daemon restart.

`tomted serve` binds `<home>/control/stop.sock` before anything else a
Launch could have touched, adopts the restarted Launches (memory only), then
starts the stop loop, so `stop-all` never misses an adopted Launch. The loop serves one request
at a time on its own thread (5 s read and write timeouts per client), with
no thread per request: `stop <id>`, `stop-all`, `status`. `tomte stop <id>`
or `tomte stop --all` reads the typed answer (`control::StopAnswer`), prints
the three parts and exits non-zero unless every Launch is fenced with scope
`reaped` or `already-gone`, and, for `stop <id>`, exactly one report for
that id came back. When `tomted` cannot be reached, `tomte stop` prints the
exact unit to stop with `systemctl --user stop`.

## Journal and registration

Each applied Launch event is sent, under the Launch's lock, to one channel;
a single writer thread owns the engine and appends them in that order. A
write SQLite refuses for a passing reason (busy writer, full disk) is
retried every 500 ms; one the core refuses is dropped and logged. Events
still queued when the daemon dies are lost; restart reconciliation is built
for that (below).

Registration is the exception: `spawn` sends it and waits up to 10 s for it
to commit, and spawns nothing if it does not. Tables `launches` (registration,
manifest command line as JSON, derived `state`/`terminal`) and
`launch_events` (schema version 2; see [store.md](store.md)) are replayed
through `Launch::apply`, like intents.

## Restart

At startup every non-terminal Launch receives `DaemonRestarted`, durably,
and is adopted with no token. Restart never binds, removes or changes a
broker socket: a recovered Launch can never dispatch again, and an owner
stop needs no broker. A `Failed(ReapUnconfirmed)`
Launch, including one a crash during `Reaping` just produced, is adopted
too, with no broker socket and no reconciler, so `tomte stop` can still reach
its scope. One reconciler thread per Launch then probes the scope by its
deterministic name, every 250 ms:

| Probe result | Event | Outcome |
|---|---|---|
| `ActiveState=active` | `ScopeConfirmedLive` | `AwaitingReauthorization`: old token denied; fenced and stopped at the reauthorization deadline (30 s) as `Failed(NotReauthorized)`, or by an owner stop |
| unit not loaded, launcher lock free | `ScopeConfirmedGone` | `Failed(Crash)` if it was `Preparing`; `ExitedReportPending(ScopeGone)` and fenced if it was `Running` |
| anything else, `systemctl` failing, or unit not loaded while a launcher from before the restart still holds the launcher lock | none, probe again | stays `Unreachable`, nothing signalled; at the probe deadline (30 s) `Failed(ReapUnconfirmed)` with a `ScopeUnconfirmed` incident |

No PID is ever adopted or signalled; only the deterministic unit is probed
or stopped. `tomted serve --scope-probe-deadline-ms` and
`--reauthorization-deadline-ms` override the deadlines.

Resource permits survive the restart. Every stored permit not yet `gone`
awaits its probe, and until each one is confirmed live or gone `tomted`
refuses every new Launch, with or without resources. A scope confirmed live
keeps its permit, as does a `Failed(ReapUnconfirmed)` scope. Only a
confirmed reap or absence releases a permit, never a deadline. The owner
socket's `start` request takes an optional `"resources": ["heavy",
"browser"]`, reserved with the registration.

## Limits

- The daemon holds each Launch's PTY master. When `tomted` dies the terminal
  hangs up, so a Launch that does not ignore SIGHUP dies with it and is then
  found gone.
- Generations above `i64::MAX` are refused at `prepare` and at registration,
  never clamped.
- A `Failed(ReapUnconfirmed)` Launch stays in the stop registry after a
  restart even once a stop confirmed its scope gone; a repeated stop reports
  `already-gone`.
- A stop recorded only in memory is never replayed: after a restart the
  Launch reconciles from its scope, as above.
- `--tool name=path` overrides a host tool; the acceptance tests use it to
  pause a spawn and to hide a scope from the probe.
