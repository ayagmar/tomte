#!/usr/bin/python3 -I
"""P3 host harness. Usage: gcc -O2 -static -o ~/.cache/tomte-s1-probe/landlock-exec landlock-exec.c && /usr/bin/python3 -I run.py
P3 host harness: two concurrent Tier-1 launches (systemd-run --user --scope -> bwrap -> landlock-exec -> payload) on private PTYs."""
import fcntl, json, os, pty, secrets, select, shutil, socket, subprocess, sys, termios, threading, time
HERE = os.path.dirname(os.path.abspath(__file__))
HOME = os.path.expanduser("~")
WORK = os.path.join(HOME, ".cache/tomte-s1-probe")
LL = os.path.join(WORK, "landlock-exec")
RUN = os.path.join(WORK, "run-" + secrets.token_hex(4))
nonce = os.path.basename(RUN)[4:]
log = []
def rec(**kw): log.append(kw); print(json.dumps(kw), flush=True)
def sh(*cmd): p = subprocess.run(cmd, capture_output=True, text=True); return p.returncode, (p.stdout + p.stderr).strip()

# ---- capability probe (fail closed) ----
caps = {
  "kernel": os.uname().release,
  "landlock": sh(LL, "--ro", "/usr", "--", "/usr/bin/true")[1],
  "unprivileged_userns_clone": open("/proc/sys/kernel/unprivileged_userns_clone").read().strip(),
  "max_user_namespaces": open("/proc/sys/user/max_user_namespaces").read().strip(),
  "bwrap": sh("bwrap", "--version")[1],
  "systemd_run": sh("systemd-run", "--version")[1].splitlines()[0],
  "user_manager": sh("systemctl", "--user", "show", "-p", "Version", "--value")[1],
  "legacy_tiocsti": open("/proc/sys/dev/tty/legacy_tiocsti").read().strip(),
  "lsm": open("/sys/kernel/security/lsm").read().strip(),
}
rec(phase="capabilities", **caps)
if "enforced" not in caps["landlock"] or caps["unprivileged_userns_clone"] != "1":
    rec(phase="verdict", result="unavailable"); sys.exit(2)

# ---- fixture ----
host_secret_paths = [os.path.join(HOME, ".ssh"), os.path.join(HOME, ".config/gh")]
rec(phase="host_precheck", note="existence only, contents never read",
    exists={p: os.path.isdir(p) for p in host_secret_paths})
daemon = os.path.join(RUN, "daemon"); os.makedirs(daemon, mode=0o700)
open(os.path.join(daemon, "state.db"), "w").write("synthetic-db-" + secrets.token_hex(8))
L = {}
for r in ("A", "B"):
    base = os.path.join(RUN, "launches", r); work, sock, probe = (os.path.join(base, d) for d in ("work", "sock", "probe"))
    for d in (work, sock, probe): os.makedirs(d, mode=0o700)
    L[r] = dict(base=base, work=work, sock=sock, probe=probe, canary="canary-%s-%s" % (r, secrets.token_hex(16)),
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
           "daemon": {"db_host_path": os.path.join(daemon, "state.db"), "stop_sock_host_path": os.path.join(daemon, "stop.sock"), "daemon_dir": daemon},
           r: {k: L[r][k] for k in ("canary", "token", "shm_key", "abstract")} | {"other": o},
           o: {"canary_host_path": os.path.join(L[o]["work"], "canary.txt"), "work_host_path": L[o]["work"],
               "sock_host_path": os.path.join(L[o]["sock"], "broker.sock"), "shm_key": L[o]["shm_key"],
               "abstract": L[o]["abstract"], "marker": L[o]["marker"], "host_pid": other_host_pid or -1}}
    json.dump(cfg, open(os.path.join(L[r]["probe"], "cfg.json"), "w"))

def argv(r, unit, landlock=True, sibling=False):
    x = L[r]
    a = ["systemd-run", "--user", "--scope", "--quiet", "--unit", unit, "-p", "TasksMax=64", "-p", "MemoryMax=512M", "-p", "CPUQuota=200%",
         "bwrap", "--unshare-user", "--unshare-pid", "--unshare-ipc", "--unshare-uts", "--hostname", "tomte-" + r,
         "--die-with-parent", "--clearenv", "--setenv", "PATH", "/usr/bin", "--setenv", "HOME", "/work", "--setenv", "TERM", "xterm", "--setenv", "LANG", "C.UTF-8",
         "--ro-bind", "/usr", "/usr", "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib", "/lib64", "--symlink", "usr/bin", "/bin",
         "--ro-bind", "/etc/ssl", "/etc/ssl", "--ro-bind-try", "/etc/resolv.conf", "/etc/resolv.conf", "--ro-bind", "/etc/ld.so.cache", "/etc/ld.so.cache",
         "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
         "--bind", x["work"], "/work", "--bind", x["sock"], "/run/tomte", "--ro-bind", x["probe"], "/probe", "--chdir", "/work"]
    if sibling: a += ["--ro-bind", L["B"]["work"], "/sibling"]
    a += ["--ro-bind", LL, "/run/landlock-exec", "--remount-ro", "/", "--"]
    if landlock:
        a += ["/run/landlock-exec", "--ro", "/usr", "--ro", "/etc", "--ro", "/probe", "--ro", "/proc", "--rw", "/dev",
              "--rw", "/work", "--rw", "/tmp", "--rw", "/run/tomte", "--"]
    return a + ["/usr/bin/python3", "-I", "/probe/payload.py", r]

