use rusqlite::Connection;
use tomte_core::{
    attempt::AttemptState,
    ids::{AttemptId, BootId},
    shift::BootInstant,
};
use tomted::store::Store;

const V11: &str = include_str!("fixtures/schema-v11.sql");
const V6: &str = include_str!("fixtures/schema-v6.sql");

#[test]
fn v13_upgrade_does_not_guess_a_live_builders_write_grant() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(V11).unwrap();
    db.execute_batch(include_str!("../src/store/schema-v12.sql"))
        .unwrap();
    db.execute_batch(include_str!("../src/store/schema-v13.sql"))
        .unwrap();
    db.pragma_update(None, "user_version", 13).unwrap();
    let mut store = Store::open(&path).unwrap();
    let builder = tomte_core::launch::Launch::registered(
        tomte_core::ids::LaunchId::new("replacement").unwrap(),
        AttemptId::new("attempt-earlier").unwrap(),
        tomte_core::ids::Generation(4),
    );
    let claims = tomted::store::LaunchClaims {
        artifact_role: Some(tomte_core::evidence::ReviewRole::Builder),
        ..tomted::store::LaunchClaims::NONE
    };
    let err = store
        .register_launch_with(&builder, "replacement.scope", "[]", &claims, 106)
        .unwrap_err();
    assert!(
        err.to_string().contains("no pinned task specification"),
        "{err}"
    );
    assert!(store.launch(builder.id()).unwrap().is_none());
    assert_eq!(
        store
            .attempt_budget(builder.attempt())
            .unwrap()
            .launches_used(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT launch_id FROM legacy_scopes WHERE launch_id='launch-earlier'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "launch-earlier"
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM attempt_specs", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn upgrade_latches_only_previously_unconsumed_infra_streaks() {
    for consumed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(V11).unwrap();
        db.execute_batch(include_str!("../src/store/schema-v12.sql"))
            .unwrap();
        db.pragma_update(None, "user_version", 12).unwrap();
        db.execute("INSERT INTO launches(launch_id,attempt_id,generation,scope_unit,manifest,state,terminal,created_at) SELECT 'l'||value,'attempt-a',1,'unit'||value,'[]',CASE value WHEN 4 THEN 'Completed' ELSE 'Failed(Crash)' END,1,0 FROM json_each('[1,2,3,4]')",[]).unwrap();
        if consumed {
            db.execute("INSERT INTO meta(key,value) SELECT 'last_infra_streak',CAST(rowid AS TEXT) FROM launches WHERE launch_id='l3'",[]).unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store
                .active_cordons()
                .unwrap()
                .iter()
                .any(|cause| cause.cause == "auto:infra"),
            !consumed
        );
    }
}

#[test]
fn spec_oid_checks_examine_bytes_after_an_embedded_nul() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let mut db = Connection::open(&path).unwrap();
    db.execute_batch(V11).unwrap();
    Store::open(&path).unwrap();
    let sha1 = "a".repeat(40);
    for (oid, valid) in [
        (sha1.clone(), true),
        ("b".repeat(64), true),
        (format!("{sha1}\0junk"), false),
        // The byte count alone would mistake this for a SHA-256 OID.
        (format!("{sha1}\0{}", "b".repeat(23)), false),
    ] {
        let tx = db.transaction().unwrap();
        for insert in [
            "INSERT INTO task_deps VALUES('task-a',?1,'[]','product','[]',0,1)",
            "INSERT INTO outcome_receipts(receipt_id,record) VALUES('r',json_set(
                '{\"task_id\":\"task-a\",\"final_state\":\"Parked\",\"evidence\":[],\"open_decisions\":[],\"open_incidents\":[],\"why_summary\":\"parked\",\"launches_spent\":0,\"reworks_spent\":0}',
                '$.spec_oid',?1))",
        ] {
            let result = tx.execute(insert, [&oid]);
            if valid { assert_eq!(result.unwrap(), 1); } else {
                assert_eq!(result.unwrap_err().sqlite_error().unwrap().extended_code, rusqlite::ffi::SQLITE_CONSTRAINT_CHECK);
            }
        }
        tx.rollback().unwrap();
    }
}

