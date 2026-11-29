//! Data minimization (ADR-0001 §5): the three recording classes, the
//! redaction applied before an excerpt is persisted, the per-Launch caps and
//! their gap markers, and the storage-pressure rule.
//!
//! - [`RecordClass::Structured`]: journal events and replay capsules. They
//!   hold ids, states, object ids and provenance only;
//!   [`check_structured_text`] refuses any string that looks like a raw
//!   prompt, diff, terminal cast or secret.
//! - [`RecordClass::Excerpt`]: diagnostic text, passed through [`redact`]
//!   and then capped by [`plan_excerpt`] at [`EXCERPT_CAP_PER_LAUNCH`].
//! - [`RecordClass::Raw`]: raw prompts and PTY output, recorded only under
//!   [`RawRecording::Enabled`] and capped by [`plan_raw`].
//!
//! Whatever a cap or a policy keeps out is reported as a [`Gap`], so a
//! reader can always tell missing data from absent data.

/// Sanitized excerpt bytes stored per Launch.
pub const EXCERPT_CAP_PER_LAUNCH: u64 = 64 * 1024;
/// Sanitized excerpt bytes stored per project (one state home in S1).
pub const EXCERPT_CAP_PER_PROJECT: u64 = 10 * 1024 * 1024;
/// Raw bytes stored per Launch when raw recording is enabled.
pub const RAW_CAP_PER_LAUNCH: u64 = 10 * 1024 * 1024;
/// The longest string a structured record may carry.
pub const STRUCTURED_TEXT_MAX: usize = 1024;
/// WAL size above which the store checkpoints (soft target).
pub const WAL_TARGET_BYTES: u64 = 64 * 1024 * 1024;
/// Free space on the state volume below which writes are refused.
pub const FREE_SPACE_FLOOR_BYTES: u64 = 512 * 1024 * 1024;

/// The three recording classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RecordClass {
    /// Structured events: always retained, never raw content.
    Structured,
    /// Sanitized diagnostic excerpts: redacted and capped.
    Excerpt,
    /// Raw prompts and terminal casts: opt-in and capped.
    Raw,
}

/// Whether raw prompts and casts are recorded. Off unless the owner opts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RawRecording {
    /// Nothing raw is stored; every raw chunk becomes a gap.
    #[default]
    Disabled,
    /// Raw chunks are stored up to [`RAW_CAP_PER_LAUNCH`].
    Enabled,
}

/// What a raw record holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RawKind {
    /// A prompt sent to a model.
    Prompt,
    /// Bytes read from a Launch's PTY.
    Pty,
}

/// Why recorded data is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GapReason {
    /// The per-Launch cap was reached.
    LaunchCap,
    /// The per-project excerpt cap was reached.
    ProjectCap,
    /// Raw recording is disabled.
    RawDisabled,
    /// The state volume is below its free-space floor.
    DiskPressure,
}

/// Bytes that were not recorded, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    /// Why.
    pub reason: GapReason,
    /// How many bytes were dropped.
    pub dropped_bytes: u64,
}

/// What to store of one chunk: its first `keep` bytes, and the gap for the
/// rest, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Leading bytes to store (a UTF-8 boundary for excerpts).
    pub keep: usize,
    /// The dropped remainder.
    pub gap: Option<Gap>,
}

/// Plans one sanitized excerpt against what the Launch and the project
/// already store. The kept prefix ends on a character boundary.
pub fn plan_excerpt(sanitized: &str, launch_used: u64, project_used: u64) -> Plan {
    let launch_left = EXCERPT_CAP_PER_LAUNCH.saturating_sub(launch_used);
    let project_left = EXCERPT_CAP_PER_PROJECT.saturating_sub(project_used);
    let (left, reason) = if launch_left <= project_left {
        (launch_left, GapReason::LaunchCap)
    } else {
        (project_left, GapReason::ProjectCap)
    };
    let allowed = usize::try_from(left).unwrap_or(usize::MAX);
    let keep = sanitized.floor_char_boundary(allowed);
    plan(sanitized.len(), keep, reason)
}

