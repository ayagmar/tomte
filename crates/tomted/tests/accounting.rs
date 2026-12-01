//! S2-03 accounting against a real state database: the Attempt journal
//! (lifecycle and budget), evidence history with its replayed CI
//! projection, and review rounds whose transitions, including rework
//! admission with its budget charge, run inside the store against durable
//! facts. The candidate is a real broker submission (bare remote, mock
//! GitHub), so push and PR intents and the Change are the ones the daemon
//! records. Each test reopens the store to prove the rows, not in-memory
//! values, carry the invariant.

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::github::*;
use common::*;
use tomte_core::attempt::{AttemptEvent, AttemptState, ParkReason};
use tomte_core::change::{Change, ChangeEvent};
use tomte_core::evidence::{
    CiGate, CiLane, DraftCiObservation, DraftCiPolicy, DraftCiVerdict, EvidenceBinding,
    EvidenceStatus, EvidenceVerdict, LeafVerdict, ReviewAssignment, ReviewObservation, ReviewRole,
    ReviewVerdict, SeatId, TestedPair,
};
use tomte_core::fence::FenceTable;
use tomte_core::ids::{AttemptId, Generation, LaunchId, ObservedAt, Oid, OpId};
use tomte_core::launch::{Launch, LaunchEvent};
use tomte_core::review::{ReviewRoundState, RiskPolicy, RoundParkReason};
use tomte_core::schedule::{BudgetEvent, ScopeId};
use tomted::broker::{self, BROKER_SOCKET, Broker};
use tomted::gitbroker::GitBroker;
use tomted::manifest::LaunchDirs;
use tomted::store::{AttemptRecord, ReviewIngestion, RoundInput, Store};
use tomted::supervisor::LAUNCHES_DIR;
use tomted::{Config, Engine, Error, workspace};

const SLOW: Duration = Duration::from_secs(60);

/// A home holding one applied broker submission, its push and PR intents
/// settled and its Change `OpenPrepared`.
struct Submitted {
    _tmp: TempDir,
    db: PathBuf,
    launch: LaunchId,
    push: OpId,
}

impl Submitted {
    fn new(tag: &str) -> Self {
        let tmp = TempDir::new(tag);
        let repo = fixture_repo(tmp.path());
        let remote = bare_remote(tmp.path(), &repo);
        let home = tmp.path().join("state");
        let engine = Engine::open(Config::new(home.clone(), repo.clone())).unwrap();
        let log = Arc::new(HeldLog::new(engine, None));
        let fences = tomted::fence::FenceTable::at_startup();
        let launch = launch_id("B");
        let token = fences.issue_token(&launch, GEN).unwrap();
        fences.authorize(&launch, GEN).unwrap();
        let dirs = LaunchDirs::new(&home.join(LAUNCHES_DIR), &launch);
        workspace::create("/usr/bin/git".as_ref(), &repo, &dirs).unwrap();
        let github = MockGitHub::start(&remote);
        let config = broker_config(&home, &remote, &github, SLOW, SLOW);
        let gitbroker = Arc::new(GitBroker::new(config, log.clone(), Arc::clone(&fences)).unwrap());
        let socket = dirs.sock.join(BROKER_SOCKET);
        let bound = Broker::bind(
            socket.clone(),
            launch.clone(),
            Arc::clone(&fences),
            gitbroker.clone(),
        )
        .unwrap();
        let candidate = commit(&dirs.work, "feature.txt", "feature\n");
        let reply = broker::call(
            &socket,
            &token.to_hex(),
            "op-call",
            &format!("submit:{candidate}"),
        )
        .unwrap();
        assert!(reply.starts_with("ok "), "{reply}");
        let push = reply_op(&reply, "push");
        // As at the end of a `try` session: the settled PR becomes a Change.
        assert_eq!(
            gitbroker.track_changes(Some(&launch)).unwrap(),
            std::slice::from_ref(&push)
        );
        drop(bound);
        drop(gitbroker);
        // Broker::drop wakes its acceptor thread asynchronously; wait until it
        // drops its last Arc<HeldLog<Engine>> so the single-writer lock is free.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&log) > 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            Arc::strong_count(&log),
            1,
            "broker thread still holds engine"
        );
        drop(log);
        Self {
            _tmp: tmp,
            db: home.join(tomted::engine::DB_FILE),
            launch,
            push,
        }
    }

    fn open(&self) -> Store {
        Store::open(Path::new(&self.db)).unwrap()
    }

    fn change(&self, store: &Store) -> Change {
        store.change(&self.push).unwrap().unwrap()
    }
}

