#!/usr/bin/env bash
# Records cold/warm/disk build baselines for docs/spec/baselines.md.
#
# Each run gets a fresh target dir and an empty CARGO_HOME, so only the repo's
# .cargo/config.toml applies (no user-level sccache or linker settings).
# Variants run interleaved (ABAB...) so host-load drift hits both equally.
# Every run is checked: the cold build compiled at least every workspace
# member, the no-op build compiled nothing, the rebuild after touching
# tomte-core compiled tomte-core and every member that depends on it, both
# binaries exist, and the binary's .comment names the expected linker.
#
# Usage: scripts/baseline.sh [rounds] [scratch-dir]
set -euo pipefail

rounds="${1:-5}"
scratch="${2:-${TMPDIR:-/tmp}/tomte-baseline}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mkdir -p "$scratch/cargo-home"

now() { date +%s.%N; }
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.2f", b - a }'; }
load1() { cut -d' ' -f1 /proc/loadavg; }

# variant name -> env assignments
declare -A variant_env=(
    [mold]="RUSTFLAGS=-Clink-arg=-fuse-ld=mold"
    [bfd]="RUSTFLAGS=-Clink-arg=-fuse-ld=bfd"
    [repo-config]=""
    [full-debug]="CARGO_PROFILE_DEV_DEBUG=true"
)
# GNU ld leaves no .comment signature, so bfd is checked as "neither mold nor lld".
declare -A variant_linker=([mold]=mold [bfd]="" [repo-config]=mold [full-debug]=mold)

run_variant() { # variant round
    local v="$1" r="$2" target="$scratch/target-$1-$2" log="$scratch/log-$1-$2"
    rm -rf "$target"
    local -a envs=(CARGO_HOME="$scratch/cargo-home" CARGO_TARGET_DIR="$target" RUSTC_WRAPPER="" CARGO_INCREMENTAL=1)
    [[ -n "${variant_env[$v]}" ]] && envs+=("${variant_env[$v]}")

    local l0 t0 t1 t2 t3 t4
    l0="$(load1)"
    t0="$(now)"
    (cd "$root" && env "${envs[@]}" cargo build --workspace --all-targets --locked) 2>"$log"
    t1="$(now)"
    (cd "$root" && env "${envs[@]}" cargo build --workspace --all-targets --locked) 2>"$log.noop"
    t2="$(now)"
    touch "$root/crates/tomte-core/src/lib.rs"
    t3="$(now)"
    (cd "$root" && env "${envs[@]}" cargo build --workspace --all-targets --locked) 2>"$log.touch"
    t4="$(now)"

    # Verify the work ran.
    local compiled noop_compiled touch_compiled comment
    compiled="$(grep -c '^ *Compiling ' "$log" || true)"
    noop_compiled="$(grep -c '^ *Compiling ' "$log.noop" || true)"
    touch_compiled="$(grep -c '^ *Compiling ' "$log.touch" || true)"
    (( compiled >= members )) || { echo "$v/$r: cold build compiled $compiled crates, workspace has $members" >&2; exit 1; }
    [[ "$noop_compiled" == 0 ]] || { echo "$v/$r: no-op build compiled $noop_compiled crates" >&2; exit 1; }
    (( touch_compiled >= core_and_dependents )) || { echo "$v/$r: touch build compiled $touch_compiled crates, expected >= $core_and_dependents" >&2; exit 1; }
    for bin in tomte tomted; do
        [[ -x "$target/debug/$bin" ]] || { echo "$v/$r: missing $bin" >&2; exit 1; }
    done
    comment="$(readelf -p .comment "$target/debug/tomte")"
    if [[ -n "${variant_linker[$v]}" ]]; then
        grep -qF "${variant_linker[$v]}" <<<"$comment" || { echo "$v/$r: tomte not linked by ${variant_linker[$v]}" >&2; exit 1; }
    elif grep -qiE 'mold|lld' <<<"$comment"; then
        echo "$v/$r: expected GNU ld, got: $comment" >&2; exit 1
    fi

    local disk bin_size
    disk="$(du -sb "$target" | cut -f1)"
    bin_size="$(stat -c %s "$target/debug/tomte")"
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$v" "$r" "$l0" \
        "$(secs "$t0" "$t1")" "$(secs "$t1" "$t2")" "$(secs "$t3" "$t4")" "$disk" "$bin_size"
    rm -rf "$target"
}

printf 'host\t%s\nnproc\t%s\nrustc\t%s\nstart-uptime\t%s\n' \
    "$(uname -sr)" "$(nproc)" "$(rustc --version)" "$(uptime)"
# Warm the rustup toolchain and filesystem cache once, untimed, and read the
# expected crate counts from the workspace instead of hardcoding them.
metadata="$(cd "$root" && CARGO_HOME="$scratch/cargo-home" RUSTC_WRAPPER="" \
    cargo metadata --locked --no-deps --format-version 1)"
read -r members core_and_dependents < <(python3 -c '
import json, sys
pkgs = json.load(sys.stdin)["packages"]
dependents = [p for p in pkgs if any(d["name"] == "tomte-core" and d.get("path") for d in p["dependencies"])]
print(len(pkgs), 1 + len(dependents))
' <<<"$metadata")
printf 'workspace-members\t%s\ntomte-core-and-dependents\t%s\n' "$members" "$core_and_dependents"
printf 'variant\tround\tload1\tcold_s\tnoop_s\ttouch_core_s\ttarget_bytes\ttomte_bin_bytes\n'
for r in $(seq 1 "$rounds"); do
    if (( r % 2 )); then order=(mold bfd repo-config full-debug); else order=(full-debug repo-config bfd mold); fi
    for v in "${order[@]}"; do run_variant "$v" "$r"; done
done
printf 'end-uptime\t%s\n' "$(uptime)"
