//! A real serving daemon, registered Pi launches and broker, with only Pi and GitHub scripted.
mod control_room;
use super::{common::*, pi::runtime};
use github::{MockGitHub, REPO, bare_remote, branch_head};
use rusqlite::Connection;
use serde_json::json;
use std::{
    fs,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tomte_core::{
    evidence::{DraftCiVerdict, EvidenceBinding, EvidenceSource, EvidenceVerdict, ReviewVerdict},
    ids::AttemptId,
    shift::{OutcomeReceipt, ReceiptState},
};
use tomted::{
    config::{DraftCiSettings, Settings},
    engine::DB_FILE,
    status::attempt_report,
    store::Store,
};

const AGENT: &str = r#"#!/run/tomte-helper/bash
set -eu
if test "$1" = --version; then echo 1.7.0; exit; fi
cd /work
case "$TOMTE_LAUNCH_ID" in
 r-*) printf '%s\n' '```tomte-review' '{"version":1,"verdict":"pass"}' '```' > "$TOMTE_REPORT_FILE";;
 *) echo "$TOMTE_LAUNCH_ID" >feature; git add feature; git -c user.name=test -c user.email=t@invalid commit -qm candidate; /run/tomte-helper/tomted submit HEAD;;
esac
"#;
struct Night {
    home: PathBuf,
    repo: PathBuf,
    remote: PathBuf,
    forge: MockGitHub,
    server: Option<Child>,
    _tmp: TempDir,
}
impl Night {
    fn new(script: &str) -> Self {
        require_tier1();
        let tmp = TempDir::new("ns");
        let repo = fixture_repo(tmp.path());
        let remote = bare_remote(tmp.path(), &repo);
        let forge = MockGitHub::start(&remote);
        let (pi, _) = runtime(tmp.path(), script);
        let n = Self {
            home: tmp.path().join("h"),
            repo,
            remote,
            forge,
            server: None,
            _tmp: tmp,
        };
        n.cli(&[
            "init",
            "--accept-disclosure",
            "--pi-bin",
            pi.binary.to_str().unwrap(),
            "--model",
            &pi.builder.model,
            "--credential-file",
            pi.auth_file.to_str().unwrap(),
            "--remote",
            n.remote.to_str().unwrap(),
            "--forge-repo",
            REPO,
            "--forge-api",
            n.forge.url(),
            "--observe-interval-secs",
            "1",
        ]);
        let mut cfg = Settings::load(&n.home).unwrap().unwrap();
        cfg.forge.as_mut().unwrap().draft_ci = Some(DraftCiSettings {
            workflow_id: 2.try_into().unwrap(),
            app_id: 4.try_into().unwrap(),
            required_leaves: vec!["test".into()],
            low_risk_paths: vec![],
        });
        cfg.resources.heavy = 2;
        cfg.save(&n.home, true).unwrap();
        n
    }
    fn cmd(&self) -> Command {
        let mut c = Command::new(tomte_bin());
        c.arg("--home")
            .arg(&self.home)
            .arg("--repo")
            .arg(&self.repo)
            .env("HOME", self._tmp.path())
            .env_remove("TOMTE_REPO");
        c
    }
    fn cli(&self, args: &[&str]) -> String {
        let out = self.cmd().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
    fn serve(&mut self) {
        self.serve_with(&[], Stdio::inherit());
    }
    fn serve_with(&mut self, args: &[&str], log: Stdio) {
        self.server = Some(
            self.cmd()
                .arg("serve")
                .args(args)
                .stderr(log)
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        wait_for("owner socket", Duration::from_secs(10), || {
            tomted::control::request(&tomted::control::owner_socket(&self.home), "host-sample")
                .is_ok()
        });
    }
    fn kill(&mut self) {
        if let Some(mut c) = self.server.take() {
            c.kill().unwrap();
            c.wait().unwrap();
        }
    }
    fn db(&self) -> Connection {
        Connection::open(self.home.join(DB_FILE)).unwrap()
    }
    fn add(&self, title: &str, extra: &[&str]) -> String {
        let mut args = vec!["task", "add", "--title", title];
        args.extend(extra);
        self.cli(&args).split_whitespace().next().unwrap().into()
    }
    fn start(&mut self, cap: u64) {
        self.authorize(cap);
        self.serve();
    }
    fn authorize(&self, cap: u64) {
        use tomted::telemetry::{LinuxReader, Reader, Reading};
        let mut engine =
            tomted::Engine::open(tomted::Config::new(self.home.clone(), self.repo.clone()))
                .unwrap();
        let clock = LinuxReader::default();
        fs::create_dir_all(self.home.join("launches")).unwrap();
        engine
            .accept_reading(Reading::collect(&clock, &self.home), |_| clock.now())
            .unwrap();
        let bounds = tomted::control::ShiftBounds {
            max_launches: Some(cap),
            max_duration_secs: Some(120),
        };
        // A file:// fixture remote cannot receive an HTTPS credential. Substitute
        // the forge permission probe only; never relax the broker's token policy.
        let tier1 = tomted::host::probe(tools())
            .map(drop)
            .map_err(|e| tomted::Error::Admission(e.to_string()));
        assert_eq!(
            engine.start_shift(bounds, tier1, Ok(()), &clock).unwrap()["state"],
            "running"
        );
    }
    fn receipts(&self) -> Vec<(String, String)> {
        self.db()
            .prepare("SELECT receipt_id,record FROM outcome_receipts ORDER BY receipt_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }
}
impl Drop for Night {
    fn drop(&mut self) {
        if self.server.is_none() && !self.home.join(DB_FILE).exists() {
            return;
        }
        // stop --all fences existing scopes, not future shift admissions.
        let shutdown = self.server.as_ref().map(|_| {
            let cordon = self
                .cmd()
                .args(["cordon", "set", "all", "--cause", "fixture-shutdown"])
                .output();
            let stop = self.cmd().args(["stop", "--all"]).output();
            [cordon, stop]
        });
        self.kill();
        // Registration precedes spawn. Read the complete fixture-owned ledger
        // after stopping the writer, including launches from previous processes.
        let db = self.db();
        let ids = db
            .prepare("SELECT launch_id FROM launches")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|row| tomte_core::ids::LaunchId::new(row.unwrap()).unwrap())
            .collect::<Vec<_>>();
        let leaked = ids
            .into_iter()
            .filter(|id| !units_left(id).is_empty())
            .collect::<Vec<_>>();
        let clean = leaked.is_empty()
            && shutdown.as_ref().is_none_or(|commands| {
                commands
                    .iter()
                    .all(|r| r.as_ref().is_ok_and(|o| o.status.success()))
            });
        if !clean {
            let failure = format!("night shift shutdown: commands={shutdown:?}, leaked={leaked:?}");
            drop(crate::restart::Scopes(leaked));
            if !std::thread::panicking() {
                panic!("{failure}");
            }
        }
    }
}

#[test]
fn bounded_shift_records_landing_and_parks_the_dependent_at_its_launch_cap() {
    let mut n = Night::new(AGENT);
    let first = n.add("first", &["--write-path", "feature"]);
    let child = n.add(
        "dependent",
        &["--depends-on", &first, "--write-path", "feature"],
    );
    n.start(3);
    wait_for("first PR", Duration::from_secs(30), || {
        n.forge.posts() == 1 && !n.forge.prs().is_empty()
    });
    let store = Store::open_read_only(&n.home.join(DB_FILE)).unwrap();
    let id = store.attempts(&first).unwrap().pop().unwrap();
    let report = || attempt_report(&store, id.clone()).unwrap();
    wait_for("candidate binding", Duration::from_secs(10), || {
        EvidenceBinding::current(report().view().change).is_some()
    });
    let binding = EvidenceBinding::current(report().view().change).unwrap();
    // Deliver Review before Draft CI so event arrival order differs from canonical receipt order.
    wait_for("review evidence", Duration::from_secs(20), || {
        n.db().query_row("SELECT EXISTS(SELECT 1 FROM receipt_evidence WHERE json_type(evidence,'$.source.Review')='object')", [], |r| r.get(0)).unwrap()
    });
    n.forge
        .ci(&binding.head_oid, &binding.base_oid, 1, "success");
    wait_for("review and CI", Duration::from_secs(30), || {
        report()
            .review_round
            .is_some_and(|r| matches!(r.state(), tomte_core::review::ReviewRoundState::Passed))
    });
    let policy = Settings::load(&n.home)
        .unwrap()
        .unwrap()
        .forge
        .unwrap()
        .draft_ci
        .unwrap()
        .policy();
    let lane = store.ci_lane(&id, &binding, &policy).unwrap();
    assert!(lane.current().is_some_and(|e| e.binding() == &binding
        && e.verdict() == EvidenceVerdict::DraftCi(DraftCiVerdict::Pass)));
    let db = n.db();
    let turn = || {
        db.query_row("SELECT logical_tick FROM wait_clock WHERE id=1", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let green_turn = turn();
    wait_for(
        "scheduler ranked work after green CI",
        Duration::from_secs(15),
        || turn() > green_turn,
    );
    assert!(n.forge.prs().first().unwrap().open);
    assert!(store.attempts(&child).unwrap().is_empty());
    assert_eq!(n.db().query_row("SELECT count(*) FROM builder_grants JOIN launches USING(launch_id) JOIN attempts USING(attempt_id) WHERE task_id=?1",[&child],|r|r.get::<_,i64>(0)).unwrap(),0);
    let pr = n.forge.prs().remove(0);
    let head = binding.head_oid.as_str();
    git(
        &n.repo,
        &["fetch", n.remote.to_str().unwrap(), &pr.head_ref],
    );
    git(&n.repo, &["merge", "--ff-only", "FETCH_HEAD"]);
    git(&n.repo, &["push", n.remote.to_str().unwrap(), "main"]);
    n.forge.resource("pulls/1",json!({"number":1,"state":"closed","merged":true,"merged_by":{"type":"User","id":7},"head":{"ref":pr.head_ref,"sha":head},"base":{"ref":"main","sha":head,"repo":{"full_name":REPO}},"merge_commit_sha":head}));
    wait_for(
        "terminal and shift-end receipts",
        Duration::from_secs(40),
        || n.receipts().len() == 2,
    );
    let saved = n.receipts();
    let mut owners = std::collections::BTreeSet::new();
    for (_, record) in &saved {
        let r: OutcomeReceipt = serde_json::from_str(record).unwrap();
        let spec: String = n
            .db()
            .query_row(
                "SELECT spec_oid FROM task_deps WHERE task_id=?1",
                [r.task_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(owners.insert(r.task_id.clone()), "duplicate task receipt");
        assert_eq!(r.spec_oid.as_str(), spec);
        assert!(r.open_decisions.is_empty() && r.open_incidents.is_empty());
        assert_eq!(r.reworks_spent, 0);
        assert!(!r.why_summary.is_empty());
        if r.task_id.as_str() == first {
            assert_eq!(r.final_state, ReceiptState::Succeeded);
            assert_eq!(r.pr_number, Some(1));
            assert_eq!(r.head_oid.as_ref(), Some(&binding.head_oid));
            assert_eq!(r.landed_oid, r.head_oid);
            assert_eq!(r.launches_spent, 2);
            let records: Vec<_> = r
                .evidence
                .iter()
                .map(|e| serde_json::to_string(e).unwrap())
                .collect();
            assert!(
                records.is_sorted(),
                "receipt provenance depends on arrival order"
            );
            let pass_from = |verdict, source| {
                r.evidence
                    .iter()
                    .any(|e| e.binding == binding && e.verdict == verdict && e.source == source)
            };
            let one = std::num::NonZeroU64::MIN;
            assert!(pass_from(
                EvidenceVerdict::DraftCi(DraftCiVerdict::Pass),
                EvidenceSource::DraftCi {
                    producer: "4".into(),
                    workflow: "2".into(),
                    run_number: Some(one),
                    run_attempt: Some(one)
                }
            ));
            let reviewer = report().launches.pop().unwrap();
            let workspace = n
                .home
                .join("launches")
                .join(reviewer.id().as_str())
                .join("work");
            assert!(pass_from(
                EvidenceVerdict::Review(ReviewVerdict::Pass),
                EvidenceSource::Review {
                    launch_id: reviewer.id().clone(),
                    generation: reviewer.generation(),
                    seat: tomte_core::evidence::SeatId(one),
                    isolated_workspace: Some(workspace.to_str().unwrap().into())
                }
            ));
        } else {
            assert_eq!(r.task_id.as_str(), child);
            assert_eq!(r.final_state, ReceiptState::Parked);
            assert_eq!(r.launches_spent, 1);
            assert!(r.why_summary.contains("shift ended"));
        }
    }
    assert!(
        n.db()
            .execute("UPDATE outcome_receipts SET record=record", [])
            .is_err()
    );
    n.kill();
    n.serve();
    assert_eq!(n.receipts(), saved);
}

#[test]
fn stale_projection_blocks_the_queue_and_only_eligible_paths_get_tickets() {
    use tomted::{
        git::Git,
        task::{self, TaskOp},
    };
    let mut n = Night::new(&AGENT.replace(
        "*) echo",
        "*) touch waiting; until test -f release; do sleep 0.05; done; echo",
    ));
    // Sort the dependent first so an unconditional FIFO ticket would deadlock its parent.
    let git = Git::open(&n.repo).unwrap();
    let mut ids = [(); 3].map(|()| tomted::ids::new_task_id().unwrap());
    ids.sort();
    let [child, parent, sibling] = ids.each_ref().map(String::as_str);
    for (id, deps) in [
        (child, vec![parent.to_owned()]),
        (parent, vec![]),
        (sibling, vec![]),
    ] {
        let op = TaskOp::Create {
            task_id: id.into(),
            title: id.into(),
            body: String::new(),
            acceptance: vec![],
            policy: task::TaskPolicy {
                write_paths: serde_json::from_value(json!(["feature"])).unwrap(),
                ..Default::default()
            },
            deps,
        };
        let oid = task::write_op_commit(&git, &op, None).unwrap();
        git.create_ref(&task::task_ref(id).unwrap(), &oid, "test")
            .unwrap();
    }
    tomted::Engine::open(tomted::Config::new(n.home.clone(), n.repo.clone()))
        .unwrap()
        .reindex()
        .unwrap();
    n.authorize(4);
    let db = n.db();
    let log = n.home.join("observer.log");
    db.execute(
        "UPDATE task_deps SET write_paths='[]' WHERE task_id=?1",
        [child],
    )
    .unwrap();
    n.serve_with(&[], fs::File::create(&log).unwrap().into());
    wait_for(
        "scheduler rejects stale projection",
        Duration::from_secs(10),
        || fs::read_to_string(&log).unwrap().contains("Stale"),
    );
    let count = |table: &str| {
        db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!((count("conflict_tickets"), count("builder_grants")), (0, 0));
    db.execute(
        "UPDATE task_deps SET write_paths='[\"feature\"]' WHERE task_id=?1",
        [child],
    )
    .unwrap();
    wait_for("eligible parent wins", Duration::from_secs(15), || {
        count("builder_grants") == 1
    });
    let (winner,launch):(String,String)=db.query_row("SELECT task_id,launch_id FROM builder_grants JOIN launches USING(launch_id) JOIN attempts USING(attempt_id)",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(winner, parent);
    assert_eq!(
        db.query_row(
            "SELECT group_concat(task_id) FROM conflict_tickets",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        sibling
    );
    fs::write(
        n.home.join("launches").join(launch).join("work/release"),
        "",
    )
    .unwrap();
}

#[test]
fn restarted_shift_charges_one_rework_for_disagreeing_seats() {
    let gate = "touch waiting; until test -f release; do sleep 0.04; done; if test -f changes; then printf '%s\\n' '```tomte-review' '{\"version\":1,\"verdict\":\"findings\",\"findings\":[{\"severity\":\"major\",\"summary\":\"wrong value\"}]}' '```' > \"$TOMTE_REPORT_FILE\"; exit; fi; ";
    let mut n = Night::new(&AGENT.replace("r-*) printf", &format!("r-*) {gate}printf")));
    let task = n.add("dual", &["--dual-review"]);
    n.start(4);
    let db = n.db();
    let seats = || {
        db.prepare("SELECT seat,workspace,op_id,result FROM review_seats ORDER BY epoch,seat")
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    PathBuf::from(r.get::<_, String>(1)?),
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    wait_for("both isolated seats ready", Duration::from_secs(30), || {
        let s = seats();
        s.len() == 2 && s.iter().all(|(_, p, _, _)| p.join("waiting").exists())
    });
    let store = Store::open_read_only(&n.home.join(DB_FILE)).unwrap();
    let id = store.attempts(&task).unwrap().pop().unwrap();
    let report = || attempt_report(&store, id.clone()).unwrap();
    let binding = EvidenceBinding::current(report().view().change).unwrap();
    n.forge
        .ci(&binding.head_oid, &binding.base_oid, 1, "success");
    n.cli(&["cordon", "set", "heavy", "--cause", "pause-rework"]);
    let frozen = seats();
    assert_ne!(frozen[0].1, frozen[1].1);
    fs::write(frozen[1].1.join("changes"), "").unwrap();
    for (_, path, _, _) in &frozen {
        fs::write(path.join("release"), "").unwrap();
    }
    wait_for("durable disagreement", Duration::from_secs(25), || {
        let s = seats();
        s[0].3.as_deref() == Some("pass") && s[1].3.as_deref() == Some("changes")
    });
    let charges = || {
        let budget = report().attempt.budget().clone();
        (budget.launches_used(), budget.reworks_used())
    };
    let before = charges();
    assert_eq!(before.0, 3);
    n.kill();
    n.serve();
    assert_eq!(charges(), before);
    let persisted = seats();
    assert_eq!(persisted[1].2, frozen[1].2);
    assert_eq!(
        db.query_row(
            "SELECT count(DISTINCT launch_id) FROM review_seats JOIN confirmed_launch_absence USING(launch_id)",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    n.cli(&["cordon", "clear", "heavy", "--cause", "pause-rework"]);
    wait_for(
        "single rework and shift-end receipt",
        Duration::from_secs(30),
        || !n.receipts().is_empty(),
    );
    assert_eq!(charges(), (4, 1));
    assert_eq!(report().launches.len(), 4);
    let debit = tomte_core::schedule::BudgetEvent::ReworkAccepted(
        binding.epoch,
        tomte_core::ids::OpId::new(&frozen[1].2).unwrap(),
    );
    assert!(report().attempt.budget().accepted(&debit));
    n.kill();
    n.serve();
    assert_eq!(charges(), (4, 1));
    assert!(report().attempt.budget().accepted(&debit));
}

/// Force the supervisor's probe deadline on a live builder, then restart a
/// second time while its write-path grant and acknowledged incident survive.
#[test]
#[ignore = "destructive daemon restarts on disposable real systemd scopes; run the S3 fault-injection gate"]
fn acknowledged_reap_still_blocks_an_overlapping_shift_builder_after_restart() {
    use crate::restart::{Daemon, hiding_systemctl, tool};
    use tomte_core::ids::LaunchId;
    let mut n = Night::new(&AGENT.replace(
        "*) echo",
        "*) trap '' HUP; touch parked-here; until test -f release; do sleep 0.05; done; echo",
    ));
    n.add("one", &["--write-path", "feature"]);
    n.add("two", &["--write-path", "feature"]);
    n.start(5);
    let db = n.db();
    let count = || {
        db.query_row("SELECT count(*) FROM builder_grants", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    wait_for("first write grant", Duration::from_secs(20), || {
        count() == 1
    });
    let launch = LaunchId::new(
        db.query_row("SELECT launch_id FROM builder_grants", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap(),
    )
    .unwrap();
    wait_for("builder waiting", Duration::from_secs(8), || {
        n.home
            .join("launches")
            .join(launch.as_str())
            .join("work/parked-here")
            .exists()
    });
    n.kill();
    let log = n.home.join("recovery.log");
    let hidden = Daemon::start_with_stderr(
        &n.home,
        &n.repo,
        &[
            "--tool".into(),
            tool(
                "systemctl",
                &hiding_systemctl(n._tmp.path(), &n.home, &launch),
            ),
            "--scope-probe-deadline-ms".into(),
            "1500".into(),
            "--dashboard".into(),
            "0".into(),
        ],
        fs::File::create(&log).unwrap().into(),
    );
    hidden.wait_state(&launch, "Failed(ReapUnconfirmed)");
    let address = control_room::dashboard_host(&log);
    let token = fs::read_to_string(n.home.join("dashboard.token")).unwrap();
    let headers = format!(
        "Host: {address}\r\nAuthorization: Bearer {}\r\n",
        token.trim()
    );
    let snapshot = || control_room::snapshot(&address, &headers);
    wait_for(
        "durable incident exposed to owner",
        Duration::from_secs(10),
        || {
            snapshot()["room"]["incidents"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
        },
    );
    let snapshot = snapshot();
    let incidents = snapshot["room"]["incidents"].as_array().unwrap();
    let [incident] = incidents.as_slice() else {
        panic!("expected one reap incident: {incidents:?}")
    };
    assert_eq!(incident["status"], "open");
    assert_eq!(incident["kind"], "reap_unconfirmed");
    assert_eq!(incident["entity"], launch.as_str());
    assert_eq!(incident["generation"], hidden.launch(&launch)["generation"]);
    let incident_id = incident["id"].as_str().unwrap();
    n.cli(&["incident", "ack", incident_id, "--note", "checking"]);
    n.cli(&["cordon", "set", "heavy", "--cause", "inspection"]);
    n.cli(&["cordon", "clear", "heavy", "--cause", "inspection"]);
    hidden.kill();
    n.serve();
    let resolve = [
        "incident",
        "resolve",
        incident_id,
        "--resolution",
        "confirmed gone",
    ];
    assert!(!n.cmd().args(resolve).output().unwrap().status.success());
    let seq = || {
        db.query_row(
            "SELECT sample_seq FROM host_sample_key WHERE visible=1",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or_default()
    };
    let restart = seq();
    wait_for(
        "fresh post-restart sample and scheduler ticks",
        Duration::from_secs(15),
        || seq() > restart + 1,
    );
    assert_eq!(count(), 1);
    assert!(!units_left(&launch).is_empty());
    let stop = n.cli(&["stop", launch.as_str(), "--json"]);
    let stop: serde_json::Value = serde_json::from_str(&stop).unwrap();
    assert_eq!(stop["reports"][0]["scope"], "reaped");
    n.cli(&resolve);
    wait_for(
        "overlapping sibling admitted after proof",
        Duration::from_secs(20),
        || count() == 2,
    );
    let task_count=db.query_row("SELECT count(DISTINCT task_id) FROM builder_grants JOIN launches USING(launch_id) JOIN attempts USING(attempt_id)",[],|r|r.get::<_,i64>(0)).unwrap();
    assert_eq!(task_count, 2);
}

#[test]
fn reboot_defaults_the_question_and_requires_a_new_healthy_sample() {
    use tomte_core::{attempt::AttemptState, ids::BootId, shift::BootInstant};
    use tomted::{
        Config, Engine,
        telemetry::{LinuxReader, Reader, Reading},
    };
    let mut n = Night::new(AGENT);
    let task = n.add("question", &[]);
    n.serve();
    let db = n.db();
    wait_for("durable telemetry", Duration::from_secs(10), || {
        db.query_row(
            "SELECT count(*) FROM host_sample_key WHERE visible=1",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    });
    n.kill();
    let path = n.home.join(DB_FILE);
    let id = AttemptId::new("decision-owner").unwrap();
    let mut store = Store::open(&path).unwrap();
    store.insert_attempt(&id, &task, 1).unwrap();
    db.execute(
        "UPDATE attempts SET admission='scheduler' WHERE attempt_id=?1",
        [id.as_str()],
    )
    .unwrap();
    store.set_attempt_budget(&id, 3, 1, 1).unwrap();
    let deadline = BootInstant {
        boot_id: BootId::new("previous-boot").unwrap(),
        elapsed_ms: i64::MAX as u64,
    };
    store.open_decision("question", &id, &deadline).unwrap();
    db.execute("UPDATE host_sample_key SET boot_id='previous-boot'", [])
        .unwrap();
    drop(store);
    let store = Store::open_read_only(&path).unwrap();
    let clock = LinuxReader::default();
    let status = || {
        db.query_row(
            "SELECT status FROM decisions WHERE decision_id='question'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    db.execute_batch("CREATE TRIGGER fail_park BEFORE INSERT ON outcome_receipts BEGIN SELECT RAISE(ABORT,'injected receipt failure'); END").unwrap();
    let log = n.home.join("deadline.log");
    n.serve_with(&[], fs::File::create(&log).unwrap().into());
    wait_for(
        "deadline worker encountered injected failure",
        Duration::from_secs(10),
        || {
            fs::read_to_string(&log).unwrap().lines().any(|line| {
                line.contains("shift deadline:") && line.contains("injected receipt failure")
            })
        },
    );
    assert_eq!(status(), "open");
    assert_eq!(
        store.journaled_attempt(&id).unwrap().unwrap().state(),
        &AttemptState::Active
    );
    db.execute_batch("DROP TRIGGER fail_park").unwrap();
    wait_for(
        "restarted deadline worker defaults the question",
        Duration::from_secs(10),
        || status() == "expired_defaulted",
    );
    assert!(matches!(
        store.journaled_attempt(&id).unwrap().unwrap().state(),
        AttemptState::Parked(_)
    ));
    drop(store);
    n.kill();
    let mut engine = Engine::open(Config::new(n.home.clone(), n.repo.clone())).unwrap();
    let bounds = tomted::control::ShiftBounds {
        max_duration_secs: Some(120),
        max_launches: Some(3),
    };
    let blocked = engine
        .start_shift(bounds, Ok(()), Ok(()), &clock)
        .unwrap_err()
        .to_string();
    assert!(blocked.contains("Unknown"), "{blocked}");
    engine
        .accept_reading(Reading::collect(&clock, &n.home), |_| clock.now())
        .unwrap();
    assert_eq!(
        engine.start_shift(bounds, Ok(()), Ok(()), &clock).unwrap()["state"],
        "running"
    );
}

#[test]
fn broker_refuses_writes_and_both_rename_endpoints_in_real_builder_scopes() {
    for (grant, cmd) in [
        ("README", "echo no >outside; git add outside"),
        ("README", "git mv README moved"),
        ("moved", "git mv README moved"),
    ] {
        let mut n =
            Night::new(&AGENT.replace("echo \"$TOMTE_LAUNCH_ID\" >feature; git add feature", cmd));
        let task = n.add("scoped edit", &["--write-path", grant]);
        let main = branch_head(&n.remote, "main").unwrap();
        n.start(4);
        wait_for("broker incident", Duration::from_secs(25), || {
            n.db().query_row("SELECT count(*) FROM incidents WHERE incident_id LIKE 'outside-grant:%' AND status='open'",[],|r|r.get::<_,i64>(0)).unwrap()==1
        });
        let store = Store::open_read_only(&n.home.join(DB_FILE)).unwrap();
        let id = store.attempts(&task).unwrap().pop().unwrap();
        let report = attempt_report(&store, id).unwrap();
        let launch = report.launches.first().unwrap();
        assert!(report.submissions.is_empty());
        assert_eq!(
            branch_head(&n.remote, &format!("tomte/{}", launch.id())),
            None
        );
        assert_eq!(branch_head(&n.remote, "main").as_ref(), Some(&main));
        assert_eq!(n.forge.posts(), 0);
    }
}
