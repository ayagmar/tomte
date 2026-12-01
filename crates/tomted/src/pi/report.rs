//! The reviewer report: one fenced [`REPORT_FENCE`] JSON block inside the
//! report file, read into a typed [`ReviewReport`]. Prose around the block
//! carries no authority, and any defect yields [`ReviewVerdict::Unknown`]
//! with a typed [`ReportDefect`] and no findings: a malformed report never
//! passes and never fails a change on its own text.
//!
//! The result is the reviewer's claim, not evidence:
//! `tomte_core::evidence::ReviewObservation::compile` decides whether the
//! sender's verdict counts. Finding summaries are untrusted diagnostic text
//! (bounded, control characters refused) to be passed on only as labeled,
//! sanitized excerpts.

use serde::Deserialize;
use tomte_core::evidence::ReviewVerdict;

/// The info string of the fenced block.
pub const REPORT_FENCE: &str = "tomte-review";
/// Largest report read.
pub const MAX_REPORT_BYTES: usize = 256 * 1024;
/// Most findings accepted.
pub const MAX_FINDINGS: usize = 64;
/// Longest finding summary, in characters.
const MAX_SUMMARY_CHARS: usize = 500;
/// Longest finding path, in bytes.
const MAX_PATH_BYTES: usize = 256;

/// What a reviewer brief tells the reviewer about the report.
pub const REPORT_INSTRUCTIONS: &str = r#"## Report format

End the report with exactly one fenced block tagged `tomte-review` holding
one JSON object, and no other block with that tag:

```tomte-review
{"version": 1, "verdict": "findings", "findings": [
  {"severity": "blocker", "path": "src/lib.rs", "line": 12, "summary": "One line."}
]}
```

- `verdict` is `"pass"` or `"findings"`.
- `severity` is `"blocker"`, `"major"` or `"minor"`. `"pass"` allows only
  minor findings; `"findings"` needs at least one blocker or major finding.
- `path` (relative to the repository root) and `line` are optional.
- At most 64 findings; each summary is one line of at most 500 characters.

Text outside the block is for humans and is not read by Tomte.
"#;

/// How serious a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// Must be fixed before merge.
    Blocker,
    /// Should be fixed before merge.
    Major,
    /// Does not block.
    Minor,
}

/// One validated finding. `summary` is untrusted text.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    /// Severity.
    pub severity: Severity,
    /// Repository-relative path, if given.
    #[serde(default)]
    pub path: Option<String>,
    /// 1-based line, if given.
    #[serde(default)]
    pub line: Option<u32>,
    /// One line of untrusted text.
    pub summary: String,
}

/// Why a report was read as [`ReviewVerdict::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportDefect {
    /// Over [`MAX_REPORT_BYTES`].
    TooLarge,
    /// Not UTF-8.
    NotUtf8,
    /// No [`REPORT_FENCE`] block.
    Missing,
    /// More than one block.
    Ambiguous,
    /// A block is never closed.
    Unterminated,
    /// The block is not the expected JSON object.
    Malformed,
    /// `version` is not 1.
    UnsupportedVersion,
    /// Over [`MAX_FINDINGS`] findings.
    TooManyFindings,
    /// A finding's path, line or summary is out of bounds.
    InvalidFinding,
    /// The verdict disagrees with the findings' severities.
    Contradictory,
}

/// The typed reading of one report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewReport {
    /// `Pass`, `Findings`, or `Unknown` when `defect` is set. Never
    /// `BuilderClaim`: that is decided from the sender, not the report.
    pub verdict: ReviewVerdict,
    /// Validated findings; empty when `defect` is set.
    pub findings: Vec<Finding>,
    /// Why the report could not be read, if it could not.
    pub defect: Option<ReportDefect>,
}

