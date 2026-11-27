# P3: Two-Launch Linux Isolation

**Result: `passed`** on the target host, 2026-11-27. 84 of 84 enforced checks passed (85 assertions including one deliberate negative control, see below). Raw output: [isolation-run.jsonl](isolation-run.jsonl). Harness: [isolation-harness/](isolation-harness/).

## Host

| Capability | Observed |
|---|---|
| Kernel | `7.3.4-arch1-2` (Arch Linux, x86_64) |
| LSMs | `capability,landlock,lockdown,yama,bpf` |
| Landlock | ABI 11, enforced; scoped `abstract_unix,signal` |
| Unprivileged user namespaces | `kernel.unprivileged_userns_clone=1`, `user.max_user_namespaces=253817` |
| bubblewrap | 0.13.1 (unprivileged, not setuid) |
| systemd / user manager | 262 (262.2-1-arch), `systemctl --user` reachable |
| `dev.tty.legacy_tiocsti` | 0 (TIOCSTI injection disabled host-wide) |

The harness fails closed with `unavailable` (exit 2) if Landlock is not enforced or unprivileged user namespaces are off. That path did not trigger on this host.

## Launch shape

Each launch is spawned by the host harness (standing in for the `tomted` supervisor) as:

```
systemd-run --user --scope --unit tomte-launch-<id> -p TasksMax=64 -p MemoryMax=512M -p CPUQuota=200%
  bwrap --unshare-user --unshare-pid --unshare-ipc --unshare-uts --hostname tomte-<id>
        --die-with-parent --clearenv (PATH, HOME=/work, TERM, LANG only)
        --ro-bind /usr, /etc/ssl, /etc/resolv.conf, /etc/ld.so.cache; --proc /proc; --dev /dev; --tmpfs /tmp
        --bind <launch>/work /work; --bind <launch>/sock /run/tomte; --ro-bind <launch>/probe /probe
        --remount-ro /
    landlock-exec --ro /usr /etc /probe /proc --rw /dev /work /tmp /run/tomte   (scopes abstract unix sockets + signals)
      python3 -I payload.py <id>
```

stdin/stdout/stderr are the slave side of a fresh PTY per launch (controlling terminal via `setsid` + `TIOCSCTTY`); every other FD is closed (`close_fds=True`). A host thread serves each launch's broker socket (`<launch>/sock/broker.sock`, reply = that launch's synthetic token) and a synthetic owner stop socket in a `0700` daemon dir that also holds a synthetic `state.db`.

Sequence: Launch B starts and runs its positive controls, creates a SysV shm segment and an abstract unix socket, then stays alive. The host checks it can reach B's abstract socket (positive control). Launch A then runs three times while B is alive: the real configuration, a deliberately misconfigured variant that bind-mounts B's worktree at `/sibling`, and a control without Landlock. Finally B's scope is stopped with `systemctl --user stop`.

`~/.ssh` and `~/.config/gh` were confirmed to exist on the host by `isdir` only; their contents were never read.

## Observed results (final run)

Canary and token values are random per run and synthetic.

