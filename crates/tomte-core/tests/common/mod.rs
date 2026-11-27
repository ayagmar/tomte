//! Fixtures shared by the tomte-core integration tests. Pure values only.
// Each test crate uses a subset; helpers sit outside #[test] fns.
#![allow(dead_code, clippy::unwrap_used)]

use proptest::test_runner::Config;
use tomte_core::change::CandidateEvaluated;
use tomte_core::ids::OpId;
use tomte_core::ids::{BranchName, Oid, PrNumber, RefName, RefValue, Remote, Repo};
use tomte_core::intent::{Intent, IntentTarget};

/// Deterministic: proptest runs without its `std` feature, so the seed is fixed
/// and nothing is persisted or read from the environment.
pub fn config() -> Config {
    Config {
        cases: 512,
        ..Config::default()
    }
}

/// A distinct SHA-1-length oid per byte.
pub fn oid(n: u8) -> Oid {
    Oid::parse(&format!("{n:02x}").repeat(20)).unwrap()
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
        ref_name: RefName::new("refs/tomte/tasks/tm-01"),
        expected_old: at(OID0),
        expected_new: oid(OID1),
    }
}

pub const CANDIDATE: u8 = 0xc0;
pub const REMOTE_OLD: u8 = 0xb0;

pub fn push_target() -> IntentTarget {
    IntentTarget::RemotePush {
        remote: Remote::new("origin"),
        branch: BranchName::new("tomte/tm-01"),
        expected_remote_old: at(REMOTE_OLD),
        candidate: oid(CANDIDATE),
    }
}

pub fn pr_target() -> IntentTarget {
    IntentTarget::PrCreate {
        repo: Repo::new("owner/fixture"),
        head_branch: BranchName::new("tomte/tm-01"),
        base_branch: BranchName::new("main"),
        candidate: oid(CANDIDATE),
    }
}

pub fn intent(op: &str, target: IntentTarget) -> Intent {
    Intent::new(OpId::new(op), target, None)
}

pub const PR: PrNumber = PrNumber(7);

pub fn candidate() -> CandidateEvaluated {
    CandidateEvaluated {
        repo: Repo::new("owner/fixture"),
        pr_number: PR,
        pr_head_oid: oid(CANDIDATE),
        tree_oid: oid(0xd0),
        target_base_oid: oid(0xa0),
        metadata_hash: "m1".to_owned(),
    }
}
