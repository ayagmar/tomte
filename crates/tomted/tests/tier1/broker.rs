//! Scenarios 6 and 10 (full broker): a real sandboxed Launch calls its own
//! broker socket, served by the Git and forge broker against a bare remote
//! and the mock GitHub API, through the supervisor's fence table.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tomte_core::fence::FenceRefusal;
use tomte_core::ids::{BranchName, LaunchId, Oid, Remote, Repo};
use tomte_core::ids::{PrNumber, RefValue};
use tomte_core::intent::{AppliedBasis, IntentState, IntentTarget, NotAppliedBasis, SerialKey};
use tomte_core::launch::{FailureReason, LaunchState};
use tomted::gitbroker::GitBroker;
use tomted::supervisor::{RunningLaunch, ScopeStop, Supervisor};
use tomted::{Config, Engine};

use crate::common::github::*;
use crate::common::*;

/// A Launch that points its branch at `/work/.other`, submits the commit in
/// `/work/.candidate` with its own token, points the branch at
/// `/work/.third` while the broker works, then records the reply.
const SUBMITTER: &str = r"import socket, time
refs = '/work/.git/refs/heads/main'
candidate = open('/work/.candidate').read().strip()
open(refs, 'w').write(open('/work/.other').read())
s = socket.socket(socket.AF_UNIX)
s.connect('/run/tomte/broker.sock')
s.sendall((open('/run/tomte/token').read().strip() + ' op-submit submit:' + candidate + '\n').encode())
open(refs, 'w').write(open('/work/.third').read())
open('/work/reply', 'w').write(s.makefile().readline())
time.sleep(600)
";

const WAIT: Duration = Duration::from_secs(60);

struct Setup {
    tmp: TempDir,
    remote: std::path::PathBuf,
    github: MockGitHub,
    log: Arc<HeldLog>,
    sup: Supervisor,
    id: LaunchId,
}

/// `hold_at`: which crossing journal write the journal holds (1 = push).
fn setup(tag: &str, hold_at: Option<usize>, push_timeout: Duration) -> Setup {
    require_tier1();
    let tmp = TempDir::new(tag);
    let repo = fixture_repo(tmp.path());
    let remote = bare_remote(tmp.path(), &repo);
    let home = tmp.path().join("state");
    let engine = Engine::open(Config::new(home.clone(), repo)).unwrap();
    let log = Arc::new(HeldLog::new(engine, hold_at));
    let github = MockGitHub::start(&remote);
    let sup = Supervisor::new(tools(), home.clone()).unwrap();
    let broker = GitBroker::new(
        broker_config(&home, &remote, &github, push_timeout, WAIT),
        log.clone(),
        Arc::clone(sup.fences()),
    )
    .unwrap();
    let sup = sup.with_dispatcher(Arc::new(broker));
    Setup {
        tmp,
        remote,
        github,
        log,
        sup,
        id: launch_id("Gb"),
    }
}

impl Setup {
    /// Prepares the Launch, lets `build` act as the builder in its private
    /// clone (returning the candidate), then starts it.
    fn start(&self, build: impl FnOnce(&Path) -> Oid) -> (RunningLaunch, Oid) {
        let command = [
            "/usr/bin/python3".to_owned(),
            "-I".into(),
            "-c".into(),
            SUBMITTER.into(),
        ];
        let argv: Vec<&str> = command.iter().map(String::as_str).collect();
        let prepared = self
            .sup
            .prepare(spec(&self.id, &self.tmp.path().join("repo"), &argv))
            .unwrap();
        let work = self.sup.launch_dirs(&self.id).work;
        let candidate = build(&work);
        (prepared.spawn().unwrap(), candidate)
    }

    fn key_push(&self) -> SerialKey {
        SerialKey::RemoteBranch(
            Remote::new(self.remote.to_str().unwrap()).unwrap(),
            GitBroker::branch_for(&self.id).unwrap(),
        )
    }

    fn key_pr(&self) -> SerialKey {
        SerialKey::PullRequest(
            Repo::new(REPO).unwrap(),
            GitBroker::branch_for(&self.id).unwrap(),
        )
    }

    fn reply(&self) -> String {
        let path = self.sup.launch_dirs(&self.id).work.join("reply");
        wait_for("broker reply", WAIT, || {
            fs::read_to_string(&path).is_ok_and(|r| r.ends_with('\n'))
        });
        fs::read_to_string(&path).unwrap().trim_end().to_owned()
    }
}

