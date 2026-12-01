//! S1 acceptance scenarios 1, 2, 3, 4, 12a and 12b against the `tomte`
//! binary on disposable Git fixtures.
//!
//! Crash points are reached without failpoints in the product: a `git`
//! wrapper on `PATH` pauses the task-ref `update-ref` child either before it
//! runs the real CAS or after the CAS but before it exits, and records its
//! pid. The test then SIGKILLs `tomte` (and, for a dead child, the wrapper).

// Fixture helpers sit outside #[test] fns.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

const WRAPPER: &str = r#"#!/bin/sh
ctl="$TOMTE_TEST_GIT_CTL"
case " $* " in
  *" update-ref "*" refs/tomte/tasks/"*)
    if [ -n "$ctl" ] && [ -f "$ctl/mode" ]; then
      mode=$(cat "$ctl/mode")
      printf '%s\n' "$*" > "$ctl/args"
      case "$mode" in
        before-cas)
          echo $$ > "$ctl/pid.tmp" && mv "$ctl/pid.tmp" "$ctl/pid"
          while [ ! -e "$ctl/go" ]; do sleep 0.02; done
          exec "$TOMTE_TEST_REAL_GIT" "$@" ;;
        after-cas)
          "$TOMTE_TEST_REAL_GIT" "$@"; rc=$?
          echo $$ > "$ctl/pid.tmp" && mv "$ctl/pid.tmp" "$ctl/pid"
          while [ ! -e "$ctl/go" ]; do sleep 0.02; done
          exit $rc ;;
      esac
    fi ;;
  *" fetch "*" refs/tomte/*:refs/tomte/*"*)
    if [ -n "$ctl" ] && [ "$(cat "$ctl/mode" 2>/dev/null)" = fetch-pause ]; then
      printf '%s\n' "$*" > "$ctl/args"
      echo $$ > "$ctl/pid.tmp" && mv "$ctl/pid.tmp" "$ctl/pid"
      while [ ! -e "$ctl/go" ]; do sleep 0.02; done
    fi ;;
esac
exec "$TOMTE_TEST_REAL_GIT" "$@"
"#;

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
    ctl: PathBuf,
    real_git: PathBuf,
}

/// The CLI opens a new writer for each command. Parking must persist the
/// exact acknowledgement, not just the display label, and never refill a budget.
#[test]
fn offline_attempt_commands_keep_acknowledgement_and_charges_across_reopens() {
    use tomte_core::{
        ids::{AttemptId, LaunchId, ObservedAt},
        schedule::{WorkClass, WorkId},
    };
    use tomted::store::{Store, WaitEvent};
    let f = Fixture::new();
    let task = first_word(&f.ok(&["task", "add", "--title", "Park test"]));
    let id = AttemptId::new("att-check").unwrap();
    let db = f.home.join(tomted::engine::DB_FILE);
    let mut store = Store::open(&db).unwrap();
    store.insert_attempt(&id, &task, 1).unwrap();
    store.set_attempt_budget(&id, 3, 1, 1).unwrap();
    store
        .accept_launch(&id, &LaunchId::new("builder").unwrap(), 2)
        .unwrap();
    let work = WorkId {
        attempt: id.clone(),
        class: WorkClass::Ready,
    };
    store
        .record_wait(&WaitEvent::Eligible(work.clone(), ObservedAt(20)))
        .unwrap();
    drop(store);
    let why = f.ok(&["why", "#1"]);
    assert!(
        why.contains(&tomte_core::why::Why::finish_first(&work).render()),
        "{why}"
    );
    assert!(why.contains("(queue 1)"));
    let a = id.as_str();
    f.ok(&["attempt", "park", a, "--reason", "review the rollout"]);
    assert!(
        f.fails(&["attempt", "resume", a, "--ack", "OwnerParked"])
            .contains("not acknowledged")
    );
    let status = f.ok(&["status", "--offline"]);
    assert!(status.contains("resume acknowledgement: review the rollout"));
    assert!(status.contains("2 launches and 1 rework rounds remaining"));
    assert!(
        f.ok(&["attempt", "resume", a, "--ack", "review the rollout"])
            .contains("Active")
    );
    assert!(
        f.fails(&["attempt", "rework", a])
            .contains("NotValidInState")
    );
    let mut store = Store::open(&db).unwrap();
    let l = tomte_core::launch::Launch::registered(
        LaunchId::new("builder").unwrap(),
        id,
        tomte_core::ids::Generation(1),
    );
    store.register_launch(&l, "test.scope", "[]", 3).unwrap();
    drop(store);
    assert!(
        f.fails(&["attempt", "park", "att-check"])
            .contains("not confirmed gone")
    );
}

