//! The Git and forge broker against a real bare remote and a local mock of
//! the GitHub pulls API, called through a real broker socket: acceptance
//! Scenario 7 (lost push and PR-creation responses) and Scenario 9 (human
//! merge of the matching or a modified head). No sandbox is needed, so this
//! runs on any host; Scenarios 6 and 10 run inside Tier-1 Launches
//! (`tier1/broker.rs`).

#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::github::*;
use common::*;
use tomte_core::attempt::{Attempt, AttemptEvent, AttemptState, AttemptView, ParkReason};
use tomte_core::change::{Change, ChangeEvent, ChangeState};
use tomte_core::ids::{AttemptId, LaunchId, ObservedAt, Oid, OpId, PrNumber, RefValue};
use tomte_core::intent::{
    AppliedBasis, Intent, IntentEvent, IntentState, OwnerDecision, PrLookup, SerialKey, Unknown,
    UnknownCause, UnknownPhase,
};
use tomted::broker::{self, BROKER_SOCKET, Broker};
use tomted::control::{Decision, Resolution};
use tomted::fence::{DispatchPhase, FenceTable};
use tomted::forge::{self, GitHub};
use tomted::gitbroker::{GitBroker, IntentLog};
use tomted::manifest::LaunchDirs;
use tomted::quiescence::OpLocks;
use tomted::store::Submission;
use tomted::supervisor::LAUNCHES_DIR;
use tomted::trusted::CandidatePolicy;
use tomted::{Config, Engine, workspace};

struct Fixture {
    _tmp: TempDir,
    home: PathBuf,
    remote: PathBuf,
    work: PathBuf,
    launch: LaunchId,
    token: String,
    log: Arc<HeldLog>,
    fences: Arc<FenceTable>,
    broker: Arc<GitBroker>,
    github: MockGitHub,
    _socket: Broker,
    socket: PathBuf,
}

impl Fixture {
    fn new(tag: &str, push_timeout: Duration, forge_timeout: Duration) -> Self {
        Self::with(
            tag,
            push_timeout,
            forge_timeout,
            None,
            CandidatePolicy::default(),
        )
    }

    /// A fixture whose journal holds the `hold_at`-th crossing write, with
    /// candidate rules `policy`.
    fn with(
        tag: &str,
        push_timeout: Duration,
        forge_timeout: Duration,
        hold_at: Option<usize>,
        policy: CandidatePolicy,
    ) -> Self {
        let tmp = TempDir::new(tag);
        let repo = fixture_repo(tmp.path());
        let remote = bare_remote(tmp.path(), &repo);
        let home = tmp.path().join("state");
        let engine = Engine::open(Config::new(home.clone(), repo.clone())).unwrap();
        let log = Arc::new(HeldLog::new(engine, hold_at));
        let fences = FenceTable::at_startup();
        let launch = launch_id("B");
        let token = fences.issue_token(&launch, GEN).unwrap();
        fences.authorize(&launch, GEN).unwrap();
        let dirs = LaunchDirs::new(&home.join(LAUNCHES_DIR), &launch);
        workspace::create("/usr/bin/git".as_ref(), &repo, &dirs).unwrap();
        let github = MockGitHub::start(&remote);
        let mut config = broker_config(&home, &remote, &github, push_timeout, forge_timeout);
        config.policy = policy;
        let broker = Arc::new(GitBroker::new(config, log.clone(), Arc::clone(&fences)).unwrap());
        let socket = dirs.sock.join(BROKER_SOCKET);
        let bound = Broker::bind(
            socket.clone(),
            launch.clone(),
            Arc::clone(&fences),
            broker.clone(),
        )
        .unwrap();
        Self {
            _tmp: tmp,
            home,
            remote,
            work: dirs.work,
            launch,
            token: token.to_hex(),
            log,
            fences,
            broker,
            github,
            _socket: bound,
            socket,
        }
    }

    fn submit(&self, candidate: &Oid) -> String {
        broker::call(
            &self.socket,
            &self.token,
            "op-call",
            &format!("submit:{candidate}"),
        )
        .unwrap()
    }

    fn state(&self, op: &tomte_core::ids::OpId) -> IntentState {
        self.log.get(op).state().clone()
    }
}

const QUICK: Duration = Duration::from_secs(2);
const SLOW: Duration = Duration::from_secs(60);

fn unknown_after(cause: UnknownCause, probes: u8) -> IntentState {
    IntentState::OutcomeUnknown(Unknown {
        cause,
        phase: UnknownPhase::Probing {
            inconclusive_probes: probes,
            reconcile: tomte_core::intent::Reconcile::Idle,
        },
    })
}

#[test]
fn rejected_edit_and_either_rename_endpoint_never_reach_the_remote() {
    for (allowed, rename) in [("README", false), ("README", true), ("moved", true)] {
        let fx = Fixture::new("path-grant", QUICK, SLOW);
        *fx.log.paths.lock().unwrap() =
            serde_json::from_value(serde_json::json!([allowed, "stamp"])).unwrap();
        let candidate = if rename {
            common::git(&fx.work, &["mv", "README", "moved"]);
            commit(&fx.work, "stamp", "ok")
        } else {
            commit(&fx.work, "outside", "no")
        };
        assert!(
            fx.submit(&candidate)
                .contains("outside-admitted-write-paths")
        );
        assert_eq!(remote_ref(&fx.remote, &fx.launch), RefValue::Absent);
        assert!(fx.log.submissions(&fx.launch).unwrap().is_empty());
        let db = rusqlite::Connection::open(rusqlite_path(&fx)).unwrap();
        assert_eq!(db.query_row("SELECT count(*) FROM incidents WHERE incident_id LIKE 'outside-grant:%' AND entity=?1 AND status='open'",[fx.launch.as_str()],|r|r.get::<_,i64>(0)).unwrap(),1);
    }
}

