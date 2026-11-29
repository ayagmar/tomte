//! Fixtures shared by the tomte-core integration tests. Pure values only.
// Each test crate uses a subset; helpers sit outside #[test] fns.
#![allow(dead_code, clippy::unwrap_used)]

use proptest::test_runner::Config;
use tomte_core::change::CandidateEvaluated;
use tomte_core::ids::{BranchName, Oid, OpId, PrNumber, ProbeSeq, RefName, RefValue, Remote, Repo};
use tomte_core::intent::{
    Intent, IntentEvent, IntentRefusal, IntentTarget, Observation, SuccessEvidence,
};

/// Deterministic: proptest runs without its `std` feature, so the seed is fixed
/// and nothing is persisted or read from the environment.
pub fn config() -> Config {
    Config {
        cases: 512,
        ..Config::default()
    }
}

/// A distinct SHA-1-length oid per byte. The leading `f` keeps every fixture
/// clear of the all-zero deletion sentinel, which `Oid::parse` refuses.
pub fn oid(n: u8) -> Oid {
    Oid::parse(&format!("f{n:02x}{}", "0".repeat(37))).unwrap()
}

pub fn at(n: u8) -> RefValue {
    RefValue::At(oid(n))
}

/// The TLA model's constants: Oid0 (expected old), Oid1 (expected new), OidExt.
pub const OID0: u8 = 0;
pub const OID1: u8 = 1;
pub const OID_EXT: u8 = 0xee;

pub fn git_ref_target() -> IntentTarget {
    IntentTarget::GitRef {
        ref_name: RefName::new("refs/tomte/tasks/tm-01").unwrap(),
        expected_old: at(OID0),
        expected_new: oid(OID1),
    }
}

pub const CANDIDATE: u8 = 0xc0;
pub const REMOTE_OLD: u8 = 0xb0;

pub fn push_target() -> IntentTarget {
    IntentTarget::RemotePush {
        remote: Remote::new("origin").unwrap(),
        repo: Repo::new("owner/fixture").unwrap(),
        branch: BranchName::new("tomte/tm-01").unwrap(),
        expected_remote_old: at(REMOTE_OLD),
        candidate: oid(CANDIDATE),
    }
}

pub fn pr_target() -> IntentTarget {
    IntentTarget::PrCreate {
        repo: Repo::new("owner/fixture").unwrap(),
        head_branch: BranchName::new("tomte/tm-01").unwrap(),
        base_branch: BranchName::new("main").unwrap(),
        candidate: oid(CANDIDATE),
    }
}

/// The forge's answer creating `pr` from the fixture's branch with `head`.
pub fn pr_created(pr: PrNumber, head: Oid) -> SuccessEvidence {
    SuccessEvidence::PrCreated {
        pr,
        repo: Repo::new("owner/fixture").unwrap(),
        head_branch: BranchName::new("tomte/tm-01").unwrap(),
        base_branch: BranchName::new("main").unwrap(),
        head,
    }
}

pub fn intent(op: &str, target: IntentTarget) -> Intent {
    Intent::new(OpId::new(op).unwrap(), target, None)
}

pub const PR: PrNumber = PrNumber(7);

pub fn candidate() -> CandidateEvaluated {
    CandidateEvaluated {
        repo: Repo::new("owner/fixture").unwrap(),
        pr_number: PR,
        pr_head_oid: oid(CANDIDATE),
        tree_oid: oid(0xd0),
        target_ref: tomte_core::ids::RefName::new("refs/heads/main").unwrap(),
        target_base_oid: oid(0xa0),
        metadata_hash: "m1".to_owned(),
    }
}

/// Takes the next probe and commits it, as the reconciler does.
pub fn observe(i: &Intent, observation: Observation) -> Result<Intent, IntentRefusal> {
    let probe = ProbeSeq(i.last_probe().0 + 1);
    i.apply(&IntentEvent::ObservationTaken { probe, observation })?
        .apply(&IntentEvent::ObservationCommitted)
}

/// The candidate every fixture binds: pushed, PR head and evaluated.
pub fn prepared() -> tomte_core::attempt::PreparedCandidate {
    tomte_core::attempt::PreparedCandidate {
        candidate: oid(CANDIDATE),
        branch: BranchName::new("tomte/tm-01").unwrap(),
        repo: Repo::new("owner/fixture").unwrap(),
        pr: PR,
    }
}