fn attempt() -> AttemptId {
    AttemptId::new("att-1").unwrap()
}

/// Registers `launch` for the Attempt, charged to its budget, and runs it to
/// `Completed`.
fn completed_launch(store: &mut Store, launch: &LaunchId) {
    store.accept_launch(&attempt(), launch, 2).unwrap();
    store
        .register_launch(
            &Launch::registered(launch.clone(), attempt(), GEN),
            &format!("unit-{launch}"),
            "{}",
            2,
        )
        .unwrap();
    for event in [
        LaunchEvent::ScopeSpawned,
        LaunchEvent::ProcessExited(0),
        LaunchEvent::ScopeReaped,
        LaunchEvent::ReportConsumed,
    ] {
        store.record_launch_event(launch, event, 3).unwrap();
    }
}

/// A v6 Attempt with budget `(8, 2)` owning the submission's Launch,
/// journaled `PreparedForHuman` on its candidate.
fn prepared(fx: &Submitted) -> Store {
    let mut store = fx.open();
    store.insert_attempt(&attempt(), "tm-01", 1).unwrap();
    store.set_attempt_budget(&attempt(), 8, 2, 1).unwrap();
    completed_launch(&mut store, &fx.launch);
    let step = store
        .apply_attempt_event(&attempt(), AttemptEvent::CandidateSubmitted, 4)
        .unwrap();
    assert!(matches!(
        step.attempt.state(),
        AttemptState::PreparedForHuman(_)
    ));
    store
}

fn base_moved(store: &mut Store, fx: &Submitted, base: u8) -> Change {
    store
        .record_change(
            &fx.push,
            &ChangeEvent::ForgeObservedBaseMoved {
                new_base_oid: Oid::parse(&format!("e{base:02x}{}", "0".repeat(37))).unwrap(),
            },
            5,
        )
        .unwrap()
}

fn policy() -> DraftCiPolicy {
    DraftCiPolicy {
        producer: "forge".into(),
        workflow: "ci".into(),
        required_leaves: vec!["lint".into(), "test".into()],
    }
}

fn ci(change: &Change, run: Option<(u64, u64)>, test: LeafVerdict) -> DraftCiObservation {
    let binding = EvidenceBinding::current(change).unwrap();
    DraftCiObservation {
        tested: TestedPair::Direct {
            head: binding.head_oid.clone(),
            base: binding.base_oid.clone(),
        },
        binding,
        producer: "forge".into(),
        workflow: "ci".into(),
        run_number: run.and_then(|r| NonZeroU64::new(r.0)),
        run_attempt: run.and_then(|r| NonZeroU64::new(r.1)),
        trusted_observer: true,
        leaves: BTreeMap::from([("lint".into(), LeafVerdict::Passed), ("test".into(), test)]),
        gate: CiGate::Passed,
    }
}

fn assignment(
    change: &Change,
    launch: &str,
    role: ReviewRole,
    workspace: &str,
) -> ReviewAssignment {
    ReviewAssignment {
        binding: EvidenceBinding::current(change).unwrap(),
        launch_id: LaunchId::new(launch).unwrap(),
        generation: Generation(1),
        role,
        seat: SeatId(NonZeroU64::MIN),
        isolated_workspace: workspace.into(),
    }
}

fn reviewer_fences() -> FenceTable {
    let mut fences = FenceTable::at_startup();
    fences
        .authorize(&LaunchId::new("reviewer-1").unwrap(), Generation(1))
        .unwrap();
    fences
}

/// A report from `sender` claiming `assignment`, ingested with the
/// supervisor's registrations.
fn report(
    change: &Change,
    from: &ReviewAssignment,
    verdict: ReviewVerdict,
    fences: &FenceTable,
) -> ReviewIngestion {
    let builder = assignment(change, "builder-0", ReviewRole::Builder, "build");
    ReviewIngestion::new(
        ReviewObservation {
            assignment: from.clone(),
            verdict,
        },
        ScopeId {
            launch: from.launch_id.clone(),
            generation: from.generation,
        },
        std::slice::from_ref(from),
        builder,
        fences,
    )
}

fn reviewer(change: &Change) -> ReviewAssignment {
    assignment(change, "reviewer-1", ReviewRole::Reviewer, "review")
}

fn op(n: u8) -> OpId {
    OpId::new(format!("rework-{n}")).unwrap()
}