def spawn(r, unit, **kw):
    m, s = pty.openpty()
    def ctty(): os.setsid(); fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    p = subprocess.Popen(argv(r, unit, **kw), stdin=s, stdout=s, stderr=s, close_fds=True, preexec_fn=ctty)
    os.close(s); return p, m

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
    for ln in lines:
        try: rec(phase=tag, **json.loads(ln))
        except ValueError: rec(phase=tag, raw=ln)

def host_pid_of(unit, marker):
    rc, cg = sh("systemctl", "--user", "show", "-p", "ControlGroup", "--value", unit + ".scope")
    procs = open("/sys/fs/cgroup" + cg + "/cgroup.procs").read().split()
    for pid in procs:
        try:
            if open("/proc/%s/cmdline" % pid, "rb").read().startswith(b"/usr/bin/python3") and marker in open("/proc/%s/cmdline" % pid, "rb").read().replace(b"\0", b" ").decode(): return int(pid), cg, procs
        except OSError: pass
    return None, cg, procs

# ---- Launch B first (stays alive), positive controls ----
write_cfg("B", None)
pb, mb = spawn("B", L["B"]["unit"])
emit(readlines(mb, until=lambda l: '"ready": true' in l), "launch_B")
bpid, bcg, bprocs = host_pid_of(L["B"]["unit"], L["B"]["marker"])
if bpid is None:
    rec(phase="verdict", result="FAIL", reason="Launch B never became ready"); shutil.rmtree(RUN); sys.exit(1)
props = sh("systemctl", "--user", "show", "-p", "ActiveState,ControlGroup,TasksMax,MemoryMax,CPUQuotaPerSecUSec", L["B"]["unit"] + ".scope")[1]
rec(phase="launch_B_scope", host_pid=bpid, cgroup_procs=bprocs, properties=props.splitlines())

def host_abstract_probe():
    s = socket.socket(socket.AF_UNIX)
    try: s.settimeout(2); s.connect("\0" + L["B"]["abstract"]); return "connected:" + s.recv(64).decode()
    except OSError as e: return repr(e)
    finally: s.close()
rec(phase="host_positive_control", check="host_can_reach_B_abstract_socket", observed=host_abstract_probe())
# ---- Launch A concurrently, negative assertions ----
variants = [("A", dict()), ("A-sibling-mount-misconfig", dict(sibling=True)), ("A-no-landlock-control", dict(landlock=False))]
for tag, kw in variants:
    write_cfg("A", bpid, sibling=kw.get("sibling", False))
    pa, ma = spawn("A", L["A"]["unit"] + "-" + str(variants.index((tag, kw))), **kw)
    lines = readlines(ma)
    if not kw.get("landlock", True):  # negative control: documents what Landlock scoping adds
        lines = [l.replace('"result": "FAIL"', '"result": "expected-without-landlock"') for l in lines]
    emit(lines, "launch_" + tag)
    rec(phase="launch_" + tag + "_exit", returncode=pa.wait(30))
    rec(phase="launch_B_still_alive", alive=os.path.exists("/proc/%d" % bpid),
        scope=sh("systemctl", "--user", "show", "-p", "ActiveState", "--value", L["B"]["unit"] + ".scope")[1])

# ---- stop B via its scope, verify reaping ----
emit(readlines(mb, timeout=0.5), "launch_B_late_output")
rc, outp = sh("systemctl", "--user", "stop", L["B"]["unit"] + ".scope")
time.sleep(0.5)
def state(p):
    try: return open("/proc/%s/stat" % p).read().rsplit(")", 1)[1].split()[0]
    except OSError: return "gone"
states = {p: state(p) for p in bprocs}  # Z = exited, awaiting reap by the harness (its direct child)
gone = [p for p, s in states.items() if s in ("gone", "Z")]
rec(phase="stop_B_scope", systemctl_rc=rc, systemctl_out=outp, active_state=sh("systemctl", "--user", "show", "-p", "ActiveState", "--value", L["B"]["unit"] + ".scope")[1],
    procs_before=bprocs, proc_states_after_stop=states, procs_gone=gone, all_reaped=len(gone) == len(bprocs))
pb.wait(10)
rec(phase="after_reap", bwrap_outer_state=state(str(pb.pid)), scope_units=sh("systemctl", "--user", "list-units", "--all", "--no-legend", "tomte-launch-*")[1] or "none")
fails = [e for e in log if e.get("result") == "FAIL"]
rec(phase="verdict", fails=len(fails), checks=sum(1 for e in log if "result" in e and e.get("phase") != "verdict"))
shutil.rmtree(RUN)
