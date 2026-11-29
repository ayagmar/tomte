//! S1-06 data minimization against the engine on disposable Git fixtures:
//! the three recording classes, replay capsules, and the storage guard.

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use tomte_core::ids::{BranchName, LaunchId, Oid, OpId, RefValue, Remote, Repo};
use tomte_core::intent::{Intent, IntentTarget};
use tomte_core::record::{
    EXCERPT_CAP_PER_LAUNCH, GapReason, RAW_CAP_PER_LAUNCH, RawKind, RawRecording,
};
use tomted::capsule::{Capsule, Subject};
use tomted::store::{GapClass, Store};
use tomted::{Config, Engine, Error, NewTask};

const TOKEN: &str = "ghp_S3cr3tT0k3nThatMustNeverBeStored00";
const PROMPT: &str = "SYSTEM: you are a builder. USER: refactor the parser";

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let fixture = Self { _dir: dir, root };
        fixture.init_repo("repo");
        fixture
    }

    fn init_repo(&self, name: &str) -> PathBuf {
        let repo = self.root.join(name);
        let out = Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .env("HOME", &self.root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        repo
    }

    fn config(&self) -> Config {
        self.config_at("state", "repo")
    }

    fn config_at(&self, home: &str, repo: &str) -> Config {
        Config::new(self.root.join(home), self.root.join(repo))
    }

    fn open(&self) -> Engine {
        Engine::open(self.config()).unwrap()
    }
}

fn task(title: &str) -> NewTask {
    NewTask {
        title: title.into(),
        body: String::new(),
        acceptance: vec![],
        deps: vec![],
    }
}

/// Every byte Tomte wrote to the state home, database and WAL included.
fn home_bytes(home: &Path) -> Vec<u8> {
    let mut all = Vec::new();
    for entry in fs::read_dir(home).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            all.extend(fs::read(path).unwrap());
        }
    }
    all
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

/// The realistic leak: a Launch prints a token to stderr and the excerpt
/// path stores it. After redaction the token is in no state file, and the
/// stored text still says where it was.
#[test]
fn excerpts_are_redacted_before_they_reach_disk() {
    let fx = Fixture::new();
    let launch = LaunchId::new("launch-a");
    let mut engine = fx.open();
    let recorded = engine
        .record_excerpt(
            &launch,
            &format!("error: push failed with GITHUB_TOKEN={TOKEN}\n"),
        )
        .unwrap();
    assert_eq!(recorded.seq, Some(1));
    assert_eq!(recorded.gap, None);
    let stored = engine.excerpts(&launch).unwrap();
    assert_eq!(
        stored[0].text,
        "error: push failed with GITHUB_TOKEN=[REDACTED:secret]\n"
    );
    assert_eq!(stored[0].redactions, 1);
    drop(engine);
    assert!(!contains(&home_bytes(&fx.root.join("state")), TOKEN));
}

/// The cap is 64 KiB per Launch exactly, counted in stored bytes; what
/// does not fit is one coalesced gap marker, never a silent drop, and
/// another Launch keeps its own budget.
#[test]
fn excerpt_cap_is_exact_per_launch_with_gap_markers() {
    let fx = Fixture::new();
    let a = LaunchId::new("launch-a");
    let b = LaunchId::new("launch-b");
    let mut engine = fx.open();
    let chunk = "x".repeat(10_000);
    let mut kept = 0;
    for _ in 0..7 {
        kept += engine.record_excerpt(&a, &chunk).unwrap().kept_bytes;
    }
    let late = engine.record_excerpt(&a, "late line").unwrap();
    assert_eq!(late.seq, None);
    assert_eq!(kept as u64, EXCERPT_CAP_PER_LAUNCH);
    let stored: usize = engine
        .excerpts(&a)
        .unwrap()
        .iter()
        .map(|e| e.text.len())
        .sum();
    assert_eq!(stored as u64, EXCERPT_CAP_PER_LAUNCH);

    let gaps = engine.gaps(&a).unwrap();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    let gap = &gaps[0];
    assert_eq!(
        (gap.class, gap.reason),
        (GapClass::Excerpt, GapReason::LaunchCap)
    );
    // 70 000 offered, 65 536 kept: 4 464 from the truncated seventh chunk
    // (stored as seq 7) plus the late line.
    assert_eq!(gap.dropped_bytes, 70_000 - EXCERPT_CAP_PER_LAUNCH + 9);
    assert_eq!(gap.dropped_chunks, 2);
    assert_eq!(gap.after_seq, 7);

    assert_eq!(engine.record_excerpt(&b, "fresh").unwrap().seq, Some(1));
    assert!(engine.gaps(&b).unwrap().is_empty());
}