/// Bug caught: a lifecycle transition authorized by a stale caller view (a
/// Launch registered since), an Attempt given budget limits after it
/// started (its journaled `Active` start would be false), or a restart
/// reporting the S1 projection instead of the journaled state.
#[test]
fn lifecycle_reads_durable_facts_and_survives_restart() {
    let fx = Submitted::new("acct-life");
    let mut store = fx.open();
    store.insert_attempt(&attempt(), "tm-01", 1).unwrap();
    assert!(
        store
            .apply_attempt_event(&attempt(), AttemptEvent::CandidateSubmitted, 2)
            .is_err()
    );
    store.set_attempt_budget(&attempt(), 8, 2, 1).unwrap();
    completed_launch(&mut store, &fx.launch);

    // A second Launch registered since any caller looked: still live, so
    // the durable facts refuse the submission and nothing is written.
    let late = LaunchId::new("late-1").unwrap();
    store.accept_launch(&attempt(), &late, 4).unwrap();
    store
        .register_launch(
            &Launch::registered(late.clone(), attempt(), GEN),
            "unit-late",
            "{}",
            4,
        )
        .unwrap();
    let before = store.attempt_records(&attempt()).unwrap().len();
    let refused = store.apply_attempt_event(&attempt(), AttemptEvent::CandidateSubmitted, 5);
    assert!(matches!(refused, Err(Error::Admission(_))), "{refused:?}");
    assert_eq!(store.attempt_records(&attempt()).unwrap().len(), before);
    store
        .record_launch_event(&late, LaunchEvent::CapabilityProbeFailed, 6)
        .unwrap();
    let prepared = store
        .apply_attempt_event(&attempt(), AttemptEvent::CandidateSubmitted, 7)
        .unwrap()
        .attempt;
    assert!(matches!(
        prepared.state(),
        AttemptState::PreparedForHuman(_)
    ));
    drop(store);

    let mut store = fx.open();
    assert_eq!(
        store.journaled_attempt(&attempt()).unwrap(),
        Some(prepared.clone())
    );
    let status = tomted::status::attempt_report(&store, attempt()).unwrap();
    assert!(status.journaled);
    assert_eq!(status.attempt, prepared);
    assert!(status.render().contains("(journaled)"));

    // Limits on an Attempt that already started are refused.
    let other = AttemptId::new("att-2").unwrap();
    store.insert_attempt(&other, "tm-02", 1).unwrap();
    store
        .register_launch(
            &Launch::registered(LaunchId::new("other-1").unwrap(), other.clone(), GEN),
            "unit-other",
            "{}",
            1,
        )
        .unwrap();
    assert!(store.set_attempt_budget(&other, 8, 2, 2).is_err());
    assert_eq!(store.journaled_attempt(&other).unwrap(), None);
}

/// Bug caught: a retried Launch charge counted twice or refused after its
/// first commit succeeded, the cap not holding across restart, or a limit
/// clamped into SQLite.
#[test]
fn launch_charges_are_acknowledged_once_and_the_cap_is_durable() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state.db");
    let mut store = Store::open(&db).unwrap();
    store.insert_attempt(&attempt(), "tm-01", 1).unwrap();
    let launch = |n: u8| LaunchId::new(format!("launch-{n}")).unwrap();
    store.set_attempt_budget(&attempt(), 2, 0, 1).unwrap();
    let one = store.accept_launch(&attempt(), &launch(1), 2).unwrap();
    let two = store.accept_launch(&attempt(), &launch(2), 3).unwrap();
    // A retry of the first charge after a later one: acknowledged with the
    // current journaled Attempt, nothing written.
    assert_eq!(store.accept_launch(&attempt(), &launch(1), 4).unwrap(), two);
    assert_ne!(one, two);
    assert!(matches!(
        store.accept_launch(&attempt(), &launch(3), 5),
        Err(Error::Admission(_))
    ));
    drop(store);

    let mut store = Store::open(&db).unwrap();
    assert_eq!(store.attempt_budget(&attempt()).unwrap(), *two.budget());
    assert_eq!(store.attempt_records(&attempt()).unwrap().len(), 3);
    assert!(store.set_attempt_budget(&attempt(), 2, 0, 6).is_ok());
    assert!(store.set_attempt_budget(&attempt(), 3, 0, 6).is_err());
    let other = AttemptId::new("att-2").unwrap();
    store.insert_attempt(&other, "tm-02", 1).unwrap();
    assert!(store.set_attempt_budget(&other, usize::MAX, 0, 1).is_err());
    assert_eq!(store.journaled_attempt(&other).unwrap(), None);
    // An S1 Attempt (no journal) accepts no charge.
    assert!(store.accept_launch(&other, &launch(9), 2).is_err());
}