/// Plans one raw chunk of `len` bytes under `policy`.
pub fn plan_raw(policy: RawRecording, len: usize, launch_used: u64) -> Plan {
    match policy {
        RawRecording::Disabled => plan(len, 0, GapReason::RawDisabled),
        RawRecording::Enabled => {
            let left = RAW_CAP_PER_LAUNCH.saturating_sub(launch_used);
            let keep = len.min(usize::try_from(left).unwrap_or(usize::MAX));
            plan(len, keep, GapReason::LaunchCap)
        }
    }
}

/// A chunk dropped whole, such as under disk pressure.
pub fn plan_dropped(len: usize, reason: GapReason) -> Plan {
    plan(len, 0, reason)
}

fn plan(len: usize, keep: usize, reason: GapReason) -> Plan {
    let dropped = u64::try_from(len.saturating_sub(keep)).unwrap_or(u64::MAX);
    Plan {
        keep,
        gap: (dropped > 0).then_some(Gap {
            reason,
            dropped_bytes: dropped,
        }),
    }
}

/// The storage limits of ADR-0001 §5.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageLimits {
    /// WAL size that triggers a checkpoint.
    pub wal_target_bytes: u64,
    /// Free space below which writes are refused.
    pub free_floor_bytes: u64,
}

impl Default for StorageLimits {
    fn default() -> Self {
        Self {
            wal_target_bytes: WAL_TARGET_BYTES,
            free_floor_bytes: FREE_SPACE_FLOOR_BYTES,
        }
    }
}

/// The storage state before a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressure {
    /// Write normally.
    Normal,
    /// Checkpoint the WAL, then write.
    WalOverTarget,
    /// Refuse new journal entries and record recordings as gaps.
    DiskLow,
}

/// Classifies the measured WAL size and free space. Low disk wins: a
/// checkpoint does not free space on the volume.
pub fn assess(limits: StorageLimits, wal_bytes: u64, free_bytes: u64) -> Pressure {
    if free_bytes < limits.free_floor_bytes {
        Pressure::DiskLow
    } else if wal_bytes > limits.wal_target_bytes {
        Pressure::WalOverTarget
    } else {
        Pressure::Normal
    }
}

/// Why a string may not go into a structured record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawContent {
    /// Longer than [`STRUCTURED_TEXT_MAX`] bytes: room for a prompt.
    TooLong,
    /// Holds terminal control bytes, as a PTY cast does.
    TerminalControl,
    /// Holds a diff header or hunk.
    Diff,
    /// Holds something [`redact`] would remove.
    Secret,
}

/// Checks one string bound for a structured record. Short owner text with
/// newlines and tabs passes; terminal escapes, diffs and secrets do not.
pub fn check_structured_text(text: &str) -> Result<(), RawContent> {
    if text.len() > STRUCTURED_TEXT_MAX {
        return Err(RawContent::TooLong);
    }
    if text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(RawContent::TerminalControl);
    }
    let diff_line = |line: &str| {
        line.starts_with("diff --git ")
            || line.starts_with("--- a/")
            || line.starts_with("+++ b/")
            || (line.starts_with("@@ -") && line.contains(" @@"))
    };
    if text.lines().any(diff_line) {
        return Err(RawContent::Diff);
    }
    if redact(text).redactions > 0 {
        return Err(RawContent::Secret);
    }
    Ok(())
}

/// Redacted text and how many spans were replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redacted {
    /// The text with every detected secret replaced by `[REDACTED:<kind>]`.
    pub text: String,
    /// Spans replaced.
    pub redactions: u32,
}

const MARKER_OPEN: &str = "[REDACTED:";

