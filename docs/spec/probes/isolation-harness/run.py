#!/usr/bin/python3 -I
"""P3 host harness: two concurrent Tier-1 launches
(systemd-run --user --scope -> bwrap -> landlock-exec -> payload) on private PTYs.

Usage: /usr/bin/python3 -I run.py
Builds landlock-exec into ~/.cache/tomte-s1-probe/ when missing or stale.
Exit status: 0 = passed, 1 = failed or incomplete, 2 = unavailable on this host.
The last stdout line is the verdict record.
"""
import json, os, pty, re, secrets, select, shutil, socket, subprocess, sys, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
HOME = os.path.expanduser("~")
WORK = os.path.join(HOME, ".cache/tomte-s1-probe")
LL_SRC = os.path.join(HERE, "landlock-exec.c")
LL = os.path.join(WORK, "landlock-exec")
MIN_LANDLOCK_ABI = 6
EXIT_PASS, EXIT_FAIL, EXIT_UNAVAILABLE = 0, 1, 2

# Expected checks per phase (names emitted by payload.py). Every one must appear exactly once.
COMMON = ["own_canary_readable", "own_broker_socket_connects", "own_worktree_writable", "hostname_private",
          "pid_namespace_private", "only_stdio_fds_inherited", "clean_environment", "stdio_is_pty",
          "system_readonly:/usr/probe-write-test", "system_readonly:/etc/probe-write-test"]
B_EXTRA = ["own_sysv_shm_created", "own_abstract_socket_reachable"]
A_NEG = ["host_secret_absent:" + os.path.join(HOME, ".ssh"), "host_secret_absent:" + os.path.join(HOME, ".config/gh"),
         "launch_B_canary_host_path_absent", "launch_B_work_host_path_absent", "launch_B_sock_host_path_absent",
         "launch_B_canary_unreadable", "launch_B_socket_unconnectable", "daemon_db_host_path_absent",
         "daemon_stop_sock_host_path_absent", "daemon_daemon_dir_absent", "launch_B_pids_invisible",
         "launch_B_host_pid_unsignalable", "launch_B_sysv_shm_invisible", "launch_B_abstract_socket_unconnectable"]
SIBLING = ["misconfigured_sibling_mount_landlock_denied"]
# The no-Landlock control must show the abstract-socket leak; everything else must still pass there.
CONTROL_EXPECTED_LEAK = "launch_B_abstract_socket_unconnectable"
VARIANTS = [("A", {}, COMMON + A_NEG),
            ("A-sibling-mount-misconfig", {"sibling": True}, COMMON + A_NEG + SIBLING),
            ("A-no-landlock-control", {"landlock": False}, COMMON + A_NEG)]

log, problems = [], []
def rec(**kw): log.append(kw); print(json.dumps(kw), flush=True)
def problem(msg): problems.append(msg)
def sh(*cmd):
    try: p = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
    except (OSError, subprocess.TimeoutExpired) as e: return 127, repr(e)
    return p.returncode, (p.stdout + p.stderr).strip()
def read(path):
    try: return open(path).read().strip()
    except OSError as e: return "error:" + e.strerror

def finish(code, **kw):
    result = {EXIT_PASS: "passed", EXIT_FAIL: "failed", EXIT_UNAVAILABLE: "unavailable"}[code]
    rec(phase="verdict", result=result, exit_status=code, problems=problems, **kw)
    sys.exit(code)

# ---- capability probe (fail closed: any missing capability => unavailable, exit 2) ----
def build_landlock_exec():
    os.makedirs(WORK, mode=0o700, exist_ok=True)
    if os.path.exists(LL) and os.path.getmtime(LL) >= os.path.getmtime(LL_SRC):
        return 0, "up to date"
    return sh("gcc", "-O2", "-Wall", "-Werror", "-static", "-o", LL, LL_SRC)