/// Bug caught: both failure lanes admitting rework for one candidate epoch,
/// a round committed without its charge, or a replay charging twice.
#[test]
fn competing_rework_admissions_commit_exactly_one_with_its_charge() {
    let fx = Submitted::new("acct-rework");
    let mut store = prepared(&fx);
    let change = fx.change(&store);
    store
        .start_review_round(&attempt(), RiskPolicy::Standard)
        .unwrap();
    assert!(
        store
            .start_review_round(&attempt(), RiskPolicy::Standard)
            .is_err()
    );
    store
        .record_ci_observation(&ci(&change, Some((1, 1)), LeafVerdict::Failed), 5)
        .unwrap();
    store
        .record_review(
            &report(
                &change,
                &reviewer(&change),
                ReviewVerdict::Findings,
                &reviewer_fences(),
            ),
            5,
        )
        .unwrap();

    let scope = ScopeId {
        launch: fx.launch.clone(),
        generation: GEN,
    };
    let cap = tomted::store::PermitCapacity {
        heavy: 1,
        browser: 0,
    };
    store
        .apply_permit(
            cap,
            &tomted::store::PermitOp::Reserve(
                scope.clone(),
                [tomte_core::schedule::Resource::Heavy].into(),
            ),
        )
        .unwrap()
        .unwrap();
    store.restart_permits().unwrap();
    // The round is still open, but committed occupancy changed underneath it.
    assert!(matches!(
        store.admit_rework(
            &attempt(),
            &op(1),
            &policy(),
            &mut FenceTable::at_startup(),
            6
        ),
        Err(Error::Admission(_))
    ));
    assert_eq!(store.attempt_budget(&attempt()).unwrap().reworks_used(), 0);
    store
        .apply_permit(cap, &tomted::store::PermitOp::ConfirmGone(scope))
        .unwrap()
        .unwrap();
    // The acceptance timestamp cannot be encoded. The SQL round update and
    // budget charge roll back, and the original Launch must remain authorized.
    let mut fences = FenceTable::at_startup();
    fences.authorize(&fx.launch, GEN).unwrap();
    let before = fences.clone();
    let open = store.review_round(&attempt()).unwrap();
    assert!(
        store
            .admit_rework(&attempt(), &op(1), &policy(), &mut fences, u64::MAX)
            .is_err()
    );
    assert_eq!(fences, before);
    assert_eq!(store.review_round(&attempt()).unwrap(), open);
    assert_eq!(store.attempt_budget(&attempt()).unwrap().reworks_used(), 0);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let competitors = [1, 2].map(|n| {
        let mut writer = fx.open();
        let launch = fx.launch.clone();
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            let mut fences = FenceTable::at_startup();
            fences.authorize(&launch, GEN).unwrap();
            barrier.wait();
            let result = writer.admit_rework(&attempt(), &op(n), &policy(), &mut fences, 6);
            if result.is_ok() {
                assert_ne!(
                    fences.admit(&launch, GEN),
                    tomte_core::fence::Admission::Admitted
                );
            }
            (n, result)
        })
    });
    let [a, b] = competitors.map(|thread| thread.join().unwrap());
    let (winner, loser, admitted) = match (a, b) {
        ((w, Ok(round)), (l, Err(Error::Admission(_))))
        | ((l, Err(Error::Admission(_))), (w, Ok(round))) => (w, l, round),
        other => panic!("expected one committed admission: {other:?}"),
    };
    let mut fences = FenceTable::at_startup();
    let rows = store.attempt_records(&attempt()).unwrap().len();
    // The admitted op again is a replay.
    assert_eq!(
        store
            .admit_rework(&attempt(), &op(winner), &policy(), &mut fences, 8)
            .unwrap(),
        admitted
    );
    assert_eq!(store.attempt_records(&attempt()).unwrap().len(), rows);
    drop(store);

    let store = fx.open();
    let round = store.review_round(&attempt()).unwrap().unwrap();
    assert_eq!(round, admitted);
    let ReviewRoundState::ReplacementAdmitted(a) = round.state() else {
        panic!("not admitted: {round:?}");
    };
    assert_eq!(a.op_id, op(winner));
    let epoch = round.binding().epoch;
    let budget = store.attempt_budget(&attempt()).unwrap();
    assert_eq!(budget.reworks_used(), 1);
    assert!(budget.accepted(&BudgetEvent::ReworkAccepted(epoch, op(winner))));
    assert!(!budget.accepted(&BudgetEvent::ReworkAccepted(epoch, op(loser))));
}