/// Replaces secrets in `text`: private key blocks, known token formats
/// (GitHub, GitLab, Slack, AWS, Google, OpenAI/Anthropic-style `sk-`, npm,
/// PyPI, Hugging Face, JWTs), bearer tokens, `key=value` and `key: value`
/// pairs whose key names a secret, URL credentials, and the query of any URL
/// carrying a signature or token (presigned URLs). Redacting twice changes
/// nothing. Detection is per call: a secret split across two calls is not
/// recognised, so callers pass whole lines.
pub fn redact(text: &str) -> Redacted {
    let mut count = 0u32;
    let unpemmed = redact_private_keys(text, &mut count);
    let mut out = String::with_capacity(unpemmed.len());
    let mut pending: Option<Pending> = None;
    let mut prev_word: Option<&str> = None;
    for segment in segments(&unpemmed) {
        let word = match segment {
            Segment::Separator(sep) => {
                out.push_str(sep);
                continue;
            }
            Segment::Word(word) => word,
        };
        let prev = prev_word.replace(word);
        if let Some(next) = pending.take() {
            match next {
                Pending::AfterAuthorization if is_auth_scheme(word) => {
                    out.push_str(word);
                    pending = Some(Pending::Value("credentials"));
                    continue;
                }
                Pending::Bearer if !token_like(word, 8) => {}
                Pending::AfterAuthorization | Pending::Bearer | Pending::Value(_)
                    if is_marker(word) => {}
                Pending::AfterAuthorization => {
                    push_marker(&mut out, "credentials", &mut count);
                    continue;
                }
                Pending::Bearer => {
                    push_marker(&mut out, "bearer", &mut count);
                    continue;
                }
                Pending::Value(kind) => {
                    push_marker(&mut out, kind, &mut count);
                    continue;
                }
            }
        }
        pending = pending_after(word, prev);
        let word = redact_word(word, &mut count);
        out.push_str(&word);
    }
    Redacted {
        text: out,
        redactions: count,
    }
}

#[derive(Debug, Clone, Copy)]
enum Pending {
    /// After `Authorization:`: an optional scheme word, then the credential.
    AfterAuthorization,
    /// After the word `Bearer`: a token-like word.
    Bearer,
    /// After `<secret key>:` or `<secret key>=`: the value.
    Value(&'static str),
}

/// What the word after `word` is, given the word before it. A lone `:` or
/// `=` (JSON `"password": "…"`, `key = value`) takes its key from `prev`.
fn pending_after(word: &str, prev: Option<&str>) -> Option<Pending> {
    if word.eq_ignore_ascii_case("bearer") {
        return Some(Pending::Bearer);
    }
    let key = if matches!(word, ":" | "=" | "=>") {
        prev?
    } else {
        word.strip_suffix(':').or_else(|| word.strip_suffix('='))?
    };
    let key = key.trim_start_matches(['-', '$']);
    if key.eq_ignore_ascii_case("authorization") || key.eq_ignore_ascii_case("proxy-authorization")
    {
        Some(Pending::AfterAuthorization)
    } else if sensitive_key(key) {
        Some(Pending::Value("secret"))
    } else {
        None
    }
}

fn is_auth_scheme(word: &str) -> bool {
    ["bearer", "basic", "token", "digest"]
        .iter()
        .any(|s| word.eq_ignore_ascii_case(s))
}

fn is_marker(word: &str) -> bool {
    word.starts_with(MARKER_OPEN)
}

fn push_marker(out: &mut String, kind: &str, count: &mut u32) {
    out.push_str(MARKER_OPEN);
    out.push_str(kind);
    out.push(']');
    *count = count.saturating_add(1);
}

enum Segment<'a> {
    Word(&'a str),
    Separator(&'a str),
}

fn is_separator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '{' | '}' | ',' | ';'
        )
}

/// Splits `text` into alternating words and separator runs.
fn segments(text: &str) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_sep: Option<bool> = None;
    for (i, c) in text.char_indices() {
        let sep = is_separator(c);
        if in_sep.is_some_and(|s| s != sep) {
            out.push(segment(text, start, i, !sep));
            start = i;
        }
        in_sep = Some(sep);
    }
    if let Some(sep) = in_sep {
        out.push(segment(text, start, text.len(), sep));
    }
    out
}

fn segment(text: &str, start: usize, end: usize, sep: bool) -> Segment<'_> {
    let part = text.get(start..end).unwrap_or_default();
    if sep {
        Segment::Separator(part)
    } else {
        Segment::Word(part)
    }
}