#[test]
fn restart_after_spawn_without_group_record_needs_an_independent_boot_witness() {
    let fx = Fixture::new("boot", QUICK, SLOW);
    let db = rusqlite::Connection::open(rusqlite_path(&fx)).unwrap();
    db.execute_batch("CREATE TRIGGER lose_child BEFORE INSERT ON push_children BEGIN SELECT RAISE(ABORT, 'lost group write'); END;").unwrap();
    let candidate = commit(&fx.work, "feature.txt", "feature\n");
    assert!(!fx.submit(&candidate).starts_with("ok "));
    let op = only_submission(&fx).push_op;
    assert_eq!(fx.state(&op), IntentState::Crossing);
    assert_eq!(remote_ref(&fx.remote, &fx.launch), RefValue::At(candidate));
    assert!(fx.log.push_proof(&op).unwrap().child.is_none());
    let cfg = broker_config(&fx.home, &fx.remote, &fx.github, QUICK, SLOW);
    let config = Config::new(fx.home.clone(), fx._tmp.path().join("repo"));
    drop((fx._socket, fx.broker, fx.log));
    let mut reopened = None;
    wait_for(
        "restart after child insert failure",
        QUICK,
        || match Engine::open(config.clone()) {
            Ok(engine) => {
                reopened = Some(engine);
                true
            }
            Err(tomted::Error::WriterBusy(_)) => false,
            Err(err) => panic!("{err}"),
        },
    );
    let engine = Arc::new(std::sync::Mutex::new(reopened.unwrap()));
    let broker = GitBroker::new(cfg, engine.clone(), FenceTable::at_startup()).unwrap();
    assert_eq!(broker.reconcile(&op).unwrap().last_probe().0, 0);
    assert!(engine.lock().unwrap().reindex().is_err());
    // Model reboot by changing only the persisted boot baseline. Neither a
    // different machine nor a still-held op lock is proof of local absence.
    let machine: String = db
        .query_row(
            "SELECT machine_id FROM push_boot_witnesses WHERE op_id=?1",
            [op.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    db.execute("UPDATE push_boot_witnesses SET boot_id='00000000-0000-4000-8000-000000000001',machine_id='11111111111111111111111111111111'",[]).unwrap();
    assert_eq!(broker.reconcile(&op).unwrap().last_probe().0, 0);
    db.execute("UPDATE push_boot_witnesses SET machine_id=?1", [machine])
        .unwrap();
    let lock = OpLocks::open(&fx.home.join("ops"))
        .unwrap()
        .acquire(&op)
        .unwrap();
    assert!(engine.lock().unwrap().reindex().is_err());
    drop(lock);
    engine.lock().unwrap().reindex().unwrap();
    assert_eq!(
        broker.reconcile(&op).unwrap().state(),
        &IntentState::ObservedApplied(AppliedBasis::RemoteObservedAtCandidate)
    );
}

/// Scenario 7a: the remote applies the push, then the answer is lost (a
/// post-update hook outlives the push budget). The push times out, its
/// process group is killed, and `git ls-remote` finds the branch at the
/// candidate: `ObservedApplied(RemoteObservedAtCandidate)`, after which the
/// PR is created once. Catches a timed-out push treated as failed or
/// retried.
#[test]
fn scenario_7a_lost_push_response_reconciles_from_the_remote() {
    let fx = Fixture::new("s7a", QUICK, SLOW);
    let group_file = fx.home.join("seen-group");
    remote_hook(
        &fx.remote,
        "post-update",
        &format!("ps -o pgid= -p $$ > '{}'; sleep 30", group_file.display()),
    );
    let candidate = commit(&fx.work, "feature.txt", "feature\n");

    let reply = fx.submit(&candidate);
    assert!(reply.starts_with("ok "), "{reply}");
    let push = reply_op(&reply, "push");
    assert_eq!(
        fx.state(&push),
        IntentState::ObservedApplied(AppliedBasis::RemoteObservedAtCandidate)
    );
    let events = journal_events(&fx, &push);
    assert!(events.contains(&IntentEvent::TimedOut), "{events:?}");
    assert_eq!(fx.log.get(&push).last_probe().0, 1, "one probe settled it");
    let seen: u32 = std::fs::read_to_string(group_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        matches!(fx.log.push_proof(&push).unwrap().child,Some(tomted::quiescence::PushChild::Group { pgid, .. }) if pgid == seen)
    );
    assert_eq!(remote_ref(&fx.remote, &fx.launch), RefValue::At(candidate));
    assert_eq!(fx.github.posts(), 1);
    assert!(fx.fences.in_flight(&fx.launch).is_empty());
}

/// Scenario 7a, negative half: the push times out before the remote changes
/// (a pre-receive hook holds it). The unchanged remote is inconclusive: the
/// intent stays `OutcomeUnknown` through every probe, parks for the owner
/// when the budget is spent, is never settled as not applied, and is never
/// pushed again; no PR is attempted. Catches "absent after timeout" read as
/// "not applied", and a blind retry.
#[test]
fn scenario_7a_unchanged_remote_after_timeout_stays_unknown() {
    let fx = Fixture::new("s7u", QUICK, SLOW);
    remote_hook(&fx.remote, "pre-receive", "sleep 30");
    let candidate = commit(&fx.work, "feature.txt", "feature\n");

    let reply = fx.submit(&candidate);
    assert!(reply.starts_with("unknown push="), "{reply}");
    let push = reply_op(&reply, "push");
    assert_eq!(fx.state(&push), unknown_after(UnknownCause::TimedOut, 1));
    let listed = fx.fences.in_flight(&fx.launch);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].op, push);
    assert_eq!(listed[0].phase, DispatchPhase::OutcomeUnknown);

    std::fs::remove_file(fx.remote.join("hooks/pre-receive")).unwrap();
    fx.broker.reconcile(&push).unwrap();
    assert_eq!(fx.state(&push), unknown_after(UnknownCause::TimedOut, 2));
    fx.broker.reconcile(&push).unwrap();
    assert!(
        matches!(
            fx.state(&push),
            IntentState::OutcomeUnknown(Unknown {
                phase: UnknownPhase::ParkedProbeBudget(_),
                ..
            })
        ),
        "{:?}",
        fx.state(&push)
    );
    assert_eq!(remote_ref(&fx.remote, &fx.launch), RefValue::Absent);
    assert_eq!(fx.github.posts(), 0);
    assert_eq!(fx.fences.in_flight(&fx.launch).len(), 1);
}

/// Scenario 7b: GitHub creates the PR and the response is lost. The PR
/// intent times out into `OutcomeUnknown` and is reconciled by a lookup on
/// repo, head, base and marker: `ObservedApplied(PrDiscovered)`, with exactly one
/// creation request and one PR. Catches a duplicate PR from a retried
/// creation, and a timeout settled without lookup.
#[test]
fn scenario_7b_lost_pr_response_reconciles_by_marker() {
    let fx = Fixture::new("s7b", SLOW, QUICK);
    fx.github.set_mode(CreateMode::CreateThenStall);
    let candidate = commit(&fx.work, "feature.txt", "feature\n");

    let reply = fx.submit(&candidate);
    assert!(reply.starts_with("ok "), "{reply}");
    assert!(reply.ends_with(" number=1"), "{reply}");
    let pr = reply_op(&reply, "pr");
    assert_eq!(
        fx.state(&pr),
        IntentState::ObservedApplied(AppliedBasis::PrDiscovered(PrNumber(1)))
    );
    let events = journal_events(&fx, &pr);
    assert!(events.contains(&IntentEvent::TimedOut), "{events:?}");
    assert_eq!(fx.github.posts(), 1);
    assert_eq!(fx.github.prs().len(), 1);
    let marker = forge::intent_marker(&pr, fx.log.get(&pr).target()).unwrap();
    assert!(fx.github.prs()[0].body.contains(&marker));
    assert!(fx.fences.in_flight(&fx.launch).is_empty());
}

/// Scenario 7b, inconclusive halves: a lost response with no PR found, and
/// one with two PRs carrying the marker, both stay `OutcomeUnknown` (and
/// park when the probe budget is spent); creation is never requested again.
/// Catches "absent" settled as not applied, an ambiguous lookup credited to
/// one PR, and a blind retry.
#[test]
fn scenario_7b_absent_or_ambiguous_lookup_stays_unknown() {
    for (mode, expected) in [
        (CreateMode::StallWithoutCreate, PrLookup::NoMatch),
        (CreateMode::CreateTwiceThenStall, PrLookup::Ambiguous),
    ] {
        let fx = Fixture::new("s7i", SLOW, QUICK);
        fx.github.set_mode(mode);
        let candidate = commit(&fx.work, "feature.txt", "feature\n");

        let reply = fx.submit(&candidate);
        assert!(reply.starts_with("unknown "), "{mode:?}: {reply}");
        let pr = reply_op(&reply, "pr");
        assert_eq!(fx.state(&pr), unknown_after(UnknownCause::TimedOut, 1));
        let taken = journal_events(&fx, &pr)
            .into_iter()
            .find_map(|e| match e {
                IntentEvent::ObservationTaken {
                    observation: tomte_core::intent::Observation::Pr(lookup),
                    ..
                } => Some(lookup),
                _ => None,
            })
            .unwrap();
        assert_eq!(taken, expected);
        fx.broker.reconcile(&pr).unwrap();
        fx.broker.reconcile(&pr).unwrap();
        assert!(
            matches!(
                fx.state(&pr),
                IntentState::OutcomeUnknown(Unknown {
                    phase: UnknownPhase::ParkedProbeBudget(_),
                    ..
                })
            ),
            "{mode:?}: {:?}",
            fx.state(&pr)
        );
        assert_eq!(fx.github.posts(), 1, "{mode:?}");
    }
}