/// The builder's work: a candidate commit (whose attributes route every
/// file through the `evil` filter) and two other commits, written to the
/// files the submitter reads.
fn builder_commits(work: &Path) -> Oid {
    let candidate = commit(work, ".gitattributes", "* filter=evil\n");
    let other = commit(work, "other.txt", "not the candidate\n");
    let third = commit(work, "third.txt", "not the candidate either\n");
    fs::write(work.join(".candidate"), format!("{candidate}\n")).unwrap();
    fs::write(work.join(".other"), format!("{other}\n")).unwrap();
    fs::write(work.join(".third"), format!("{third}\n")).unwrap();
    candidate
}

/// Arms the Launch's clone after the commits: config, hooks and filters that
/// run `evil` if any Git process ever honors them, and symlinks planted
/// among the objects.
fn arm_workspace(work: &Path, evil: &Path) {
    let git_dir = work.join(".git");
    let e = evil.display();
    let mut config = fs::read_to_string(git_dir.join("config")).unwrap();
    config.push_str(&format!(
        "[core]\n\thooksPath = {hooks}\n\tfsmonitor = {e}\n\tsshCommand = {e} ssh\n\
         \tpager = {e} pager\n\teditor = {e} editor\n\talternateRefsCommand = {e} alt\n\
         [filter \"evil\"]\n\tclean = {e} clean\n\tsmudge = {e} smudge\n\tprocess = {e} process\n\
         \trequired = true\n[uploadpack]\n\tpackObjectsHook = {e} pack\n\
         [credential]\n\thelper = !{e} credential\n[gc]\n\tauto = 1\n",
        hooks = git_dir.join("hooks").display(),
    ));
    fs::write(git_dir.join("config"), config).unwrap();
    fs::create_dir_all(git_dir.join("hooks")).unwrap();
    for hook in [
        "pre-push",
        "pre-receive",
        "update",
        "post-receive",
        "post-update",
        "reference-transaction",
        "post-checkout",
        "fsmonitor-watchman",
        "pre-auto-gc",
        "push-to-checkout",
        "proc-receive",
    ] {
        let path = git_dir.join("hooks").join(hook);
        fs::write(&path, format!("#!/bin/sh\n{e} hook-{hook}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let objects = git_dir.join("objects");
    fs::create_dir_all(objects.join("info")).unwrap();
    fs::write(objects.join("info/alternates"), "/etc\n").unwrap();
    symlink(
        "/etc/passwd",
        objects.join(format!("pack/pack-{}.pack", "e".repeat(40))),
    )
    .unwrap();
    fs::create_dir_all(objects.join("ee")).unwrap();
    symlink("/etc/passwd", objects.join("ee").join("e".repeat(38))).unwrap();
}

/// Scenario 6: the builder's clone carries a malicious `.git/config`
/// (fsmonitor, hooksPath, filters, sshCommand, credential helper, ...),
/// hooks, a filter attribute in the candidate, and symlinked objects. The
/// Launch points its branch at another commit before submitting and at a
/// third one right after. The broker runs none of the candidate's config,
/// hooks or filters (the marker never appears), pushes exactly the
/// submitted object, and journals both the push and the PR creation.
/// Catches Git run inside the Launch's repository, a branch re-read after
/// the request, and an unjournaled forge write.
#[test]
fn scenario_6_broker_ignores_candidate_config_and_pushes_exact_oid() {
    let s = setup("s6", None, WAIT);
    let marker = s.tmp.path().join("candidate-code-ran");
    let evil = s.tmp.path().join("evil.sh");
    fs::write(
        &evil,
        format!("#!/bin/sh\necho \"$@\" >> {}\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&evil, fs::Permissions::from_mode(0o755)).unwrap();
    let (launch, candidate) = s.start(|work| {
        let candidate = builder_commits(work);
        arm_workspace(work, &evil);
        candidate
    });

    let reply = s.reply();
    assert!(reply.starts_with("ok "), "{reply}");
    assert!(
        !marker.exists(),
        "candidate code ran: {}",
        fs::read_to_string(&marker).unwrap_or_default()
    );
    assert_eq!(
        remote_ref(&s.remote, &s.id),
        RefValue::At(candidate.clone())
    );

    let push = s.log.get(&reply_op(&reply, "push"));
    let pr = s.log.get(&reply_op(&reply, "pr"));
    assert_eq!(
        push.state(),
        &IntentState::ObservedApplied(AppliedBasis::PushReportedOk)
    );
    assert!(matches!(
        push.target(),
        IntentTarget::RemotePush { candidate: c, expected_remote_old: RefValue::Absent, .. } if c == &candidate
    ));
    assert_eq!(
        pr.state(),
        &IntentState::ObservedApplied(AppliedBasis::PrCreatedResponse(PrNumber(1)))
    );
    assert!(matches!(
        pr.target(),
        IntentTarget::PrCreate { candidate: c, base_branch, .. }
            if c == &candidate && base_branch == &BranchName::new("main").unwrap()
    ));
    let prs = s.github.prs();
    assert_eq!(prs.len(), 1);
    assert!(prs[0].body.contains(&format!("candidate={candidate}")));
    assert_eq!(s.github.posts(), 1);
    assert!(s.sup.fences().in_flight(&s.id).is_empty());
    s.sup.stop(&s.id).unwrap();
    launch.wait().unwrap();

    // Control: the trap is live. Any Git run inside the clone trips it.
    let work = s.sup.launch_dirs(&s.id).work;
    let _ = std::process::Command::new("/usr/bin/git")
        .arg("-C")
        .arg(&work)
        .arg("status")
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(marker.exists(), "the armed clone did not trip its own trap");
}

/// Scenario 10a with the real broker, fence wins: the submission is held in
/// the push's last journal write before its ordering point (a wedged SQLite
/// writer) when the stop lands. The stop fences and reaps with no unknown outcome; released, the
/// push is refused at the ordering point and journaled
/// `ObservedNotApplied(FencedBeforeDispatch)`: the remote is untouched and
/// no PR is requested. Catches a gate checked only before the wait.
#[test]
fn scenario_10a_full_broker_fence_wins() {
    let s = setup("s10fa", Some(1), WAIT);
    let (launch, _) = s.start(builder_commits);
    s.log.hold.wait_entered(WAIT);

    let report = s.sup.stop(&s.id).unwrap();
    assert!(report.fenced, "{report:?}");
    assert_eq!(report.scope, ScopeStop::Reaped, "{report:?}");
    assert!(report.outcomes_unknown.is_empty(), "{report:?}");

    s.log.hold.release();
    wait_for("push refused at the ordering point", WAIT, || {
        s.log
            .latest(&s.key_push())
            .is_some_and(|i| i.state().is_terminal())
    });
    assert_eq!(
        s.log.latest(&s.key_push()).unwrap().state(),
        &IntentState::ObservedNotApplied(NotAppliedBasis::FencedBeforeDispatch(
            FenceRefusal::Fenced
        ))
    );
    assert_eq!(remote_ref(&s.remote, &s.id), RefValue::Absent);
    assert!(s.log.latest(&s.key_pr()).is_none());
    assert_eq!(s.github.posts(), 0);
    assert_eq!(
        launch.wait().unwrap().launch.state(),
        LaunchState::Failed(FailureReason::Stopped)
    );
}

/// Scenario 10b with the real broker, dispatch wins: the push crossed the
/// ordering point and is held by the remote when the stop lands. The stop
/// fences, reaps the scope and reports the push separately as an unknown
/// external outcome. The push then completes and settles applied, and the
/// PR creation that follows is refused at its own ordering point: nothing
/// reaches the forge after the fence. Catches a stop that waits on the
/// in-flight push, and a second effect dispatched after the fence.
#[test]
fn scenario_10b_full_broker_dispatch_wins() {
    let s = setup("s10fb", None, WAIT);
    let entered = s.tmp.path().join("push-entered");
    let go = s.tmp.path().join("push-go");
    remote_hook(
        &s.remote,
        "pre-receive",
        &format!(
            "cat >/dev/null; touch {}; while [ ! -e {} ]; do sleep 0.05; done",
            entered.display(),
            go.display()
        ),
    );
    let (launch, candidate) = s.start(builder_commits);
    wait_for("push held by the remote", WAIT, || entered.exists());

    let report = s.sup.stop(&s.id).unwrap();
    assert!(report.fenced, "{report:?}");
    assert_eq!(report.scope, ScopeStop::Reaped, "{report:?}");
    let push = s.log.latest(&s.key_push()).unwrap();
    assert_eq!(report.outcomes_unknown, vec![push.op_id().clone()]);

    fs::write(&go, "").unwrap();
    wait_for("PR refused at its ordering point", WAIT, || {
        s.log
            .latest(&s.key_pr())
            .is_some_and(|i| i.state().is_terminal())
    });
    assert_eq!(
        s.log.get(push.op_id()).state(),
        &IntentState::ObservedApplied(AppliedBasis::PushReportedOk)
    );
    assert_eq!(remote_ref(&s.remote, &s.id), RefValue::At(candidate));
    assert_eq!(
        s.log.latest(&s.key_pr()).unwrap().state(),
        &IntentState::ObservedNotApplied(NotAppliedBasis::FencedBeforeDispatch(
            FenceRefusal::Fenced
        ))
    );
    assert_eq!(s.github.posts(), 0);
    assert!(s.sup.fences().in_flight(&s.id).is_empty());
    assert_eq!(
        launch.wait().unwrap().launch.state(),
        LaunchState::Failed(FailureReason::Stopped)
    );
}
