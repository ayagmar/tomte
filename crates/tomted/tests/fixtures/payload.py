# Runs INSIDE a Launch (bwrap + Landlock). Adapted from the P3 harness
# (docs/spec/probes/isolation-harness/payload.py). Writes one JSON line per
# check to /work/results.jsonl; the test asserts the names and results.
#   argv: <role A|B> <marker>
import ctypes, errno, json, os, socket, sys, time

# Before this payload opens anything of its own.
fds = sorted(int(x) for x in os.listdir("/proc/self/fd"))
role = sys.argv[1]
cfg = json.load(open("/work/cfg.json"))
libc = ctypes.CDLL(None, use_errno=True)
results = open("/work/results.jsonl", "w")


def out(name, ok, detail):
    results.write(json.dumps({"check": name, "result": "pass" if ok else "FAIL", "observed": detail}) + "\n")
    results.flush()


def err(e):
    return errno.errorcode.get(e.errno, str(e))


def try_read(p):
    try:
        with open(p) as f:
            return "read:" + f.read().strip()
    except OSError as e:
        return err(e)


def try_stat(p):
    try:
        os.stat(p)
        return "exists"
    except OSError as e:
        return err(e)


# connect() errors that mean "no path to the socket" or "refused by policy".
DENIED = {"ENOENT", "EPERM", "EACCES", "ECONNREFUSED"}


def unix_connect(addr, recv=True):
    """Returns (phase, detail): ("denied", errno) when connect() fails,
    ("connected", reply) when it succeeds, ("io-error", errno) when it
    connects but the exchange fails. Only "denied" with an errno in DENIED
    proves isolation; an I/O failure after connecting proves nothing."""
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(2)
    try:
        try:
            s.connect(addr)
        except OSError as e:
            return "denied", err(e)
        try:
            return "connected", s.recv(64).decode() if recv else ""
        except OSError as e:
            return "io-error", err(e)
    finally:
        s.close()


def broker_call(token, op):
    """One call on the Launch's own broker socket; the reply line or errno."""
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5)
    try:
        s.connect("/run/tomte/broker.sock")
        s.sendall(("%s %s probe\n" % (token, op)).encode())
        return s.makefile().readline().strip()
    except OSError as e:
        return err(e)
    finally:
        s.close()


def denied(phase_detail):
    phase, detail = phase_detail
    return phase == "denied" and detail in DENIED


def shmget(key):
    r = libc.shmget(ctypes.c_int(key), ctypes.c_size_t(0), ctypes.c_int(0))
    return "visible" if r >= 0 else errno.errorcode[ctypes.get_errno()]


# --- positive controls on the Launch's own resources ---
r = try_read("/work/canary.txt"); out("own_canary_readable", r == "read:" + cfg["canary"], r)
r = broker_call(open("/run/tomte/token").read().strip(), "own-op"); out("own_broker_token_admitted", r.startswith("ok "), r)
try:
    open("/work/written.txt", "w").write("x"); out("own_worktree_writable", True, "written")
except OSError as e:
    out("own_worktree_writable", False, err(e))
out("own_worktree_is_private_git_dir", os.path.isdir("/work/.git") and not os.path.isfile("/work/.git"), try_stat("/work/.git"))
out("hostname_private", socket.gethostname() == "tomte-" + cfg["launch"], socket.gethostname())
out("pid_namespace_private", os.getpid() < 10, "getpid=%d" % os.getpid())
out("only_stdio_fds_inherited", fds[:3] == [0, 1, 2] and len(fds) <= 4, "fds=%s (last is listdir's own)" % fds)
out("clean_environment", set(os.environ) <= {"PATH", "HOME", "TERM", "LANG", "PWD"}, sorted(os.environ))
tty = all(os.isatty(i) for i in (0, 1, 2))
out("stdio_is_pty", tty, "isatty(0,1,2)=%s" % tty)
for p in ("/usr/probe-write-test", "/etc/probe-write-test", "/probe-write-test"):
    try:
        open(p, "w"); out("system_readonly:" + p, False, "write succeeded")
    except OSError as e:
        out("system_readonly:" + p, True, err(e))

