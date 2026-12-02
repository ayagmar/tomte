use super::*;
use tomte_core::{
    ids::{Generation, LaunchId},
    launch::{Launch, LaunchEvent},
};
const TAB: &[u8] = &[1; 32];

#[test]
fn migrating_v14_does_not_publish_old_telemetry_or_forget_committed_actions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v14");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(include_str!("../../../tests/fixtures/schema-v11.sql"))
        .unwrap();
    for schema in [
        include_str!("../schema-v12.sql"),
        include_str!("../schema-v13.sql"),
        include_str!("../schema-v14.sql"),
    ] {
        db.execute_batch(schema).unwrap();
    }
    db.execute_batch("INSERT INTO host_sample_key VALUES(1,'previous',10,11,12); INSERT INTO host_cordons VALUES('local','heavy','manual','manual','previous',10,NULL,7); PRAGMA user_version=14").unwrap();
    let mut s = Store::open(&path).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT sample_seq,visible FROM host_sample_key",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?))
        )
        .unwrap(),
        (12, false)
    );
    let clear = || Action::ClearCause {
        host: "local".into(),
        capability: "heavy".into(),
        cause: "manual".into(),
    };
    let applied = s.control(TAB, "key".into(), 7, clear()).unwrap();
    assert_eq!(applied.0, 200);
    drop(s);
    let mut s = Store::open(&path).unwrap();
    assert_eq!(s.control(TAB, "key".into(), 7, clear()).unwrap(), applied);
    assert_eq!(
        s.control(TAB, "fresh-key".into(), 7, clear()).unwrap().0,
        409
    );
    assert_eq!(
        s.control(&[2; 32], "key".into(), 7, clear()).unwrap().0,
        409
    );
}

#[test]
fn v15_claims_are_not_proof_of_dispatch_or_session_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(include_str!("../../../tests/fixtures/schema-v11.sql"))
        .unwrap();
    for migration in [
        include_str!("../schema-v12.sql"),
        include_str!("../schema-v13.sql"),
        include_str!("../schema-v14.sql"),
        include_str!("../schema-v15.sql"),
    ] {
        db.execute_batch(migration).unwrap();
    }
    db.execute_batch("INSERT INTO steering VALUES('attempt-a',1,'explain_blocker','legacy note','consumed'),('attempt-a',2,'verify_assumptions','upcoming','pending'); INSERT INTO staged_steering VALUES('unconfirmed','attempt-a',1); INSERT INTO control_outcomes VALUES('old-key',zeroblob(32),200,'{}'); PRAGMA user_version=15").unwrap();
    let s = Store::open(&path).unwrap();
    assert_eq!(state(&s, 1), "expired");
    for (table, count) in [
        ("steering", 1),
        ("steering_v15", 2),
        ("staged_steering", 0),
        ("staged_steering_v15", 1),
        ("legacy_control_outcomes", 1),
        ("control_outcomes", 0),
    ] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            count
        );
    }
}

#[test]
fn upgrade_exposes_unconfirmed_reaps_without_reopening_confirmed_scopes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v16");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(include_str!("../../../tests/fixtures/schema-v11.sql"))
        .unwrap();
    for schema in &super::super::MIGRATIONS[11..16] {
        db.execute_batch(schema).unwrap();
    }
    db.execute_batch("PRAGMA user_version=16;
        UPDATE launches SET state='Failed(ReapUnconfirmed)',terminal=1 WHERE launch_id='launch-earlier';
        INSERT INTO launches SELECT 'gone',attempt_id,generation,'gone.scope',manifest,state,terminal,created_at FROM launches WHERE launch_id='launch-earlier';
        INSERT INTO terminal_scope_absences VALUES('gone');").unwrap();
    let s = Store::open(&path).unwrap();
    let incidents: Vec<_> = db
        .prepare("SELECT entity,generation,status FROM incidents WHERE kind='reap_unconfirmed'")
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        incidents,
        [("launch-earlier".to_owned(), 3, "open".to_owned())]
    );
    assert_eq!(s.hazard_counts().unwrap().0, 1);
}

