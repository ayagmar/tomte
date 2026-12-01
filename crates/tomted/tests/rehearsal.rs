#![allow(
    clippy::panic_in_result_fn,
    reason = "integration tests propagate fixture errors and assert observable outcomes"
)]
mod common;
use rusqlite::Connection;
use serde_json::Value;
use std::{fs, path::Path};
use tomte_core::{ids::BootId, shift::BootInstant};
use tomted::{
    Config, Engine, Error, Result,
    control::{ShiftBounds, ShiftCommand},
    git::Git,
    task::{self, TaskOp},
    telemetry::{LinuxReader, Metrics, Reader, ThermalSensor},
};

struct Host {
    boot: &'static str,
    time: u64,
    metrics: Option<Metrics>,
}
impl Default for Host {
    fn default() -> Self {
        Self {
            boot: "boot-a",
            time: 100,
            metrics: Some(Metrics {
                load_one: 1.,
                zone_millicelsius: Default::default(),
                available_disk_bytes: 1 << 30,
                available_ram_bytes: 1 << 30,
            }),
        }
    }
}
impl Reader for Host {
    fn now(&self) -> Result<BootInstant> {
        Ok(BootInstant {
            boot_id: BootId::new(self.boot)?,
            elapsed_ms: self.time,
        })
    }
    fn metrics(&self, _: &Path) -> Result<Metrics> {
        self.metrics
            .clone()
            .ok_or_else(|| Error::Invalid("no data".into()))
    }
}
trait SampleHost {
    fn sample_host(&mut self, reader: &Host) -> Result<()>;
}
impl SampleHost for Engine {
    fn sample_host(&mut self, reader: &Host) -> Result<()> {
        let reading = tomted::telemetry::Reading::collect(reader, self.home());
        self.accept_reading(reading, |_| reader.now())
    }
}
const CAPS: ShiftBounds = ShiftBounds {
    max_duration_secs: Some(60),
    max_launches: Some(1),
};
fn check(report: &Value, name: &str) -> Option<bool> {
    report
        .get("checks")?
        .as_array()?
        .iter()
        .find(|c| c.get("name").and_then(Value::as_str) == Some(name))?
        .get("pass")?
        .as_bool()
}

