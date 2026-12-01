//! S1 closure: the integrated `tomte` binary end to end on the real host
//! kernel. `tomte init` (disclosure refused, then accepted), `task add`,
//! `try` with a deterministic mock `claude` inside the Tier-1 sandbox that
//! commits and submits through the broker socket, the trusted push and the
//! mock GitHub PR, sanitized excerpts and sealed capsules, `status`, `why`
//! and human-merge observation, once with an in-process daemon and once
//! through `tomte serve` and its scheduled observer. In between, a session
//! cut off after its PR (no Change, no capsules) is finished by the next
//! daemon start.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use rusqlite::Connection;
use serde_json::Value;

use crate::common::github::*;
use crate::common::*;

/// A token the mock prints: GitHub-shaped, so redaction must catch it.
const LEAKED: &str = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// Bytes of filler the mock prints after submitting: more than the 64 KiB
/// excerpt cap of one Launch.
const FILLER: usize = 70 * 1024;

/// The mock agent: prints its context and a secret, checks its API key is
/// readable, commits one file and submits HEAD with the helper's broker
/// client, as the prompt asks; then floods its terminal past the cap.
fn mock_claude(dir: &Path) -> PathBuf {
    let path = dir.join("claude");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\n\
             printf '\\033[1mmock claude\\033[0m in %s for %s\\n' \"$(pwd)\" \"$TOMTE_TASK_ID\"\n\
             test -n \"$TOMTE_BROKER_TOKEN\" && echo token-in-env\n\
             head -n 1 /run/tomte/launch-*-g1-brief.md\n\
             test -s /run/tomte/anthropic-api-key && echo key-readable\n\
             echo \"debug: GITHUB_TOKEN={LEAKED}\"\n\
             echo \"$TOMTE_LAUNCH_ID\" > feature.txt\n\
             git add feature.txt\n\
             git -c user.name=agent -c user.email=agent@invalid commit -q -m 'add feature'\n\
             /run/tomte-helper/tomted submit HEAD || exit 7\n\
             echo mock done\n\
             yes 'filler line' | head -c {FILLER}\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

struct Closure {
    _tmp: TempDir,
    home: PathBuf,
    repo: PathBuf,
    remote: PathBuf,
    claude: PathBuf,
    key: PathBuf,
    github: MockGitHub,
}

impl Closure {
    fn new(tag: &str) -> Self {
        require_tier1();
        let tmp = TempDir::new(tag);
        let repo = fixture_repo(tmp.path());
        let remote = bare_remote(tmp.path(), &repo);
        let github = MockGitHub::start(&remote);
        let key = tmp.path().join("anthropic-key");
        fs::write(&key, "sk-ant-mock-key\n").unwrap();
        Self {
            key,
            home: tmp.path().join("state"),
            claude: mock_claude(tmp.path()),
            repo,
            remote,
            github,
            _tmp: tmp,
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(tomte_bin());
        cmd.arg("--home")
            .arg(&self.home)
            .args(args)
            .current_dir(&self.repo)
            .env_remove("TOMTE_HOME")
            .env_remove("TOMTE_REPO")
            .stdin(Stdio::null());
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "tomte {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn init(&self) {
        let out = self.ok(&[
            "init",
            "--accept-disclosure",
            "--claude-bin",
            self.claude.to_str().unwrap(),
            "--api-key-file",
            self.key.to_str().unwrap(),
            "--remote",
            self.remote.to_str().unwrap(),
            "--forge-repo",
            REPO,
            "--forge-api",
            self.github.url(),
            "--observe-interval-secs",
            "1",
        ]);
        assert!(
            out.contains("host probe: Tier-1 isolation available"),
            "{out}"
        );
    }

    fn add_task(&self, title: &str) -> String {
        self.ok(&[
            "task",
            "add",
            "--title",
            title,
            "--accept",
            "feature.txt exists",
        ])
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
    }

    fn status_json(&self) -> Value {
        serde_json::from_str(&self.ok(&["status", "--json", "--offline"])).unwrap()
    }

    /// The latest Attempt of `task` in `tomte status --json`.
    fn attempt(&self, task: &str) -> Value {
        let status = self.status_json();
        status["report"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["task_id"] == task)
            .unwrap()["attempt"]
            .clone()
    }

    fn db(&self) -> Connection {
        Connection::open(self.home.join("tomte.db")).unwrap()
    }

    fn serve(&self) -> Serving {
        let serving = Serving(
            self.cmd(&["serve"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let socket = self.home.join("control/owner.sock");
        wait_for("tomte serve", Duration::from_secs(30), || {
            std::os::unix::net::UnixStream::connect(&socket).is_ok()
        });
        serving
    }
}

fn count(db: &Connection, sql: &str, arg: &str) -> i64 {
    db.query_row(sql, [arg], |r| r.get(0)).unwrap()
}

/// The capsules sealed for `launch` and for its submission's intents.
fn capsules(c: &Closure, launch: &str, sub: &Value) -> [i64; 3] {
    let db = c.db();
    let sealed = |subject: String| {
        count(
            &db,
            "SELECT count(*) FROM replay_capsules WHERE subject = ?1",
            &subject,
        )
    };
    [
        sealed(format!("launch:{launch}")),
        sealed(format!("intent:{}", sub["push"]["op"].as_str().unwrap())),
        sealed(format!("intent:{}", sub["pr"]["op"].as_str().unwrap())),
    ]
}

/// Checks what one finished `try` left: a Completed Launch, the exact
/// candidate pushed and one PR, redacted excerpts, sealed capsules.
fn assert_tried(c: &Closure, task: &str, pr: u64) -> String {
    let attempt = c.attempt(task);
    assert_eq!(attempt["state"], "PreparedForHuman", "{attempt}");
    assert_eq!(attempt["launches"][0]["state"], "Completed", "{attempt}");
    let launch = attempt["launches"][0]["launch"]
        .as_str()
        .unwrap()
        .to_owned();
    let sub = &attempt["submissions"][0];
    assert_eq!(sub["push"]["state"], "ObservedApplied", "{attempt}");
    assert_eq!(sub["pr"]["state"], "ObservedApplied", "{attempt}");
    assert_eq!(sub["pr"]["number"], pr, "{attempt}");
    assert_eq!(sub["change"], "OpenPrepared", "{attempt}");
    let candidate = sub["candidate"].as_str().unwrap();
    assert_eq!(
        branch_head(&c.remote, &format!("tomte/{launch}")).as_deref(),
        Some(candidate)
    );
    assert!(c.github.prs().iter().any(|p| p.number == pr && p.open));

    let db = c.db();
    let mut stmt = db
        .prepare("SELECT text FROM excerpts WHERE launch_id = ?1 ORDER BY seq")
        .unwrap();
    let text: String = stmt
        .query_map([&launch], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(text.contains("mock claude in /work"), "{text}");
    assert!(text.contains("token-in-env"), "{text}");
    assert!(text.contains(&format!("# Task {task}")), "{text}");
    assert!(text.contains("[REDACTED"), "{text}");
    assert!(!text.contains(LEAKED), "secret recorded: {text}");
    assert!(
        !text.contains('\u{1b}'),
        "terminal escapes recorded: {text:?}"
    );
    assert!(text.contains("key-readable"), "{text}");
    assert!(text.contains("mock done"), "{text}");
    // The filler hit the per-Launch cap: the excerpts stop at 64 KiB and a
    // gap marker records the rest.
    assert!(text.len() <= 64 * 1024, "{} excerpt bytes", text.len());
    let gaps: Vec<String> = db
        .prepare("SELECT class || ':' || reason || ':' || dropped_bytes || '@' || after_seq FROM recording_gaps WHERE launch_id = ?1")
        .unwrap()
        .query_map([&launch], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        text.len() > 60 * 1024,
        "{} excerpt bytes, gaps {gaps:?}",
        text.len()
    );
    let capped = count(
        &db,
        "SELECT count(*) FROM recording_gaps
         WHERE launch_id = ?1 AND class = 'excerpt' AND reason = 'launch_cap'",
        &launch,
    );
    assert_eq!(capped, 1);
    // Raw recording is off: only its gap marker.
    let raw: i64 = db
        .query_row("SELECT count(*) FROM raw_records", [], |r| r.get(0))
        .unwrap();
    assert_eq!(raw, 0);
    let raw_off = count(
        &db,
        "SELECT count(*) FROM recording_gaps
         WHERE launch_id = ?1 AND class = 'raw' AND reason = 'raw_disabled'",
        &launch,
    );
    assert_eq!(raw_off, 1);
    assert_eq!(capsules(c, &launch, sub), [1, 1, 1]);
    // The API key did not outlive the Launch.
    let key = c
        .home
        .join(format!("launches/{launch}/sock/anthropic-api-key"));
    assert!(!key.exists(), "{} left behind", key.display());
    // Neither the prompt nor the key is in the journaled manifest.
    let manifest: String = db
        .query_row(
            "SELECT manifest FROM launches WHERE launch_id = ?1",
            [&launch],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!manifest.contains("feature.txt exists"), "{manifest}");
    assert!(!manifest.contains("sk-ant-mock-key"), "{manifest}");
    launch
}

struct Serving(Child);

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The whole S1 flow against the integrated binary. Catches any break
/// between init, the runtime adapter, the sandbox, the broker, the
/// recorder, the persisted Change and the observer.
#[test]
fn s1_closure_init_try_status_why_and_human_merge() {
    let c = Closure::new("s1c");

    // The disclosure is shown and, unaccepted, nothing is written.
    let refused = c.run(&[
        "init",
        "--skip-probe",
        "--claude-bin",
        c.claude.to_str().unwrap(),
    ]);
    assert_eq!(refused.status.code(), Some(3), "{refused:?}");
    let shown = String::from_utf8_lossy(&refused.stdout);
    assert!(
        shown.contains("Confidentiality Disclosure") && shown.contains("Anthropic"),
        "{shown}"
    );
    assert!(!c.home.join("tomte.toml").exists());
    let not_init = c.run(&["try", "#1"]);
    assert!(!not_init.status.success());
    assert!(
        String::from_utf8_lossy(&not_init.stderr).contains("tomte init"),
        "{not_init:?}"
    );

    c.init();
    let first = c.add_task("Add the feature file");

    // In-process daemon: no tomted is serving this home.
    let tried = c.ok(&["try", &first]);
    assert!(tried.contains("mock claude in /work"), "{tried}");
    assert!(!tried.contains(LEAKED), "{tried}");
    assert!(tried.contains("PreparedForHuman"), "{tried}");
    let launch = assert_tried(&c, &first, 1);
    let status = c.ok(&["status", "--offline"]);
    assert!(status.contains("tomted: not running"), "{status}");
    assert!(
        status.contains(&format!("launch {launch}: Completed")),
        "{status}"
    );
    assert!(
        status.contains("change: OpenPrepared (PR #1 in acme/widgets)"),
        "{status}"
    );
    // The task has an open PR: a second Attempt is refused.
    let again = c.run(&["try", &first]);
    assert!(!again.status.success(), "{again:?}");
    let refused = String::from_utf8_lossy(&again.stderr);
    assert!(
        refused.contains("already has attempt") && refused.contains("PR"),
        "{again:?}"
    );

    // A session cut off after its PR was created: no Change and no capsules
    // were recorded, and a key file was left behind. The next daemon start
    // finishes all three.
    let sub = c.attempt(&first)["submissions"][0].clone();
    let key = c
        .home
        .join(format!("launches/{launch}/sock/anthropic-api-key"));
    {
        let db = c.db();
        let push = sub["push"]["op"].as_str().unwrap();
        db.execute("DELETE FROM change_events WHERE push_op = ?1", [push])
            .unwrap();
        db.execute("DELETE FROM changes WHERE push_op = ?1", [push])
            .unwrap();
        // Partly sealed: the Launch capsule made it, the intent capsules
        // did not. Recovery must not skip them for that.
        db.execute(
            "DELETE FROM replay_capsules WHERE subject LIKE 'intent:%'",
            [],
        )
        .unwrap();
        fs::write(&key, "sk-ant-mock-key").unwrap();
    }
    assert_eq!(capsules(&c, &launch, &sub), [1, 0, 0]);
    let cut_off = c.attempt(&first);
    assert_eq!(cut_off["state"], "Active", "{cut_off}");
    assert_eq!(cut_off["submissions"][0]["change"], Value::Null);
    let serving = c.serve();
    wait_for(
        "the restarted daemon tracks the Change and seals the capsules",
        Duration::from_secs(30),
        || {
            c.attempt(&first)["submissions"][0]["change"] == "OpenPrepared"
                && capsules(&c, &launch, &sub) == [1, 1, 1]
        },
    );
    assert_eq!(c.attempt(&first)["state"], "PreparedForHuman");
    assert!(!key.exists(), "abandoned key not swept");
    // Writes need the daemon stopped.
    let blocked = c.add_task_while_serving_fails();
    assert!(blocked.contains("writer lock"), "{blocked}");
    drop(serving);

    // A human merges the exact prepared head; `status` observes it.
    c.github.merge(1);
    let status = c.ok(&["status"]);
    assert!(status.contains("LandedMatchingCandidate"), "{status}");
    assert!(status.contains("Succeeded (derived)"), "{status}");
    let why = c.ok(&["why", &first]);
    assert!(
        why.contains("attempt") && why.contains("Succeeded"),
        "{why}"
    );

    // Through `tomte serve`: try streams from the daemon, status and why
    // read while it holds the writer lock, and its observer sees the merge.
    let second = c.add_task("Second feature");
    let serving = c.serve();
    // Recovery at this second start finds nothing left to seal.
    assert_eq!(capsules(&c, &launch, &sub), [1, 1, 1]);
    let tried = c.ok(&["try", &second]);
    assert!(tried.contains("mock claude in /work"), "{tried}");
    assert_tried(&c, &second, 2);
    let status = c.ok(&["status", "--offline"]);
    assert!(status.contains("tomted: serving"), "{status}");
    c.github.merge(2);
    wait_for(
        "the daemon observer sees the merge",
        Duration::from_secs(30),
        || c.attempt(&second)["state"] == "Succeeded",
    );
    let why = c.ok(&["why", &second]);
    assert!(why.contains("LandedMatchingCandidate"), "{why}");
    drop(serving);
}

impl Closure {
    /// `task add` while a daemon holds the writer lock: refused, naming it.
    fn add_task_while_serving_fails(&self) -> String {
        let out = self.run(&["task", "add", "--title", "blocked"]);
        assert!(!out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
}
