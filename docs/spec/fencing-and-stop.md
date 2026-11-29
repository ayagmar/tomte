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
have not finished. The mutex is never held across I/O.

| Operation | Rule |
|---|---|
| `issue_token(launch, gen)` | 32 bytes from `getrandom`, bound to `(launch, gen)`; replaces any earlier token. Admits nothing until authorized |
| `authorize` / `fence` | The Launch machine's `Authorize(gen)` / `Revoke(gen)` effects. `fence` returns the calls still in flight: their outcomes are unknown |
| `check(launch, token)` | Early gate a broker runs before pre-dispatch work |
| `cross(launch, token, op)` | **The ordering point.** Checks the token and the rule and records the call in flight in one critical section; the returned ticket removes it when dropped |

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
binds `<launch>/sock/broker.sock` (`0600`). The sandbox binds only that
directory, at `/run/tomte`, so a Launch reaches no other Launch's socket or
token. One call is one line, `<token-hex> <op-id> <verb>`, answered `ok
<detail>`, `refused <reason>` or `error <detail>`:

1. `check` (refuse early);
2. `Dispatcher::prepare`: pre-dispatch work, such as journaling, that may
   wait on SQLite;
3. `cross`: the ordering point. Refused here, `Dispatcher::refused` runs and
   nothing is dispatched (fence wins);
4. `Dispatcher::dispatch`: the external call (dispatch wins; a fence now
   leaves it in flight and the stop reports it unknown).

S1-08 ships no broker operation (`NoBrokerOps` answers `error` at step 2);
S1-09 plugs the Git and forge broker in as the `Dispatcher`. A broker socket
is served while its Launch is non-terminal.

## Independent stop

`Supervisor::stop` runs from any thread, using memory and `systemctl` only:

1. apply `StopRequested` (its `Revoke` fences under the Launch's lock);
2. fence again unconditionally, which also covers states whose stop has no
   `Revoke`, and take the calls still in flight;
3. `systemctl --user stop tomte-launch-<id>.scope` (SIGTERM, 10 s, SIGKILL)
   and confirm the unit gone within 15 s.

The report lists, separately: `fenced` (the table holds `Fenced`), `scope`
(`reaped`, `already-gone` or `unconfirmed`), and `outcomes_unknown` (op ids of
calls that crossed before the fence and had not finished). The applied
events are queued for the journal and never awaited.

`tomted serve` serves the stop path on `<home>/control/stop.sock` on its own
thread (`stop <id>`, `stop-all`, `status`); `tomte stop <id>` or `tomte stop
--all` prints the three parts and exits non-zero unless every Launch is
fenced and its scope confirmed gone. With `tomted` dead, `systemctl --user
stop tomte-launch-<id>.scope` stops a scope directly.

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
and is adopted with no token; its broker socket is rebound and refuses
everything. One reconciler thread per Launch then probes the scope by its
deterministic name, every 250 ms:

| Probe result | Event | Outcome |
|---|---|---|
| `ActiveState=active` | `ScopeConfirmedLive` | `AwaitingReauthorization`: old token denied; fenced and stopped at the reauthorization deadline (30 s) as `Failed(NotReauthorized)`, or by an owner stop |
| unit not loaded | `ScopeConfirmedGone` | `Failed(Crash)` if it was `Preparing`; `ExitedReportPending(ScopeGone)` and fenced if it was `Running` |
| anything else, or `systemctl` failing | none, probe again | stays `Unreachable`, nothing signalled; at the probe deadline (30 s) `Failed(ReapUnconfirmed)` with a `ScopeUnconfirmed` incident |

No PID is ever adopted or signalled; only the deterministic unit is probed
or stopped. `tomted serve --scope-probe-deadline-ms` and
`--reauthorization-deadline-ms` override the deadlines.

## Limits

- The daemon holds each Launch's PTY master. When `tomted` dies the terminal
  hangs up, so a Launch that does not ignore SIGHUP dies with it and is then
  found gone.
- A stop recorded only in memory is never replayed: after a restart the
  Launch reconciles from its scope, as above.
- `--tool name=path` overrides a host tool; the acceptance tests use it to
  pause a spawn and to hide a scope from the probe.