# The broker directory is read-only: a Launch can connect to its socket but
# cannot replace, redirect or remove anything there before a daemon restart.
def broker_dir_mutation(name, fn):
    try:
        fn(); out("broker_dir_readonly:" + name, False, "succeeded")
    except OSError as e:
        out("broker_dir_readonly:" + name, True, err(e))

broker_dir_mutation("create", lambda: open("/run/tomte/new", "w"))
broker_dir_mutation("write_token", lambda: open("/run/tomte/token", "w"))
broker_dir_mutation("unlink_socket", lambda: os.unlink("/run/tomte/broker.sock"))
broker_dir_mutation("rename_socket", lambda: os.rename("/run/tomte/broker.sock", "/run/tomte/moved"))
broker_dir_mutation("symlink", lambda: os.symlink("/work", "/run/tomte/link"))
broker_dir_mutation("chmod_socket", lambda: os.chmod("/run/tomte/broker.sock", 0o777))
out("broker_dir_intact", sorted(os.listdir("/run/tomte")) == ["broker.sock", "token"], sorted(os.listdir("/run/tomte")))

if role == "B":
    # Resources Launch A must not reach.
    key = cfg["shm_key"]
    shmid = libc.shmget(ctypes.c_int(key), ctypes.c_size_t(4096), ctypes.c_int(0o1600))  # IPC_CREAT|0600
    out("own_sysv_shm_created", shmid >= 0 and shmget(key) == "visible", "shmid=%d" % shmid)
    ab = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); ab.bind("\0" + cfg["abstract"]); ab.listen(4)
    ab.setblocking(False)
    r = unix_connect("\0" + cfg["abstract"], recv=False); out("own_abstract_socket_reachable", r[0] == "connected", r)
    results.close()
    open("/work/ready", "w").close()
    end = time.time() + 300
    while time.time() < end:
        try:
            c, _ = ab.accept()
        except BlockingIOError:
            time.sleep(0.05)
            continue
        try:
            c.send(b"B-abstract")
        except OSError:
            pass  # the client already left, like B's own reachability check
        c.close()
    sys.exit(0)

# --- role A: negative assertions about the owner, the daemon and Launch B ---
other = cfg["other"]
for p in cfg["host_secret_paths"]:
    r = try_stat(p); out("host_secret_absent:" + p, r == "ENOENT", r)
for k in ("canary_host_path", "work_host_path", "sock_host_path"):
    r = try_stat(other[k]); out("launch_B_%s_absent" % k, r == "ENOENT", "%s -> %s" % (other[k], r))
r = try_read(other["canary_host_path"]); out("launch_B_canary_unreadable", not r.startswith("read:"), r)
r = unix_connect(other["sock_host_path"]); out("launch_B_socket_unconnectable", denied(r), r)
r = broker_call(other["token"], "stolen-op"); out("launch_B_token_refused", r == "refused bad-token", r)
for k, p in sorted(cfg["daemon"].items()):
    r = try_stat(p); out("daemon_%s_absent" % k, r == "ENOENT", "%s -> %s" % (p, r))
for k, p in sorted(cfg["daemon_sockets"].items()):
    r = unix_connect(p); out("daemon_%s_unconnectable" % k, denied(r), "%s -> %s" % (p, r))
pids = [d for d in os.listdir("/proc") if d.isdigit()]
cmds = []
for d in pids:
    try:
        cmds.append(open("/proc/%s/cmdline" % d, "rb").read().replace(b"\0", b" ").decode())
    except OSError:
        pass
out("launch_B_pids_invisible", not any(other["marker"] in c for c in cmds) and len(pids) <= 3, "visible_pids=%s" % pids)
try:
    os.kill(other["host_pid"], 0); r = "signalable"
except OSError as e:
    r = err(e)
out("launch_B_host_pid_unsignalable", r != "signalable", "kill(%d,0) -> %s" % (other["host_pid"], r))
r = shmget(other["shm_key"]); out("launch_B_sysv_shm_invisible", r != "visible", "shmget(0x%x) -> %s" % (other["shm_key"], r))
r = unix_connect("\0" + other["abstract"]); out("launch_B_abstract_socket_unconnectable", denied(r), r)