/// Bug caught: an admission decided on a Change or CI projection that moved
/// before the round row was advanced (the round snapshot still matches but
/// the candidate binding does not).
#[test]
fn a_base_move_recorded_first_blocks_rework_on_the_old_binding() {
    let fx = Submitted::new("acct-stale");
    let mut store = prepared(&fx);
    let old = fx.change(&store);
    store
        .start_review_round(&attempt(), RiskPolicy::Standard)
        .unwrap();
    store
        .record_ci_observation(&ci(&old, Some((1, 1)), LeafVerdict::Failed), 5)
        .unwrap();
    let moved = base_moved(&mut store, &fx, 1);
    let stored_round = store.review_round(&attempt()).unwrap();
    let rows = store.attempt_records(&attempt()).unwrap().len();
    let refused = store.admit_rework(
        &attempt(),
        &op(1),
        &policy(),
        &mut FenceTable::at_startup(),
        6,
    );
    assert!(matches!(refused, Err(Error::Admission(_))), "{refused:?}");
    assert_eq!(store.review_round(&attempt()).unwrap(), stored_round);
    assert_eq!(store.attempt_records(&attempt()).unwrap().len(), rows);

    // The failure on the old binding does not carry to the refreshed round.
    let refreshed = store
        .apply_review_round(&attempt(), RoundInput::BaseMoved)
        .unwrap();
    assert_eq!(
        refreshed.binding(),
        &EvidenceBinding::current(&moved).unwrap()
    );
    assert!(
        store
            .admit_rework(
                &attempt(),
                &op(1),
                &policy(),
                &mut FenceTable::at_startup(),
                7
            )
            .is_err()
    );
    assert_eq!(store.attempt_budget(&attempt()).unwrap().reworks_used(), 0);
}

/// Bug caught: a passed round reopened or replaced by a later write, or a
/// pass taken from evidence the store does not hold.
#[test]
fn a_passed_round_cannot_be_reopened() {
    let fx = Submitted::new("acct-pass");
    let mut store = prepared(&fx);
    let change = fx.change(&store);
    store
        .start_review_round(&attempt(), RiskPolicy::Standard)
        .unwrap();
    // No stored evidence yet: the join cannot pass.
    assert!(
        store
            .apply_review_round(&attempt(), RoundInput::JoinPassed(&policy()))
            .is_err()
    );
    store
        .record_ci_observation(&ci(&change, Some((1, 1)), LeafVerdict::Passed), 5)
        .unwrap();
    store
        .record_review(
            &report(
                &change,
                &reviewer(&change),
                ReviewVerdict::Pass,
                &reviewer_fences(),
            ),
            5,
        )
        .unwrap();
    let passed = store
        .apply_review_round(&attempt(), RoundInput::JoinPassed(&policy()))
        .unwrap();
    assert_eq!(passed.state(), &ReviewRoundState::Passed);
    for input in [
        RoundInput::JoinPassed(&policy()),
        RoundInput::ReplacementRejected,
        RoundInput::ReplacementOwnerResolved,
    ] {
        assert!(store.apply_review_round(&attempt(), input).is_err());
    }
    assert!(
        store
            .admit_rework(
                &attempt(),
                &op(1),
                &policy(),
                &mut FenceTable::at_startup(),
                6
            )
            .is_err()
    );
    drop(store);
    assert_eq!(fx.open().review_round(&attempt()).unwrap(), Some(passed));
}

/// Bug caught: a durable parked round invisible to the Attempt view after a
/// restart, so the Attempt can never park on it; and a low-risk round
/// admitting rework instead of parking without a charge.
#[test]
fn a_parked_round_parks_the_attempt_through_the_durable_view() {
    let fx = Submitted::new("acct-park");
    let mut store = prepared(&fx);
    let change = fx.change(&store);
    store
        .start_review_round(&attempt(), RiskPolicy::LowRiskPolicyMatched)
        .unwrap();
    store
        .record_ci_observation(&ci(&change, Some((1, 1)), LeafVerdict::Failed), 5)
        .unwrap();
    let parked = store
        .admit_rework(
            &attempt(),
            &op(1),
            &policy(),
            &mut FenceTable::at_startup(),
            6,
        )
        .unwrap();
    let reason = RoundParkReason::RoundBudgetExhausted;
    assert_eq!(parked.state(), &ReviewRoundState::Parked(reason));
    assert_eq!(store.attempt_budget(&attempt()).unwrap().reworks_used(), 0);
    drop(store);

    let mut store = fx.open();
    let status = tomted::status::attempt_report(&store, attempt()).unwrap();
    assert_eq!(status.view().review_round, Some(&parked));
    let step = store
        .apply_attempt_event(&attempt(), AttemptEvent::ReviewRoundParked(reason), 7)
        .unwrap();
    assert_eq!(
        step.attempt.state(),
        &AttemptState::Parked(ParkReason::ReviewRound(reason))
    );
}