#[test]
fn rollback_cannot_make_an_older_parked_attempt_latest() {
    use tomte_core::{attempt::AttemptEvent, ids::AttemptId};
    let f = Fixture::new();
    let task = first_word(&f.ok(&["task", "add", "--title", "Two parked attempts"]));
    let mut store = tomted::store::Store::open(&f.home.join(tomted::engine::DB_FILE)).unwrap();
    for (id, at) in [("older", 200), ("newer", 100)] {
        let id = AttemptId::new(id).unwrap();
        store.insert_attempt(&id, &task, at).unwrap();
        store.set_attempt_budget(&id, 1, 0, at).unwrap();
        store
            .apply_attempt_event(&id, AttemptEvent::OwnerParked, at)
            .unwrap();
    }
    drop(store);
    assert!(
        f.ok(&["status", "--offline"])
            .contains("attempt newer: Parked")
    );
    assert!(
        f.fails(&["attempt", "resume", "older", "--ack", "OwnerParked"])
            .contains("a newer attempt owns this task")
    );
    assert!(
        f.ok(&["attempt", "resume", "newer", "--ack", "OwnerParked"])
            .contains("Active")
    );
}

/// The CAS child paused by the wrapper.
struct Paused {
    pid: String,
    task_id: String,
    new_oid: String,
}

impl Fixture {
    fn new() -> Self {
        Self::in_dir(tempfile::tempdir().unwrap(), find_on_path("git"))
    }

    /// A second, empty fixture (own repo and state home).
    fn sibling(&self) -> Self {
        Self::in_dir(
            tempfile::tempdir_in(&self.root).unwrap(),
            self.real_git.clone(),
        )
    }

    fn in_dir(dir: TempDir, real_git: PathBuf) -> Self {
        let root = dir.path().to_path_buf();
        let fixture = Self {
            home: root.join("state"),
            repo: root.join("repo"),
            ctl: root.join("ctl"),
            real_git,
            root,
            _dir: dir,
        };
        for d in ["bin", "user-home", "ctl"] {
            fs::create_dir_all(fixture.root.join(d)).unwrap();
        }
        let wrapper = fixture.root.join("bin/git");
        fs::write(&wrapper, WRAPPER).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let out = fixture
            .real_git_cmd()
            .args(["init", "-q"])
            .arg(&fixture.repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        fixture
    }

    fn path_env(&self) -> String {
        format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap()
        )
    }

    fn tomte(&self) -> Command {
        self.tomte_with_home(&self.home)
    }

    fn tomte_with_home(&self, home: &std::path::Path) -> Command {
        self.tomte_at(home, &self.repo)
    }

    fn tomte_at(&self, home: &std::path::Path, repo: &std::path::Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tomte"));
        cmd.env_clear()
            .env("PATH", self.path_env())
            .env("HOME", self.root.join("user-home"))
            .env("TOMTE_TEST_REAL_GIT", &self.real_git)
            .env("TOMTE_TEST_GIT_CTL", &self.ctl)
            .arg("--home")
            .arg(home)
            .arg("--repo")
            .arg(repo);
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.tomte().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "tomte {args:?} failed: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "tomte {args:?} succeeded: {out:?}");
        String::from_utf8(out.stderr).unwrap()
    }

    fn show_json(&self, task: &str) -> Value {
        serde_json::from_str(&self.ok(&["task", "show", task, "--json"])).unwrap()
    }

