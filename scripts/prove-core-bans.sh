#!/usr/bin/env bash
# Proves the per-crate bans fail on real violations and stay scoped: the
# pure-core bans to tomte-core, the stdout ban to tomted. Works on a scratch copy of the workspace; the checkout is not
# modified. Offline: the banned crates are stand-in path crates named like the
# real ones, which is what cargo-deny matches on.
#
# Usage: scripts/prove-core-bans.sh   (set TMPDIR to move the scratch copy)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# The relocks below run offline; fetch the locked registry crates (proptest
# and its dependencies) first so a cold CI runner has them.
(cd "$root" && cargo fetch --locked --quiet)

failures=0
pass() { printf 'ok    %s\n' "$1"; }
fail() { printf 'FAIL  %s\n' "$1"; failures=$((failures + 1)); }

fresh_copy() {
    rm -rf "$work/ws"
    mkdir -p "$work/ws"
    (cd "$root" && git ls-files -z --cached --others --exclude-standard \
        | xargs -0 cp --parents -t "$work/ws")
}

stub_crate() { # name
    mkdir -p "$work/ws/stubs/$1/src"
    printf '[package]\nname = "%s"\nversion = "1.0.0"\nedition = "2024"\nlicense = "MIT"\npublish = false\n' "$1" \
        >"$work/ws/stubs/$1/Cargo.toml"
    : >"$work/ws/stubs/$1/src/lib.rs"
}

add_dep() { # crate-dir table dep-name
    printf '\n[%s.%s]\npath = "../../stubs/%s"\n' "$2" "$3" "$3" >>"$work/ws/crates/$1/Cargo.toml"
}

# Re-resolve Cargo.lock after a dependency mutation (offline: stubs are path
# crates), so the checks below can run with --locked like the real gate.
relock() {
    (cd "$work/ws" && cargo update --workspace --offline --quiet)
}

core_deny() {
    (cd "$work/ws" && cargo deny --locked --manifest-path crates/tomte-core/Cargo.toml \
        --config crates/tomte-core/deny.toml check bans 2>&1)
}

clippy() {
    (cd "$work/ws" && CARGO_TARGET_DIR="$work/target" \
        cargo clippy --workspace --all-targets --locked -- -D warnings 2>&1)
}

expect_fail() { # label output-file pattern...
    local label="$1" out="$2"
    shift 2
    if [[ "$(cat "$out.status")" == 0 ]]; then
        fail "$label: check passed, expected failure"
        return
    fi
    local p
    for p in "$@"; do
        if grep -qF -- "$p" "$out"; then pass "$label: reports $p"; else fail "$label: missing '$p'"; fi
    done
}

expect_pass() { # label output-file
    if [[ "$(cat "$2.status")" == 0 ]]; then pass "$1"; else fail "$1"; sed 's/^/      /' "$2"; fi
}

run() { # output-file command...
    local out="$1"
    shift
    set +e
    "$@" >"$out"
    echo $? >"$out.status"
    set -e
}

# 0. Every ban path in clippy.toml resolves. Clippy only warns on a typo, and
#    that warning does not fail `-D warnings`, so a misspelled ban is silent.
fresh_copy
run "$work/clippy-clean" clippy
expect_pass "clippy passes on the unmodified workspace" "$work/clippy-clean"
if grep -qE "does not refer to (a reachable|an existing)" "$work/clippy-clean"; then
    fail "clippy.toml has ban paths that resolve to nothing:"
    grep -E "does not refer to" "$work/clippy-clean" | sed 's/^/      /'
else
    pass "every clippy.toml ban path resolves"
fi

# 1. cargo-deny: banned crates as tomte-core dependencies (normal and dev).
fresh_copy
stub_crate tokio
stub_crate rusqlite
stub_crate reqwest
add_dep tomte-core dependencies tokio
add_dep tomte-core dependencies rusqlite
add_dep tomte-core dev-dependencies reqwest
relock
run "$work/deny-core" core_deny
expect_fail "cargo-deny on tomte-core" "$work/deny-core" \
    "crate 'tokio = 1.0.0' is explicitly banned" \
    "crate 'rusqlite = 1.0.0' is explicitly banned" \
    "crate 'reqwest = 1.0.0' is explicitly banned"

# 1b. cargo-deny: rand is allowed only as proptest's dependency, and getrandom
#     (OS randomness, reached through proptest's `std` feature) never.
fresh_copy
stub_crate rand
stub_crate getrandom
add_dep tomte-core dev-dependencies rand
add_dep tomte-core dev-dependencies getrandom
relock
run "$work/deny-core-rand" core_deny
expect_fail "cargo-deny on tomte-core randomness" "$work/deny-core-rand" \
    "crate 'rand = 1.0.0' is explicitly banned" \
    "crate 'getrandom = 1.0.0' is explicitly banned"