/// A green run on the wrong pair, from the wrong workflow, or missing a
/// required job must never certify the candidate.
#[test]
fn merge_ref_workflow_fixture_rejects_green_suite_attached_to_pr_head() {
    use tomte_core::{
        change::CandidateEpoch,
        evidence::{DraftCiPolicy, DraftCiVerdict, EvidenceBinding, EvidenceVerdict},
    };
    let fx = Fixture::new("attestation", SLOW, SLOW);
    let responses: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_str(include_str!("fixtures/merge-workflow.json")).unwrap();
    for (path, body) in &responses {
        fx.github.resource(path, body.clone());
    }
    let binding = EvidenceBinding {
        repo: tomte_core::ids::Repo::new(REPO).unwrap(),
        pr_number: PrNumber(39),
        epoch: CandidateEpoch(1),
        head_oid: Oid::parse("6c66900e9efeed4758fa6a3cd7fa33a6339239e7").unwrap(),
        base_oid: Oid::parse("6b6baa2e31e52af4d2154d8780eb1ea43185ef00").unwrap(),
    };
    let policy = DraftCiPolicy {
        workflow: "51263".into(),
        producer: "15368".into(),
        required_leaves: vec!["integration".into()],
    };
    let verdict = || {
        fx.broker
            .forge()
            .draft_ci(&binding, "refs/heads/main", &policy)
            .unwrap()
            .compile(&policy)
            .verdict()
    };
    assert_eq!(verdict(), EvidenceVerdict::DraftCi(DraftCiVerdict::Pass));
    let path = "check-suites/30560211";
    let mut suite = responses[path].clone();
    suite["head_sha"] = serde_json::json!(binding.head_oid.as_str());
    fx.github.resource(path, suite);
    assert_eq!(verdict(), EvidenceVerdict::DraftCi(DraftCiVerdict::Unknown));
}

#[test]
fn draft_ci_requires_verified_parents_workflow_and_complete_jobs() {
    use serde_json::json;
    use tomte_core::evidence::{DraftCiPolicy, DraftCiVerdict, EvidenceBinding, EvidenceVerdict};
    let fx = Fixture::new("lanes", SLOW, SLOW);
    let head = commit(&fx.work, "feature.txt", "new\n");
    let push = reply_op(&fx.submit(&head), "push");
    let candidate = fx.broker.candidate_evaluated(&push).unwrap();
    let change = Change::drafting()
        .apply(&ChangeEvent::PrCreated(candidate.clone()))
        .unwrap();
    let b = EvidenceBinding::current(&change).unwrap();
    let base = b.base_oid.as_str();
    let merge = "cccccccccccccccccccccccccccccccccccccccc";
    let policy = DraftCiPolicy {
        producer: "4".into(),
        workflow: "2".into(),
        required_leaves: vec!["test".into()],
    };
    let verdict = || {
        fx.broker
            .forge()
            .draft_ci(&b, candidate.target_ref.as_str(), &policy)
            .unwrap()
            .compile(&policy)
            .verdict()
    };
    let ci = EvidenceVerdict::DraftCi;
    let runs = format!("actions/workflows/2/runs?head_sha={merge}&per_page=100");
    let run = |workflow, gate| json!({"workflow_runs":[{"id":7,"workflow_id":workflow,"check_suite_id":8,"repository":{"full_name":b.repo.as_str()},"head_sha":merge,"run_number":6,"run_attempt":3,"status":"completed","conclusion":gate}],"total_count":1});
    let job = |name, conclusion| json!({"name":name,"status":"completed","conclusion":conclusion,"run_attempt":3,"run_id":7,"head_sha":merge});
    let jobs = |items: Vec<serde_json::Value>| {
        fx.github.resource(
            "actions/runs/7/attempts/3/jobs?per_page=100",
            json!({"total_count":items.len(),"jobs":items}),
        )
    };
    fx.github.resource("pulls/1",json!({"number":1,"state":"open","draft":true,"head":{"ref":"pr","sha":head.as_str()},"base":{"ref":"main","sha":base,"repo":{"full_name":b.repo.as_str()}},"merge_commit_sha":merge}));
    let parents = |base| {
        fx.github.resource(
            &format!("commits/{merge}"),
            json!({"sha":merge,"parents":[{"sha":base},{"sha":head.as_str()}]}),
        )
    };
    parents(head.as_str());
    assert_eq!(verdict(), ci(DraftCiVerdict::Unknown));
    parents(base);
    fx.github.resource(&runs, run(1, "success"));
    assert_eq!(verdict(), ci(DraftCiVerdict::Unknown));
    fx.github.resource(&runs, run(2, "success"));
    fx.github.resource(
        "check-suites/8",
        json!({"id":8,"app":{"id":4},"head_sha":merge}),
    );
    jobs(vec![]);
    assert_eq!(verdict(), ci(DraftCiVerdict::Unknown));
    jobs(vec![job("test", "success")]);
    assert_eq!(verdict(), ci(DraftCiVerdict::Pass));
    fx.github.resource(&runs, run(2, "failure"));
    for (leaf, expected) in [
        ("success", DraftCiVerdict::DraftPolicyRefused),
        ("failure", DraftCiVerdict::LeafFailure),
    ] {
        jobs(vec![
            job("test", leaf),
            job("tomte-draft-policy-refused", "success"),
            job("tomte-landing-gate", "failure"),
        ]);
        assert_eq!(verdict(), ci(expected));
    }
}