#[test]
fn incident_resolution_requires_gone_for_the_named_generation() {
    use tomte_core::{
        ids::{Generation, LaunchId},
        launch::Launch,
        schedule::ScopeId,
        shift::{IncidentKind, Severity},
    };
    use tomted::{control::ShiftCommand, store::PermitOp};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    Connection::open(&path).unwrap().execute_batch(V11).unwrap();
    let mut s = Store::open(&path).unwrap();
    let launch = LaunchId::new("l-probe").unwrap();
    let scope = ScopeId {
        launch: launch.clone(),
        generation: Generation(1),
    };
    let l = Launch::registered(
        launch.clone(),
        AttemptId::new("attempt-a").unwrap(),
        Generation(1),
    );
    s.register_launch(&l, "unit", "[]", 1).unwrap();
    s.apply_permit(
        Default::default(),
        &PermitOp::Reserve(scope.clone(), Default::default()),
    )
    .unwrap()
    .unwrap();
    let resolve = |id: &str| ShiftCommand::ResolveIncident {
        incident: id.into(),
        resolution: "probe confirmed absence".into(),
    };
    for (id, generation) in [("current", 1), ("other-generation", 2)] {
        s.open_incident(
            id,
            Severity::Critical,
            &IncidentKind::ReapUnconfirmed(ScopeId {
                launch: launch.clone(),
                generation: Generation(generation),
            }),
        )
        .unwrap();
        s.shift_command(ShiftCommand::Acknowledge {
            incident: id.into(),
            note: "seen".into(),
        })
        .unwrap();
        assert!(s.shift_command(resolve(id)).is_err());
    }
    s.apply_permit(Default::default(), &PermitOp::ConfirmGone(scope))
        .unwrap()
        .unwrap();
    assert!(s.shift_command(resolve("other-generation")).is_err());
    assert_eq!(
        s.shift_command(resolve("current")).unwrap()["status"],
        "resolved"
    );
}

fn fixture_rows(
    conn: &Connection,
    sql: &str,
) -> rusqlite::Result<Vec<Vec<rusqlite::types::Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let count = stmt.column_count();
    stmt.query_map([], |r| (0..count).map(|i| r.get(i)).collect())?
        .collect()
}