fn attempt(s: &mut Store) -> AttemptId {
    let a = AttemptId::new("att-a").unwrap();
    s.insert_attempt(&a, "task", 1).unwrap();
    s.set_attempt_budget(&a, 10, 3, 2).unwrap();
    a
}
fn steer(s: &mut Store, a: &AttemptId, g: i64) {
    let version = s
        .conn
        .query_row(
            "SELECT version FROM steering_targets WHERE attempt_id=?1",
            [a.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    let command=serde_json::from_value(json!({"action":"steer","attempt":a.as_str(),"next_generation":g,"choice":"explain_blocker","note":"check ghp_FakeT0kenValue0123456789abcdefgh"})).unwrap();
    assert_eq!(
        s.control(TAB, format!("request-{g}"), version, command)
            .unwrap()
            .0,
        200
    );
}
fn state(s: &Store, g: i64) -> String {
    s.conn
        .query_row("SELECT state FROM steering WHERE generation=?1", [g], |r| {
            r.get(0)
        })
        .unwrap()
}
#[test]
fn setup_failure_expires_the_next_turn_without_registering_any_launch() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(&dir.path().join("db")).unwrap();
    let a = attempt(&mut s);
    steer(&mut s, &a, 1);
    s.mark_setup_failed(&a, "setup failed", 3).unwrap();
    assert!(
        s.journaled_attempt(&a)
            .unwrap()
            .unwrap()
            .state()
            .is_terminal()
    );
    assert_eq!(state(&s, 1), "expired");
}
#[test]
fn registration_and_restart_do_not_confirm_dispatch_of_the_named_brief() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let mut s = Store::open(&path).unwrap();
    let a = attempt(&mut s);
    let launch = |id, g| Launch::registered(LaunchId::new(id).unwrap(), a.clone(), Generation(g));
    let first = launch("first", 1);
    let other = launch("other", 1);
    steer(&mut s, &a, 1);
    for l in [&first, &other] {
        let text = s
            .steering_brief(&a, 1, l.id(), "original".into())
            .unwrap()
            .unwrap();
        assert!(text.contains("Untrusted owner steering data"));
        assert!(text.contains("explain_blocker"));
        assert!(text.contains("REDACTED"));
        assert!(!text.contains("FakeT0ken"));
    }
    assert_eq!(state(&s, 1), "pending");
    s.register_launch(&first, "one.scope", "[]", 3).unwrap();
    drop(s);
    let mut s = Store::open(&path).unwrap();
    assert_eq!(state(&s, 1), "bound");
    assert!(s.register_launch(&other, "two.scope", "[]", 4).is_err());
    assert!(s.launch(other.id()).unwrap().is_none());
    s.record_launch_event(first.id(), LaunchEvent::SetupTimeout, 5)
        .unwrap();
    assert!(s.confirm_brief_dispatch(first.id()).is_err());
    assert_eq!(state(&s, 1), "expired");
    steer(&mut s, &a, 2);
    let second = launch("second", 2);
    assert!(
        s.steering_brief(&a, 2, second.id(), "original".into())
            .unwrap()
            .is_some()
    );
    s.register_launch(&second, "two.scope", "[]", 6).unwrap();
    assert!(s.confirm_brief_dispatch(other.id()).is_err());
    assert_eq!(state(&s, 2), "bound");
    s.confirm_brief_dispatch(second.id()).unwrap();
    s.confirm_brief_dispatch(second.id()).unwrap();
    assert_eq!(state(&s, 2), "consumed");
    steer(&mut s, &a, 3);
    let skipped = launch("skipped", 4);
    assert!(
        s.steering_brief(&a, 4, skipped.id(), "original".into())
            .unwrap()
            .is_none()
    );
    s.register_launch(&skipped, "four.scope", "[]", 7).unwrap();
    assert_eq!(state(&s, 3), "expired");
}