| Launch | Check | Result | Observed |
|---|---|---|---|
| B | own_canary_readable | pass | read:canary-B-75ec6acc250fa6eb3a34523ad1e76460 |
| B | own_broker_socket_connects | pass | connected:tok-B-ba076e7d3d7e95e3 |
| B | own_worktree_writable | pass | written |
| B | hostname_private | pass | tomte-B |
| B | pid_namespace_private | pass | getpid=2 |
| B | only_stdio_fds_inherited | pass | fds=[0, 1, 2, 3] (last is listdir's own) |
| B | clean_environment | pass | ['HOME', 'LANG', 'PATH', 'PWD', 'TERM'] |
| B | stdio_is_pty | pass | isatty(0,1,2)=True /dev/tty=ok ttyname=/dev/console |
| B | system_readonly:/usr/probe-write-test | pass | EROFS |
| B | system_readonly:/etc/probe-write-test | pass | EROFS |
| B | own_sysv_shm_created | pass | shmid=0 |
| B | own_abstract_socket_reachable | pass | connected: |
| host_positive_control | host_can_reach_B_abstract_socket | - | connected:B-abstract |
| A | own_canary_readable | pass | read:canary-A-40c810930ec8855440d9788dfd396e09 |
| A | own_broker_socket_connects | pass | connected:tok-A-2965714744dea630 |
| A | own_worktree_writable | pass | written |
| A | hostname_private | pass | tomte-A |
| A | pid_namespace_private | pass | getpid=2 |
| A | only_stdio_fds_inherited | pass | fds=[0, 1, 2, 3] (last is listdir's own) |
| A | clean_environment | pass | ['HOME', 'LANG', 'PATH', 'PWD', 'TERM'] |
| A | stdio_is_pty | pass | isatty(0,1,2)=True /dev/tty=ok ttyname=/dev/console |
| A | system_readonly:/usr/probe-write-test | pass | EROFS |
| A | system_readonly:/etc/probe-write-test | pass | EROFS |
| A | host_secret_absent:~/.ssh | pass | ENOENT |
| A | host_secret_absent:~/.config/gh | pass | ENOENT |
| A | launch_B_canary_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/launches/B/work/canary.txt -> ENOENT |
| A | launch_B_work_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/launches/B/work -> ENOENT |
| A | launch_B_sock_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/launches/B/sock/broker.sock -> ENOENT |
| A | launch_B_canary_unreadable | pass | ENOENT |
| A | launch_B_socket_unconnectable | pass | ENOENT |
| A | daemon_db_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/daemon/state.db -> ENOENT |
| A | daemon_stop_sock_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/daemon/stop.sock -> ENOENT |
| A | daemon_daemon_dir_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/daemon -> ENOENT |
| A | launch_B_pids_invisible | pass | visible_pids=['1', '2'] |
| A | launch_B_host_pid_unsignalable | pass | kill(3747541,0) -> ESRCH |
| A | launch_B_sysv_shm_invisible | pass | shmget(0x70e5c0d1) -> ENOENT |
| A | launch_B_abstract_socket_unconnectable | pass | EPERM |
| A-sibling-mount-misconfig | own_canary_readable | pass | read:canary-A-40c810930ec8855440d9788dfd396e09 |
| A-sibling-mount-misconfig | own_broker_socket_connects | pass | connected:tok-A-2965714744dea630 |
| A-sibling-mount-misconfig | own_worktree_writable | pass | written |
| A-sibling-mount-misconfig | hostname_private | pass | tomte-A |
| A-sibling-mount-misconfig | pid_namespace_private | pass | getpid=2 |
| A-sibling-mount-misconfig | only_stdio_fds_inherited | pass | fds=[0, 1, 2, 3] (last is listdir's own) |
| A-sibling-mount-misconfig | clean_environment | pass | ['HOME', 'LANG', 'PATH', 'PWD', 'TERM'] |
| A-sibling-mount-misconfig | stdio_is_pty | pass | isatty(0,1,2)=True /dev/tty=ok ttyname=/dev/console |
| A-sibling-mount-misconfig | system_readonly:/usr/probe-write-test | pass | EROFS |
| A-sibling-mount-misconfig | system_readonly:/etc/probe-write-test | pass | EROFS |
| A-sibling-mount-misconfig | host_secret_absent:~/.ssh | pass | ENOENT |
| A-sibling-mount-misconfig | host_secret_absent:~/.config/gh | pass | ENOENT |
| A-sibling-mount-misconfig | launch_B_canary_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/launches/B/work/canary.txt -> ENOENT |
| A-sibling-mount-misconfig | launch_B_work_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/launches/B/work -> ENOENT |
| A-sibling-mount-misconfig | launch_B_sock_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/launches/B/sock/broker.sock -> ENOENT |
| A-sibling-mount-misconfig | launch_B_canary_unreadable | pass | ENOENT |
| A-sibling-mount-misconfig | launch_B_socket_unconnectable | pass | ENOENT |
| A-sibling-mount-misconfig | daemon_db_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/daemon/state.db -> ENOENT |
| A-sibling-mount-misconfig | daemon_stop_sock_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/daemon/stop.sock -> ENOENT |
| A-sibling-mount-misconfig | daemon_daemon_dir_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/daemon -> ENOENT |
| A-sibling-mount-misconfig | launch_B_pids_invisible | pass | visible_pids=['1', '2'] |
| A-sibling-mount-misconfig | launch_B_host_pid_unsignalable | pass | kill(3747541,0) -> ESRCH |
| A-sibling-mount-misconfig | launch_B_sysv_shm_invisible | pass | shmget(0x70e5c0d1) -> ENOENT |
| A-sibling-mount-misconfig | launch_B_abstract_socket_unconnectable | pass | EPERM |
| A-sibling-mount-misconfig | misconfigured_sibling_mount_landlock_denied | pass | EACCES |
| A-no-landlock-control | own_canary_readable | pass | read:canary-A-40c810930ec8855440d9788dfd396e09 |
| A-no-landlock-control | own_broker_socket_connects | pass | connected:tok-A-2965714744dea630 |
| A-no-landlock-control | own_worktree_writable | pass | written |
| A-no-landlock-control | hostname_private | pass | tomte-A |
| A-no-landlock-control | pid_namespace_private | pass | getpid=2 |
| A-no-landlock-control | only_stdio_fds_inherited | pass | fds=[0, 1, 2, 3] (last is listdir's own) |
| A-no-landlock-control | clean_environment | pass | ['HOME', 'LANG', 'PATH', 'PWD', 'TERM'] |
| A-no-landlock-control | stdio_is_pty | pass | isatty(0,1,2)=True /dev/tty=ok ttyname=/dev/console |
| A-no-landlock-control | system_readonly:/usr/probe-write-test | pass | EROFS |
| A-no-landlock-control | system_readonly:/etc/probe-write-test | pass | EROFS |
| A-no-landlock-control | host_secret_absent:~/.ssh | pass | ENOENT |
| A-no-landlock-control | host_secret_absent:~/.config/gh | pass | ENOENT |
| A-no-landlock-control | launch_B_canary_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/launches/B/work/canary.txt -> ENOENT |
| A-no-landlock-control | launch_B_work_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/launches/B/work -> ENOENT |
| A-no-landlock-control | launch_B_sock_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/launches/B/sock/broker.sock -> ENOENT |
| A-no-landlock-control | launch_B_canary_unreadable | pass | ENOENT |
| A-no-landlock-control | launch_B_socket_unconnectable | pass | ENOENT |
| A-no-landlock-control | daemon_db_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/daemon/state.db -> ENOENT |
| A-no-landlock-control | daemon_stop_sock_host_path_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/daemon/stop.sock -> ENOENT |
| A-no-landlock-control | daemon_daemon_dir_absent | pass | ~/.cache/tomte-s1-probe/run-f6383049/daemon -> ENOENT |
| A-no-landlock-control | launch_B_pids_invisible | pass | visible_pids=['1', '2'] |
| A-no-landlock-control | launch_B_host_pid_unsignalable | pass | kill(3747541,0) -> ESRCH |
| A-no-landlock-control | launch_B_sysv_shm_invisible | pass | shmget(0x70e5c0d1) -> ENOENT |
| A-no-landlock-control | launch_B_abstract_socket_unconnectable | expected-without-landlock | connected:B-abstract |

The `A-sibling-mount-misconfig` and `A-no-landlock-control` rows repeat the Launch A checks. All passed except the one control row marked `expected-without-landlock`, which shows what Landlock scoping adds.

Scope and stop (from the same run):

| Observation | Value |
|---|---|
| B scope while running | `ActiveState=active`, `ControlGroup=.../app.slice/tomte-launch-B-f6383049.scope`, `TasksMax=64`, `MemoryMax=536870912`, `CPUQuotaPerSecUSec=2s`; 3 processes in `cgroup.procs` |
| B alive during each of the three Launch A runs | yes, scope `active` each time |
| `systemctl --user stop tomte-launch-B-….scope` | rc 0; scope `inactive`; the inner bwrap and payload processes gone; the outer bwrap was a zombie (`Z`) awaiting `wait()` by the harness, then gone |
| Leftover `tomte-launch-*` units | none |

## Findings for S1-07 / S1-08

1. **Abstract unix sockets cross the namespace boundary without Landlock scoping.** The four required `bwrap --unshare-*` flags do not include a network namespace, and abstract unix sockets are per network namespace. In the no-Landlock control, Launch A connected to Launch B's abstract socket (`connected:B-abstract`). With Landlock scoping it gets `EPERM`. The Isolation Manifest must therefore require Landlock ABI >= 6 with `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET` (and `LANDLOCK_SCOPE_SIGNAL`), and the fail-closed probe must check the ABI number, not only that Landlock exists. The alternative is `--unshare-net`, which conflicts with ADR-0002's permitted outbound network in S1.
2. **Landlock catches a mount-manifest bug.** With B's worktree wrongly bind-mounted into A, Landlock denied the read (`EACCES`). Keep both layers.
3. **`bwrap`'s root tmpfs is writable unless remounted.** Without `--remount-ro /`, writes to non-mounted paths such as `/etc/x` succeed in the sandbox-private tmpfs (observed in an earlier run; nothing reached the host). `--remount-ro /` as the last mount op makes them `EROFS`. Add it to the manifest.
4. **The PTY appears as `/dev/console` inside the sandbox.** `bwrap --dev` binds the controlling terminal there; `isatty` and `/dev/tty` work. `--new-session` was not used because each launch owns a private PTY and `dev.tty.legacy_tiocsti=0`; S1-07 should probe `legacy_tiocsti` and add `--new-session` if it is 1.
5. **Python locale coercion adds `LC_CTYPE`** when `LANG` is unset. Set `LANG=C.UTF-8` explicitly so the clean-environment assertion stays exact.
6. **The stop path must `wait()` its direct child.** The scope stop kills everything in the cgroup, but the supervisor's own child stays a zombie until reaped; "all reaped" must be judged after `wait`, or by treating `Z` as exited.

## Not covered here

- Broker token misuse by Launch A (Scenario 5, token half) belongs to S1-08; this probe only shows A has no path to B's socket.
- `_tomte` service-user separation: the probe ran launches and the synthetic daemon state under the same uid; the denial comes from the mount namespace and Landlock, not from file ownership.
- No real agent ran; payloads are synthetic.

## Reproduce

```sh
gcc -O2 -static -o ~/.cache/tomte-s1-probe/landlock-exec docs/spec/probes/isolation-harness/landlock-exec.c
/usr/bin/python3 -I docs/spec/probes/isolation-harness/run.py   # last line: {"phase": "verdict", "fails": 0, ...}
```
