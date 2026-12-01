//! Exercise the owner CLI across the v5 migration and the serving writer.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod common;

use common::{fixture_repo, git, github::*, tomte_bin, wait_for};
use rusqlite::{Connection, params};
use std::path::PathBuf;
use std::process::{Child, Command, Output};
use std::time::Duration;
use tomte_core::fence::Admission;
use tomte_core::ids::{BranchName, Oid, OpId, RefValue, Remote, Repo};
use tomte_core::intent::{Intent, IntentEvent, IntentTarget, SuccessEvidence};
use tomted::config::{DisclosureAck, ForgeFile, RuntimeSettings, Settings};
use tomted::engine::DB_FILE;
use tomted::{codec, store};

#[test]
fn shift_commands_rebuild_git_policy_and_mutate_only_the_named_entity() {
    use tomte_core::{
        ids::{AttemptId, BootId, Generation, LaunchId, TaskId},
        schedule::ScopeId,
        shift::{BootInstant, IncidentKind, OutcomeReceipt, ReceiptState, Severity},
    };
    let f = Fixture::new();
    let ok = |args: &[&str]| {
        let o = f.run(args);
        assert!(
            o.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8(o.stdout).unwrap()
    };
    let json = |args: &[&str]| {
        let mut args = args.to_vec();
        if !args.contains(&"--json") {
            args.push("--json");
        }
        serde_json::from_str::<serde_json::Value>(&ok(&args)).unwrap()
    };
    ok(&["task", "add", "--title", "First"]);
    assert!(
        !f.run(&[
            "task",
            "add",
            "--title",
            "bad",
            "--write-path",
            "src/../secret"
        ])
        .status
        .success()
    );
    ok(&[
        "task",
        "add",
        "--title",
        "Second",
        "--depends-on",
        "#1",
        "--write-path",
        "src",
        "--write-path",
        "docs",
        "--lane",
        "maintenance",
        "--dual-review",
    ]);
    let path = f.home.join(DB_FILE);
    let db = Connection::open(&path).unwrap();
    db.execute("DELETE FROM task_deps", []).unwrap();
    ok(&["tasks", "reindex"]);
    let task = json(&["task", "show", "#2", "--json"]);
    assert_eq!(task["review_seats"], "dual");
    assert_eq!(task["write_paths"], serde_json::json!(["docs", "src"]));
    assert_eq!(task["lane"], "maintenance");
    assert_eq!(
        task["deps"][0],
        json(&["task", "show", "#1", "--json"])["task_id"]
    );
    let t = task["task_id"].as_str().unwrap();
    let oid = task["head_oid"].as_str().unwrap();
    let tip = Command::new("git")
        .current_dir(&f.repo)
        .args(["rev-parse", &format!("refs/tomte/tasks/{t}")])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(tip.stdout).unwrap().trim(), oid);
    assert_eq!(
        db.query_row(
            "SELECT spec_oid FROM task_deps WHERE task_id=?1",
            [t],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        oid
    );
    let a = AttemptId::new("a-shift").unwrap();
    let mut store = store::Store::open(&path).unwrap();
    store.insert_attempt(&a, t, 0).unwrap();
    store.set_attempt_budget(&a, 2, 0, 1).unwrap();
    store
        .open_decision(
            "q",
            &a,
            &BootInstant {
                boot_id: BootId::new("previous-boot").unwrap(),
                elapsed_ms: 1,
            },
        )
        .unwrap();
    let scope = ScopeId {
        launch: LaunchId::new("unreaped").unwrap(),
        generation: Generation(3),
    };
    store
        .open_incident(
            "hazard",
            Severity::Critical,
            &IncidentKind::ReapUnconfirmed(scope),
        )
        .unwrap();
    store
        .open_incident(
            "other",
            Severity::Warning,
            &IncidentKind::Other(TaskId::new(t).unwrap()),
        )
        .unwrap();
    let receipt = OutcomeReceipt {
        task_id: TaskId::new(t).unwrap(),
        spec_oid: Oid::parse(oid).unwrap(),
        final_state: ReceiptState::Parked,
        pr_number: None,
        head_oid: None,
        landed_oid: None,
        evidence: vec![],
        launches_spent: 1,
        reworks_spent: 0,
        open_decisions: vec!["q".into()],
        open_incidents: vec!["hazard".into()],
        why_summary: "Waiting for confirmation".into(),
    };
    store.record_receipt("morning", &receipt).unwrap();
    for malformed in ["a".repeat(39), "G".repeat(40), "0".repeat(64)] {
        assert!(db.execute("INSERT INTO outcome_receipts(receipt_id,record) SELECT 'broken',json_set(record,'$.spec_oid',?1) FROM outcome_receipts WHERE receipt_id='morning'",[malformed]).is_err());
    }
    assert!(store.record_receipt("morning", &receipt).is_err());
    drop(store);
    assert_eq!(
        json(&["decision", "answer", "q", "--choice", "go", "--json"])["status"],
        "expired_defaulted"
    );
    let _daemon = f.serve();
    for id in ["hazard", "other"] {
        assert_eq!(
            json(&["incident", "ack", id, "--note", "seen"])["status"],
            "acknowledged"
        );
    }
    let rehearsal = f.run(&[
        "shift",
        "rehearse",
        "--max-duration-secs",
        "60",
        "--max-launches",
        "2",
        "--json",
    ]);
    assert!(!rehearsal.status.success());
    let report: serde_json::Value = serde_json::from_slice(&rehearsal.stdout).unwrap();
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "hazards"
                && c["pass"] == false
                && c["detail"].as_str().unwrap().contains("ReapUnconfirmed: 1"))
    );
    let refusal = f.run(&["incident", "resolve", "hazard", "--resolution", "seen"]);
    assert!(!refusal.status.success());
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("MissingProof"));
    assert_eq!(
        json(&["incident", "resolve", "other", "--resolution", "reviewed"])["status"],
        "resolved"
    );
    for cause in ["thermal", "disk"] {
        ok(&["cordon", "set", "heavy", "--host", "test", "--cause", cause]);
    }
    ok(&[
        "cordon", "clear", "heavy", "--host", "test", "--cause", "thermal",
    ]);
    assert_eq!(
        db.query_row(
            "SELECT group_concat(cause_key) FROM host_cordons WHERE host_id='test'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "disk"
    );
    assert!(
        json(&["receipt", "list", "--task", t, "--json"])
            .as_array()
            .unwrap()
            .contains(&json(&["receipt", "show", "morning"]))
    );
    assert_eq!(
        json(&["receipt", "show", "morning"])["receipt"],
        serde_json::to_value(receipt).unwrap()
    );
    assert_eq!(
        json(&["receipt", "list", "--task", "absent"]),
        serde_json::json!([])
    );
}