/// Raw prompts are off by default: a prompt full of secrets leaves only a
/// gap marker saying how much was not recorded.
#[test]
fn raw_recording_is_disabled_by_default() {
    let fx = Fixture::new();
    let launch = LaunchId::new("launch-a");
    assert_eq!(fx.config().raw_recording, RawRecording::Disabled);
    let mut engine = fx.open();
    let prompt = format!("{PROMPT} using {TOKEN}");
    let recorded = engine
        .record_raw(&launch, RawKind::Prompt, prompt.as_bytes())
        .unwrap();
    assert_eq!(recorded.seq, None);
    assert_eq!(recorded.kept_bytes, 0);
    assert!(engine.raw_records(&launch).unwrap().is_empty());
    engine
        .record_raw(&launch, RawKind::Pty, b"\x1b[31mred\x1b[0m")
        .unwrap();
    let gaps = engine.gaps(&launch).unwrap();
    assert_eq!(gaps.len(), 1);
    assert_eq!(
        (gaps[0].class, gaps[0].reason),
        (GapClass::Raw, GapReason::RawDisabled)
    );
    assert_eq!(gaps[0].dropped_bytes, prompt.len() as u64 + 12);
    drop(engine);
    let bytes = home_bytes(&fx.root.join("state"));
    assert!(!contains(&bytes, PROMPT));
    assert!(!contains(&bytes, TOKEN));
}

/// Opted in, raw records are stored as given up to 10 MiB per Launch, and
/// the remainder is a gap.
#[test]
fn enabled_raw_recording_is_capped_with_a_gap() {
    let fx = Fixture::new();
    let launch = LaunchId::new("launch-a");
    let mut config = fx.config();
    config.raw_recording = RawRecording::Enabled;
    let mut engine = Engine::open(config).unwrap();
    let first = engine
        .record_raw(&launch, RawKind::Prompt, PROMPT.as_bytes())
        .unwrap();
    assert_eq!(first.seq, Some(1));
    let big = vec![b'p'; usize::try_from(RAW_CAP_PER_LAUNCH).unwrap() - PROMPT.len() - 3];
    engine.record_raw(&launch, RawKind::Pty, &big).unwrap();
    let last = engine
        .record_raw(&launch, RawKind::Pty, b"0123456789")
        .unwrap();
    assert_eq!((last.seq, last.kept_bytes), (Some(3), 3));
    let records = engine.raw_records(&launch).unwrap();
    assert_eq!(records[0].data, PROMPT.as_bytes());
    assert_eq!(records[2].data, b"012");
    let gaps = engine.gaps(&launch).unwrap();
    assert_eq!(
        (gaps[0].reason, gaps[0].dropped_bytes, gaps[0].after_seq),
        (GapReason::LaunchCap, 7, 3)
    );
}

/// Class 1 refuses raw content at the store, below the types: a remote
/// URL carrying a token is not journaled, and nothing is written for it.
#[test]
fn structured_journal_refuses_secrets_in_free_text_fields() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("t.db")).unwrap();
    let op = OpId::new("op-leak");
    let intent = Intent::new(
        op.clone(),
        IntentTarget::RemotePush {
            remote: Remote::new(format!("https://x-access-token:{TOKEN}@github.com/o/r.git")),
            repo: Repo::new("o/r"),
            branch: BranchName::new("tm/feature"),
            expected_remote_old: RefValue::Absent,
            candidate: Oid::parse(&"a".repeat(40)).unwrap(),
        },
        None,
    );
    let refused = store.journal(intent, &[], 1);
    assert!(
        matches!(refused, Err(Error::RawContent { .. })),
        "{refused:?}"
    );
    assert!(store.intent(&op).unwrap().is_none());
    drop(store);
    assert!(!contains(&home_bytes(dir.path()), TOKEN));
}

/// A capsule is deterministic (sealing the same facts twice yields the same
/// bytes and row), validates on read, and refuses edited or re-encoded
/// documents. Tampering is the realistic failure: a capsule whose state no
/// longer matches its events would mislead a replay.
#[test]
fn intent_capsule_is_deterministic_and_validated() {
    let fx = Fixture::new();
    let mut engine = fx.open();
    let added = engine.add_task(task("first")).unwrap();
    let op = added.intent.op_id().clone();
    let first = engine.seal_capsule(&Subject::intent(&op)).unwrap();
    let again = engine.seal_capsule(&Subject::intent(&op)).unwrap();
    assert_eq!((first.id, &first.json), (again.id, &again.json));
    assert_eq!(engine.capsule(first.id).unwrap(), first);

    let capsule = &first.capsule;
    assert_eq!(capsule.schema_version, 1);
    assert_eq!(capsule.intents.len(), 1);
    assert_eq!(capsule.intents[0].state, "ObservedApplied");
    assert_eq!(capsule.intents[0].events.len(), 2);
    assert!(!first.json.contains('\n'));
    assert_eq!(Capsule::from_json(&first.json).unwrap(), *capsule);

    let tampered = first
        .json
        .replace("\"ObservedApplied\"", "\"ObservedNotApplied\"");
    assert!(matches!(
        Capsule::from_json(&tampered),
        Err(Error::Capsule(_))
    ));
    let pretty = serde_json::to_string_pretty(capsule).unwrap();
    assert!(matches!(
        Capsule::from_json(&pretty),
        Err(Error::Capsule(_))
    ));
    let future = first
        .json
        .replacen("\"schema_version\":1", "\"schema_version\":2", 1);
    assert!(matches!(
        Capsule::from_json(&future),
        Err(Error::Capsule(_))
    ));
    let extra = first.json.replacen('{', "{\"prompt\":\"hi\",", 1);
    assert!(Capsule::from_json(&extra).is_err());
}

