use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use rusqlite::Connection;
use tomte_core::ids::Generation;
use tomted::artifacts::ArtifactNames;
use tomted::daemon::{Daemon, parse_args};

use crate::common::*;

/// A failed stage, then a refused registration, must leave the same active
/// reference. The predecessor cannot see even a *staged* successor report.
#[test]
fn failed_stage_and_live_predecessor_never_publish_a_successor() {
    require_tier1();
    let tmp = TempDir::new("arts");
    let home = tmp.path().join("state");
    let repo = fixture_repo(tmp.path());
    let daemon = Daemon::start(
        parse_args(
            [
                "--home".into(),
                home.clone().into(),
                "--repo".into(),
                repo.clone().into(),
            ],
            tools().sandbox_helper,
        )
        .unwrap(),
    )
    .unwrap();
    let sup = daemon.supervisor();
    let a = launch_id("old");
    let b = launch_id("next");
    let c = launch_id("retry");
    let names = ArtifactNames::new(&b, Generation(2));
    let cmd = format!(
        "set -eu; while ! test -e /work/go; do sleep 0.05; done; ! test -e /run/tomte/{0}; ! test -e /run/tomte/{1}; ! touch /run/tomte/{1}; echo previous > /run/tomte/launch-{a}-g1-report.md",
        names.brief, names.report
    );
    let mut spec_a = spec(&a, &repo, &["/bin/sh", "-ec", &cmd]);
    let attempt = daemon
        .ask(|e| {
            let task = e.add_task(tomted::NewTask {
                title: "artifact generations".into(),
                body: String::new(),
                acceptance: vec![],
                deps: vec![],
                policy: Default::default(),
            })?;
            Ok(e.begin_attempt(&task.task_id)?.0)
        })
        .unwrap();
    spec_a.attempt = attempt.clone();
    spec_a.generation = Generation(1);
    let running = sup
        .prepare(spec_a)
        .unwrap()
        .stage_artifacts(b"old")
        .unwrap()
        .spawn()
        .unwrap();
    let work = running.dirs().work.clone();
    let db = Connection::open(home.join("tomte.db")).unwrap();
    let active = || {
        db.query_row(
            "SELECT launch_id FROM active_launch_artifacts WHERE attempt_id=?1",
            [attempt.as_str()],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    let successor = |id, body: &str| {
        let mut launch = spec(id, &repo, &["/bin/sh", "-ec", body]);
        launch.attempt = attempt.clone();
        launch.generation = Generation(2);
        sup.prepare(launch).unwrap()
    };
    let fail = launch_id("fail");
    let prepared = successor(&fail, "touch /work/spawned");
    let sentinel = prepared.manifest().dirs().work.join("spawned");
    let collision = prepared
        .manifest()
        .dirs()
        .sock
        .join(ArtifactNames::new(&fail, Generation(2)).report);
    fs::write(&collision, "do not replace").unwrap();
    assert!(prepared.stage_artifacts(b"not active").is_err());
    assert_eq!(fs::read_to_string(collision).unwrap(), "do not replace");
    assert_eq!(active(), a.as_str());
    assert!(!sentinel.exists());
    assert_eq!(units_left(&fail), "");
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM launches WHERE launch_id=?1",
            [fail.as_str()],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    let b_prepared = successor(&b, "exit 99").stage_artifacts(b"staged").unwrap();
    let b_report = b_prepared.manifest().dirs().sock.join(names.report);
    assert!(b_prepared.spawn().is_err());
    assert_eq!(active(), a.as_str());
    fs::write(work.join("go"), "go").unwrap();
    assert_eq!(running.wait().unwrap().exit_code, Some(0));
    assert!(fs::read(b_report).unwrap().is_empty());
    sup.report_consumed(&a).unwrap();
    let names = ArtifactNames::new(&c, Generation(2));
    let cmd = format!(
        "cat /run/tomte/{} > /run/tomte/{}",
        names.brief, names.report
    );
    let next = successor(&c, &cmd)
        .stage_artifacts(b"successor")
        .unwrap()
        .spawn()
        .unwrap();
    let report = next.dirs().sock.join(names.report);
    assert_eq!(next.wait().unwrap().exit_code, Some(0));
    assert_eq!(fs::read(&report).unwrap(), b"successor");
    assert_eq!(
        report.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(active(), c.as_str());
}