#[test]
fn migration_does_not_certify_old_dependencies_even_when_the_git_tip_matches() {
    use tomted::{
        git::Git,
        task::{self, TaskOp},
    };
    let f = Fixture::new();
    let git = Git::open(&f.repo).unwrap();
    let id = "tm-0000000000000001";
    let op = TaskOp::Create {
        task_id: id.into(),
        title: "First".into(),
        body: String::new(),
        acceptance: vec![],
        deps: vec![],
        policy: Default::default(),
    };
    let tip = task::write_op_commit(&git, &op, None).unwrap();
    git.create_ref(&task::task_ref(id).unwrap(), &tip, "fixture")
        .unwrap();
    let db = Connection::open(f.home.join(DB_FILE)).unwrap();
    db.execute(
        "INSERT INTO task_specs VALUES(?1,'First','','[]','[\"wrong\"]',NULL,?2,1)",
        params![id, tip.as_str()],
    )
    .unwrap();
    let store = store::Store::open(&f.home.join(DB_FILE)).unwrap();
    assert!(store.task_heads().unwrap().is_empty());
    assert!(store.task(id).unwrap().is_none());
    drop(store);
    assert!(f.run(&["tasks", "reindex"]).status.success());
    let store = store::Store::open_read_only(&f.home.join(DB_FILE)).unwrap();
    let (spec, _) = store.task(id).unwrap().unwrap();
    assert_eq!(spec.head_oid, tip.as_str());
    assert!(spec.deps.is_empty());
}