#[test]
fn legacy_task_alias_attempt_and_scheduler_admission_survive_the_upgrade() {
    const V5: &str = include_str!("fixtures/schema-v5.sql");
    for (schema, admission) in [(V5, "owner"), (V6, "owner"), (V11, "scheduler")] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(schema).unwrap();
        if schema == V5 {
            conn.execute_batch("PRAGMA foreign_keys=ON;
                INSERT INTO task_specs VALUES ('task-a','Fixture','body','[\"test\"]','[]',NULL,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',1);
                INSERT INTO task_aliases VALUES(4,'task-a');
                INSERT INTO attempts VALUES ('attempt-a','task-a',NULL,123);
                INSERT INTO launches VALUES ('l-old','attempt-a',1,'tomte-old.scope','[]','Running',0,124);
                INSERT INTO launch_events VALUES ('l-old',1,'ScopeSpawned',125);
                INSERT INTO excerpts VALUES ('l-old',1,'ready',5,0,126);").unwrap();
        }
        // Compare every legacy column, including history and live reservations.
        let mut tables = conn
            .prepare(
                "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            )
            .unwrap();
        let mut legacy_rows = Vec::new();
        for table in tables.query_map([], |r| r.get::<_, String>(0)).unwrap() {
            let table = table.unwrap();
            let columns: String = conn
                .query_row(
                    "SELECT group_concat(name,',') FROM pragma_table_info(?1)",
                    [&table],
                    |r| r.get(0),
                )
                .unwrap();
            let sql = format!("SELECT {columns} FROM {table} ORDER BY rowid");
            let before = fixture_rows(&conn, &sql).unwrap();
            legacy_rows.push((sql, before));
        }
        drop(tables);
        let store = Store::open(&path).unwrap();
        for (sql, before) in legacy_rows {
            assert_eq!(fixture_rows(&conn, &sql).unwrap(), before, "{sql}");
        }
        assert!(store.task("task-a").unwrap().is_none());
        assert!(store.task_heads().unwrap().is_empty());
        let legacy: (String, i64, String) = conn
            .query_row(
                "SELECT task_id,created_at,admission FROM attempts WHERE attempt_id='attempt-a'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(legacy, ("task-a".into(), 123, admission.into()));
        assert_eq!(conn.query_row("SELECT count(*) FROM pragma_table_list WHERE strict AND name IN ('task_deps','decisions','incidents','host_cordons','outcome_receipts','lane_leases','sse_events')",[],|r|r.get::<_,i64>(0)).unwrap(),7);
        assert_eq!(
            conn.pragma_query_value(None, "integrity_check", |r| r.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            tomted::store::SCHEMA_VERSION
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
            0
        );
    }
}

#[test]
fn wal_snapshot_and_cursor_agree_even_if_another_writer_commits_during_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let writer = Connection::open(&path).unwrap();
    writer.execute_batch(V11).unwrap();
    let mut store = Store::open(&path).unwrap();
    let attempt = AttemptId::new("attempt-a").unwrap();
    let first = store.allocate_worker(&attempt).unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert!(store.allocate_worker(&attempt).unwrap() > first);
    store.set_meta("example", "before").unwrap();
    let (title, epoch, cursor) = store
        .shift_snapshot(|s| {
            writer.execute("UPDATE meta SET value='after' WHERE key='example'", [])?;
            s.meta("example")
        })
        .unwrap();
    assert_eq!(title.as_deref(), Some("before"));
    let (title, again, next) = store.shift_snapshot(|s| s.meta("example")).unwrap();
    assert_eq!(
        (title, again, next),
        (Some("after".into()), epoch, cursor + 1)
    );
}

#[test]
fn terminal_attempt_cancels_open_questions_and_refuses_new_ones() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(V11).unwrap();
    let mut s = Store::open(&path).unwrap();
    let a = AttemptId::new("attempt-a").unwrap();
    s.set_attempt_budget(&a, 1, 1, 1).unwrap();
    let deadline = BootInstant {
        boot_id: BootId::new("b").unwrap(),
        elapsed_ms: 1,
    };
    s.open_decision("before", &a, &deadline).unwrap();
    let step = s
        .apply_attempt_event(&a, tomte_core::attempt::AttemptEvent::BudgetExhausted, 2)
        .unwrap();
    assert_eq!(step.attempt.state(), &AttemptState::Exhausted);
    assert!(s.open_decision("after", &a, &deadline).is_err());
    assert_eq!(
        db.query_row(
            "SELECT group_concat(decision_id||':'||status||':'||version) FROM decisions",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "before:cancelled:2"
    );
}

#[test]
fn shift_end_parks_queued_attempts_once_on_timeout_reboot_or_launch_cap() {
    for (boot, ms, spent) in [("boot", 100, 0), ("reboot", 0, 0), ("boot", 1, 2)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(V11).unwrap();
        let mut s = Store::open(&path).unwrap();
        db.execute(
            "INSERT INTO task_deps SELECT task_id,head_oid,'[]','product','[]',0,1 FROM task_specs",
            [],
        )
        .unwrap();
        db.execute("INSERT INTO shifts(state,boot_id,deadline,max_launches,spent) VALUES('running','boot',100,2,?1)",[spent]).unwrap();
        let id = AttemptId::new("shift-member").unwrap();
        db.execute("INSERT INTO attempts(attempt_id,task_id,created_at,admission) VALUES(?1,'task-a',1,'scheduler')",[id.as_str()]).unwrap();
        s.set_attempt_budget(&id, 4, 1, 2).unwrap();
        drop(s);
        let mut s = Store::open(&path).unwrap();
        let now = || {
            Some(BootInstant {
                boot_id: BootId::new(boot).unwrap(),
                elapsed_ms: ms,
            })
        };
        s.sweep_shift(now).unwrap();
        s.sweep_shift(now).unwrap();
        assert!(matches!(
            s.journaled_attempt(&id).unwrap().unwrap().state(),
            AttemptState::Parked(_)
        ));
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM outcome_receipts WHERE final_state='Parked'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }
}

#[test]
fn deadline_tick_retries_committed_parks_without_another_expiry() {
    use tomte_core::{
        ids::{Generation, LaunchId},
        launch::Launch,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(V11).unwrap();
    let mut store = Store::open(&path).unwrap();
    db.execute(
        "INSERT INTO task_deps SELECT task_id,head_oid,'[]','product','[]',0,1 FROM task_specs",
        [],
    )
    .unwrap();
    let a = AttemptId::new("pending-stop").unwrap();
    store.insert_attempt(&a, "task-a", 0).unwrap();
    store.set_attempt_budget(&a, 2, 1, 0).unwrap();
    let l = Launch::registered(
        LaunchId::new("pending-launch").unwrap(),
        a.clone(),
        Generation(1),
    );
    store.register_launch(&l, "pending.scope", "[]", 1).unwrap();
    let deadline = BootInstant {
        boot_id: BootId::new("old").unwrap(),
        elapsed_ms: 10,
    };
    store.open_decision("q", &a, &deadline).unwrap();
    assert_eq!(store.sweep_decisions(|| Some(deadline.clone())).unwrap(), 1);
    drop(store);
    let mut store = Store::open(&path).unwrap();
    for _ in 0..2 {
        assert_eq!(
            store.deadline_drains(|| Some(deadline.clone())).unwrap(),
            std::slice::from_ref(&a)
        );
    }
}

#[test]
fn unattended_deadline_survives_restart_and_receipt_keeps_the_original_spec() {
    for (boot, elapsed_ms) in [("old", 10), ("new", 1)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(V11).unwrap();
        let mut store = Store::open(&path).unwrap();
        db.execute(
            "INSERT INTO task_deps SELECT task_id,head_oid,'[]','product','[]',0,1 FROM task_specs",
            [],
        )
        .unwrap();
        let a = AttemptId::new("shift-attempt").unwrap();
        store.insert_attempt(&a, "task-a", 0).unwrap();
        store.set_attempt_budget(&a, 2, 1, 0).unwrap();
        let at = |boot: &str, elapsed_ms| BootInstant {
            boot_id: BootId::new(boot).unwrap(),
            elapsed_ms,
        };
        store.open_decision("q", &a, &at("old", 10)).unwrap();
        assert_eq!(store.sweep_decisions(|| Some(at("old", 9))).unwrap(), 0);
        let pinned: String = db
            .query_row(
                "SELECT spec_oid FROM attempt_specs WHERE attempt_id=?1",
                [a.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        db.execute("UPDATE task_deps SET spec_oid=?1", ["b".repeat(40)])
            .unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(
            store
                .sweep_decisions(|| Some(at(boot, elapsed_ms)))
                .unwrap(),
            1
        );
        assert_eq!(store.sweep_decisions(|| None).unwrap(), 0);
        let receipt: String = db
            .query_row("SELECT record FROM outcome_receipts", [], |r| r.get(0))
            .unwrap();
        let receipt: tomte_core::shift::OutcomeReceipt = serde_json::from_str(&receipt).unwrap();
        assert_eq!(receipt.spec_oid.as_str(), pinned);
        assert_eq!(receipt.final_state, tomte_core::shift::ReceiptState::Parked);
        assert!(receipt.open_decisions.is_empty());
    }
}

#[test]
fn answering_at_deadline_or_on_another_boot_commits_the_park_and_answer_together() {
    for (boot, elapsed, expires) in [("b", 9, false), ("b", 10, true), ("new", 1, true)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(V11).unwrap();
        let mut s = Store::open(&path).unwrap();
        let a = AttemptId::new("attempt-a").unwrap();
        s.set_attempt_budget(&a, 3, 1, 1).unwrap();
        let time = |boot: &str, elapsed_ms| BootInstant {
            boot_id: BootId::new(boot).unwrap(),
            elapsed_ms,
        };
        s.open_decision("question", &a, &time("b", 10)).unwrap();
        let answer = |s: &mut Store, boot: &str, elapsed, choice: &str, rationale: &str| {
            s.answer_decision("question", choice.into(), Some(rationale.into()), || {
                Some(time(boot, elapsed))
            })
        };
        assert!(answer(&mut s, "b", 9, "", "invalid choice").is_err());
        assert!(answer(&mut s, "b", 9, "continue", "").is_err());
        if expires {
            db.execute_batch("CREATE TRIGGER fail_answer BEFORE UPDATE ON decisions BEGIN SELECT RAISE(ABORT,'test failure'); END;").unwrap();
            let watermark = s.shift_snapshot(|_| Ok(())).unwrap();
            assert!(answer(&mut s, boot, elapsed, "", "").is_err());
            assert_eq!(s.shift_snapshot(|_| Ok(())).unwrap(), watermark);
            assert_eq!(
                s.journaled_attempt(&a).unwrap().unwrap().state(),
                &AttemptState::Active
            );
            db.execute_batch("DROP TRIGGER fail_answer").unwrap();
        }
        let (choice, rationale) = if expires {
            ("", "")
        } else {
            ("continue", "reviewed")
        };
        let reply = answer(&mut s, boot, elapsed, choice, rationale).unwrap();
        assert_eq!(
            reply["status"],
            if expires {
                "expired_defaulted"
            } else {
                "answered"
            }
        );
        assert_eq!(
            matches!(
                s.journaled_attempt(&a).unwrap().unwrap().state(),
                AttemptState::Parked(_)
            ),
            expires
        );
        assert!(answer(&mut s, "b", 1, "continue", "reviewed").is_err());
    }
}