/// Bug caught: the stored CI projection diverging from the core lane after
/// restart (an obsolete run restoring a pass, an unordered report erasing
/// the watermark), a binding the stored Change left still projecting
/// current evidence, or a run key clamped into SQLite.
#[test]
fn ci_projection_replays_ordering_against_the_stored_change() {
    let fx = Submitted::new("acct-ci");
    let mut store = prepared(&fx);
    let change = fx.change(&store);
    let binding = EvidenceBinding::current(&change).unwrap();
    let mut untrusted = ci(&change, Some((9, 9)), LeafVerdict::Passed);
    untrusted.trusted_observer = false;
    let sequence = [
        ci(&change, Some((1, 1)), LeafVerdict::Failed),
        ci(&change, Some((2, 1)), LeafVerdict::Passed),
        ci(&change, Some((1, 2)), LeafVerdict::Passed),
        ci(&change, None, LeafVerdict::Passed),
        ci(&change, Some((2, 1)), LeafVerdict::Passed),
        untrusted,
        ci(&change, Some((2, 2)), LeafVerdict::Failed),
        ci(&change, Some((2, 2)), LeafVerdict::Passed),
    ];
    let mut live = CiLane::new(binding.clone(), policy());
    for (n, observation) in sequence.iter().enumerate() {
        live.observe(observation);
        store
            .record_ci_observation(observation, u64::try_from(n).unwrap())
            .unwrap();
        assert_eq!(
            store.ci_lane(&attempt(), &binding, &policy()).unwrap(),
            live,
            "after observation {n}"
        );
    }
    assert_eq!(
        live.current().unwrap().verdict(),
        EvidenceVerdict::DraftCi(DraftCiVerdict::LeafFailure)
    );
    let too_big = ci(&change, Some((u64::MAX, 1)), LeafVerdict::Passed);
    assert!(store.record_ci_observation(&too_big, 99).is_err());
    drop(store);

    let mut store = fx.open();
    assert_eq!(
        store.ci_lane(&attempt(), &binding, &policy()).unwrap(),
        live
    );
    let moved = base_moved(&mut store, &fx, 1);
    let stale = store.ci_lane(&attempt(), &binding, &policy()).unwrap();
    assert_eq!(
        stale.current().unwrap().status(),
        EvidenceStatus::Superseded
    );
    let fresh = EvidenceBinding::current(&moved).unwrap();
    assert_eq!(
        store
            .ci_lane(&attempt(), &fresh, &policy())
            .unwrap()
            .current(),
        None
    );
}

/// Bug caught: a review verdict trusted from storage instead of recompiled
/// from its ingestion, so a builder claim or a report after fencing reads
/// as an independent pass, or a superseded binding reads as current.
#[test]
fn review_evidence_recompiles_each_ingestion_across_restart() {
    let fx = Submitted::new("acct-review");
    let mut store = prepared(&fx);
    let change = fx.change(&store);
    let binding = EvidenceBinding::current(&change).unwrap();
    let mut fenced = reviewer_fences();
    fenced.fence(&LaunchId::new("reviewer-1").unwrap(), Generation(1));
    let builder = assignment(&change, "builder-0", ReviewRole::Builder, "build");
    let ingested = [
        report(
            &change,
            &reviewer(&change),
            ReviewVerdict::Pass,
            &reviewer_fences(),
        ),
        report(&change, &builder, ReviewVerdict::Pass, &reviewer_fences()),
        report(&change, &reviewer(&change), ReviewVerdict::Pass, &fenced),
    ];
    let compiled: Vec<_> = ingested
        .iter()
        .map(|i| store.record_review(i, 5).unwrap())
        .collect();
    assert_eq!(
        compiled.iter().map(|r| r.verdict()).collect::<Vec<_>>(),
        [
            EvidenceVerdict::Review(ReviewVerdict::Pass),
            EvidenceVerdict::Review(ReviewVerdict::BuilderClaim),
            EvidenceVerdict::Review(ReviewVerdict::Unknown),
        ]
    );
    drop(store);

    let mut store = fx.open();
    assert_eq!(
        store.review_evidence(&attempt(), &binding).unwrap(),
        compiled
    );
    base_moved(&mut store, &fx, 1);
    assert!(
        store
            .review_evidence(&attempt(), &binding)
            .unwrap()
            .iter()
            .all(|r| r.status() == EvidenceStatus::Superseded)
    );
}

