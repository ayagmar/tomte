//! Data minimization rules (ADR-0001 §5): redaction, the structured-text
//! guard, the excerpt and raw caps with their gap markers, and the storage
//! pressure rule.

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod common;

use common::config;
use proptest::prelude::*;
use tomte_core::record::{
    EXCERPT_CAP_PER_LAUNCH, EXCERPT_CAP_PER_PROJECT, Gap, GapReason, Plan, Pressure,
    RAW_CAP_PER_LAUNCH, RawContent, RawRecording, STRUCTURED_TEXT_MAX, StorageLimits, assess,
    check_structured_text, plan_excerpt, plan_raw, redact,
};

const GITHUB: &str = "ghp_R4nd0mT0k3nValue0123456789abcdef";
const ANTHROPIC: &str = "sk-ant-api03-AbCdEfGhIjKlMnOpQrStUvWxYz012345";
const AWS_KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
const JWT: &str =
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
const OPAQUE: &str = "hunter2-correct-horse";

/// Each realistic leak shape a Launch's stderr could carry: the secret text
/// is gone and a marker stands in its place.
#[test]
fn redacts_every_supported_secret_shape() {
    let cases: &[(String, &str)] = &[
        (format!("cloning with {GITHUB} now"), GITHUB),
        (format!("ANTHROPIC_API_KEY={ANTHROPIC}"), ANTHROPIC),
        (format!("export AWS_ACCESS_KEY_ID={AWS_KEY_ID}"), AWS_KEY_ID),
        (format!("token ({AWS_KEY_ID})"), AWS_KEY_ID),
        (format!("got {JWT}."), JWT),
        (format!("Authorization: Bearer {OPAQUE}"), OPAQUE),
        (format!("authorization: token {OPAQUE}"), OPAQUE),
        (format!("curl -H 'Bearer {OPAQUE}'"), OPAQUE),
        (format!("password: {OPAQUE}"), OPAQUE),
        (format!("DB_PASSWORD=\"{OPAQUE}\""), OPAQUE),
        (format!("{{\"client_secret\": \"{OPAQUE}\"}}"), OPAQUE),
        (format!("apiKey = {OPAQUE}"), OPAQUE),
        (format!("--token={OPAQUE}"), OPAQUE),
        (
            format!("fetch https://x-access-token:{OPAQUE}@github.com/o/r.git"),
            OPAQUE,
        ),
        (
            "GET https://bucket.s3.amazonaws.com/k?X-Amz-Credential=AKID%2F20261129&X-Amz-Signature=deadbeefcafe".into(),
            "deadbeefcafe",
        ),
        (
            "blob https://acct.blob.core.windows.net/c/b?sv=2024&sig=AbC%2Bsecret%3D".into(),
            "AbC%2Bsecret",
        ),
        (
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----\ndone".into(),
            "b3BlbnNzaC1rZXktdjEAAAAA",
        ),
        (
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEtruncated-no-footer".into(),
            "MIIEtruncated",
        ),
    ];
    for (text, secret) in cases {
        let out = redact(text);
        assert!(
            !out.text.contains(secret),
            "{text:?} leaked {secret:?}: {:?}",
            out.text
        );
        assert!(out.redactions >= 1, "{text:?}");
        assert!(out.text.contains("[REDACTED:"), "{text:?}: {:?}", out.text);
    }
    let pem = redact(
        "a\n-----BEGIN OPENSSH PRIVATE KEY-----\nxyz\n-----END OPENSSH PRIVATE KEY-----\ndone",
    );
    assert_eq!(pem.text, "a\n[REDACTED:private-key]\ndone");
}

/// Over-redaction hides the diagnostics an owner needs: ordinary build
/// output, Git ids and unsigned URLs pass through unchanged.
#[test]
fn leaves_ordinary_output_alone() {
    for text in [
        "error[E0308]: mismatched types at src/main.rs:12:5",
        "max_tokens=4096 author: Alice tokens: 12",
        "refs/tomte/tasks/tm-0123456789abcdef at 5f1c2a9d0e8b7c6a5f4e3d2c1b0a998877665544",
        "see https://example.com/docs?page=2&lang=en#intro",
        "ssh://git@github.com/owner/repo.git",
        "pip install scikit-learn; uses sk-learn",
        "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
        "Bearer of bad news",
        "",
    ] {
        let out = redact(text);
        assert_eq!(out.text, text);
        assert_eq!(out.redactions, 0, "{text:?}");
    }
}

#[test]
fn structured_text_refuses_raw_content() {
    assert_eq!(
        check_structured_text("refs/tomte/tasks/tm-0123456789abcdef"),
        Ok(())
    );
    assert_eq!(check_structured_text("checked by hand\n\tok"), Ok(()));
    let long = "a".repeat(STRUCTURED_TEXT_MAX + 1);
    assert_eq!(check_structured_text(&long), Err(RawContent::TooLong));
    assert_eq!(
        check_structured_text("\u{1b}[31mred\u{1b}[0m"),
        Err(RawContent::TerminalControl)
    );
    assert_eq!(
        check_structured_text("a\rb"),
        Err(RawContent::TerminalControl)
    );
    assert_eq!(
        check_structured_text("--- a/src/x.rs\n+++ b/src/x.rs"),
        Err(RawContent::Diff)
    );
    assert_eq!(
        check_structured_text(&format!("https://u:{OPAQUE}@host/r")),
        Err(RawContent::Secret)
    );
}

fn gap(reason: GapReason, dropped_bytes: u64) -> Option<Gap> {
    Some(Gap {
        reason,
        dropped_bytes,
    })
}