#[test]
fn base_only_push_advances_epoch_without_changing_pr_head() {
    let fx = Fixture::new("base", SLOW, SLOW);
    let head = commit(&fx.work, "feature.txt", "new\n");
    let push = reply_op(&fx.submit(&head), "push");
    let candidate = fx.broker.candidate_evaluated(&push).unwrap();
    let change = Change::drafting()
        .apply(&ChangeEvent::PrCreated(candidate))
        .unwrap();
    git(
        &fx.work,
        &[
            "push",
            fx.remote.to_str().unwrap(),
            &format!("{head}:refs/heads/main"),
        ],
    );
    let event = forge::observe_change(fx.broker.forge(), change.state(), ObservedAt(1))
        .unwrap()
        .unwrap();
    assert_eq!(
        event,
        ChangeEvent::ForgeObservedBaseMoved {
            new_base_oid: head.clone()
        }
    );
    assert!(change.apply(&event).unwrap().epoch() > change.epoch());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Merge {
    Matching,
    ModifiedHead,
    Retargeted,
}

/// Scenario 9: a submitted candidate is prepared for a human; (a) the human
/// merges the exact prepared head: `LandedMatchingCandidate`, Attempt
/// `Succeeded`; (b) the head is changed and merged before the next poll:
/// `LandedModifiedExternally`, Attempt `Parked(LandedDifferentHead)`, never
/// crediting the stale candidate; (c) the PR is retargeted to another base
/// and merged at the prepared head: also `LandedModifiedExternally`. Catches
/// a landing judged by PR state, merge commit or head alone instead of the
/// merged head on the evaluated target.
#[test]
fn scenario_9_human_merge_of_matching_and_modified_head() {
    for merge in [Merge::Matching, Merge::ModifiedHead, Merge::Retargeted] {
        let fx = Fixture::new("s9", SLOW, SLOW);
        let candidate = commit(&fx.work, "feature.txt", "feature\n");
        let reply = fx.submit(&candidate);
        assert!(reply.starts_with("ok "), "{reply}");
        let (push, pr) = (reply_op(&reply, "push"), reply_op(&reply, "pr"));

        let evaluated = fx.broker.candidate_evaluated(&push).unwrap();
        assert_eq!(evaluated.pr_head_oid, candidate);
        assert_eq!(evaluated.pr_number, PrNumber(1));
        let change = Change::drafting()
            .apply(&ChangeEvent::PrCreated(evaluated))
            .unwrap();
        let intents = [fx.log.get(&push), fx.log.get(&pr)];
        let view = |change| AttemptView {
            review_round: None,
            launches: &[],
            intents: &intents,
            change,
        };
        let attempt = Attempt::new(AttemptId::new("att-s9").unwrap())
            .apply(AttemptEvent::CandidateSubmitted, &view(&change))
            .unwrap()
            .attempt;
        assert!(matches!(attempt.state(), AttemptState::PreparedForHuman(_)));

        let forge =
            GitHub::new(broker_config("/".as_ref(), &fx.remote, &fx.github, SLOW, SLOW).forge)
                .unwrap();
        // Nothing happened yet: the poll reports nothing.
        assert_eq!(
            forge::observe_change(&forge, change.state(), ObservedAt(1)).unwrap(),
            None
        );
        if merge == Merge::Retargeted {
            fx.github.retarget(1, "release");
        }
        if merge == Merge::ModifiedHead {
            // Someone pushes another head to the PR branch, then a human
            // merges before Tomte polls again.
            let other = commit(&fx.work, "other.txt", "changed by a human\n");
            git(
                &fx.work,
                &[
                    "push",
                    "--quiet",
                    fx.remote.to_str().unwrap(),
                    &format!("{other}:refs/heads/tomte/{}", fx.launch),
                ],
            );
        }
        fx.github.merge(1);
        let event = forge::observe_change(&forge, change.state(), ObservedAt(2))
            .unwrap()
            .unwrap();
        let landed = change.apply(&event).unwrap();
        let next = attempt
            .apply(AttemptEvent::ChangeObserved, &view(&landed))
            .unwrap()
            .attempt;
        if merge != Merge::Matching {
            assert!(
                matches!(landed.state(), ChangeState::LandedModifiedExternally { .. }),
                "{merge:?}: {:?}",
                landed.state()
            );
            assert_eq!(
                next.state(),
                &AttemptState::Parked(ParkReason::LandedDifferentHead)
            );
        } else {
            assert!(
                matches!(landed.state(), ChangeState::LandedMatchingCandidate { .. }),
                "{:?}",
                landed.state()
            );
            assert_eq!(next.state(), &AttemptState::Succeeded);
        }
    }
}

/// Critical ordering (ADR-0002 §4): a stop that lands while the last journal
/// write before an ordering point is held (a wedged SQLite writer) refuses
/// that effect once the write completes. Held at the push's crossing: no
/// push, no PR request. Held at the PR's crossing: the push applied before
/// the stop, but no PR request. Catches a gate crossed before a durable
/// write the effect then waits on.
#[test]
fn stop_during_the_crossing_write_dispatches_nothing() {
    for hold_at in [1, 2] {
        let fx = Fixture::with("xw", SLOW, SLOW, Some(hold_at), CandidatePolicy::default());
        let candidate = commit(&fx.work, "feature.txt", "feature\n");
        let fx = Arc::new(fx);
        let submit = {
            let fx = Arc::clone(&fx);
            let candidate = candidate.clone();
            std::thread::spawn(move || fx.submit(&candidate))
        };
        fx.log.hold.wait_entered(SLOW);
        let in_flight = fx.fences.fence(&fx.launch, GEN);
        assert!(in_flight.is_empty(), "{in_flight:?}");
        fx.log.hold.release();
        let reply = submit.join().unwrap();
        assert_eq!(reply, "refused fenced", "hold {hold_at}");
        assert_eq!(fx.github.posts(), 0, "hold {hold_at}");
        let fenced = IntentState::ObservedNotApplied(
            tomte_core::intent::NotAppliedBasis::FencedBeforeDispatch(
                tomte_core::fence::FenceRefusal::Fenced,
            ),
        );
        let submission = only_submission(&fx);
        let push = fx.log.get(&submission.push_op);
        if hold_at == 1 {
            assert_eq!(push.state(), &fenced);
            assert_eq!(remote_ref(&fx.remote, &fx.launch), RefValue::Absent);
            assert_eq!(submission.pr_op, None);
        } else {
            assert_eq!(
                push.state(),
                &IntentState::ObservedApplied(AppliedBasis::PushReportedOk)
            );
            assert_eq!(fx.state(submission.pr_op.as_ref().unwrap()), fenced);
        }
        assert!(fx.fences.in_flight(&fx.launch).is_empty());
        assert!(pins(&fx).is_empty(), "{:?}", pins(&fx));
    }
}

/// ADR-0002 §3 candidate rules, checked on `base..candidate` before anything
/// is journaled or pushed: a protected path, too many files, too much new
/// content. Each is answered with its bare code, leaves no submission, no
/// pin, no remote branch and no PR request. An object the Launch does not
/// have is answered with a bare code too, never Git's stderr. Catches a
/// candidate validated by ancestry alone, and Git output echoed to the
/// Launch.
#[test]
fn candidate_rules_refuse_before_push() {
    let policy = CandidatePolicy {
        forbidden_paths: vec![".github/".into(), "deploy".into()],
        max_changed_files: 2,
        max_diff_bytes: 64,
    };
    type Change = fn(&std::path::Path);
    let cases: [(&str, Change); 5] = [
        ("forbidden-path", |work| {
            std::fs::create_dir_all(work.join(".github/workflows")).unwrap();
            std::fs::write(work.join(".github/workflows/ci.yml"), "x\n").unwrap();
        }),
        ("forbidden-path", |work| {
            std::fs::create_dir_all(work.join("deploy")).unwrap();
            std::fs::write(work.join("deploy/prod.sh"), "x\n").unwrap();
        }),
        ("too-many-files", |work| {
            for name in ["a", "b", "c"] {
                std::fs::write(work.join(name), "x\n").unwrap();
            }
        }),
        ("diff-too-large", |work| {
            std::fs::write(work.join("big.txt"), "x".repeat(65)).unwrap();
        }),
        ("import-failed", |_| {}),
    ];
    for (code, change) in cases {
        let fx = Fixture::with("rules", SLOW, SLOW, None, policy.clone());
        let candidate = if code == "import-failed" {
            Oid::parse(&"ab".repeat(20)).unwrap()
        } else {
            change(&fx.work);
            git(&fx.work, &["add", "-A"]);
            git(&fx.work, &["commit", "--quiet", "-m", code]);
            head(&fx.work)
        };
        assert_eq!(fx.submit(&candidate), format!("error {code}"));
        assert_eq!(
            remote_ref(&fx.remote, &fx.launch),
            RefValue::Absent,
            "{code}"
        );
        assert!(
            fx.log.engine.submissions(&fx.launch).unwrap().is_empty(),
            "{code}"
        );
        assert!(pins(&fx).is_empty(), "{code}: {:?}", pins(&fx));
        assert_eq!(fx.github.posts(), 0, "{code}");
    }
    // Within the rules the same fixture submits.
    let fx = Fixture::with("rules-ok", SLOW, SLOW, None, policy);
    let candidate = commit(&fx.work, "small.txt", "small\n");
    assert!(fx.submit(&candidate).starts_with("ok "));
}

/// The Launch's branch already exists on the remote (a human or another
/// tool created it): the broker never leases over it. Answered
/// `branch-exists`, nothing journaled, the branch untouched. Catches a lease
/// on whatever the remote currently holds.
#[test]
fn existing_branch_is_never_overwritten() {
    let fx = Fixture::new("brx", SLOW, SLOW);
    let human = commit(&fx.work, "human.txt", "a human's work\n");
    git(
        &fx.work,
        &[
            "push",
            "--quiet",
            fx.remote.to_str().unwrap(),
            &format!("{human}:refs/heads/tomte/{}", fx.launch),
        ],
    );
    let candidate = commit(&fx.work, "feature.txt", "feature\n");
    assert_eq!(fx.submit(&candidate), "error branch-exists");
    assert_eq!(remote_ref(&fx.remote, &fx.launch), RefValue::At(human));
    assert!(fx.log.engine.submissions(&fx.launch).unwrap().is_empty());
    assert_eq!(fx.github.posts(), 0);
}

/// One candidate per Launch, kept in SQLite: a PR creation the forge
/// rejects leaves the applied push and its submission; submitting the same
/// candidate again resumes at the PR step (no second push) with a PR intent
/// that supersedes the rejected one; once it is open, the same submission
/// is answered from the journal and another candidate is refused. The
/// evaluated candidate comes from SQLite after every trusted-repository pin
/// is gone. Catches an applied push stranded without its PR, a second push
/// over the first, and evidence that depends on trusted-repository refs.
#[test]
fn applied_push_resumes_at_the_pr_step() {
    let fx = Fixture::new("resume", SLOW, SLOW);
    fx.github.set_mode(CreateMode::Reject);
    let candidate = commit(&fx.work, "feature.txt", "feature\n");
    let first = fx.submit(&candidate);
    assert!(first.ends_with(" not-created"), "{first}");
    let push = reply_op(&first, "push");
    let rejected = reply_op(&first, "pr");
    assert_eq!(
        remote_ref(&fx.remote, &fx.launch),
        RefValue::At(candidate.clone())
    );

    fx.github.set_mode(CreateMode::Normal);
    let second = fx.submit(&candidate);
    assert!(second.starts_with(&format!("ok push={push} ")), "{second}");
    let pr = reply_op(&second, "pr");
    assert_ne!(pr, rejected);
    assert_eq!(fx.log.get(&pr).supersedes(), Some(&rejected));
    assert_eq!(fx.github.posts(), 2);
    assert_eq!(journal_events(&fx, &push).len(), 3, "pushed once");

    assert_eq!(fx.submit(&candidate), second, "answered from the journal");
    let other = commit(&fx.work, "other.txt", "other\n");
    assert_eq!(fx.submit(&other), "error candidate-already-submitted");
    assert_eq!(
        remote_ref(&fx.remote, &fx.launch),
        RefValue::At(candidate.clone())
    );
    assert_eq!(fx.github.posts(), 2);

    assert!(pins(&fx).is_empty(), "{:?}", pins(&fx));
    let evaluated = fx.broker.candidate_evaluated(&push).unwrap();
    assert_eq!(evaluated.pr_head_oid, candidate);
    assert_eq!(evaluated.pr_number, PrNumber(1));
    assert_eq!(evaluated.target_ref.as_str(), "refs/heads/main");
    let base = branch_head(&fx.remote, "main").unwrap();
    assert_eq!(evaluated.target_base_oid.as_str(), base);
}

/// A 201 whose PR is not this intent's (here: another base) is not credited:
/// the intent is `AmbiguousError` and reconciled by lookup, which finds no
/// marked PR into the intended base, so it stays unknown. Catches PR
/// evidence bound by head object alone.
#[test]
fn pr_answer_for_another_base_is_not_credited() {
    let fx = Fixture::new("wrongbase", SLOW, SLOW);
    fx.github.set_mode(CreateMode::WrongBase);
    let candidate = commit(&fx.work, "feature.txt", "feature\n");
    let reply = fx.submit(&candidate);
    assert!(reply.starts_with("unknown "), "{reply}");
    let pr = reply_op(&reply, "pr");
    assert_eq!(
        fx.state(&pr),
        unknown_after(UnknownCause::AmbiguousError, 1)
    );
    assert_eq!(fx.github.posts(), 1);
}

/// Recovery talks only to what the intent journaled: after the owner points
/// the daemon at another remote, an unknown push is refused before any
/// probe, so nothing is recorded and no credential leaves for the new
/// target. A token is only accepted for HTTPS endpoints. Catches recovery
/// that sends today's credentials to yesterday's target, and a bearer token
/// sent in clear.
#[test]
fn recovery_is_bound_to_the_journaled_remote() {
    let fx = Fixture::new("bound", QUICK, SLOW);
    remote_hook(&fx.remote, "pre-receive", "sleep 30");
    let candidate = commit(&fx.work, "feature.txt", "feature\n");
    let reply = fx.submit(&candidate);
    assert!(reply.starts_with("unknown push="), "{reply}");
    let push = reply_op(&reply, "push");
    let probes = fx.log.get(&push).last_probe();

    let elsewhere = fx.home.join("elsewhere.git");
    git(
        &fx.home,
        &[
            "clone",
            "--quiet",
            "--bare",
            fx.remote.to_str().unwrap(),
            elsewhere.to_str().unwrap(),
        ],
    );
    let config = broker_config(&fx.home, &elsewhere, &fx.github, SLOW, SLOW);
    let moved = GitBroker::new(config, fx.log.clone(), Arc::clone(&fx.fences)).unwrap();
    std::fs::remove_file(fx.remote.join("hooks/pre-receive")).unwrap();
    assert!(moved.reconcile(&push).is_err());
    assert_eq!(fx.log.get(&push).last_probe(), probes, "no probe recorded");

    let token_file = fx.home.join("token");
    std::fs::write(&token_file, "secret\n").unwrap();
    let mut config = broker_config(&fx.home, &fx.remote, &fx.github, SLOW, SLOW);
    config.forge.token = Some(tomted::forge::ForgeToken::from_file(&token_file).unwrap());
    assert!(
        GitHub::new(config.forge.clone()).is_err(),
        "token over http://"
    );
    assert!(
        GitBroker::new(config, fx.log.clone(), Arc::clone(&fx.fences)).is_err(),
        "token with a non-HTTPS remote"
    );
}

/// PR recovery talks only to the forge origin the submission recorded:
/// after the owner points the daemon at another forge API, an unknown PR is
/// refused before any request (the new forge sees none, nothing is
/// recorded), and a pushed submission's PR step is refused before any POST.
/// Catches a lookup or creation sent with today's token to another forge.
#[test]
fn pr_recovery_is_bound_to_the_recorded_forge() {
    let fx = Fixture::new("origin", SLOW, QUICK);
    fx.github.set_mode(CreateMode::StallWithoutCreate);
    let candidate = commit(&fx.work, "feature.txt", "feature\n");
    let reply = fx.submit(&candidate);
    assert!(reply.starts_with("unknown "), "{reply}");
    let pr = reply_op(&reply, "pr");
    let probes = fx.log.get(&pr).last_probe();

    let other = MockGitHub::start(&fx.remote);
    let config = broker_config(&fx.home, &fx.remote, &other, SLOW, SLOW);
    let moved = Arc::new(GitBroker::new(config, fx.log.clone(), Arc::clone(&fx.fences)).unwrap());
    assert!(moved.reconcile(&pr).is_err());
    assert_eq!(fx.log.get(&pr).last_probe(), probes, "no probe recorded");
    assert_eq!(other.requests(), 0);

    // The same submission through the reconfigured broker: no PR request.
    let socket = fx.home.join("moved.sock");
    let _bound = Broker::bind(
        socket.clone(),
        fx.launch.clone(),
        Arc::clone(&fx.fences),
        moved,
    )
    .unwrap();
    let reply = broker::call(
        &socket,
        &fx.token,
        "op-call",
        &format!("submit:{candidate}"),
    )
    .unwrap();
    assert_eq!(reply, "error submission-target-changed");
    assert_eq!(other.requests(), 0);
    assert_eq!(
        forge::origin("HTTPS://User@API.Example.com:8443/v3?x").unwrap(),
        "https://api.example.com:8443"
    );
}

/// The PR link is compare-and-set: a PR intent journaled against a stale
/// view of the submission (no PR yet, or a superseded one) is refused and
/// the applied link stays. Catches two concurrent resumes overwriting an
/// applied PR with a second creation.
#[test]
fn pr_link_never_overwrites_an_applied_pr() {
    let fx = Fixture::new("cas", SLOW, SLOW);
    let candidate = commit(&fx.work, "feature.txt", "feature\n");
    let reply = fx.submit(&candidate);
    assert!(reply.starts_with("ok "), "{reply}");
    let (push, pr) = (reply_op(&reply, "push"), reply_op(&reply, "pr"));
    let target = fx.log.get(&pr).target().clone();
    for (n, previous) in [None, Some(tomte_core::ids::OpId::new("op-stale").unwrap())]
        .into_iter()
        .enumerate()
    {
        let late = tomte_core::intent::Intent::new(
            tomte_core::ids::OpId::new(format!("op-late-{n}")).unwrap(),
            target.clone(),
            previous,
        );
        assert!(fx.log.engine.journal_pr(late, &push).is_err());
        assert_eq!(only_submission(&fx).pr_op, Some(pr.clone()));
    }
    assert_eq!(fx.submit(&candidate), reply);
    assert_eq!(fx.github.posts(), 1);
}

/// A crash between import and journaling leaves candidate pins no
/// submission owns. The startup sweep removes them and every base pin, and
/// keeps only the head pin of a push that is still unsettled. Catches pins
/// leaking without bound across crashes.
#[test]
fn startup_sweep_removes_orphaned_pins() {
    let fx = Fixture::new("sweep", QUICK, SLOW);
    remote_hook(&fx.remote, "pre-receive", "sleep 30");
    let candidate = commit(&fx.work, "feature.txt", "feature\n");
    let reply = fx.submit(&candidate);
    assert!(reply.starts_with("unknown push="), "{reply}");
    let push = reply_op(&reply, "push");
    let live = format!("refs/tomte/candidates/{push}/head");
    assert_eq!(pins(&fx), vec![live.clone()]);

    let trusted = fx.home.join("broker/trusted.git");
    for orphan in [
        "refs/tomte/candidates/op-crashed/head",
        "refs/tomte/candidates/op-crashed/base",
        &format!("refs/tomte/candidates/{push}/base"),
    ] {
        git(
            &fx.home,
            &[
                "--git-dir",
                trusted.to_str().unwrap(),
                "update-ref",
                orphan,
                candidate.as_str(),
            ],
        );
    }
    let removed = fx.broker.sweep_pins().unwrap();
    assert_eq!(removed.len(), 3, "{removed:?}");
    assert_eq!(pins(&fx), vec![live]);
}

/// The refusal code of a `finish_submission` that sent nothing.
fn refused(result: tomted::Result<tomte_core::intent::Intent>, code: &str) {
    match result {
        Err(err) => assert!(err.to_string().contains(code), "{code}: {err}"),
        Ok(pr) => panic!("{code}: finished {pr:?}"),
    }
}

fn resolution(decision: Decision, rationale: &str, pr: Option<u64>) -> Resolution {
    Resolution {
        decision,
        rationale: rationale.into(),
        pr,
    }
}

fn parked(state: &IntentState) -> bool {
    matches!(
        state,
        IntentState::OutcomeUnknown(Unknown {
            phase: UnknownPhase::ParkedProbeBudget(_),
            ..
        })
    )
}

/// `tomte intent resolve` on a push: refused while the reconciler still
/// probes it, for a blank rationale, for a PR number on a push, and while a
/// process holds its op lock, each writing nothing; accepted once parked,
/// journaling `OwnerResolved` only and releasing the fence entry and the
/// candidate pin. The owner claiming "applied" for a push the remote never
/// received makes no request and gives `finish` no proof: it reads the
/// branch, finds it absent, and neither pushes nor creates a PR. Catches a
/// manual settlement that races the reconciler, settles a live push, or
/// stands in for remote evidence.
#[test]
fn owner_resolves_a_parked_push_without_adding_evidence() {
    let fx = Fixture::new("rsp", QUICK, SLOW);
    remote_hook(&fx.remote, "pre-receive", "sleep 30");
    let candidate = commit(&fx.work, "feature.txt", "feature\n");
    let reply = fx.submit(&candidate);
    assert!(reply.starts_with("unknown push="), "{reply}");
    let push = reply_op(&reply, "push");
    let applied = |text: &str, pr| resolution(Decision::Applied, text, pr);

    refused(fx.broker.finish_submission(&push), "push-outcome-unknown");
    let probing = journal_events(&fx, &push).len();
    assert!(fx.broker.resolve(&push, &applied("checked", None)).is_err());
    assert_eq!(journal_events(&fx, &push).len(), probing, "still probing");

    std::fs::remove_file(fx.remote.join("hooks/pre-receive")).unwrap();
    fx.broker.reconcile(&push).unwrap();
    fx.broker.reconcile(&push).unwrap();
    assert!(parked(&fx.state(&push)), "{:?}", fx.state(&push));
    let before = journal_events(&fx, &push).len();
    for refused in [applied("  \n", None), applied("checked", Some(3))] {
        assert!(fx.broker.resolve(&push, &refused).is_err(), "{refused:?}");
    }
    let mut config = broker_config(&fx.home, &fx.remote, &fx.github, SLOW, SLOW);
    config.quiescence_wait = Duration::from_millis(100);
    let impatient = GitBroker::new(config, fx.log.clone(), Arc::clone(&fx.fences)).unwrap();
    let lock = OpLocks::open(&fx.home.join("ops"))
        .unwrap()
        .acquire(&push)
        .unwrap();
    assert!(impatient.resolve(&push, &applied("checked", None)).is_err());
    drop(lock);
    assert_eq!(journal_events(&fx, &push).len(), before, "nothing written");
    assert_eq!(fx.fences.in_flight(&fx.launch).len(), 1);

    let resolved = fx
        .broker
        .resolve(&push, &applied("pushed by hand", None))
        .unwrap();
    assert!(
        matches!(resolved.state(), IntentState::ResolvedByOwner(r) if r.rationale.as_str() == "pushed by hand"),
        "{:?}",
        resolved.state()
    );
    let events = journal_events(&fx, &push);
    assert_eq!(events.len(), before + 1);
    assert!(matches!(
        events.last(),
        Some(IntentEvent::OwnerResolved { .. })
    ));
    assert!(fx.fences.in_flight(&fx.launch).is_empty());
    assert!(pins(&fx).is_empty(), "{:?}", pins(&fx));
    assert!(fx.broker.resolve(&push, &applied("again", None)).is_err());

    assert_eq!(fx.submit(&candidate), "error submission-resolved-by-owner");
    refused(
        fx.broker.finish_submission(&push),
        "branch-not-at-candidate",
    );
    assert_eq!(journal_events(&fx, &push).len(), before + 1, "never pushed");
    assert_eq!(remote_ref(&fx.remote, &fx.launch), RefValue::Absent);
    assert_eq!(fx.github.requests(), 0);
    assert_eq!(only_submission(&fx).pr_op, None);
}

/// `tomte intent resolve` on a PR whose creation answer was lost and whose
/// lookups found nothing: `finish` refuses while it is unresolved; "applied"
/// must name the PR and "not applied" must not. Applied with a number is
/// recorded as that PR without any forge request and starts no Change. Not
/// applied lets `finish` create the PR again, superseding it, without a
/// push; a lost answer to that request is reconciled by marker lookup.
/// Catches a resolution without its PR, a resolution that queries or
/// fabricates forge evidence, and an owner finish that pushes or is never
/// reconciled.
#[test]
fn owner_resolves_a_parked_pr_and_finishes_after_not_applied() {
    for decision in [Decision::Applied, Decision::NotApplied] {
        let fx = Fixture::new("rpr", SLOW, QUICK);
        fx.github.set_mode(CreateMode::StallWithoutCreate);
        let candidate = commit(&fx.work, "feature.txt", "feature\n");
        let reply = fx.submit(&candidate);
        assert!(reply.starts_with("unknown "), "{reply}");
        let (push, pr) = (reply_op(&reply, "push"), reply_op(&reply, "pr"));
        fx.broker.reconcile(&pr).unwrap();
        fx.broker.reconcile(&pr).unwrap();
        assert!(parked(&fx.state(&pr)), "{:?}", fx.state(&pr));
        refused(fx.broker.finish_submission(&push), "pr-outcome-unknown");
        let pushed = journal_events(&fx, &push).len();
        let requests = fx.github.requests();
        for refused in [
            resolution(Decision::Applied, "found it", None),
            resolution(Decision::NotApplied, "none", Some(1)),
        ] {
            assert!(fx.broker.resolve(&pr, &refused).is_err(), "{refused:?}");
        }

        if matches!(decision, Decision::Applied) {
            let resolved = fx
                .broker
                .resolve(&pr, &resolution(decision, "opened by hand", Some(42)))
                .unwrap();
            assert_eq!(resolved.applied_pr(), Some(PrNumber(42)));
            assert_eq!(fx.github.requests(), requests, "no forge request");
            // The owner's word is not forge proof of the PR: neither a
            // restart's tracking nor a finish starts a Change from it.
            let config = broker_config(&fx.home, &fx.remote, &fx.github, SLOW, SLOW);
            let restarted = GitBroker::new(config, fx.log.clone(), Arc::clone(&fx.fences)).unwrap();
            assert_eq!(restarted.track_changes(None).unwrap(), Vec::new());
            assert!(restarted.candidate_evaluated(&push).is_err());
            assert_eq!(restarted.finish_submission(&push).unwrap(), resolved);
            assert_eq!(fx.log.change(&push).unwrap(), None, "no Change");
            assert_eq!(fx.github.requests(), requests, "no forge request");
            continue;
        }
        let resolved = fx
            .broker
            .resolve(&pr, &resolution(decision, "no PR on GitHub", None))
            .unwrap();
        assert_eq!(resolved.state().outcome(), Some(OwnerDecision::NotApplied));
        assert!(fx.fences.in_flight(&fx.launch).is_empty());

        fx.github.set_mode(CreateMode::CreateThenStall);
        assert_eq!(fx.submit(&candidate), "error submission-resolved-by-owner");
        let again = fx.broker.finish_submission(&push).unwrap();
        assert_eq!(again.supersedes(), Some(&pr));
        assert_eq!(
            again.state(),
            &IntentState::ObservedApplied(AppliedBasis::PrDiscovered(PrNumber(1)))
        );
        assert!(journal_events(&fx, again.op_id()).contains(&IntentEvent::TimedOut));
        assert!(matches!(
            fx.log.change(&push).unwrap().as_ref().map(Change::state),
            Some(ChangeState::OpenPrepared(_))
        ));
        assert_eq!(fx.github.posts(), 2);
        assert_eq!(journal_events(&fx, &push).len(), pushed, "never pushed");
        assert_eq!(only_submission(&fx).pr_op.as_ref(), Some(again.op_id()));
    }
}

/// Submits a candidate whose push applies while a stop lands during the PR
/// step's crossing write: pushed, PR intent fenced, Launch fenced.
fn stopped_before_pr(tag: &str) -> Arc<Fixture> {
    let fx = Arc::new(Fixture::with(
        tag,
        SLOW,
        SLOW,
        Some(2),
        CandidatePolicy::default(),
    ));
    let candidate = commit(&fx.work, "feature.txt", "feature\n");
    let submit = {
        let fx = Arc::clone(&fx);
        std::thread::spawn(move || fx.submit(&candidate))
    };
    fx.log.hold.wait_entered(SLOW);
    fx.fences.fence(&fx.launch, GEN);
    fx.log.hold.release();
    assert_eq!(submit.join().unwrap(), "refused fenced");
    fx
}

/// `tomte submission finish` for a pushed submission whose PR step a stop
/// refused (its Launch is fenced and cannot resubmit): refused before any
/// request by a broker pointed at another forge; then creates the PR once,
/// superseding the fenced PR intent, without pushing, and starts the
/// Change when the forge confirms it. A second finish is answered from the
/// journal. Catches a stranded pushed submission, a re-push, a PR sent to a
/// reconfigured forge, and a duplicate PR.
#[test]
fn owner_finishes_a_submission_whose_pr_step_was_stopped() {
    let fx = stopped_before_pr("fin");
    let submission = only_submission(&fx);
    let push = submission.push_op.clone();
    let fenced = submission.pr_op.clone().unwrap();
    let pushed = journal_events(&fx, &push).len();
    assert_eq!(fx.github.posts(), 0);

    let other = MockGitHub::start(&fx.remote);
    let config = broker_config(&fx.home, &fx.remote, &other, SLOW, SLOW);
    let moved = GitBroker::new(config, fx.log.clone(), Arc::clone(&fx.fences)).unwrap();
    refused(moved.finish_submission(&push), "submission-target-changed");
    assert_eq!(other.requests(), 0);

    let pr = fx.broker.finish_submission(&push).unwrap();
    assert_eq!(pr.supersedes(), Some(&fenced));
    assert_eq!(
        pr.state(),
        &IntentState::ObservedApplied(AppliedBasis::PrCreatedResponse(PrNumber(1)))
    );
    let marker = forge::intent_marker(pr.op_id(), pr.target()).unwrap();
    assert_eq!(
        fx.github.prs()[0].body,
        format!("{marker}\n\n{}", submission.pr_body),
        "the stored body after this intent's marker"
    );
    let change = fx.log.change(&push).unwrap().unwrap();
    let ChangeState::OpenPrepared(evaluated) = change.state() else {
        panic!("{:?}", change.state());
    };
    assert_eq!(evaluated.pr_head_oid, submission.candidate);
    assert_eq!(fx.github.posts(), 1);
    assert_eq!(journal_events(&fx, &push).len(), pushed, "never pushed");
    assert!(fx.fences.in_flight(&fx.launch).is_empty());

    assert_eq!(fx.broker.finish_submission(&push).unwrap(), pr);
    assert_eq!(fx.log.change(&push).unwrap(), Some(change));
    assert_eq!(fx.github.posts(), 1);
}

/// Two owner finishes of one submission at once send one PR request: the
/// PR link is compare-and-set and the PR key admits one unresolved intent,
/// so the loser is answered from the winner's intent. Catches two PRs for
/// one submission.
#[test]
fn a_tick_during_owner_dispatch_does_not_take_a_second_probe() {
    let fx = Fixture::new("owner-probe", SLOW, SLOW);
    fx.github.set_mode(CreateMode::Reject);
    let candidate = commit(&fx.work, "one", "one");
    let push = reply_op(&fx.submit(&candidate), "push");
    fx.github.set_mode(CreateMode::WrongBase);
    let hold = Arc::new(Hold::armed());
    *fx.log.after_ambiguous.lock().unwrap() = Some(hold.clone());
    let broker = fx.broker.clone();
    let thread = std::thread::spawn(move || broker.finish_submission(&push));
    hold.wait_entered(QUICK);
    let op = only_submission(&fx).pr_op.unwrap();
    let before = fx.github.requests();
    let polled = fx.broker.poll_unknown(&op);
    let after = fx.github.requests();
    hold.release();
    let finished = thread.join().unwrap().unwrap();
    polled.unwrap();
    assert_eq!(before, after, "the active dispatcher owns the observation");
    assert_eq!(finished.last_probe().0, 1);
}

#[test]
fn concurrent_finishes_create_one_pr() {
    let fx = stopped_before_pr("finx");
    let push = only_submission(&fx).push_op;
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let racers: Vec<_> = (0..2)
        .map(|_| {
            let (broker, push, barrier) =
                (Arc::clone(&fx.broker), push.clone(), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                broker.finish_submission(&push)
            })
        })
        .collect();
    let outcomes: Vec<_> = racers.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(fx.github.posts(), 1, "{outcomes:?}");
    let winner = only_submission(&fx).pr_op.unwrap();
    for outcome in &outcomes {
        match outcome {
            Ok(pr) => assert_eq!(pr.op_id(), &winner),
            // It read the winner's link while that PR was still in flight.
            Err(err) => assert!(err.to_string().contains("pr-outcome-unknown"), "{err}"),
        }
    }
    assert!(outcomes.iter().any(Result::is_ok), "{outcomes:?}");
    assert!(fx.log.change(&push).unwrap().is_some());
}