if grep -qF "crate 'rand = 0." "$work/deny-core-rand"; then
    fail "cargo-deny on tomte-core randomness: proptest's own rand was reported"
else
    pass "cargo-deny on tomte-core randomness: proptest's rand stays allowed"
fi

# 2. cargo-deny scoping: the same crates in tomted are allowed. tomted already
#    depends on the real rusqlite (S1-05), so only tokio is injected.
fresh_copy
stub_crate tokio
add_dep tomted dependencies tokio
relock
run "$work/deny-daemon" core_deny
expect_pass "cargo-deny allows tokio and rusqlite in tomted" "$work/deny-daemon"

# 3. clippy: ambient I/O and clock reads in tomte-core, in library and test code.
fresh_copy
cat >>"$work/ws/crates/tomte-core/src/lib.rs" <<'RS'

pub fn violations() -> std::io::Result<()> {
    let _ = std::fs::read_to_string("x")?;
    let _ = std::fs::File::open("x")?;
    let _ = std::time::SystemTime::now();
    let _ = std::time::Instant::now();
    let _ = std::net::TcpStream::connect("127.0.0.1:1")?;
    let _ = std::process::Command::new("true").status()?;
    let _ = std::env::var("HOME");
    Ok(())
}

pub fn elapsed_reads(t: std::time::SystemTime, i: std::time::Instant) {
    let _ = t.elapsed();
    let _ = i.elapsed();
}

pub fn fs_probes(p: &std::path::Path, m: std::fs::Metadata) -> bool {
    let _ = m;
    p.is_file()
}

pub static CACHE: std::sync::Mutex<u32> = std::sync::Mutex::new(0);

// A `_` arm in a transition table lets a new state or event slip through.
pub fn wildcard_transition(s: launch::LaunchState) -> bool {
    match s {
        launch::LaunchState::Running => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_reads_clock() {
        let _ = std::time::Instant::now();
    }

    #[test]
    fn test_prints() {
        println!("core tests stay pure");
        dbg!(1);
    }
}
RS
run "$work/clippy-core" clippy
expect_fail "clippy on tomte-core" "$work/clippy-core" \
    "use of a disallowed method \`std::fs::read_to_string\`" \
    "use of a disallowed type \`std::fs::File\`" \
    "use of a disallowed method \`std::time::SystemTime::now\`" \
    "use of a disallowed type \`std::net::TcpStream\`" \
    "use of a disallowed type \`std::process::Command\`" \
    "use of a disallowed method \`std::env::var\`" \
    "tomte-core reads no clock: take the instant as an argument" \
    "use of a disallowed method \`std::time::SystemTime::elapsed\`" \
    "use of a disallowed method \`std::time::Instant::elapsed\`" \
    "use of a disallowed type \`std::fs::Metadata\`" \
    "use of a disallowed method \`std::path::Path::is_file\`" \
    "use of a disallowed type \`std::sync::Mutex\`" \
    "wildcard match will also match any future added variants" \
    "use of \`println!\`" \
    "the \`dbg!\` macro is intended as a debugging tool"
instant_hits="$(grep -cF "use of a disallowed method \`std::time::Instant::now\`" "$work/clippy-core" || true)"
if [[ "$instant_hits" -ge 2 ]]; then pass "clippy on tomte-core: bans apply in #[cfg(test)] too"; else fail "clippy on tomte-core: Instant::now in test not reported"; fi

# 4. clippy: tomted must not write stdout, even without the print macros.
fresh_copy
cat >>"$work/ws/crates/tomted/src/main.rs" <<'RS'

#[allow(dead_code)]
fn pollutes_stdout() -> std::io::Result<()> {
    use std::io::Write as _;
    writeln!(std::io::stdout(), "protocol noise")
}
RS
run "$work/clippy-stdout" clippy
expect_fail "clippy on tomted stdout" "$work/clippy-stdout" \
    "use of a disallowed method \`std::io::stdout\`"

# 5. clippy scoping: I/O and clock reads in tomted, printing in the tomte CLI, are allowed.
fresh_copy
cat >>"$work/ws/crates/tomted/src/main.rs" <<'RS'

#[allow(dead_code)]
fn io_is_fine_here() -> std::io::Result<()> {
    let _ = std::fs::read_to_string("x")?;
    let _ = std::time::Instant::now();
    Ok(())
}
RS
cat >>"$work/ws/crates/tomte/src/main.rs" <<'RS'

#[allow(dead_code)]
fn cli_may_print() {
    use std::io::Write as _;
    let _ = writeln!(std::io::stdout(), "for the human");
}
RS
run "$work/clippy-daemon" clippy
expect_pass "clippy allows std::fs and Instant::now in tomted, stdout in tomte" "$work/clippy-daemon"

if [[ "$failures" -ne 0 ]]; then
    printf '\n%d check(s) failed\n' "$failures"
    exit 1
fi
printf '\nall ban checks behaved as expected\n'