/// Whether a key such as `GITHUB_TOKEN`, `apiKey` or `db.password` names a
/// secret. `max_tokens` and `author` do not.
fn sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase().replace(['-', '.'], "_");
    const PARTS: &[&str] = &[
        "password",
        "passwd",
        "pwd",
        "passphrase",
        "secret",
        "token",
        "apikey",
        "auth",
        "credential",
        "credentials",
        "signature",
    ];
    const SUFFIXES: &[&str] = &["token", "secret", "password", "passwd", "apikey"];
    const PAIRS: &[&str] = &[
        "api_key",
        "access_key",
        "private_key",
        "secret_key",
        "client_secret",
        "session_key",
    ];
    lower.split('_').any(|part| PARTS.contains(&part))
        || SUFFIXES.iter().any(|s| lower.ends_with(s))
        || PAIRS.iter().any(|p| lower.contains(p))
}

/// Redacts inside one word: URL credentials and signed queries, embedded
/// `key=value` secrets, then known token formats.
fn redact_word(word: &str, count: &mut u32) -> String {
    if is_marker(word) {
        return word.to_owned();
    }
    let word = if word.contains("://") {
        redact_url(word, count)
    } else {
        redact_assignment(word, count)
    };
    redact_tokens(&word, count)
}

fn redact_assignment(word: &str, count: &mut u32) -> String {
    let Some(split) = word.find(['=', ':']) else {
        return word.to_owned();
    };
    let (key, rest) = word.split_at(split);
    let value = rest.get(1..).unwrap_or_default();
    let key_name = key.trim_start_matches(['-', '$']);
    if value.is_empty() || is_marker(value) || !sensitive_key(key_name) {
        return word.to_owned();
    }
    let mut out = String::with_capacity(word.len());
    out.push_str(key);
    out.push_str(rest.get(..1).unwrap_or_default());
    push_marker(&mut out, "secret", count);
    out
}

const SIGNED_QUERY_PARAMS: &[&str] = &[
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
    "x-goog-signature",
    "x-goog-credential",
    "signature",
    "sig",
    "token",
    "access_token",
    "refresh_token",
    "id_token",
    "api_key",
    "apikey",
    "key",
    "secret",
    "client_secret",
    "password",
    "auth",
    "code",
];

fn redact_url(word: &str, count: &mut u32) -> String {
    let Some(scheme_end) = word.find("://").map(|i| i.saturating_add(3)) else {
        return word.to_owned();
    };
    let (head, after_scheme) = word.split_at(scheme_end);
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let (authority, tail) = after_scheme.split_at(authority_end);
    let mut out = String::with_capacity(word.len());
    out.push_str(head);
    match authority.rfind('@') {
        Some(at) => {
            let (userinfo, host) = authority.split_at(at);
            if !is_marker(userinfo) && (userinfo.contains(':') || token_like(userinfo, 20)) {
                push_marker(&mut out, "credentials", count);
            } else {
                out.push_str(userinfo);
            }
            out.push_str(host);
        }
        None => out.push_str(authority),
    }
    let Some(query_at) = tail.find('?') else {
        out.push_str(tail);
        return out;
    };
    let (path, query) = tail.split_at(query_at);
    out.push_str(path);
    let query = query.get(1..).unwrap_or_default();
    let signed = query
        .split(['&', '#'])
        .filter_map(|param| param.split('=').next())
        .any(|name| {
            let name = name.to_ascii_lowercase();
            SIGNED_QUERY_PARAMS.contains(&name.as_str()) || sensitive_key(&name)
        });
    out.push('?');
    if signed && !is_marker(query) {
        push_marker(&mut out, "presigned-url", count);
    } else {
        out.push_str(query);
    }
    out
}

/// Known token formats: prefix and the shortest tail that counts.
const TOKEN_PREFIXES: &[(&str, usize)] = &[
    ("github_pat_", 20),
    ("ghp_", 20),
    ("gho_", 20),
    ("ghu_", 20),
    ("ghs_", 20),
    ("ghr_", 20),
    ("glpat-", 20),
    ("xoxb-", 10),
    ("xoxp-", 10),
    ("xoxa-", 10),
    ("xoxr-", 10),
    ("xoxs-", 10),
    ("sk_live_", 16),
    ("sk_test_", 16),
    ("rk_live_", 16),
    ("sk-", 20),
    ("AIza", 30),
    ("npm_", 30),
    ("pypi-", 30),
    ("hf_", 30),
];

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn token_like(text: &str, min: usize) -> bool {
    text.len() >= min && text.chars().all(token_char)
}

