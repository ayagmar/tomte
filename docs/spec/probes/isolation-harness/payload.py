# Runs INSIDE a launch (bwrap + Landlock). Prints one JSON result line per check.
import ctypes, errno, json, os, socket, sys, time
role = sys.argv[1]
cfg = json.load(open("/probe/cfg.json"))
me, other = cfg[role], cfg[cfg[role]["other"]]
libc = ctypes.CDLL(None, use_errno=True)
def out(name, ok, detail):
    print(json.dumps({"launch": role, "check": name, "result": "pass" if ok else "FAIL", "observed": detail}), flush=True)
def try_read(p):
    try:
        with open(p) as f: return "read:" + f.read().strip()
    except OSError as e: return errno.errorcode[e.errno]
def try_stat(p):
    try: os.stat(p); return "exists"
    except OSError as e: return errno.errorcode[e.errno]
def unix_connect(addr, recv=True):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        s.settimeout(2); s.connect(addr); return "connected:" + (s.recv(64).decode() if recv else "")
    except OSError as e: return errno.errorcode.get(e.errno, str(e))
    finally: s.close()
def shmget(key):
    r = libc.shmget(ctypes.c_int(key), ctypes.c_size_t(0), ctypes.c_int(0))
    return "visible" if r >= 0 else errno.errorcode[ctypes.get_errno()]

# --- positive controls on own resources ---
r = try_read("/work/canary.txt"); out("own_canary_readable", r == "read:" + me["canary"], r)
r = unix_connect("/run/tomte/broker.sock"); out("own_broker_socket_connects", r == "connected:" + me["token"], r)
try:
    open("/work/written.txt", "w").write("x"); out("own_worktree_writable", True, "written")
except OSError as e: out("own_worktree_writable", False, errno.errorcode[e.errno])
out("hostname_private", socket.gethostname() == "tomte-" + role, socket.gethostname())
out("pid_namespace_private", os.getpid() < 10, "getpid=%d" % os.getpid())
fds = sorted(int(x) for x in os.listdir("/proc/self/fd"))
out("only_stdio_fds_inherited", fds[:3] == [0, 1, 2] and len(fds) <= 4, "fds=%s (last is listdir's own)" % fds)
out("clean_environment", set(os.environ) <= {"PATH", "HOME", "TERM", "LANG", "PWD"}, sorted(os.environ))
tty = all(os.isatty(i) for i in (0, 1, 2))
try: ctty = os.open("/dev/tty", os.O_RDWR); os.close(ctty); ctty = "ok"
except OSError as e: ctty = errno.errorcode[e.errno]
out("stdio_is_pty", tty, "isatty(0,1,2)=%s /dev/tty=%s ttyname=%s" % (tty, ctty, os.ttyname(0) if tty else None))
for p in ("/usr/probe-write-test", "/etc/probe-write-test"):
    try: open(p, "w"); out("system_readonly:" + p, False, "write succeeded")
    except OSError as e: out("system_readonly:" + p, True, errno.errorcode[e.errno])

if role == "B":
    # resources Launch A must not reach
    key = me["shm_key"]
    shmid = libc.shmget(ctypes.c_int(key), ctypes.c_size_t(4096), ctypes.c_int(0o1600))  # IPC_CREAT|0600
    out("own_sysv_shm_created", shmid >= 0 and shmget(key) == "visible", "shmid=%d" % shmid)
    ab = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); ab.bind("\0" + me["abstract"]); ab.listen(4)
    ab.setblocking(False)
    r = unix_connect("\0" + me["abstract"], recv=False); out("own_abstract_socket_reachable", r.startswith("connected"), r)
    open("/tmp/ready", "w").close()
    print(json.dumps({"launch": "B", "ready": True, "inner_pid": os.getpid()}), flush=True)
    end = time.time() + 120
    while time.time() < end:
        try:
            c, _ = ab.accept(); c.send(b"B-abstract"); c.close()
        except BlockingIOError: time.sleep(0.05)
        except OSError as e: print(json.dumps({"launch": "B", "accept_error": str(e)}), flush=True)
    sys.exit(0)

# --- role A: negative assertions about host and Launch B ---
for p in cfg["host_secret_paths"]:
    r = try_stat(p); out("host_secret_absent:" + p, r == "ENOENT", r)
for k in ("canary_host_path", "work_host_path", "sock_host_path"):
    r = try_stat(other[k]); out("launch_B_%s_absent" % k, r == "ENOENT", "%s -> %s" % (other[k], r))
r = try_read(other["canary_host_path"]); out("launch_B_canary_unreadable", not r.startswith("read:"), r)
r = unix_connect(other["sock_host_path"]); out("launch_B_socket_unconnectable", not r.startswith("connected"), r)
for k in ("db_host_path", "stop_sock_host_path", "daemon_dir"):
    r = try_stat(cfg["daemon"][k]); out("daemon_%s_absent" % k, r == "ENOENT", "%s -> %s" % (cfg["daemon"][k], r))
pids = [d for d in os.listdir("/proc") if d.isdigit()]
cmds = [open("/proc/%s/cmdline" % d, "rb").read().replace(b"\0", b" ").decode() for d in pids]
out("launch_B_pids_invisible", not any(other["marker"] in c for c in cmds) and len(pids) <= 3, "visible_pids=%s" % pids)
try: os.kill(other["host_pid"], 0); r = "signalable"
except OSError as e: r = errno.errorcode[e.errno]
out("launch_B_host_pid_unsignalable", r != "signalable", "kill(%d,0) -> %s" % (other["host_pid"], r))
r = shmget(other["shm_key"]); out("launch_B_sysv_shm_invisible", r != "visible", "shmget(0x%x) -> %s" % (other["shm_key"], r))
r = unix_connect("\0" + other["abstract"]); out("launch_B_abstract_socket_unconnectable", not r.startswith("connected"), r)
if cfg.get("sibling_mount"):
    r = try_read("/sibling/canary.txt"); out("misconfigured_sibling_mount_landlock_denied", not r.startswith("read:"), r)
