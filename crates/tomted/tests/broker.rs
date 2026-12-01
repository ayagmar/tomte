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
use tomted::gitbroker::{GitBroker, IntentLog as _};
use tomted::manifest::LaunchDirs;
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