#[test]
fn receipt_list_exits_successfully_when_the_reader_closes_stdout() {
    let f = Fixture::new();
    for args in [vec!["receipt", "list"], vec!["receipt", "list", "--json"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = f.cmd().args(args).stdout(writer).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    remote: PathBuf,
    repo: PathBuf,
    forge: MockGitHub,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let repo = fixture_repo(tmp.path());
        let remote = bare_remote(tmp.path(), &repo);
        let home = tmp.path().join("state");
        std::fs::create_dir(&home).unwrap();
        let forge = MockGitHub::start(&remote);
        Settings {
            repo: repo.clone(),
            runtime: RuntimeSettings::Claude {
                claude_bin: "/bin/false".into(),
                model: None,
                api_key_file: None,
            },
            disclosure: DisclosureAck::current(),
            recording: Default::default(),
            resources: Default::default(),
            forge: Some(ForgeFile {
                remote: remote.display().to_string(),
                repo: REPO.into(),
                base_branch: "main".into(),
                api: forge.url().into(),
                token_file: None,
                draft_ci: None,
                observe_interval_secs: 1,
            }),
        }
        .save(&home, false)
        .unwrap();
        Connection::open(home.join(DB_FILE))
            .unwrap()
            .execute_batch(include_str!("fixtures/schema-v5.sql"))
            .unwrap();
        Self {
            _tmp: tmp,
            home,
            remote,
            repo,
            forge,
        }
    }

    fn pushed(&self, id: &str, unknown_pr: bool) {
        let conn = Connection::open(self.home.join(DB_FILE)).unwrap();
        let branch = format!("tomte/{id}");
        let candidate = branch_head(&self.remote, "main").unwrap();
        git(
            &self.remote,
            &["update-ref", &format!("refs/heads/{branch}"), &candidate],
        );
        let tree = Command::new("git")
            .current_dir(&self.repo)
            .args(["rev-parse", "HEAD^{tree}"])
            .output()
            .unwrap();
        assert!(tree.status.success());
        let push = format!("op-push-{id}");
        let pr = format!("op-pr-{id}");
        let target = IntentTarget::RemotePush {
            remote: Remote::new(self.remote.display().to_string()).unwrap(),
            repo: Repo::new(REPO).unwrap(),
            branch: BranchName::new(&branch).unwrap(),
            expected_remote_old: RefValue::Absent,
            candidate: Oid::parse(&candidate).unwrap(),
        };
        journal(
            &conn,
            &push,
            target,
            IntentEvent::AuthoritativeSuccess(SuccessEvidence::PushExitedOk),
        );
        if unknown_pr {
            journal(
                &conn,
                &pr,
                IntentTarget::PrCreate {
                    repo: Repo::new(REPO).unwrap(),
                    head_branch: BranchName::new(&branch).unwrap(),
                    base_branch: BranchName::new("main").unwrap(),
                    candidate: Oid::parse(&candidate).unwrap(),
                },
                IntentEvent::TimedOut,
            );
        }
        conn.execute(
            "INSERT INTO submissions VALUES (?1,?2,?3,?4,'refs/heads/main',?3,?5,?6,1)",
            params![
                push,
                id,
                candidate,
                String::from_utf8(tree.stdout).unwrap().trim(),
                self.forge.url(),
                unknown_pr.then_some(pr)
            ],
        )
        .unwrap();
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(tomte_bin());
        c.env_clear()
            .env("HOME", self._tmp.path())
            .env("PATH", "/usr/bin:/bin")
            .arg("--home")
            .arg(&self.home);
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }
    fn serve(&self) -> DaemonChild {
        let child = DaemonChild(self.cmd().arg("serve").spawn().unwrap());
        wait_for("owner socket", Duration::from_secs(10), || {
            tomted::control::owner_socket(&self.home).exists()
        });
        child
    }
}
struct DaemonChild(Child);
impl Drop for DaemonChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn journal(conn: &Connection, id: &str, target: IntentTarget, last: IntentEvent) {
    let key = store::serial_key_text(&target.serial_key());
    let target_json = codec::encode_target(&target);
    let mut intent = Intent::new(OpId::new(id).unwrap(), target, None);
    let events = [IntentEvent::Dispatch(Admission::Admitted), last];
    for event in &events {
        intent = intent.apply(event).unwrap();
    }
    conn.execute(
        "INSERT INTO intents VALUES (?1,?2,?3,NULL,?4,?5,1)",
        params![
            id,
            key,
            target_json,
            intent.why().state,
            intent.state().is_terminal()
        ],
    )
    .unwrap();
    for (seq, event) in (1..).zip(events) {
        conn.execute(
            "INSERT INTO intent_events VALUES (?1,?2,?3,1)",
            params![id, seq, codec::encode_event(&event)],
        )
        .unwrap();
    }
}

#[test]
fn v5_applied_push_finishes_offline_and_online_without_another_push() {
    let f = Fixture::new();
    f.pushed("one", false);
    let marker = f.home.join("unexpected-push");
    remote_hook(
        &f.remote,
        "pre-receive",
        &format!("touch '{}'; exit 1", marker.display()),
    );
    // Compare every column of every populated v5 table before dispatching
    // the missing step. v6 adds metadata but cannot rewrite prior evidence.
    let db = Connection::open(f.home.join(DB_FILE)).unwrap();
    let snapshot = || {
        ["SELECT json_array(op_id,serial_key,target,supersedes,state,terminal,created_at) FROM intents ORDER BY op_id",
         "SELECT json_array(op_id,seq,event,recorded_at) FROM intent_events ORDER BY op_id,seq",
         "SELECT json_array(push_op,launch_id,candidate,tree_oid,target_ref,target_base,forge_origin,pr_op,created_at) FROM submissions ORDER BY push_op"]
            .map(|sql| db.prepare(sql).unwrap().query_map([], |row| row.get::<_,String>(0)).unwrap().collect::<Result<Vec<_>,_>>().unwrap())
    };
    let v5 = snapshot();
    drop(store::Store::open(&f.home.join(DB_FILE)).unwrap());
    assert_eq!(snapshot(), v5);
    let args = ["submission", "finish", "op-push-one"];
    let offline = f.run(&args);
    assert!(
        offline.status.success(),
        "{}",
        String::from_utf8_lossy(&offline.stderr)
    );
    let db = Connection::open(f.home.join(DB_FILE)).unwrap();
    let version: i64 = db
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, store::SCHEMA_VERSION);
    let count = |table: &str, predicate: &str| {
        db.query_row(
            &format!("SELECT count(*) FROM {table} WHERE {predicate}"),
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(count("intent_events", "op_id = 'op-push-one'"), 2);
    assert_eq!(
        count("intents", "json_extract(target,'$.kind')='remote_push'"),
        1
    );
    assert_eq!(
        count(
            "submissions",
            "push_op = 'op-push-one' AND pr_op IS NOT NULL"
        ),
        1
    );
    assert_eq!(count("changes", "push_op = 'op-push-one'"), 1);
    // A completed owner request can be safely repeated through the serving daemon.
    let _daemon = f.serve();
    let online = f.run(&args);
    assert!(
        online.status.success(),
        "{}",
        String::from_utf8_lossy(&online.stderr)
    );
    assert_eq!(f.forge.posts(), 1);
    assert_eq!(offline.stdout, online.stdout);
    assert!(!marker.exists());
}

#[test]
fn restarted_push_guards_need_the_recorded_group_to_be_gone() {
    use std::os::unix::{fs::MetadataExt, process::CommandExt};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    use tomte_core::ids::ProbeSeq;
    use tomte_core::intent::Observation;
    use tomted::control::{Decision, Resolution};
    use tomted::gitbroker::{GitBroker, IntentLog};
    use tomted::quiescence::PushChild;
    use tomted::{Config, Engine};

    let f = Fixture::new();
    f.pushed("one", false);
    let op = OpId::new("op-push-one").unwrap();
    // Stand in for a lost push reply in a v5/v6 journal: older stores do
    // not have a process identity. The free (here missing) lock is not proof.
    let db = Connection::open(f.home.join(DB_FILE)).unwrap();
    db.execute(
        "UPDATE intent_events SET event=?1 WHERE seq=2",
        [codec::encode_event(&IntentEvent::TimedOut)],
    )
    .unwrap();
    db.execute("UPDATE intents SET terminal=0, state='OutcomeUnknown'", [])
        .unwrap();
    let open = || {
        let mut config = Config::new(f.home.clone(), f.repo.clone());
        config.quiescence_wait = Duration::ZERO;
        let start = std::time::Instant::now();
        loop {
            match Engine::open(config.clone()) {
                Err(tomted::Error::WriterBusy(_)) if start.elapsed() < Duration::from_secs(2) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                result => break result.unwrap(),
            }
        }
    };
    let broker = || {
        let mut cfg = broker_config(
            &f.home,
            &f.remote,
            &f.forge,
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        cfg.quiescence_wait = Duration::ZERO;
        GitBroker::new(
            cfg,
            Arc::new(Mutex::new(open())),
            tomted::fence::FenceTable::at_startup(),
        )
        .unwrap()
    };
    assert_eq!(broker().reconcile(&op).unwrap().last_probe(), ProbeSeq(0));

    // Both processes close stdin. Reap the original leader and leave one
    // group member alive, exactly the case a flock or leader PID alone misses.
    let sleeper = |group| {
        DaemonChild(
            Command::new("/usr/bin/sleep")
                .arg("60")
                .stdin(Stdio::null())
                .process_group(group)
                .spawn()
                .unwrap(),
        )
    };
    let leader = sleeper(0);
    let pgid = leader.0.id();
    let member = sleeper(i32::try_from(pgid).unwrap());
    drop(leader);
    {
        let writer = Mutex::new(open());
        writer
            .record_push_child(
                &op,
                PushChild::Group {
                    pgid,
                    boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                        .unwrap()
                        .trim()
                        .into(),
                    pid_namespace: i64::try_from(
                        std::fs::metadata("/proc/self/ns/pid").unwrap().ino(),
                    )
                    .unwrap(),
                },
            )
            .unwrap();
    }
    assert_eq!(broker().reconcile(&op).unwrap().last_probe(), ProbeSeq(0));
    // Recreate a parked journal as it would stand after a previous daemon
    // spent its probe budget. Both owner paths must recheck quiescence.
    let mut writer = open();
    assert!(
        writer
            .reindex()
            .unwrap_err()
            .to_string()
            .contains("cannot reindex")
    );
    for seq in 1..=3 {
        writer
            .record_intent(
                &op,
                &IntentEvent::ObservationTaken {
                    probe: ProbeSeq(seq),
                    observation: Observation::ProbeFailed,
                },
            )
            .unwrap();
        writer
            .record_intent(&op, &IntentEvent::ObservationCommitted)
            .unwrap();
    }
    drop(writer);
    let resolution = Resolution {
        decision: Decision::Applied,
        rationale: "checked remote".into(),
        pr: None,
    };
    assert!(broker().resolve(&op, &resolution).is_err());
    assert!(open().owner_resolve(&op, &resolution).is_err());
    drop(member);
    // ESRCH in the wrong namespace is not evidence either.
    db.execute("UPDATE push_children SET pid_namespace=pid_namespace+1", [])
        .unwrap();
    assert!(open().owner_resolve(&op, &resolution).is_err());
    db.execute("UPDATE push_children SET pid_namespace=pid_namespace-1", [])
        .unwrap();
    open().reindex().unwrap();
    // Back to the original v5 facts: no PGID. Migration witnessed the
    // upgrade boot; only a subsequent reboot can clear this owner guard.
    db.execute("DELETE FROM push_children", []).unwrap();
    assert!(open().owner_resolve(&op, &resolution).is_err());
    assert_eq!(
        db.execute(
            "UPDATE push_boot_witnesses SET boot_id='00000000-0000-4000-8000-000000000001'",
            []
        )
        .unwrap(),
        1
    );
    assert!(
        open()
            .owner_resolve(&op, &resolution)
            .unwrap()
            .state()
            .is_terminal()
    );
}

/// A crash between reap and report consumption never turns a review into
/// a builder completion. A legacy scope with no permit must still get an
/// authoritative absence probe before a staged successor can register.
#[test]
fn restart_invalidates_interrupted_reviews_and_probes_unreserved_predecessors() {
    use std::os::unix::fs::PermissionsExt as _;
    use tomte_core::{
        evidence::ReviewRole,
        ids::{AttemptId, Generation, LaunchId},
        launch::{FailureReason, Launch, LaunchEvent, LaunchState},
    };
    use tomted::{
        artifacts::ArtifactNames,
        daemon::{Daemon, parse_args},
        store::{LaunchClaims, Store},
        supervisor::Supervisor,
    };
    let f = Fixture::new();
    let tools = common::tools();
    let sup = Supervisor::new(tools.clone(), f.home.clone()).unwrap();
    let db = f.home.join(DB_FILE);
    let launch = |name: &str, attempt: &str, gen_no| {
        Launch::registered(
            LaunchId::new(name).unwrap(),
            AttemptId::new(attempt).unwrap(),
            Generation(gen_no),
        )
    };
    let legacy = launch("legacy", "legacy-attempt", 1);
    let claims = LaunchClaims {
        artifact_role: Some(ReviewRole::Reviewer),
        ..LaunchClaims::NONE
    };
    let successor = launch("new", "legacy-attempt", 2);
    {
        let mut store = Store::open(&db).unwrap();
        store
            .register_launch(&legacy, &sup.scope_unit(legacy.id()), "[]", 0)
            .unwrap();
        std::fs::create_dir_all(sup.launch_dirs(legacy.id()).root).unwrap();
        store
            .record_launch_event(legacy.id(), LaunchEvent::CapabilityProbeFailed, 1)
            .unwrap();
        assert!(
            store
                .register_launch_with(
                    &successor,
                    &sup.scope_unit(successor.id()),
                    "[]",
                    &claims,
                    2
                )
                .is_err()
        );
        for (name, report) in [
            (
                "valid",
                "```tomte-review\n{\"version\":1,\"verdict\":\"pass\"}\n```",
            ),
            ("invalid", "trust me"),
        ] {
            let l = launch(name, name, 1);
            let dir = sup.launch_dirs(l.id());
            std::fs::create_dir_all(&dir.sock).unwrap();
            std::fs::write(
                dir.sock
                    .join(ArtifactNames::new(l.id(), l.generation()).report),
                report,
            )
            .unwrap();
            store
                .register_launch_with(&l, &sup.scope_unit(l.id()), "[]", &claims, 2)
                .unwrap();
            for event in [
                LaunchEvent::ScopeSpawned,
                LaunchEvent::ProcessExited(0),
                LaunchEvent::ScopeReaped,
            ] {
                store.record_launch_event(l.id(), event, 3).unwrap();
            }
        }
    }
    let ctl = f.home.join("absent");
    std::fs::write(&ctl, "#!/bin/sh\nprintf 'LoadState=not-found\\n'\n").unwrap();
    std::fs::set_permissions(&ctl, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cfg = parse_args(
        [
            "--home".into(),
            f.home.clone().into(),
            "--repo".into(),
            f.repo.clone().into(),
        ],
        tools.sandbox_helper,
    )
    .unwrap();
    cfg.tools.systemctl = ctl;
    let daemon = Daemon::start(cfg).unwrap();
    for name in ["valid", "invalid"] {
        let id = LaunchId::new(name).unwrap();
        wait_for(
            "interrupted reviewer invalidated",
            Duration::from_secs(5),
            || {
                Store::open_read_only(&db)
                    .unwrap()
                    .launch(&id)
                    .unwrap()
                    .unwrap()
                    .state()
                    == LaunchState::Failed(FailureReason::ReportInvalid)
            },
        );
    }
    daemon
        .ask(move |engine| {
            engine.register_launch(
                &successor,
                &sup.scope_unit(successor.id()),
                &[],
                &claims.resources,
                claims.artifact_role,
            )
        })
        .unwrap();
}

#[test]
fn a_terminal_launch_releases_its_restart_reservation_only_after_scope_absence() {
    use std::os::unix::fs::PermissionsExt;
    use tomte_core::ids::{AttemptId, Generation, LaunchId};
    use tomte_core::launch::{Launch, LaunchEvent};
    use tomte_core::schedule::{Resource, ScopeId};
    use tomted::store::{PermitCapacity, PermitOp, Store};
    let f = Fixture::new();
    let scope = ScopeId {
        launch: LaunchId::new("launch-failed-setup").unwrap(),
        generation: Generation(1),
    };
    let sup = tomted::supervisor::Supervisor::new(common::tools(), f.home.clone()).unwrap();
    let dirs = sup.launch_dirs(&scope.launch);
    let db = f.home.join(DB_FILE);
    {
        let mut store = Store::open(&db).unwrap();
        let launch = Launch::registered(
            scope.launch.clone(),
            AttemptId::new("attempt-one").unwrap(),
            scope.generation,
        );
        store
            .register_launch(&launch, &sup.scope_unit(&scope.launch), "{}", 0)
            .unwrap();
        store
            .apply_permit(
                PermitCapacity {
                    heavy: 1,
                    browser: 0,
                },
                &PermitOp::Reserve(scope.clone(), [Resource::Heavy].into()),
            )
            .unwrap()
            .unwrap();
        store
            .record_launch_event(&scope.launch, LaunchEvent::CapabilityProbeFailed, 1)
            .unwrap();
    }
    let ctl = f.home.join("systemctl");
    std::fs::write(&ctl, "#!/bin/sh\nprintf 'LoadState=not-found\\n'\n").unwrap();
    std::fs::set_permissions(&ctl, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(&dirs.root).unwrap();
    let lock = tomted::quiescence::acquire_file(&dirs.root.join(tomted::supervisor::LAUNCHER_LOCK))
        .unwrap();
    let start = || {
        DaemonChild(
            Command::new(env!("CARGO_BIN_EXE_tomted"))
                .env_clear()
                .env("HOME", f._tmp.path())
                .env("PATH", "/usr/bin")
                .args(["serve", "--home"])
                .arg(&f.home)
                .arg("--repo")
                .arg(&f.repo)
                .args(["--tool", &format!("systemctl={}", ctl.display())])
                .spawn()
                .unwrap(),
        )
    };
    let state = || {
        Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT state,awaiting_probe FROM resource_permits",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
            )
            .unwrap()
    };
    let daemon = start();
    wait_for(
        "terminal permit invalidated",
        Duration::from_secs(5),
        || state().1,
    );
    drop(daemon);
    assert_ne!(state().0, "gone");
    drop(lock);
    let _daemon = start();
    wait_for("terminal scope gone", Duration::from_secs(5), || {
        state() == ("gone".to_owned(), false)
    });
    assert!(
        Store::open_read_only(&db)
            .unwrap()
            .launch(&scope.launch)
            .unwrap()
            .unwrap()
            .state()
            .is_terminal()
    );
}

// Simulate a storage fault on each side of terminal settlement. Recover the
// held observation without spending a second probe, then retry Change creation.
#[test]
fn a_failed_commit_or_change_write_does_not_strand_a_confirmed_pr() {
    use tomted::forge::{GitHub, intent_marker};
    let f = Fixture::new();
    f.pushed("one", true);
    let op = OpId::new("op-pr-one").unwrap();
    let db = Connection::open(f.home.join(DB_FILE)).unwrap();
    let target: String = db
        .query_row(
            "SELECT target FROM intents WHERE op_id=?1",
            [op.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    let target = codec::decode_target(&target).unwrap();
    let marker = intent_marker(&op, &target).unwrap();
    let config = broker_config(
        &f.home,
        &f.remote,
        &f.forge,
        Duration::from_secs(2),
        Duration::from_secs(2),
    );
    GitHub::new(config.forge)
        .unwrap()
        .create_pr(
            &BranchName::new("tomte/one").unwrap(),
            &BranchName::new("main").unwrap(),
            "test",
            &marker,
        )
        .unwrap();
    db.execute_batch("CREATE TRIGGER fail_commit BEFORE INSERT ON intent_events WHEN json_extract(NEW.event,'$.kind')='observation_committed' BEGIN SELECT RAISE(ABORT,'fault'); END;
    CREATE TRIGGER fail_change BEFORE INSERT ON changes BEGIN SELECT RAISE(ABORT,'fault'); END;").unwrap();
    let _daemon = f.serve();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    wait_for("held observation", Duration::from_secs(5), || {
        count(
            "SELECT count(*) FROM intent_events WHERE json_extract(event,'$.kind')='observation_taken'",
        ) == 1
    });
    db.execute_batch("DROP TRIGGER fail_commit").unwrap();
    wait_for("PR confirmed", Duration::from_secs(5), || {
        count("SELECT count(*) FROM intents WHERE op_id='op-pr-one' AND state='ObservedApplied'")
            == 1
    });
    assert_eq!(count("SELECT count(*) FROM changes"), 0);
    db.execute_batch("DROP TRIGGER fail_change").unwrap();
    wait_for("missing Change retried", Duration::from_secs(5), || {
        count("SELECT count(*) FROM changes") == 1
    });
    assert_eq!(
        count(
            "SELECT count(*) FROM intent_events WHERE json_extract(event,'$.kind')='observation_taken'"
        ),
        1
    );
    assert_eq!(f.forge.posts(), 1);
}

#[test]
fn serving_writer_polls_unknown_prs_fairly_then_stops_at_the_probe_cap() {
    let f = Fixture::new();
    for id in ["one", "two"] {
        f.pushed(id, true);
    }
    let _daemon = f.serve();
    wait_for("startup lookups", Duration::from_secs(5), || {
        f.forge.requests() >= 2
    });
    let start = std::time::Instant::now();
    let resolve = |op, pr: Option<&str>| {
        let mut args = vec![
            "intent",
            "resolve",
            op,
            "--rationale",
            "checked the forge",
            "--decision",
            "applied",
        ];
        if let Some(n) = pr {
            args.extend(["--pr", n]);
        }
        f.run(&args)
    };
    assert!(
        !resolve("op-pr-one", Some("42")).status.success(),
        "still probing"
    );
    wait_for("both probe budgets", Duration::from_secs(12), || {
        f.forge.requests() == 6
    });
    assert!(start.elapsed() >= Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(1300));
    assert_eq!(f.forge.requests(), 6, "parked PRs no longer poll");
    assert!(!resolve("op-pr-one", None).status.success());
    let accepted = resolve("op-pr-one", Some("42"));
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    assert!(
        !resolve("op-pr-one", Some("42")).status.success(),
        "already terminal"
    );
    assert_eq!(f.forge.posts(), 0);
    let db = Connection::open(f.home.join(DB_FILE)).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM changes", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}