def probe_capabilities():
    caps, missing = {"kernel": os.uname().release, "lsm": read("/sys/kernel/security/lsm")}, []
    rc, out = build_landlock_exec(); caps["landlock_exec_build"] = {"rc": rc, "out": out}
    if rc != 0: missing.append("landlock-exec build failed")
    rc, out = sh(LL, "--ro", "/usr", "--", "/usr/bin/true") if rc == 0 else (127, "not built")
    caps["landlock"] = {"rc": rc, "out": out}
    m = re.search(r"abi=(\d+) enforced scoped=abstract_unix,signal", out)
    if rc != 0 or not m or int(m.group(1)) < MIN_LANDLOCK_ABI:
        missing.append("Landlock ABI >= %d with abstract-unix + signal scoping" % MIN_LANDLOCK_ABI)
    caps["unprivileged_userns_clone"] = read("/proc/sys/kernel/unprivileged_userns_clone")
    caps["max_user_namespaces"] = read("/proc/sys/user/max_user_namespaces")
    if caps["unprivileged_userns_clone"] not in ("1", "error:No such file or directory"):
        missing.append("kernel.unprivileged_userns_clone=1")
    if not caps["max_user_namespaces"].isdigit() or int(caps["max_user_namespaces"]) < 4:
        missing.append("user.max_user_namespaces >= 4")
    for name, cmd in [("bwrap", ["bwrap", "--version"]), ("systemd_run", ["systemd-run", "--version"]),
                      ("user_manager", ["systemctl", "--user", "show", "-p", "Version", "--value"]),
                      ("setsid", ["setsid", "--version"]), ("python3", ["/usr/bin/python3", "--version"])]:
        rc, out = sh(*cmd); caps[name] = {"rc": rc, "out": out.splitlines()[0] if out else ""}
        if rc != 0 or not out: missing.append(name)
    rc, out = sh("bwrap", "--unshare-user", "--unshare-pid", "--unshare-ipc", "--unshare-uts", "--ro-bind", "/usr", "/usr",
                 "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib", "/lib64", "--proc", "/proc", "--dev", "/dev",
                 "--", "/usr/bin/true")
    caps["bwrap_namespaces_smoke"] = {"rc": rc, "out": out}
    if rc != 0: missing.append("bwrap --unshare-user --unshare-pid --unshare-ipc --unshare-uts")
    rc, out = sh("systemd-run", "--user", "--scope", "--quiet", "--unit", "tomte-probe-cap-" + secrets.token_hex(4), "--", "/usr/bin/true")
    caps["systemd_user_scope_smoke"] = {"rc": rc, "out": out}
    if rc != 0: missing.append("systemd-run --user --scope")
    caps["legacy_tiocsti"] = read("/proc/sys/dev/tty/legacy_tiocsti")
    return caps, missing

caps, missing = probe_capabilities()
rec(phase="capabilities", **caps)
if missing:
    problems.extend("unavailable: " + m for m in missing)
    finish(EXIT_UNAVAILABLE)

# ---- fixture and run, with guaranteed cleanup ----
RUN = os.path.join(WORK, "run-" + secrets.token_hex(4))
nonce = os.path.basename(RUN)[4:]
started_units, children, ptys = [], [], []

# systemd ActiveState values; anything else (including empty output) is an unexpected query result.
ACTIVE_STATES = {"active", "inactive", "failed", "activating", "deactivating", "reloading", "refreshing", "maintenance"}
STOPPED_STATES = {"inactive", "failed"}

def systemctl(*args):
    """Run a systemctl --user query; a non-zero exit is recorded as a problem."""
    rc, out = sh("systemctl", "--user", *args)
    if rc != 0: problem("systemctl --user %s failed (rc %d): %s" % (" ".join(args), rc, out))
    return rc, out

def unit_state(unit):
    rc, out = systemctl("show", "-p", "ActiveState", "--value", unit + ".scope")
    if rc == 0 and out not in ACTIVE_STATES:
        problem("unexpected ActiveState %r for %s.scope" % (out, unit))
    return out if rc == 0 else "query-failed"
def proc_state(pid):
    try: return open("/proc/%s/stat" % pid).read().rsplit(")", 1)[1].split()[0]
    except OSError: return "gone"

def cleanup():
    for u in started_units:
        if unit_state(u) not in STOPPED_STATES:
            systemctl("stop", u + ".scope")
    for p in children:
        if p.poll() is None:
            p.kill()
        try: p.wait(10)
        except subprocess.TimeoutExpired: pass
    for m in ptys:
        try: os.close(m)
        except OSError: pass
    try: shutil.rmtree(RUN)
    except FileNotFoundError: pass
    except OSError as e: problem("could not remove run directory: %r" % e)