/// Capsules, excerpts and gap markers live in the state database, so a
/// backup restored into an empty fixture serves the same capsule bytes and
/// the excerpts it references.
#[test]
fn capsules_and_recordings_survive_backup_and_restore() {
    let fx = Fixture::new();
    let launch = LaunchId::new("launch-a");
    let mut engine = fx.open();
    let added = engine.add_task(task("first")).unwrap();
    engine
        .record_excerpt(&launch, "warning: unused import")
        .unwrap();
    engine
        .record_raw(&launch, RawKind::Prompt, PROMPT.as_bytes())
        .unwrap();
    let intent_capsule = engine
        .seal_capsule(&Subject::intent(added.intent.op_id()))
        .unwrap();
    let launch_capsule = engine.seal_capsule(&Subject::launch(&launch)).unwrap();
    assert_eq!(launch_capsule.capsule.excerpts.len(), 1);
    assert_eq!(launch_capsule.capsule.gaps.len(), 1);
    assert!(!launch_capsule.json.contains("unused import"));
    let backup = fx.root.join("backup");
    engine.backup(&backup).unwrap();
    drop(engine);

    fx.init_repo("repo2");
    let (restored, _) = Engine::restore(fx.config_at("state2", "repo2"), &backup).unwrap();
    for sealed in [&intent_capsule, &launch_capsule] {
        assert_eq!(restored.capsule(sealed.id).unwrap().json, sealed.json);
    }
    assert_eq!(
        restored.excerpts(&launch).unwrap()[0].text,
        "warning: unused import"
    );
    assert_eq!(
        restored.gaps(&launch).unwrap()[0].reason,
        GapReason::RawDisabled
    );
}

/// Below the free-space floor a ref mutation is refused before any Git
/// object or journal row is written, a capsule is not sealed, and an
/// excerpt becomes a `disk_pressure` gap rather than vanishing.
#[test]
fn disk_pressure_refuses_mutations_and_marks_recordings() {
    let fx = Fixture::new();
    let launch = LaunchId::new("launch-a");
    let mut config = fx.config();
    config.storage.free_floor_bytes = u64::MAX;
    let mut engine = Engine::open(config).unwrap();
    let refused = engine.add_task(task("first"));
    assert!(
        matches!(refused, Err(Error::DiskPressure { .. })),
        "{refused:?}"
    );
    let refs = Command::new("git")
        .args(["for-each-ref", "refs/tomte/"])
        .current_dir(fx.root.join("repo"))
        .output()
        .unwrap();
    assert!(refs.stdout.is_empty());
    assert!(matches!(
        engine.seal_capsule(&Subject::launch(&launch)),
        Err(Error::DiskPressure { .. })
    ));
    let recorded = engine.record_excerpt(&launch, "build output").unwrap();
    assert_eq!(recorded.seq, None);
    let gaps = engine.gaps(&launch).unwrap();
    assert_eq!(
        (gaps[0].reason, gaps[0].dropped_bytes),
        (GapReason::DiskPressure, 12)
    );
}

/// Without the guard the WAL grows with every write until SQLite's own
/// 1000-page autocheckpoint; with it, crossing the target checkpoints and
/// the next write truncates the WAL back to the target.
#[test]
fn wal_guard_keeps_the_wal_near_its_target() {
    let wal_after = |target: Option<u64>| {
        let fx = Fixture::new();
        let mut config = fx.config();
        if let Some(target) = target {
            config.storage.wal_target_bytes = target;
        }
        let mut engine = Engine::open(config).unwrap();
        let line = "y".repeat(300);
        for i in 0..150 {
            engine
                .record_excerpt(&LaunchId::new(format!("launch-{}", i % 3)), &line)
                .unwrap();
        }
        engine.storage_status().unwrap().wal_bytes
    };
    let unguarded = wal_after(None);
    let guarded = wal_after(Some(64 * 1024));
    assert!(unguarded > 512 * 1024, "control WAL only {unguarded} bytes");
    assert!(guarded <= 128 * 1024, "guarded WAL {guarded} bytes");
}