/// The fixture's journal, except that its first `stale` Change reads miss,
/// as they do for a caller that checked before a concurrent one recorded.
#[derive(Debug)]
struct StaleChanges {
    log: Arc<HeldLog>,
    stale: std::sync::Mutex<usize>,
}

impl IntentLog for StaleChanges {
    fn outside_grant(&self, launch: &LaunchId, op: &OpId) -> tomted::Result<()> {
        self.log.outside_grant(launch, op)
    }
    fn admitted_paths(&self, launch: &LaunchId) -> tomted::Result<tomted::gitbroker::BuilderScope> {
        self.log.admitted_paths(launch)
    }
    fn record_push_child(
        &self,
        op: &OpId,
        child: tomted::quiescence::PushChild,
    ) -> tomted::Result<()> {
        self.log.record_push_child(op, child)
    }
    fn push_proof(&self, op: &OpId) -> tomted::Result<tomted::quiescence::PushProof> {
        self.log.push_proof(op)
    }

    fn journal_push(&self, i: Intent, s: Submission) -> tomted::Result<Intent> {
        self.log.journal_push(i, s)
    }
    fn journal_pr(&self, i: Intent, push: &OpId) -> tomted::Result<Intent> {
        self.log.journal_pr(i, push)
    }
    fn record(&self, op: &OpId, e: &IntentEvent) -> tomted::Result<Intent> {
        IntentLog::record(&*self.log, op, e)
    }
    fn intent(&self, op: &OpId) -> tomted::Result<Option<Intent>> {
        self.log.intent(op)
    }
    fn unresolved(&self) -> tomted::Result<Vec<Intent>> {
        self.log.unresolved()
    }
    fn latest(&self, key: &SerialKey) -> tomted::Result<Option<Intent>> {
        IntentLog::latest(&*self.log, key)
    }
    fn submission(&self, push: &OpId) -> tomted::Result<Option<Submission>> {
        self.log.submission(push)
    }
    fn submission_for_pr(&self, pr: &OpId) -> tomted::Result<Option<Submission>> {
        self.log.submission_for_pr(pr)
    }
    fn submissions(&self, launch: &LaunchId) -> tomted::Result<Vec<Submission>> {
        self.log.submissions(launch)
    }
    fn all_submissions(&self) -> tomted::Result<Vec<Submission>> {
        self.log.all_submissions()
    }
    fn change(&self, push: &OpId) -> tomted::Result<Option<Change>> {
        let mut stale = self.stale.lock().unwrap();
        if *stale > 0 {
            *stale -= 1;
            return Ok(None);
        }
        self.log.change(push)
    }
    fn record_change(&self, push: &OpId, e: &ChangeEvent) -> tomted::Result<Change> {
        self.log.record_change(push, e)
    }
}