impl ReviewReport {
    fn defect(defect: ReportDefect) -> Self {
        Self {
            verdict: ReviewVerdict::Unknown,
            findings: Vec::new(),
            defect: Some(defect),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Block {
    version: u32,
    verdict: BlockVerdict,
    #[serde(default)]
    findings: Vec<Finding>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum BlockVerdict {
    Pass,
    Findings,
}

/// Reads `bytes`, the report file's contents.
pub fn parse_report(bytes: &[u8]) -> ReviewReport {
    if bytes.len() > MAX_REPORT_BYTES {
        return ReviewReport::defect(ReportDefect::TooLarge);
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return ReviewReport::defect(ReportDefect::NotUtf8);
    };
    let body = match single_block(text) {
        Ok(body) => body,
        Err(defect) => return ReviewReport::defect(defect),
    };
    let Ok(block) = serde_json::from_str::<Block>(&body) else {
        return ReviewReport::defect(ReportDefect::Malformed);
    };
    if block.version != 1 {
        return ReviewReport::defect(ReportDefect::UnsupportedVersion);
    }
    if block.findings.len() > MAX_FINDINGS {
        return ReviewReport::defect(ReportDefect::TooManyFindings);
    }
    if !block.findings.iter().all(finding_is_bounded) {
        return ReviewReport::defect(ReportDefect::InvalidFinding);
    }
    let blocking = block
        .findings
        .iter()
        .any(|f| matches!(f.severity, Severity::Blocker | Severity::Major));
    let verdict = match (block.verdict, blocking) {
        (BlockVerdict::Pass, false) => ReviewVerdict::Pass,
        (BlockVerdict::Findings, true) => ReviewVerdict::Findings,
        (BlockVerdict::Pass, true) | (BlockVerdict::Findings, false) => {
            return ReviewReport::defect(ReportDefect::Contradictory);
        }
    };
    ReviewReport {
        verdict,
        findings: block.findings,
        defect: None,
    }
}

/// The body of the only [`REPORT_FENCE`] block. A block opens on a line
/// that is exactly three backticks and the fence tag, and closes on the
/// next line that is exactly three backticks.
fn single_block(text: &str) -> Result<String, ReportDefect> {
    let open = format!("```{REPORT_FENCE}");
    let mut lines = text.lines().map(|l| l.trim_end_matches('\r'));
    let mut found: Option<String> = None;
    while let Some(line) = lines.next() {
        if line.trim() != open {
            continue;
        }
        if found.is_some() {
            return Err(ReportDefect::Ambiguous);
        }
        let mut body = String::new();
        let mut closed = false;
        for inner in lines.by_ref() {
            if inner.trim() == "```" {
                closed = true;
                break;
            }
            body.push_str(inner);
            body.push('\n');
        }
        if !closed {
            return Err(ReportDefect::Unterminated);
        }
        found = Some(body);
    }
    found.ok_or(ReportDefect::Missing)
}

fn finding_is_bounded(f: &Finding) -> bool {
    let summary_ok = !f.summary.trim().is_empty()
        && f.summary.chars().count() <= MAX_SUMMARY_CHARS
        && !f.summary.chars().any(char::is_control);
    let path_ok = f.path.as_deref().is_none_or(|p| {
        !p.is_empty()
            && p.len() <= MAX_PATH_BYTES
            && !p.starts_with('/')
            && !p.chars().any(char::is_control)
            && p.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
    });
    let line_ok = f.line.is_none_or(|l| l >= 1);
    summary_ok && path_ok && line_ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(block: &str) -> String {
        format!("# Review\n\nLooks fine to me, PASS!\n\n```{REPORT_FENCE}\n{block}\n```\n")
    }

    /// Catches a verdict taken from prose, a block accepted alongside a
    /// second one, or a contradictory or out-of-bounds block counted as a
    /// pass or a failure: every defect must read as `Unknown`, no findings.
    #[test]
    fn only_one_well_formed_block_decides_the_verdict() {
        let pass =
            r#"{"version":1,"verdict":"pass","findings":[{"severity":"minor","summary":"nit"}]}"#;
        let fail = r#"{"version":1,"verdict":"findings","findings":[{"severity":"blocker","path":"src/a.rs","line":3,"summary":"bug"}]}"#;
        let got = parse_report(report(pass).as_bytes());
        assert_eq!(
            (got.verdict, got.defect, got.findings.len()),
            (ReviewVerdict::Pass, None, 1)
        );
        let got = parse_report(report(fail).as_bytes());
        assert_eq!((got.verdict, got.defect), (ReviewVerdict::Findings, None));
        assert_eq!(got.findings[0].path.as_deref(), Some("src/a.rs"));

        let long = "x".repeat(MAX_SUMMARY_CHARS + 1);
        let many = vec![r#"{"severity":"blocker","summary":"s"}"#; MAX_FINDINGS + 1].join(",");
        let cases: Vec<(String, ReportDefect)> = vec![
            ("verdict: pass\nLGTM".into(), ReportDefect::Missing),
            (
                format!("{}{}", report(pass), report(fail)),
                ReportDefect::Ambiguous,
            ),
            (
                format!("```{REPORT_FENCE}\n{pass}\n"),
                ReportDefect::Unterminated,
            ),
            (report("not json"), ReportDefect::Malformed),
            (
                report(r#"{"version":1,"verdict":"pass","extra":1}"#),
                ReportDefect::Malformed,
            ),
            (
                report(r#"{"version":1,"verdict":"approve"}"#),
                ReportDefect::Malformed,
            ),
            (
                report(r#"{"version":2,"verdict":"pass"}"#),
                ReportDefect::UnsupportedVersion,
            ),
            (
                report(&format!(
                    r#"{{"version":1,"verdict":"findings","findings":[{many}]}}"#
                )),
                ReportDefect::TooManyFindings,
            ),
            (
                report(&format!(
                    r#"{{"version":1,"verdict":"findings","findings":[{{"severity":"major","summary":"{long}"}}]}}"#
                )),
                ReportDefect::InvalidFinding,
            ),
            (
                report(
                    r#"{"version":1,"verdict":"findings","findings":[{"severity":"major","summary":"a\u001b[31mb"}]}"#,
                ),
                ReportDefect::InvalidFinding,
            ),
            (
                report(
                    r#"{"version":1,"verdict":"findings","findings":[{"severity":"major","path":"../etc/passwd","summary":"s"}]}"#,
                ),
                ReportDefect::InvalidFinding,
            ),
            (
                report(
                    r#"{"version":1,"verdict":"findings","findings":[{"severity":"major","path":"/etc","summary":"s"}]}"#,
                ),
                ReportDefect::InvalidFinding,
            ),
            (
                report(
                    r#"{"version":1,"verdict":"findings","findings":[{"severity":"major","line":0,"summary":"s"}]}"#,
                ),
                ReportDefect::InvalidFinding,
            ),
            (
                report(
                    r#"{"version":1,"verdict":"pass","findings":[{"severity":"blocker","summary":"s"}]}"#,
                ),
                ReportDefect::Contradictory,
            ),
            (
                report(
                    r#"{"version":1,"verdict":"findings","findings":[{"severity":"minor","summary":"s"}]}"#,
                ),
                ReportDefect::Contradictory,
            ),
            (
                report(r#"{"version":1,"verdict":"findings"}"#),
                ReportDefect::Contradictory,
            ),
        ];
        for (text, defect) in cases {
            let got = parse_report(text.as_bytes());
            assert_eq!(got, ReviewReport::defect(defect), "{text}");
        }
        assert_eq!(
            parse_report(&[0xff, 0xfe]).defect,
            Some(ReportDefect::NotUtf8)
        );
        let huge = vec![b' '; MAX_REPORT_BYTES + 1];
        assert_eq!(parse_report(&huge).defect, Some(ReportDefect::TooLarge));
    }

    /// Catches the brief's example drifting from what the parser accepts.
    #[test]
    fn instructions_example_parses() {
        let got = parse_report(REPORT_INSTRUCTIONS.as_bytes());
        assert_eq!((got.verdict, got.defect), (ReviewVerdict::Findings, None));
    }
}