    fn real_git_cmd(&self) -> Command {
        let mut cmd = Command::new(&self.real_git);
        cmd.env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", self.root.join("user-home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "owner")
            .env("GIT_AUTHOR_EMAIL", "owner@example.invalid")
            .env("GIT_COMMITTER_NAME", "owner")
            .env("GIT_COMMITTER_EMAIL", "owner@example.invalid");
        cmd
    }

    fn git(&self, args: &[&str], stdin: Option<&str>) -> String {
        let mut cmd = self.real_git_cmd();
        cmd.arg("-C").arg(&self.repo).args(args);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        if let Some(input) = stdin {
            use std::io::Write as _;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
        }
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn read_ref(&self, name: &str) -> Option<String> {
        let line = self.git(
            &["for-each-ref", "--format=%(objectname) %(refname)", name],
            None,
        );
        line.lines().find_map(|l| {
            l.split_once(' ')
                .filter(|(_, r)| *r == name)
                .map(|(o, _)| o.to_owned())
        })
    }

    fn tomte_refs(&self) -> String {
        self.git(&["for-each-ref", "refs/tomte/"], None)
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.home.join("tomte.db")).unwrap()
    }

    /// `(op_id, state)` of every journaled intent, oldest first.
    fn intents(&self) -> Vec<(String, String)> {
        let db = self.db();
        let mut stmt = db
            .prepare("SELECT op_id, state FROM intents ORDER BY created_at, rowid")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// The `kind` of each journaled event of `op`, in order.
    fn event_kinds(&self, op: &str) -> Vec<String> {
        let db = self.db();
        let mut stmt = db
            .prepare("SELECT event FROM intent_events WHERE op_id = ?1 ORDER BY seq")
            .unwrap();
        stmt.query_map([op], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|e| {
                let v: Value = serde_json::from_str(&e.unwrap()).unwrap();
                v["kind"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    fn set_mode(&self, mode: &str) {
        fs::write(self.ctl.join("mode"), mode).unwrap();
    }

    fn clear_mode(&self) {
        let _ = fs::remove_file(self.ctl.join("mode"));
    }

    fn release_child(&self) {
        fs::write(self.ctl.join("go"), "").unwrap();
    }

    /// Starts `tomte task add` and waits until the wrapper paused its CAS.
    fn add_until_paused(&self, mode: &str, title: &str) -> (Child, Paused) {
        self.until_paused(
            mode,
            &[
                "task",
                "add",
                "--title",
                title,
                "--accept",
                "survives the crash",
            ],
        )
    }

    /// Starts `tomte <args>` and waits until the wrapper paused its CAS.
    fn until_paused(&self, mode: &str, args: &[&str]) -> (Child, Paused) {
        let _ = fs::remove_file(self.ctl.join("pid"));
        let _ = fs::remove_file(self.ctl.join("go"));
        self.set_mode(mode);
        let child = self
            .tomte()
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid_file = self.ctl.join("pid");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !pid_file.exists() {
            assert!(
                Instant::now() < deadline,
                "CAS child never reached the pause"
            );
            sleep(Duration::from_millis(10));
        }
        let pid = fs::read_to_string(&pid_file).unwrap().trim().to_owned();
        let args = fs::read_to_string(self.ctl.join("args")).unwrap();
        // Task CAS children name the ref and its new value; fetches do not.
        let mut words = args.split_whitespace();
        let ref_name = words
            .find(|w| w.starts_with("refs/tomte/tasks/"))
            .unwrap_or_default();
        let new_oid = words.next().unwrap_or_default().to_owned();
        let task_id = ref_name.trim_start_matches("refs/tomte/tasks/").to_owned();
        (
            child,
            Paused {
                pid,
                task_id,
                new_oid,
            },
        )
    }
}

impl Drop for Fixture {
    /// Reaps a still-paused wrapper child even when an assertion failed, so
    /// no test leaves a process behind.
    fn drop(&mut self) {
        let _ = fs::remove_file(self.ctl.join("mode"));
        // Signal the recorded pid only while it is still this fixture's
        // wrapper: once that child exits, the pid may belong to anyone.
        let wrapper = self.root.join("bin/git");
        if let Ok(pid) = fs::read_to_string(self.ctl.join("pid"))
            && let Ok(cmdline) = fs::read(format!("/proc/{}/cmdline", pid.trim()))
            && cmdline
                .split(|b| *b == 0)
                .any(|arg| arg == wrapper.as_os_str().as_encoded_bytes())
        {
            kill_pid(pid.trim());
        }
    }
}

fn find_on_path(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap()
}

fn sigkill(child: &mut Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

fn kill_pid(pid: &str) {
    let _ = Command::new("kill").args(["-9", pid]).status();
}

fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn task_ref(task_id: &str) -> String {
    format!("refs/tomte/tasks/{task_id}")
}

fn first_word(stdout: &str) -> String {
    stdout.split_whitespace().next().unwrap().to_owned()
}

fn wait_gone(pid: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while alive(pid) {
        assert!(Instant::now() < deadline, "process {pid} did not exit");
        sleep(Duration::from_millis(10));
    }
}

/// Scenario 1. Catches a task written without a journaled CAS, or a
/// projection that does not return the exact spec.
#[test]
fn scenario_1_add_writes_journaled_task_ref_and_show_returns_exact_spec() {
    let f = Fixture::new();
    let out = f.ok(&[
        "task",
        "add",
        "--title",
        "Write the store",
        "--body",
        "Line one\nLine two",
        "--accept",
        "WAL is on",
        "--accept",
        "refs are CAS-updated",
    ]);
    let task_id = first_word(&out);
    assert!(out.contains("(#1)"), "{out}");

    let spec = f.show_json(&task_id);
    assert_eq!(spec["task_id"], task_id.as_str());
    assert_eq!(spec["alias"], 1);
    assert_eq!(spec["title"], "Write the store");
    assert_eq!(spec["body"], "Line one\nLine two");
    assert_eq!(
        spec["acceptance"],
        serde_json::json!(["WAL is on", "refs are CAS-updated"])
    );
    assert_eq!(spec["deps"], serde_json::json!([]));
    assert_eq!(spec["tombstone"], Value::Null);
    let head = f.read_ref(&task_ref(&task_id)).unwrap();
    assert_eq!(spec["head_oid"], head.as_str());
    assert_eq!(f.show_json("#1"), spec);

    // The ref holds one versioned operation commit.
    let op: Value =
        serde_json::from_str(&f.git(&["cat-file", "blob", &format!("{head}:op.json")], None))
            .unwrap();
    assert_eq!(op["schema"], 1);
    assert_eq!(op["op"]["kind"], "create");
    assert_eq!(op["op"]["task_id"], task_id.as_str());
    assert_eq!(f.git(&["rev-list", "--count", &head], None), "1");

    // One intent, dispatched then settled by the CAS exit; nothing left pinned.
    let intents = f.intents();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].1, "ObservedApplied");
    assert_eq!(
        f.event_kinds(&intents[0].0),
        ["dispatch", "authoritative_success"]
    );
    assert_eq!(f.tomte_refs().lines().count(), 1, "{}", f.tomte_refs());
    assert_eq!(fs::read_dir(f.home.join("ops")).unwrap().count(), 0);
}

/// Scenario 2, dead child. Catches settling without quiescence, or
/// mistaking a dead CAS for an applied one.
#[test]
fn scenario_2_crash_before_cas_with_dead_child_settles_not_applied() {
    let f = Fixture::new();
    let (mut tomte, paused) = f.add_until_paused("before-cas", "Crash before CAS");
    let ref_name = task_ref(&paused.task_id);

    // Journal before CAS: `Executing` is durable while the ref is untouched.
    let intents = f.intents();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].1, "Executing");
    assert_eq!(f.read_ref(&ref_name), None);

    sigkill(&mut tomte);
    kill_pid(&paused.pid);
    f.clear_mode();

    let why = f.ok(&["why", &intents[0].0]);
    assert!(why.contains("is ObservedNotApplied"), "{why}");
    assert_eq!(f.read_ref(&ref_name), None);
    assert_eq!(
        f.event_kinds(&intents[0].0),
        [
            "dispatch",
            "daemon_restarted",
            "observation_taken",
            "observation_committed"
        ]
    );
    let stderr = f.fails(&["task", "show", &paused.task_id]);
    assert!(stderr.contains("not found"), "{stderr}");

    // The settled intent no longer blocks the ref's lifecycle or other tasks.
    let other = first_word(&f.ok(&["task", "add", "--title", "After recovery"]));
    assert_eq!(f.show_json(&other)["title"], "After recovery");
    assert!(
        f.tomte_refs()
            .lines()
            .all(|l| !l.contains("refs/tomte/staging/"))
    );
}

/// Scenario 2, surviving child. Catches settling `ObservedNotApplied` from a
/// ref read while the CAS child that may still apply it is alive.
#[test]
fn scenario_2_crash_before_cas_with_surviving_child_waits_for_quiescence() {
    let f = Fixture::new();
    let (mut tomte, paused) = f.add_until_paused("before-cas", "Surviving child");
    let ref_name = task_ref(&paused.task_id);

    // Single writer: a second engine cannot start while the first runs.
    let stderr = f.fails(&["why", &paused.task_id]);
    assert!(stderr.contains("writer lock"), "{stderr}");
    // Nor can a second state home take over the same repository.
    let out = f
        .tomte_with_home(&f.root.join("other-state"))
        .args(["task", "show", "#1"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("writer lock"),
        "{out:?}"
    );

    sigkill(&mut tomte);
    assert!(alive(&paused.pid), "the CAS child must outlive tomted");

    // The ref still reads `expected_old`, but the child is alive: no settlement.
    let out = f
        .tomte()
        .args(["--quiescence-wait-ms", "200", "why", &paused.task_id])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let why = String::from_utf8(out.stdout.clone()).unwrap();
    assert!(why.contains("is OutcomeUnknown"), "{why}");
    assert!(why.contains("wakes on:"), "{why}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("still running"),
        "{out:?}"
    );
    let op = f.intents()[0].0.clone();
    assert_eq!(f.event_kinds(&op), ["dispatch", "daemon_restarted"]);
    // Whole-store operations wait for the child too.
    for args in [
        vec!["tasks", "reindex"],
        vec!["backup", f.root.join("early-backup").to_str().unwrap()],
    ] {
        let out = f
            .tomte()
            .arg("--quiescence-wait-ms")
            .arg("100")
            .args(&args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("still running"),
            "{out:?}"
        );
    }
    assert!(!f.root.join("early-backup").exists());
    assert_eq!(f.read_ref(&ref_name), None);

    // Recovery waits; the child then applies the CAS and exits.
    let waiting = f
        .tomte()
        .args(["why", &paused.task_id])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    sleep(Duration::from_millis(300));
    f.release_child();
    let out = waiting.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let why = String::from_utf8(out.stdout).unwrap();
    assert!(why.contains("is ObservedApplied"), "{why}");
    wait_gone(&paused.pid);
    assert_eq!(f.read_ref(&ref_name), Some(paused.new_oid.clone()));
    assert_eq!(f.show_json(&paused.task_id)["title"], "Surviving child");
}

/// Scenario 3. Catches a lost settlement after the CAS, or a replayed CAS
/// that writes a duplicate operation.
#[test]
fn scenario_3_crash_after_cas_before_settle_reconciles_applied_once() {
    let f = Fixture::new();
    let (mut tomte, paused) = f.add_until_paused("after-cas", "Crash after CAS");
    let ref_name = task_ref(&paused.task_id);
    assert_eq!(f.read_ref(&ref_name), Some(paused.new_oid.clone()));
    assert_eq!(f.intents()[0].1, "Executing");

    sigkill(&mut tomte);
    kill_pid(&paused.pid);
    f.clear_mode();

    let spec = f.show_json(&paused.task_id);
    assert_eq!(spec["title"], "Crash after CAS");
    assert_eq!(spec["head_oid"], paused.new_oid.as_str());
    let intents = f.intents();
    assert_eq!(intents.len(), 1, "no duplicate intent");
    assert_eq!(intents[0].1, "ObservedApplied");
    assert_eq!(
        f.event_kinds(&intents[0].0),
        [
            "dispatch",
            "daemon_restarted",
            "observation_taken",
            "observation_committed"
        ]
    );
    assert_eq!(
        f.git(&["rev-list", "--count", &ref_name], None),
        "1",
        "no duplicate op"
    );
    assert_eq!(f.read_ref(&ref_name), Some(paused.new_oid));
    let why = f.ok(&["why", &paused.task_id]);
    assert!(why.contains("is ObservedApplied"), "{why}");
}

/// Scenario 4. Catches recovery "repairing" an owner's ref edit or settling
/// on a value that is neither the expected old nor new one.
#[test]
fn scenario_4_unexpected_ref_edit_is_recorded_and_never_overwritten() {
    let f = Fixture::new();
    let (mut tomte, paused) = f.add_until_paused("before-cas", "Owner edits the ref");
    let ref_name = task_ref(&paused.task_id);
    sigkill(&mut tomte);
    kill_pid(&paused.pid);
    f.clear_mode();
    let op = f.intents()[0].0.clone();
    assert_eq!(f.intents()[0].1, "Executing");

    // The owner points the ref at OidExt while the intent is unresolved.
    let tree = f.git(&["mktree"], Some(""));
    let oid_ext = f.git(&["commit-tree", &tree, "-m", "owner edit"], None);
    f.git(&["update-ref", &ref_name, &oid_ext], None);

    let why = f.ok(&["why", &paused.task_id]);
    assert!(why.contains("is OutcomeUnknown"), "{why}");
    assert!(why.contains(&oid_ext), "{why}");
    assert!(why.contains("divergence recorded"), "{why}");
    assert!(why.contains("owner"), "{why}");
    assert_eq!(f.read_ref(&ref_name), Some(oid_ext.clone()));
    let events = f.event_kinds(&op);

    // Another restart neither re-probes nor touches the owner's value.
    let again = f.ok(&["why", &op]);
    assert_eq!(again, why);
    assert_eq!(f.event_kinds(&op), events);
    let count: i64 = f
        .db()
        .query_row(
            "SELECT count(*) FROM divergences WHERE op_id = ?1",
            [&op],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);

    // The parked intent's replay capsule carries its divergence, replays to
    // its parked state, and is the same bytes when sealed again.
    let capsule_text = f.ok(&["capsule", &op]);
    let capsule: Value = serde_json::from_str(&capsule_text).unwrap();
    assert_eq!(capsule["schema_version"], 1);
    assert_eq!(capsule["intents"][0]["state"], "OutcomeUnknown");
    assert_eq!(capsule["divergences"][0]["observed"], oid_ext.as_str());
    assert_eq!(f.ok(&["capsule", &paused.task_id]), capsule_text);

    // The ref stays serialized behind the parked intent; other tasks do not.
    let stderr = f.fails(&["task", "rm", &paused.task_id, "--reason", "retry"]);
    assert!(stderr.contains("unresolved intent"), "{stderr}");
    assert_eq!(f.read_ref(&ref_name), Some(oid_ext));
    f.ok(&["task", "add", "--title", "Unrelated task"]);

    // A second state home cannot journal this repository's refs, nor sweep
    // the parked intent's retention pin.
    let out = f
        .tomte_with_home(&f.root.join("other-state"))
        .args(["tasks", "reindex"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("owned by state home"),
        "{out:?}"
    );
    assert!(f.read_ref(&format!("refs/tomte/staging/{op}")).is_some());

    let resolve = [
        "intent",
        "resolve",
        &op,
        "--decision",
        "not-applied",
        "--rationale",
    ];
    let mut bad = resolve.to_vec();
    bad.push("  ");
    f.fails(&bad);
    let mut accepted = resolve.to_vec();
    accepted.push("Checked the owner edit");
    assert!(f.ok(&accepted).contains("ResolvedByOwner"));
    f.fails(&accepted);
    assert!(f.read_ref(&format!("refs/tomte/staging/{op}")).is_none());
}

/// Scenario 12a. Catches a reindex that loses specs, or that rewrites the
/// SQLite-owned journal or aliases.
#[test]
fn scenario_12a_reindex_rebuilds_specs_and_keeps_intents_and_aliases() {
    let f = Fixture::new();
    let a = first_word(&f.ok(&["task", "add", "--title", "A", "--accept", "a-1"]));
    let b = first_word(&f.ok(&["task", "add", "--title", "B", "--dep", "#1"]));
    f.ok(&["task", "rm", "#1", "--reason", "superseded by B"]);
    let before = (f.show_json(&a), f.show_json(&b));
    assert_eq!(before.0["tombstone"], "superseded by B");
    assert_eq!(before.1["deps"], serde_json::json!([a.as_str()]));
    let snapshot = |f: &Fixture| {
        let db = f.db();
        let dump = |sql: &str| -> Vec<String> {
            let mut stmt = db.prepare(sql).unwrap();
            stmt.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        (
            dump("SELECT op_id || ' ' || state FROM intents ORDER BY op_id"),
            dump("SELECT op_id || seq || event FROM intent_events ORDER BY op_id, seq"),
            dump("SELECT alias || ' ' || task_id FROM task_aliases ORDER BY alias"),
        )
    };
    let owned = snapshot(&f);

    f.db().execute("DELETE FROM task_specs", []).unwrap();
    f.fails(&["task", "show", &a]);

    let out = f.ok(&["tasks", "reindex"]);
    assert!(out.contains("reindexed 2 tasks"), "{out}");
    assert_eq!((f.show_json(&a), f.show_json(&b)), before);
    assert_eq!(snapshot(&f), owned);
}

/// Catches a reindex that skips or half-applies an operation log it cannot
/// read, instead of failing loudly with the projection intact.
#[test]
fn reindex_fails_loudly_on_unknown_schema_and_keeps_the_projection() {
    let f = Fixture::new();
    let a = first_word(&f.ok(&["task", "add", "--title", "A"]));
    let b = first_word(&f.ok(&["task", "add", "--title", "B"]));
    // A partial rebuild would restore B before failing on the bad ref.
    f.db()
        .execute("DELETE FROM task_specs WHERE task_id = ?1", [&b])
        .unwrap();
    let blob = f.git(
        &["hash-object", "-w", "--stdin"],
        Some(r#"{"schema":99,"op":{"kind":"create"}}"#),
    );
    let tree = f.git(&["mktree"], Some(&format!("100644 blob {blob}\top.json\n")));
    let commit = f.git(&["commit-tree", &tree, "-m", "future"], None);
    f.git(
        &[
            "update-ref",
            "refs/tomte/tasks/tm-zzzzzzzzzzzzzzzz",
            &commit,
        ],
        None,
    );

    let stderr = f.fails(&["tasks", "reindex"]);
    assert!(
        stderr.contains("unsupported operation schema 99"),
        "{stderr}"
    );
    assert_eq!(f.show_json(&a)["title"], "A");
    f.fails(&["task", "show", &b]);
}

/// Catches a recovery or a CAS that follows a symbolic task ref onto the
/// branch it names.
#[test]
fn symbolic_task_refs_are_refused_and_their_target_is_untouched() {
    let f = Fixture::new();
    let a = first_word(&f.ok(&["task", "add", "--title", "A"]));
    let head = f.read_ref(&task_ref(&a)).unwrap();
    f.git(&["update-ref", "refs/heads/victim", &head], None);
    f.git(
        &[
            "symbolic-ref",
            "refs/tomte/tasks/tm-0000000000000000",
            "refs/heads/victim",
        ],
        None,
    );

    let stderr = f.fails(&["tasks", "reindex"]);
    assert!(stderr.contains("symbolic ref"), "{stderr}");
    let stderr = f.fails(&["task", "rm", "tm-0000000000000000", "--reason", "x"]);
    assert!(stderr.contains("symbolic ref"), "{stderr}");
    assert_eq!(f.read_ref("refs/heads/victim"), Some(head));
}

/// Scenario 1 and 4 at the CAS itself. Catches an unconditional ref write
/// replacing the compare-and-swap: the owner moves the ref after the intent
/// is journaled and before the CAS runs, for a create (expected absent) and
/// a tombstone (expected at the old head).
#[test]
fn cas_refuses_an_owner_edit_made_after_journaling() {
    let f = Fixture::new();
    let tree = f.git(&["mktree"], Some(""));
    let oid_ext = f.git(&["commit-tree", &tree, "-m", "owner edit"], None);

    let (tomte, paused) = f.add_until_paused("before-cas", "Raced create");
    f.git(&["update-ref", &task_ref(&paused.task_id), &oid_ext], None);
    f.release_child();
    let out = tomte.wait_with_output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("outcome of"),
        "{out:?}"
    );
    assert_eq!(
        f.read_ref(&task_ref(&paused.task_id)),
        Some(oid_ext.clone())
    );
    let why = f.ok(&["why", &paused.task_id]);
    assert!(why.contains("divergence recorded"), "{why}");
    f.clear_mode();

    let b = first_word(&f.ok(&["task", "add", "--title", "B"]));
    let (tomte, paused) = f.until_paused("before-cas", &["task", "rm", &b, "--reason", "raced"]);
    assert_eq!(paused.task_id, b);
    f.git(&["update-ref", &task_ref(&b), &oid_ext], None);
    f.release_child();
    let out = tomte.wait_with_output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(f.read_ref(&task_ref(&b)), Some(oid_ext));
    f.clear_mode();
    let why = f.ok(&["why", &b]);
    assert!(why.contains("is OutcomeUnknown"), "{why}");
}

/// Catches backup or restore paths resolved against the repository instead
/// of the working directory.
#[test]
fn backup_and_restore_resolve_relative_paths_against_the_cwd() {
    let f = Fixture::new();
    let a = first_word(&f.ok(&["task", "add", "--title", "A"]));
    let cwd = f.root.join("elsewhere");
    fs::create_dir_all(&cwd).unwrap();
    let out = f
        .tomte()
        .current_dir(&cwd)
        .args(["backup", "snap"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(cwd.join("snap/refs.bundle").is_file());
    assert!(cwd.join("snap/tomte.db").is_file());

    let g = f.sibling();
    let out = g
        .tomte()
        .current_dir(&cwd)
        .args(["restore", "snap"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(g.show_json(&a)["title"], "A");
}

/// Catches a resumed restore racing the fetch child of the killed one:
/// while that child lives, rerunning the restore is refused.
#[test]
fn restore_resume_waits_for_a_surviving_fetch_child() {
    let f = Fixture::new();
    let a = first_word(&f.ok(&["task", "add", "--title", "A"]));
    let dest = f.root.join("backup");
    f.ok(&["backup", dest.to_str().unwrap()]);

    let g = f.sibling();
    let (mut tomte, paused) = g.until_paused("fetch-pause", &["restore", dest.to_str().unwrap()]);
    sigkill(&mut tomte);
    assert!(alive(&paused.pid), "the fetch child must outlive tomte");
    // A resume that ignored the live child would fetch again; let that run
    // through so a broken guard fails here instead of hanging.
    g.clear_mode();

    // The fetch lock is the repository's, so it refuses every state home:
    // this one resuming or opening, and another one restoring or opening.
    let other_home = g.root.join("other-state");
    let attempts: [(&std::path::Path, Vec<&str>); 4] = [
        (&g.home, vec!["restore", dest.to_str().unwrap()]),
        (&g.home, vec!["task", "show", &a]),
        (&other_home, vec!["restore", dest.to_str().unwrap()]),
        (&other_home, vec!["task", "show", &a]),
    ];
    for (home, args) in attempts {
        let out = g
            .tomte_with_home(home)
            .args(["--quiescence-wait-ms", "100"])
            .args(&args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("git fetch into"),
            "{args:?}: {out:?}"
        );
    }
    assert!(!other_home.join("tomte.db").exists());

    g.release_child();
    wait_gone(&paused.pid);
    let stderr = g.fails(&["task", "show", &a]);
    assert!(stderr.contains("interrupted restore"), "{stderr}");
    g.ok(&["restore", dest.to_str().unwrap()]);
    assert_eq!(g.show_json(&a), f.show_json(&a));
    assert!(!g.home.join("restore-in-progress").exists());
}

/// Catches a resume that trusts any marker: after a restore killed with its
/// fetch child, rerunning it with another backup or into another repository
/// is refused, and the original restore still completes.
#[test]
fn restore_resume_after_a_dead_fetch_child_checks_backup_and_repo() {
    let f = Fixture::new();
    let a = first_word(&f.ok(&["task", "add", "--title", "A"]));
    let dest = f.root.join("backup");
    f.ok(&["backup", dest.to_str().unwrap()]);
    f.ok(&["task", "add", "--title", "B"]);
    let other_backup = f.root.join("backup-2");
    f.ok(&["backup", other_backup.to_str().unwrap()]);

    let g = f.sibling();
    let (mut tomte, paused) = g.until_paused("fetch-pause", &["restore", dest.to_str().unwrap()]);
    sigkill(&mut tomte);
    kill_pid(&paused.pid);
    g.clear_mode();
    let marker: Value =
        serde_json::from_str(&fs::read_to_string(g.home.join("restore-in-progress")).unwrap())
            .unwrap();
    assert_eq!(marker["phase"], "fetching");

    let stderr = g.fails(&["restore", other_backup.to_str().unwrap()]);
    assert!(stderr.contains("different backup"), "{stderr}");
    let other_repo = g.root.join("other-repo");
    g.git(&["init", "-q", other_repo.to_str().unwrap()], None);
    let out = g
        .tomte_at(&g.home, &other_repo)
        .args(["restore", dest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("interrupted restore into repository"),
        "{out:?}"
    );

    g.ok(&["restore", dest.to_str().unwrap()]);
    assert_eq!(g.show_json(&a), f.show_json(&a));
    g.fails(&["task", "show", "#2"]);
}

/// Catches an open that is refused for a home bound to another repository
/// but still rewrites that repository's ownership record.
#[test]
fn refused_open_leaves_the_other_repository_ownership_alone() {
    let f = Fixture::new();
    f.ok(&["task", "add", "--title", "A"]);
    let owner_marker = |fx: &Fixture| fs::read(fx.repo.join(".git/tomte-owner")).ok();

    // Repository B owned by its own home.
    let g = f.sibling();
    g.ok(&["task", "add", "--title", "B"]);
    let before = owner_marker(&g);
    assert!(before.is_some());
    // Repository C never opened.
    let h = f.sibling();

    for (target, expected) in [(&g, before), (&h, None)] {
        let out = f
            .tomte_at(&f.home, &target.repo)
            .args(["task", "show", "#1"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("bound to repository"),
            "{out:?}"
        );
        assert_eq!(owner_marker(target), expected);
    }
    assert_eq!(g.show_json("#1")["title"], "B");
    h.ok(&["task", "add", "--title", "C"]);
}

/// Scenario 12b. Catches a backup whose database and refs disagree, or a
/// restore that loses specs, aliases or journal history.
#[test]
fn scenario_12b_backup_restores_into_an_empty_fixture() {
    let f = Fixture::new();
    let a = first_word(&f.ok(&["task", "add", "--title", "A", "--accept", "x"]));
    let b = first_word(&f.ok(&["task", "add", "--title", "B", "--dep", &a]));
    f.ok(&["task", "rm", &b, "--reason", "not needed"]);
    let specs = (f.show_json(&a), f.show_json(&b));
    let refs = f.tomte_refs();
    let intents = f.intents();

    let attempt = tomte_core::ids::AttemptId::new("attempt-backup").unwrap();
    let budget = {
        let mut store = tomted::store::Store::open(&f.home.join(tomted::engine::DB_FILE)).unwrap();
        store.insert_attempt(&attempt, &a, 1).unwrap();
        store.set_attempt_budget(&attempt, 5, 2, 2).unwrap()
    };
    let dest = f.root.join("backup");
    f.ok(&["backup", dest.to_str().unwrap()]);
    let stderr = f.fails(&["backup", dest.to_str().unwrap()]);
    assert!(stderr.contains("already exists"), "{stderr}");

    let g = f.sibling();
    let out = g.ok(&["restore", dest.to_str().unwrap()]);
    assert!(out.contains("projection matches refs"), "{out}");
    assert_eq!((g.show_json(&a), g.show_json(&b)), specs);
    assert_eq!(g.tomte_refs(), refs);
    assert_eq!(g.intents(), intents);
    let restored =
        tomted::store::Store::open_read_only(&g.home.join(tomted::engine::DB_FILE)).unwrap();
    assert_eq!(&restored.attempt_budget(&attempt).unwrap(), budget.budget());
    let original_epoch: String = f
        .db()
        .query_row("SELECT epoch FROM sse_epoch", [], |r| r.get(0))
        .unwrap();
    let (_, restored_epoch, _) = restored.shift_snapshot(|_| Ok(())).unwrap();
    assert_ne!(original_epoch, restored_epoch);
    let why = g.ok(&["why", "#2"]);
    assert!(why.contains("is ObservedApplied"), "{why}");
    let c = g.ok(&["task", "add", "--title", "C"]);
    assert!(c.contains("(#3)"), "{c}");

    // A restore never overwrites existing state.
    let stderr = g.fails(&["restore", dest.to_str().unwrap()]);
    assert!(stderr.contains("already has a database"), "{stderr}");
}