/// Two trackers both find a submission's Change missing (a session end and
/// a startup or poll pass), and the first one's Change has landed before the
/// second writes: the landed Change refuses the second `PrCreated`, and that
/// tracker answers with it instead of failing. Catches a tracking pass that
/// errors, and stops tracking every later submission, because another one
/// won the race.
#[test]
fn concurrent_change_tracking_answers_with_the_winner() {
    let fx = Fixture::new("trk", SLOW, SLOW);
    let candidate = commit(&fx.work, "feature.txt", "feature\n");
    assert!(fx.submit(&candidate).starts_with("ok "));
    let push = only_submission(&fx).push_op;
    assert_eq!(fx.broker.track_changes(None).unwrap(), vec![push.clone()]);
    let open = fx.log.change(&push).unwrap().unwrap();
    fx.github.merge(1);
    let landing = forge::observe_change(fx.broker.forge(), open.state(), ObservedAt(1))
        .unwrap()
        .unwrap();
    let winner = fx.log.record_change(&push, &landing).unwrap();
    assert!(matches!(
        winner.state(),
        ChangeState::LandedMatchingCandidate { .. }
    ));

    let stale = Arc::new(StaleChanges {
        log: fx.log.clone(),
        stale: std::sync::Mutex::new(2),
    });
    let config = broker_config(&fx.home, &fx.remote, &fx.github, SLOW, SLOW);
    let loser = GitBroker::new(config, stale, Arc::clone(&fx.fences)).unwrap();
    assert_eq!(loser.track_changes(None).unwrap(), vec![push.clone()]);
    assert_eq!(fx.log.change(&push).unwrap(), Some(winner));
}