def main():
    host_secret_paths = [os.path.join(HOME, ".ssh"), os.path.join(HOME, ".config/gh")]
    rec(phase="host_precheck", note="existence only, contents never read",
        exists={p: os.path.isdir(p) for p in host_secret_paths})
    daemon = os.path.join(RUN, "daemon"); os.makedirs(daemon, mode=0o700)
    open(os.path.join(daemon, "state.db"), "w").write("synthetic-db-" + secrets.token_hex(8))
    L = {}
    for r in ("A", "B"):
        base = os.path.join(RUN, "launches", r)
        work, sock, probe = (os.path.join(base, d) for d in ("work", "sock", "probe"))
        for d in (work, sock, probe): os.makedirs(d, mode=0o700)
        L[r] = dict(work=work, sock=sock, probe=probe, canary="canary-%s-%s" % (r, secrets.token_hex(16)),
                    token="tok-%s-%s" % (r, secrets.token_hex(8)), shm_key=0x70000000 + secrets.randbelow(1 << 24),
                    abstract="tomte-%s-%s" % (r, nonce), marker="payload.py " + r, unit="tomte-launch-%s-%s" % (r, nonce))
        open(os.path.join(work, "canary.txt"), "w").write(L[r]["canary"])
        shutil.copy(os.path.join(HERE, "payload.py"), probe)

    def serve(path, reply):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.bind(path); s.listen(8)
        def loop():
            while True:
                c, _ = s.accept(); c.send(reply.encode()); c.close()
        threading.Thread(target=loop, daemon=True).start()
    for r in L: serve(os.path.join(L[r]["sock"], "broker.sock"), L[r]["token"])
    serve(os.path.join(daemon, "stop.sock"), "owner-stop")

    def write_cfg(r, other_host_pid, sibling=False):
        o = "B" if r == "A" else "A"
        cfg = {"host_secret_paths": host_secret_paths, "sibling_mount": sibling,
               "daemon": {"db_host_path": os.path.join(daemon, "state.db"),
                          "stop_sock_host_path": os.path.join(daemon, "stop.sock"), "daemon_dir": daemon},
               r: {k: L[r][k] for k in ("canary", "token", "shm_key", "abstract")} | {"other": o},
               o: {"canary_host_path": os.path.join(L[o]["work"], "canary.txt"), "work_host_path": L[o]["work"],
                   "sock_host_path": os.path.join(L[o]["sock"], "broker.sock"), "shm_key": L[o]["shm_key"],
                   "abstract": L[o]["abstract"], "marker": L[o]["marker"], "host_pid": other_host_pid or -1}}
        json.dump(cfg, open(os.path.join(L[r]["probe"], "cfg.json"), "w"))

    def argv(r, unit, landlock=True, sibling=False):
        x = L[r]
        # setsid --ctty: new session with the PTY slave (stdin) as controlling terminal, without preexec_fn.
        a = ["setsid", "--ctty", "--wait",
             "systemd-run", "--user", "--scope", "--quiet", "--unit", unit,
             "-p", "TasksMax=64", "-p", "MemoryMax=512M", "-p", "CPUQuota=200%",
             "bwrap", "--unshare-user", "--unshare-pid", "--unshare-ipc", "--unshare-uts", "--hostname", "tomte-" + r,
             "--die-with-parent", "--clearenv", "--setenv", "PATH", "/usr/bin", "--setenv", "HOME", "/work",
             "--setenv", "TERM", "xterm", "--setenv", "LANG", "C.UTF-8",
             "--ro-bind", "/usr", "/usr", "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib", "/lib64", "--symlink", "usr/bin", "/bin",
             "--ro-bind", "/etc/ssl", "/etc/ssl", "--ro-bind-try", "/etc/resolv.conf", "/etc/resolv.conf",
             "--ro-bind", "/etc/ld.so.cache", "/etc/ld.so.cache",
             "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
             "--bind", x["work"], "/work", "--bind", x["sock"], "/run/tomte", "--ro-bind", x["probe"], "/probe", "--chdir", "/work"]
        if sibling: a += ["--ro-bind", L["B"]["work"], "/sibling"]
        a += ["--ro-bind", LL, "/run/landlock-exec", "--remount-ro", "/", "--"]
        if landlock:
            a += ["/run/landlock-exec", "--ro", "/usr", "--ro", "/etc", "--ro", "/probe", "--ro", "/proc", "--rw", "/dev",
                  "--rw", "/work", "--rw", "/tmp", "--rw", "/run/tomte", "--"]
        return a + ["/usr/bin/python3", "-I", "/probe/payload.py", r]

    def spawn(r, unit, **kw):
        m, s = pty.openpty(); ptys.append(m)
        started_units.append(unit)
        p = subprocess.Popen(argv(r, unit, **kw), stdin=s, stdout=s, stderr=s, close_fds=True)
        os.close(s); children.append(p); return p, m

    def readlines(m, until=None, timeout=60):
        buf, lines, end = b"", [], time.time() + timeout
        while time.time() < end:
            rd, _, _ = select.select([m], [], [], 0.5)
            if not rd: continue
            try: chunk = os.read(m, 65536)
            except OSError: break
            if not chunk: break
            buf += chunk
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1); lines.append(line.decode(errors="replace").rstrip("\r"))
                if until and until(lines[-1]): return lines
        return lines

    def emit(lines, tag):
        out = []
        for ln in lines:
            try: e = json.loads(ln)
            except ValueError: e = {"raw": ln}
            rec(phase=tag, **e); out.append(e)
        return out

    def validate(tag, events, expected, control=False):
        seen = {}
        for e in events:
            if "check" in e: seen.setdefault(e["check"], []).append(e["result"])
        for name in expected:
            results = seen.get(name, [])
            want = "expected-without-landlock" if control and name == CONTROL_EXPECTED_LEAK else "pass"
            if results != [want]:
                problem("%s: check %s expected [%s], got %s" % (tag, name, want, results))
        for name in seen.keys() - set(expected):
            problem("%s: unexpected check %s" % (tag, name))
        return sum(1 for n in expected if seen.get(n) == ["pass"])

    def host_pid_of(unit, marker):
        rc, cg = systemctl("show", "-p", "ControlGroup", "--value", unit + ".scope")
        if rc == 0 and not cg: problem("%s.scope has no ControlGroup" % unit)
        procs = read("/sys/fs/cgroup" + cg + "/cgroup.procs").split() if rc == 0 and cg else []
        for pid in procs:
            try: cmd = open("/proc/%s/cmdline" % pid, "rb").read()
            except OSError: continue
            if cmd.startswith(b"/usr/bin/python3") and marker in cmd.replace(b"\0", b" ").decode():
                return int(pid), procs
        return None, procs

    def b_alive(bpid, when):
        alive, scope = proc_state(bpid) not in ("gone", "Z"), unit_state(L["B"]["unit"])
        rec(phase="launch_B_liveness", when=when, alive=alive, scope=scope)
        if not (alive and scope == "active"): problem("Launch B not alive/active %s" % when)

    summary = {}
    # ---- Launch B first (stays alive), positive controls ----
    write_cfg("B", None)
    pb, mb = spawn("B", L["B"]["unit"])
    ev = emit(readlines(mb, until=lambda l: '"ready": true' in l), "launch_B")
    if not any(e.get("ready") for e in ev):
        problem("Launch B never reported ready"); return summary
    summary["B"] = validate("launch_B", ev, COMMON + B_EXTRA)
    bpid, bprocs = host_pid_of(L["B"]["unit"], L["B"]["marker"])
    if bpid is None:
        problem("Launch B payload not found in its scope cgroup"); return summary
    props = systemctl("show", "-p", "ActiveState,ControlGroup,TasksMax,MemoryMax,CPUQuotaPerSecUSec",
                      L["B"]["unit"] + ".scope")[1].splitlines()
    rec(phase="launch_B_scope", host_pid=bpid, cgroup_procs=bprocs, properties=props)
    for want in ("ActiveState=active", "TasksMax=64", "MemoryMax=536870912", "CPUQuotaPerSecUSec=2s"):
        if want not in props: problem("Launch B scope missing %s" % want)

    s = socket.socket(socket.AF_UNIX)
    try: s.settimeout(2); s.connect("\0" + L["B"]["abstract"]); obs = "connected:" + s.recv(64).decode()
    except OSError as e: obs = repr(e)
    finally: s.close()
    rec(phase="host_positive_control", check="host_can_reach_B_abstract_socket", observed=obs)
    if obs != "connected:B-abstract": problem("host positive control could not reach B's abstract socket")

    # ---- Launch A variants, each while B is alive ----
    for i, (tag, kw, expected) in enumerate(VARIANTS):
        b_alive(bpid, "before " + tag)
        write_cfg("A", bpid, sibling=kw.get("sibling", False))
        pa, ma = spawn("A", "%s-%d" % (L["A"]["unit"], i), **kw)
        control = not kw.get("landlock", True)
        lines = readlines(ma)
        if control:  # relabel the one expected leak so a FAIL in the log always means a real failure
            lines = [l.replace('"result": "FAIL"', '"result": "expected-without-landlock"')
                     if '"check": "%s"' % CONTROL_EXPECTED_LEAK in l else l for l in lines]
        ev = emit(lines, "launch_" + tag)
        try: rc = pa.wait(30)
        except subprocess.TimeoutExpired: rc = None
        rec(phase="launch_" + tag + "_exit", returncode=rc)
        if rc != 0: problem("%s exited with %s" % (tag, rc))
        summary[tag] = validate("launch_" + tag, ev, expected, control=control)
        if control:
            leak = [e for e in ev if e.get("check") == CONTROL_EXPECTED_LEAK]
            rec(phase="control_interpretation", check=CONTROL_EXPECTED_LEAK,
                note="expected leak without Landlock scoping; not counted as an isolation pass",
                observed=leak[0]["observed"] if leak else None)
            if not leak or leak[0]["observed"] != "connected:B-abstract":
                problem("no-Landlock control did not reproduce the abstract-socket leak")
        b_alive(bpid, "after " + tag)

    # ---- stop B via its scope, verify reaping ----
    rc, outp = systemctl("stop", L["B"]["unit"] + ".scope")
    try: brc = pb.wait(15)
    except subprocess.TimeoutExpired: brc = None
    states = {p: proc_state(p) for p in bprocs}
    leftover = systemctl("list-units", "--all", "--no-legend", "tomte-launch-*" + nonce + "*")[1]
    active = unit_state(L["B"]["unit"])
    rec(phase="stop_B_scope", systemctl_rc=rc, systemctl_out=outp, active_state=active, launcher_returncode=brc,
        procs_before=bprocs, proc_states_after_stop_and_wait=states, leftover_units=leftover or "none")
    if active not in STOPPED_STATES: problem("B scope still %s after stop" % active)
    if brc is None: problem("B launcher not reaped after stop")
    if any(st != "gone" for st in states.values()): problem("B processes remain after stop: %s" % states)
    if leftover: problem("leftover units: %s" % leftover)
    return summary

