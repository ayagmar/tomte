use super::*;
use tomte_core::{
    ids::{Generation, LaunchId},
    launch::Launch,
};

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
    let applied = s.control("key".into(), 7, clear()).unwrap();
    assert_eq!(applied.0, 200);
    drop(s);
    let mut s = Store::open(&path).unwrap();
    assert_eq!(s.control("key".into(), 7, clear()).unwrap(), applied);
    assert_eq!(s.control("fresh-key".into(), 7, clear()).unwrap().0, 409);
}

#[test]
fn only_committing_the_named_brief_consumes_steering() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let mut store = Store::open(&path).unwrap();
    let a = AttemptId::new("att-a").unwrap();
    store.insert_attempt(&a, "task", 1).unwrap();
    store.set_attempt_budget(&a, 10, 3, 2).unwrap();
    let version = |store: &Store| {
        store
            .conn
            .query_row(
                "SELECT version FROM steering_targets WHERE attempt_id='att-a'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    let steer = |store: &mut Store, g| {
        let (status, _) = store
            .control(
                format!("request-{g}"),
                version(store),
                Action::Steer {
                    attempt: "att-a".into(),
                    next_generation: g,
                    choice: Choice::ExplainBlocker,
                    note: Some("check ghp_FakeT0kenValue0123456789abcdefgh".into()),
                },
            )
            .unwrap();
        assert_eq!(status, 200);
    };
    let launch = |id, g| Launch::registered(LaunchId::new(id).unwrap(), a.clone(), Generation(g));
    let first = launch("first", 1);
    let other = launch("other", 1);
    steer(&mut store, 1);
    for l in [&first, &other] {
        let text = store
            .steering_brief(&a, 1, l.id(), "original".into())
            .unwrap();
        assert!(text.contains("Untrusted owner steering data"));
        assert!(text.contains("explain_blocker"));
        assert!(text.contains("REDACTED"));
        assert!(!text.contains("FakeT0ken"));
    }
    let state = |s: &Store, g| {
        s.conn
            .query_row("SELECT state FROM steering WHERE generation=?1", [g], |r| {
                r.get::<_, String>(0)
            })
            .unwrap()
    };
    assert_eq!(state(&store, 1), "pending");
    store.register_launch(&first, "one.scope", "[]", 3).unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(state(&store, 1), "consumed");
    assert!(store.register_launch(&other, "two.scope", "[]", 4).is_err());
    assert!(store.launch(other.id()).unwrap().is_none());
    steer(&mut store, 2);
    let skipped = launch("skipped", 3);
    assert_eq!(
        store
            .steering_brief(&a, 3, skipped.id(), "original".into())
            .unwrap(),
        "original"
    );
    store
        .register_launch(&skipped, "three.scope", "[]", 5)
        .unwrap();
    assert_eq!(state(&store, 2), "expired");
}
