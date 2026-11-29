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
use tomte_core::ids::{AttemptId, LaunchId, ObservedAt, Oid, PrNumber, RefValue};
use tomte_core::intent::{
    AppliedBasis, IntentEvent, IntentState, PrLookup, Unknown, UnknownCause, UnknownPhase,
};
use tomted::broker::{self, BROKER_SOCKET, Broker};
use tomted::fence::{DispatchPhase, FenceTable};
use tomted::forge::{self, GitHub};
use tomted::gitbroker::GitBroker;
use tomted::manifest::LaunchDirs;
use tomted::supervisor::LAUNCHES_DIR;
use tomted::{Config, Engine, workspace};

struct Fixture {
    _tmp: TempDir,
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
        let tmp = TempDir::new(tag);
        let repo = fixture_repo(tmp.path());
        let remote = bare_remote(tmp.path(), &repo);
        let home = tmp.path().join("state");
        let engine = Engine::open(Config::new(home.clone(), repo.clone())).unwrap();
        let log = Arc::new(HeldLog::new(engine, Hold::default()));
        let fences = FenceTable::at_startup();
        let launch = launch_id("B");
        let token = fences.issue_token(&launch, GEN).unwrap();
        fences.authorize(&launch, GEN).unwrap();
        let dirs = LaunchDirs::new(&home.join(LAUNCHES_DIR), &launch);
        workspace::create("/usr/bin/git".as_ref(), &repo, &dirs).unwrap();
        let github = MockGitHub::start(&remote);
        let broker = Arc::new(
            GitBroker::new(
                broker_config(&home, &remote, &github, push_timeout, forge_timeout),
                log.clone(),
                Arc::clone(&fences),
            )
            .unwrap(),
        );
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

/// Scenario 7a: the remote applies the push, then the answer is lost (a
/// post-update hook outlives the push budget). The push times out, its
/// process group is killed, and `git ls-remote` finds the branch at the
/// candidate: `ObservedApplied(RemoteObservedAtCandidate)`, after which the
/// PR is created once. Catches a timed-out push treated as failed or
/// retried.
#[test]
fn scenario_7a_lost_push_response_reconciles_from_the_remote() {
    let fx = Fixture::new("s7a", QUICK, SLOW);
    remote_hook(&fx.remote, "post-update", "sleep 30");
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

/// Scenario 9: a submitted candidate is prepared for a human; (a) the human
/// merges the exact prepared head: `LandedMatchingCandidate`, Attempt
/// `Succeeded`; (b) the head is changed and merged before the next poll:
/// `LandedModifiedExternally`, Attempt `Parked(LandedDifferentHead)`, never
/// crediting the stale candidate. Catches a landing judged by PR state or
/// merge commit instead of the merged head.
#[test]
fn scenario_9_human_merge_of_matching_and_modified_head() {
    for modified in [false, true] {
        let fx = Fixture::new("s9", SLOW, SLOW);
        let candidate = commit(&fx.work, "feature.txt", "feature\n");
        let reply = fx.submit(&candidate);
        assert!(reply.starts_with("ok "), "{reply}");
        let (push, pr) = (reply_op(&reply, "push"), reply_op(&reply, "pr"));

        let evaluated = fx.broker.candidate_evaluated(&push, &pr).unwrap();
        assert_eq!(evaluated.pr_head_oid, candidate);
        assert_eq!(evaluated.pr_number, PrNumber(1));
        let change = Change::drafting()
            .apply(&ChangeEvent::PrCreated(evaluated))
            .unwrap();
        let intents = [fx.log.get(&push), fx.log.get(&pr)];
        let view = |change| AttemptView {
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
        if modified {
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
        if modified {
            assert!(
                matches!(landed.state(), ChangeState::LandedModifiedExternally { .. }),
                "{:?}",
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
    fx.work
        .ancestors()
        .find(|p| p.ends_with("state"))
        .unwrap()
        .join(tomted::engine::DB_FILE)
}