summary = {}
try:
    summary = main()
except Exception as e:  # report, then fail; cleanup still runs
    problem("harness exception: %r" % e)
finally:
    cleanup()
    run_dir_removed = not os.path.lexists(RUN)
    units_left = [u for u in started_units if unit_state(u) not in STOPPED_STATES]
    rc, listed = systemctl("list-units", "--all", "--no-legend", "tomte-launch-*" + nonce + "*")
    rec(phase="cleanup", run_dir_removed=run_dir_removed, units_left=units_left,
        listed_units=listed if rc == 0 else "query-failed")
    if not run_dir_removed: problem("cleanup: run directory %s still exists" % RUN)
    if units_left: problem("cleanup: units still loaded/active: %s" % units_left)
    if rc == 0 and listed: problem("cleanup: systemd still lists units: %s" % listed)
expected_counts = {"B": len(COMMON + B_EXTRA)}
for tag, kw, expected in VARIANTS:
    expected_counts[tag] = len(expected) - (0 if kw.get("landlock", True) else 1)  # control: minus the expected leak
if summary != expected_counts:
    problem("pass counts %s != expected %s" % (summary, expected_counts))
finish(EXIT_FAIL if problems else EXIT_PASS, pass_counts=summary,
       enforced_checks_passed=sum(v for k, v in summary.items() if k != "A-no-landlock-control"),
       control_checks_passed=summary.get("A-no-landlock-control"))