/// The length of a token starting at `rest`, if one does.
fn token_at(rest: &str) -> Option<usize> {
    let run = |from: &str, extra: char| {
        from.char_indices()
            .find(|&(_, c)| !(token_char(c) || c == extra))
            .map_or(from.len(), |(i, _)| i)
    };
    for &(prefix, min_tail) in TOKEN_PREFIXES {
        if let Some(tail) = rest.strip_prefix(prefix) {
            let len = run(tail, '_');
            if len >= min_tail {
                return Some(prefix.len().saturating_add(len));
            }
        }
    }
    for prefix in ["AKIA", "ASIA"] {
        if let Some(tail) = rest.strip_prefix(prefix) {
            let len = tail
                .char_indices()
                .find(|&(_, c)| !(c.is_ascii_uppercase() || c.is_ascii_digit()))
                .map_or(tail.len(), |(i, _)| i);
            if len == 16 {
                return Some(prefix.len().saturating_add(len));
            }
        }
    }
    if rest.starts_with("eyJ") {
        // header.payload.signature: exactly three base64url segments, so
        // what follows the signature never changes the match.
        let mut len = 0usize;
        for segment in 0..3 {
            let from = rest.get(len..).unwrap_or_default();
            let seg = run(from, '_');
            if seg == 0 {
                return None;
            }
            len = len.saturating_add(seg);
            if segment < 2 {
                if !rest.get(len..).unwrap_or_default().starts_with('.') {
                    return None;
                }
                len = len.saturating_add(1);
            }
        }
        if len >= 30 {
            return Some(len);
        }
    }
    None
}

fn redact_tokens(word: &str, count: &mut u32) -> String {
    let mut out = String::with_capacity(word.len());
    let mut copied = 0;
    let mut prev: Option<char> = None;
    let mut skip_to = 0;
    for (i, c) in word.char_indices() {
        // Right after a redacted token counts as a boundary: the marker
        // ends in `]`, so a second pass would see one there.
        let boundary = (i == skip_to && i > 0) || prev.is_none_or(|p| !p.is_ascii_alphanumeric());
        prev = Some(c);
        if i < skip_to || !boundary {
            continue;
        }
        let rest = word.get(i..).unwrap_or_default();
        if let Some(len) = token_at(rest) {
            out.push_str(word.get(copied..i).unwrap_or_default());
            push_marker(&mut out, "token", count);
            copied = i.saturating_add(len);
            skip_to = copied;
        }
    }
    out.push_str(word.get(copied..).unwrap_or_default());
    out
}

fn redact_private_keys(text: &str, count: &mut u32) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(begin) = rest.find("-----BEGIN ") {
        let after = rest.get(begin..).unwrap_or_default();
        let header_end = after
            .get(11..)
            .and_then(|h| h.find("-----"))
            .map(|i| i.saturating_add(16));
        let is_key = header_end
            .and_then(|end| after.get(..end))
            .is_some_and(|header| header.contains("PRIVATE KEY"));
        let skip = header_end.unwrap_or(11);
        if !is_key {
            out.push_str(rest.get(..begin.saturating_add(skip)).unwrap_or_default());
            rest = rest.get(begin.saturating_add(skip)..).unwrap_or_default();
            continue;
        }
        out.push_str(rest.get(..begin).unwrap_or_default());
        push_marker(&mut out, "private-key", count);
        let end = after.find("-----END ").and_then(|e| {
            let footer = after.get(e.saturating_add(9)..)?;
            footer
                .find("-----")
                .map(|f| e.saturating_add(9).saturating_add(f).saturating_add(5))
        });
        rest = end.and_then(|e| after.get(e..)).unwrap_or_default();
    }
    out.push_str(rest);
    out
}