#[test]
fn linux_vm_without_zones_can_report_but_unreadable_advertised_sensors_fail_closed() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(tomted::supervisor::LAUNCHES_DIR)).unwrap();
    let proc_root = root.join("proc");
    let thermal_root = root.join("thermal");
    fs::create_dir_all(proc_root.join("sys/kernel/random")).unwrap();
    fs::write(
        proc_root.join("sys/kernel/random/boot_id"),
        "00000000-0000-4000-8000-000000000001\n",
    )
    .unwrap();
    fs::write(proc_root.join("loadavg"), "0.25 0.50 0.32 1/20 483\n").unwrap();
    fs::write(
        proc_root.join("meminfo"),
        "MemFree: 4 kB\nMemAvailable: 5000 kB\n",
    )
    .unwrap();
    let reader = LinuxReader {
        proc_root: proc_root.clone(),
        thermal_root: thermal_root.clone(),
    };
    let m = reader.metrics(root)?;
    assert!(m.zone_millicelsius.is_empty());
    assert_eq!(m.load_one, 0.25);
    assert_eq!(m.available_ram_bytes, 5000 * 1024);
    assert_eq!(
        reader.now()?.boot_id.as_str(),
        "00000000-0000-4000-8000-000000000001"
    );
    fs::create_dir_all(thermal_root.join("thermal_zone0")).unwrap();
    assert!(reader.metrics(root).is_err());
    fs::write(thermal_root.join("thermal_zone0/temp"), "92000\n").unwrap();
    let type_file = thermal_root.join("thermal_zone0/type");
    assert!(reader.metrics(root).is_err(), "missing zone type");
    fs::write(&type_file, "cpu\npackage\n").unwrap();
    assert!(reader.metrics(root).is_err(), "multiline zone type");
    fs::write(&type_file, "CPU package\n").unwrap();
    assert_eq!(
        reader
            .metrics(root)?
            .zone_millicelsius
            .get(&ThermalSensor::new(0, "CPU package")?),
        Some(&92000)
    );
    fs::write(proc_root.join("meminfo"), "MemAvailable: 123 MB").unwrap();
    assert!(reader.metrics(root).is_err());
    Ok(())
}
#[test]
fn reused_zone_index_requires_the_original_sensor_type_to_recover() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = common::fixture_repo(root);
    let mut engine = Engine::open(Config::new(root.join("home"), repo))?;
    let reader = LinuxReader {
        proc_root: root.to_owned(),
        thermal_root: root.join("thermal"),
    };
    fs::create_dir(root.join(tomted::supervisor::LAUNCHES_DIR)).unwrap();
    fs::write(root.join("loadavg"), "0.10").unwrap();
    fs::write(root.join("meminfo"), "MemAvailable: 1048576 kB").unwrap();
    let zone = reader.thermal_root.join("thermal_zone3");
    fs::create_dir_all(&zone).unwrap();
    fs::write(zone.join("type"), "cpu-package\n").unwrap();
    fs::write(zone.join("temp"), "92000").unwrap();
    let mut h = Host {
        metrics: Some(reader.metrics(root)?),
        ..Host::default()
    };
    engine.sample_host(&h)?;
    let hot = engine.store().active_cordons()?;
    assert_eq!(hot.len(), 1);
    fs::rename(&zone, root.join("removed-zone")).unwrap();
    fs::create_dir(&zone).unwrap();
    fs::write(zone.join("type"), "gpu-package\n").unwrap();
    fs::write(zone.join("temp"), "42000").unwrap();
    h.time += 70_000;
    h.metrics = Some(reader.metrics(root)?);
    engine.sample_host(&h)?;
    let still_hot = engine.store().active_cordons()?;
    assert_eq!(
        still_hot.len(),
        1,
        "replacement sensor cleared the hot CPU cordon"
    );
    assert_eq!(still_hot[0].cause, hot[0].cause);
    fs::write(zone.join("type"), "cpu-package\n").unwrap();
    h.metrics = Some(reader.metrics(root)?);
    engine.sample_host(&h)?;
    assert!(engine.store().active_cordons()?.is_empty());
    Ok(())
}
#[test]
fn recovery_of_one_sensor_cannot_clear_another_or_spend_an_attempt() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let repo = common::fixture_repo(dir.path());
    let home = dir.path().join("home");
    let mut e = Engine::open(Config::new(home.clone(), repo.clone()))?;
    let mut h = Host::default();
    let cpu = ThermalSensor::new(0, "cpu")?;
    h.metrics.as_mut().unwrap().zone_millicelsius = [
        (cpu.clone(), 42_000),
        (ThermalSensor::new(1, "gpu")?, 38_000),
    ]
    .into();
    let clean = h.metrics.clone();
    let m = h.metrics.as_mut().unwrap();
    m.zone_millicelsius.insert(cpu.clone(), 97000);
    m.available_disk_bytes = 0;
    m.available_ram_bytes = 0;
    e.sample_host(&h)?;
    assert_eq!(e.store().active_cordons()?.len(), 3);
    assert_eq!(
        check(&e.rehearse(CAPS, Ok(()), Ok(()), &h), "telemetry"),
        Some(false)
    );
    h.time += 70_000;
    h.metrics = None;
    assert!(e.sample_host(&h).is_err());
    assert_eq!(e.store().active_cordons()?.len(), 3);
    h.metrics = clean.clone();
    h.metrics.as_mut().unwrap().zone_millicelsius.remove(&cpu); // The other sensor is still cool.
    h.metrics.as_mut().unwrap().available_disk_bytes = 0;
    e.sample_host(&h)?;
    assert_eq!(
        e.store().active_cordons()?.len(),
        2,
        "a disappearing hot sensor is not a cool reading"
    );
    h.metrics = clean.clone();
    h.metrics.as_mut().unwrap().available_disk_bytes = 0;
    e.sample_host(&h)?;
    let c = e.store().active_cordons()?;
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].cause, "auto:disk");
    drop(e);
    let mut e = Engine::open(Config::new(home.clone(), repo))?;
    h.metrics = clean;
    h.boot = "boot-b";
    h.time = 1;
    e.sample_host(&h)?;
    assert_eq!(e.store().active_cordons()?.len(), 1);
    h.time += 60_000;
    e.sample_host(&h)?;
    assert!(e.store().active_cordons()?.is_empty());
    let db = Connection::open(home.join(tomted::engine::DB_FILE))?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM attempts", [], |r| r.get::<_, i64>(0))?,
        0
    );
    Ok(())
}
#[test]
fn same_boot_restart_keeps_the_sample_barrier_but_not_a_live_observation() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let repo = common::fixture_repo(dir.path());
    let home = dir.path().join("home");
    let open = || Engine::open(Config::new(home.clone(), repo.clone()));
    let mut e = open()?;
    let mut h = Host::default();
    e.sample_host(&h)?;
    e.sample_host(&h)?;
    let sample =
        |e: &Engine, h: &Host| serde_json::to_value(e.host_sample(h.now().ok().as_ref())).unwrap();
    let reading = tomted::telemetry::Reading::collect(&h, e.home());
    // At acceptance, sequence and elapsed time coincide. Restarting the allocator
    // from elapsed time alone would emit the same sequence a second time.
    h.time += 2;
    e.accept_reading(reading, |_| h.now())?;
    let before = sample(&e, &h);
    h.time -= 1;
    assert_eq!(
        sample(&e, &h)["state"],
        "Unknown",
        "now between collection and acceptance is a regression"
    );
    h.time += 1;
    drop(e);
    let mut e = open()?;
    assert_eq!(sample(&e, &h)["state"], "Unknown");
    h.time -= 1;
    e.sample_host(&h)?;
    assert_eq!(sample(&e, &h)["state"], "Unknown");
    h.time += 1;
    e.sample_host(&h)?;
    let after = sample(&e, &h);
    assert!(after["sample_seq"].as_u64().unwrap() > before["sample_seq"].as_u64().unwrap());
    Ok(())
}
#[test]
fn infra_cooldown_does_not_release_an_unconfirmed_scope_or_replay_a_consumed_fault() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let repo = common::fixture_repo(dir.path());
    let home = dir.path().join("home");
    let mut e = Engine::open(Config::new(home.clone(), repo))?;
    let db = Connection::open(home.join(tomted::engine::DB_FILE))?;
    for (id, state) in [
        ("lost", "Failed(ReapUnconfirmed)"),
        ("1", "Failed(Crash)"),
        ("2", "Failed(SetupTimeout)"),
        ("3", "Failed(IsolationUnsupported)"),
        ("4", "Completed"), // The success before the poll must not hide the completed streak.
    ] {
        db.execute("INSERT INTO launches(launch_id,attempt_id,generation,scope_unit,manifest,state,terminal,created_at) VALUES(?1,'attempt',1,?1,'[]','Preparing',0,0)",[id])?;
        db.execute(
            "UPDATE launches SET state=?2,terminal=1 WHERE launch_id=?1",
            rusqlite::params![id, state],
        )?;
    }
    assert!(
        e.store()
            .active_cordons()?
            .iter()
            .any(|cause| cause.cause == "auto:infra" && cause.state == "pending")
    );
    let mut h = Host::default();
    e.sample_host(&h)?;
    assert_eq!(e.store().active_cordons()?.len(), 2);
    h.time += 60_000;
    e.sample_host(&h)?;
    let causes = e.store().active_cordons()?;
    assert_eq!(causes.len(), 1);
    assert_eq!(causes[0].state, "awaiting_reap");
    assert_eq!(
        check(&e.rehearse(CAPS, Ok(()), Ok(()), &h), "hazards"),
        Some(false)
    );
    db.execute("INSERT INTO terminal_scope_absences VALUES('lost')", [])?;
    e.sample_host(&h)?;
    assert!(e.store().active_cordons()?.is_empty());
    assert_eq!(e.rehearse(CAPS, Ok(()), Ok(()), &h)["pass"], true);
    Ok(())
}
#[test]
fn rehearsal_checks_authority_not_acknowledgement_or_index_presence() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let repo = common::fixture_repo(dir.path());
    let home = dir.path().join("home");
    let mut e = Engine::open(Config::new(home.clone(), repo.clone()))?;
    let db = Connection::open(home.join(tomted::engine::DB_FILE))?;
    let git = Git::open(&repo)?;
    let mut h = Host::default();
    e.sample_host(&h)?;
    let add = |id: &str, deps: Vec<String>| -> Result<()> {
        let oid = task::write_op_commit(
            &git,
            &TaskOp::Create {
                task_id: id.into(),
                title: id.into(),
                body: String::new(),
                acceptance: vec![],
                policy: Default::default(),
                deps,
            },
            None,
        )?;
        git.create_ref(&task::task_ref(id)?, &oid, "test")
    };
    add("leaf", vec![])?;
    let run = |e: &Engine, h: &Host| e.rehearse(CAPS, Ok(()), Ok(()), h);
    assert_eq!(check(&run(&e, &h), "dag"), Some(false));
    e.reindex()?;
    let cursor = e.store().shift_snapshot(|_| Ok(()))?;
    let refs = git.list_refs(task::TASK_PREFIX)?;
    assert_eq!(run(&e, &h)["pass"], true);
    assert_eq!(e.store().shift_snapshot(|_| Ok(()))?, cursor);
    assert_eq!(git.list_refs(task::TASK_PREFIX)?, refs);
    for bounds in [
        ShiftBounds {
            max_launches: None,
            ..CAPS
        },
        ShiftBounds {
            max_duration_secs: Some(0),
            ..CAPS
        },
    ] {
        assert_eq!(
            check(&e.rehearse(bounds, Ok(()), Ok(()), &h), "policy"),
            Some(false)
        );
    }
    h.time += 15_001;
    assert_eq!(check(&run(&e, &h), "telemetry"), Some(false));
    h.boot = "new-boot";
    assert_eq!(check(&run(&e, &h), "telemetry"), Some(false));
    e.sample_host(&h)?;
    db.execute("UPDATE task_deps SET depends_on='[\"leaf\"]'", [])?;
    assert_eq!(check(&run(&e, &h), "dag"), Some(false));
    add("cycle", vec!["cycle".into()])?;
    e.reindex()?;
    let cycle = run(&e, &h);
    assert_eq!(check(&cycle, "dag"), Some(false));
    assert!(cycle.to_string().contains("Cycle"));
    db.execute("INSERT INTO incidents(incident_id,kind,severity,entity,generation,status) VALUES('i','reap_unconfirmed','critical','l',1,'open')",[])?;
    e.shift_command(ShiftCommand::Acknowledge {
        incident: "i".into(),
        note: "investigating".into(),
    })?;
    assert_eq!(check(&run(&e, &h), "hazards"), Some(false));
    e.sample_host(&h)?;
    assert_eq!(check(&run(&e, &h), "cordons"), Some(false));
    assert!(
        e.shift_command(ShiftCommand::ClearCordon {
            host: "local".into(),
            capability: "all".into(),
            cause: "auto:reap:1:l".into()
        })
        .is_err()
    );
    h.time += 100_000;
    e.sample_host(&h)?;
    assert_eq!(e.store().active_cordons()?.len(), 1);
    db.execute("INSERT INTO intents(op_id,serial_key,target,state,terminal,created_at) VALUES('pending','ref','{}','OutcomeUnknown',0,1)",[])?;
    assert!(
        run(&e, &h)
            .to_string()
            .contains("OutcomeUnknown records: 1")
    );
    Ok(())
}