/// The cap is exact: 64 KiB fit, the next byte is a gap, and a full Launch
/// keeps nothing but still reports what it dropped.
#[test]
fn excerpt_cap_is_exact_with_explicit_gaps() {
    let cap = usize::try_from(EXCERPT_CAP_PER_LAUNCH).unwrap();
    let full = "x".repeat(cap);
    assert_eq!(
        plan_excerpt(&full, 0, 0),
        Plan {
            keep: cap,
            gap: None
        }
    );
    let over = "x".repeat(cap + 1);
    assert_eq!(
        plan_excerpt(&over, 0, 0),
        Plan {
            keep: cap,
            gap: gap(GapReason::LaunchCap, 1)
        }
    );
    assert_eq!(
        plan_excerpt("abc", EXCERPT_CAP_PER_LAUNCH, 0),
        Plan {
            keep: 0,
            gap: gap(GapReason::LaunchCap, 3)
        }
    );
    // A multi-byte character straddling the cap is dropped whole.
    let straddle = format!("{}é", "x".repeat(cap - 1));
    assert_eq!(
        plan_excerpt(&straddle, 0, 0),
        Plan {
            keep: cap - 1,
            gap: gap(GapReason::LaunchCap, 2)
        }
    );
    // The project cap binds when it leaves less room than the Launch's.
    assert_eq!(
        plan_excerpt("abcd", 0, EXCERPT_CAP_PER_PROJECT - 1),
        Plan {
            keep: 1,
            gap: gap(GapReason::ProjectCap, 3)
        }
    );
}

#[test]
fn raw_recording_is_off_unless_enabled() {
    assert_eq!(RawRecording::default(), RawRecording::Disabled);
    assert_eq!(
        plan_raw(RawRecording::default(), 10, 0),
        Plan {
            keep: 0,
            gap: gap(GapReason::RawDisabled, 10)
        }
    );
    assert_eq!(
        plan_raw(RawRecording::Enabled, 10, 0),
        Plan {
            keep: 10,
            gap: None
        }
    );
    assert_eq!(
        plan_raw(RawRecording::Enabled, 10, RAW_CAP_PER_LAUNCH - 4),
        Plan {
            keep: 4,
            gap: gap(GapReason::LaunchCap, 6)
        }
    );
}

#[test]
fn storage_pressure_prefers_low_disk() {
    let limits = StorageLimits::default();
    let mib = 1024 * 1024;
    assert_eq!(assess(limits, 0, 1024 * mib), Pressure::Normal);
    assert_eq!(assess(limits, 64 * mib, 512 * mib), Pressure::Normal);
    assert_eq!(
        assess(limits, 64 * mib + 1, 512 * mib),
        Pressure::WalOverTarget
    );
    assert_eq!(assess(limits, 0, 512 * mib - 1), Pressure::DiskLow);
    assert_eq!(assess(limits, 128 * mib, 0), Pressure::DiskLow);
}

/// Fragments a log line is built from: secrets, near misses and separators.
fn fragment() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        GITHUB,
        ANTHROPIC,
        AWS_KEY_ID,
        JWT,
        "password=",
        "password",
        "Authorization:",
        "Bearer",
        "token",
        ":",
        "=",
        OPAQUE,
        "https://u:pw@h/p?sig=abc",
        "https://h/p?page=1",
        "[REDACTED:",
        "]",
        "max_tokens=5",
        "sk-",
        "ghp_",
        "é",
        " ",
        "\n",
        "\"",
        "'",
        ",",
        "x",
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----END RSA PRIVATE KEY-----",
    ])
}

proptest! {
    #![proptest_config(config())]

    /// Redaction is a fixed point (a sanitized excerpt never changes when
    /// sanitized again, so the guard on stored text is stable), and no
    /// planted token survives in any surrounding text.
    #[test]
    fn redaction_is_idempotent_and_removes_tokens(parts in prop::collection::vec(fragment(), 0..24)) {
        let text: String = parts.concat();
        let once = redact(&text);
        let twice = redact(&once.text);
        prop_assert_eq!(&twice.text, &once.text, "input {:?}", text);
        prop_assert_eq!(twice.redactions, 0);
        for secret in [GITHUB, ANTHROPIC, JWT] {
            let alone = format!(" {secret} ");
            if text.contains(&alone) {
                prop_assert!(!once.text.contains(&alone), "{:?} -> {:?}", text, once.text);
            }
        }
    }

    /// Over any sequence of excerpts into one Launch: kept + dropped equals
    /// what was offered, the total kept never passes the cap and reaches it
    /// exactly when enough was offered, and nothing is kept after a gap.
    #[test]
    fn excerpt_budget_accounts_for_every_byte(lens in prop::collection::vec(0usize..20_000, 0..16)) {
        let mut used = 0u64;
        let mut offered = 0u64;
        let mut capped = false;
        for len in lens {
            let text = "y".repeat(len);
            let plan = plan_excerpt(&text, used, used);
            let dropped = plan.gap.map_or(0, |g| g.dropped_bytes);
            prop_assert_eq!(plan.keep as u64 + dropped, len as u64);
            if capped {
                prop_assert_eq!(plan.keep, 0);
            }
            if let Some(g) = plan.gap {
                prop_assert_eq!(g.reason, GapReason::LaunchCap);
                capped = true;
            }
            used += plan.keep as u64;
            offered += len as u64;
            prop_assert!(used <= EXCERPT_CAP_PER_LAUNCH);
        }
        prop_assert_eq!(used, offered.min(EXCERPT_CAP_PER_LAUNCH));
    }
}