/// An old green check must not look current in the owner's diagnostics, and
/// asking for rework on a prepared attempt must not reset its launch budget.
#[test]
fn owner_rework_and_status_use_the_persisted_round_and_budget() {
    use tomted::control::AttemptCommand;
    let fx = Submitted::new("owner-rework");
    let mut store = prepared(&fx);
    store
        .start_review_round(&attempt(), RiskPolicy::Standard)
        .unwrap();
    let change = fx.change(&store);
    store
        .record_ci_observation(&ci(&change, Some((1, 1)), LeafVerdict::Passed), 5)
        .unwrap();
    store
        .record_review(
            &report(
                &change,
                &reviewer(&change),
                ReviewVerdict::Pass,
                &reviewer_fences(),
            ),
            5,
        )
        .unwrap();
    let render = |store: &Store| {
        let mut r = tomted::status::attempt_report(store, attempt()).unwrap();
        r.enrich(store, Some(&policy()), ObservedAt(6)).unwrap();
        (r.render(), r.explain(), r.to_json())
    };
    let (text, why, json) = render(&store);
    assert_eq!(json["review_round"]["number"], 1);
    assert!(
        text.contains("draft CI: DraftCi(Pass)")
            && text.contains("independent review: Review(Pass)"),
        "{text}"
    );
    assert!(
        why.contains(
            &tomte_core::why::Why::review_round(&store.review_round(&attempt()).unwrap().unwrap())
                .render()
        )
    );
    drop(store);
    let mut e = Engine::open(Config::new(
        fx._tmp.path().join("state"),
        fx._tmp.path().join("repo"),
    ))
    .unwrap();
    e.attempt_offline(&attempt(), AttemptCommand::Rework)
        .unwrap();
    assert_eq!(
        tomted::status::attempt_report(e.store(), attempt())
            .unwrap()
            .park_ack(e.store())
            .unwrap()
            .as_deref(),
        Some("OwnerRequestedRework")
    );
    e.attempt_offline(
        &attempt(),
        AttemptCommand::Resume {
            ack: "OwnerRequestedRework".into(),
        },
    )
    .unwrap();
    assert_eq!(
        e.store()
            .attempt_budget(&attempt())
            .unwrap()
            .remaining_launches(),
        7
    );
    drop(e);
    let mut store = fx.open();
    base_moved(&mut store, &fx, 1);
    let (stale, _, _) = render(&store);
    assert!(
        stale.contains("draft CI: Superseded") && stale.contains("independent review: Superseded"),
        "{stale}"
    );
}