/// The one submission journaled in the fixture.
fn only_submission(fx: &Fixture) -> tomted::store::Submission {
    let mut all = fx.log.engine.submissions(&fx.launch).unwrap();
    assert_eq!(all.len(), 1, "{all:?}");
    all.remove(0)
}

/// The trusted repository's candidate pins.
fn pins(fx: &Fixture) -> Vec<String> {
    let out = std::process::Command::new("/usr/bin/git")
        .arg("--git-dir")
        .arg(fx.home.join("broker/trusted.git"))
        .args(["for-each-ref", "--format=%(refname)", "refs/tomte/"])
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The clone's `HEAD` commit.
fn head(work: &std::path::Path) -> Oid {
    let out = std::process::Command::new("/usr/bin/git")
        .arg("-C")
        .arg(work)
        .args(["rev-parse", "HEAD"])
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    Oid::parse(String::from_utf8_lossy(&out.stdout).trim()).unwrap()
}

/// The journaled events of `op`, in order.
fn journal_events(fx: &Fixture, op: &tomte_core::ids::OpId) -> Vec<IntentEvent> {
    let db = rusqlite_path(fx);
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT event FROM intent_events WHERE op_id = ?1 ORDER BY seq")
        .unwrap();
    stmt.query_map([op.as_str()], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|json| tomted::codec::decode_event(&json.unwrap()).unwrap())
        .collect()
}

fn rusqlite_path(fx: &Fixture) -> PathBuf {
    fx.home.join(tomted::engine::DB_FILE)
}