/// A correct acknowledgement is not evidence that an ambiguous owned push
/// settled. Guard against checking only the latest PR or the park text.
#[test]
fn matching_owner_ack_cannot_resume_past_an_unknown_push() {
    use tomte_core::{
        fence::Admission,
        ids::BranchName,
        intent::{Intent, IntentEvent, IntentTarget},
    };
    use tomted::control::AttemptCommand;
    let fx = Submitted::new("resume-unknown");
    let store = fx.open();
    let mut sub = store.submission(&fx.push).unwrap().unwrap();
    let mut target = store.intent(&fx.push).unwrap().unwrap().target().clone();
    let IntentTarget::RemotePush { branch, .. } = &mut target else {
        panic!("not a push")
    };
    sub.branch = BranchName::new("another").unwrap();
    *branch = sub.branch.clone();
    sub.push_op = op(9);
    sub.pr_op = None;
    drop(store);
    let mut e = Engine::open(Config::new(
        fx._tmp.path().join("state"),
        fx._tmp.path().join("repo"),
    ))
    .unwrap();
    e.journal_push(Intent::new(op(9), target, None), &sub)
        .unwrap();
    e.record_intent(&op(9), &IntentEvent::Dispatch(Admission::Admitted))
        .unwrap();
    e.record_intent(&op(9), &IntentEvent::TimedOut).unwrap();
    drop(e);
    let mut store = fx.open();
    store.insert_attempt(&attempt(), "tm-01", 1).unwrap();
    store.set_attempt_budget(&attempt(), 3, 1, 1).unwrap();
    completed_launch(&mut store, &fx.launch);
    drop(store);
    let mut e = Engine::open(Config::new(
        fx._tmp.path().join("state"),
        fx._tmp.path().join("repo"),
    ))
    .unwrap();
    e.attempt_offline(&attempt(), AttemptCommand::Park { reason: None })
        .unwrap();
    let err = e
        .attempt_offline(
            &attempt(),
            AttemptCommand::Resume {
                ack: "OwnerParked".into(),
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("IntentsUnresolved"), "{err}");
}

/// Bug caught: corrupt journal or round rows replayed as truth: a summary
/// column disagreeing with its record, a lifecycle row no transition
/// produces, a PR zero candidate, or a charge on an inactive Attempt.
#[test]
fn corrupt_rows_are_refused_on_replay() {
    let fx = Submitted::new("acct-corrupt");
    let mut store = prepared(&fx);
    store
        .start_review_round(&attempt(), RiskPolicy::Standard)
        .unwrap();
    drop(store);
    let raw = rusqlite::Connection::open(&fx.db).unwrap();
    let relabel = |label: &str| {
        raw.execute("UPDATE review_rounds SET state = ?1", [label])
            .unwrap();
    };
    for label in ["replacement_admitted", "passed"] {
        relabel(label);
        assert!(fx.open().review_round(&attempt()).is_err(), "{label}");
    }
    relabel("open");
    assert!(fx.open().review_round(&attempt()).unwrap().is_some());

    let seq: i64 = raw
        .query_row(
            "SELECT max(seq) FROM attempt_events WHERE attempt_id = ?1",
            [attempt().as_str()],
            |r| r.get(0),
        )
        .unwrap();
    let candidate = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";
    let rows = [
        // PreparedForHuman cannot submit again into Succeeded.
        r#"{"kind":"lifecycle","event":{"kind":"candidate_submitted"},"state":{"kind":"succeeded"}}"#
            .to_owned(),
        // A replacement onto another repository, branch and PR zero.
        format!(
            r#"{{"kind":"lifecycle","event":{{"kind":"candidate_replaced"}},"state":{{"kind":"prepared_for_human","candidate":"{candidate}","branch":"b","repo":"o/r","pr":0}}}}"#
        ),
    ];
    for row in rows {
        raw.execute("DROP TRIGGER attempt_events_no_delete", [])
            .ok();
        raw.execute(
            "INSERT INTO attempt_events (attempt_id, seq, event, recorded_at) VALUES (?1, ?2, ?3, 9)",
            rusqlite::params![attempt().as_str(), seq + 1, row],
        )
        .unwrap();
        assert!(fx.open().journaled_attempt(&attempt()).is_err(), "{row}");
        raw.execute(
            "DELETE FROM attempt_events WHERE attempt_id = ?1 AND seq = ?2",
            rusqlite::params![attempt().as_str(), seq + 1],
        )
        .unwrap();
    }
    // Owner-parked, then a Launch charge: refused on replay as inactive.
    let mut store = fx.open();
    store
        .apply_attempt_event(&attempt(), AttemptEvent::OwnerRequestedRework, 9)
        .unwrap();
    assert!(
        store
            .accept_launch(&attempt(), &LaunchId::new("later-1").unwrap(), 9)
            .is_err()
    );
    drop(store);
    raw.execute(
        "INSERT INTO attempt_events (attempt_id, seq, event, acceptance_id, recorded_at)
         VALUES (?1, ?2, ?3, 'launch:later-1', 9)",
        rusqlite::params![
            attempt().as_str(),
            seq + 2,
            r#"{"kind":"launch_accepted","launch_id":"later-1"}"#
        ],
    )
    .unwrap();
    assert!(fx.open().journaled_attempt(&attempt()).is_err());
    let records = {
        raw.execute(
            "DELETE FROM attempt_events WHERE attempt_id = ?1 AND seq = ?2",
            rusqlite::params![attempt().as_str(), seq + 2],
        )
        .unwrap();
        fx.open().attempt_records(&attempt()).unwrap()
    };
    assert!(matches!(
        records.last(),
        Some(AttemptRecord::Lifecycle {
            event: AttemptEvent::OwnerRequestedRework,
            ..
        })
    ));
}
