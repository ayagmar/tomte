#!/bin/sh
# Black-box tests of install.sh against a local file:// release.
#
#   scripts/test-install.sh          # fake binaries built here
#   scripts/test-install.sh DIST VERSION
#       real release assets (tarballs + SHA256SUMS) in DIST; VERSION is the
#       expected `tomte --version` number from the release metadata, e.g. 0.0.1
#
# Runs with a temporary HOME; never touches the real ~/.local/bin.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
installer="$root/install.sh"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
pass() { printf 'ok: %s\n' "$*"; }

case "$(uname -m)" in
  x86_64 | amd64) target=x86_64-unknown-linux-musl ;;
  aarch64 | arm64) target=aarch64-unknown-linux-musl ;;
  *) fail "no release target for $(uname -m)" ;;
esac
asset="tomte-$target.tar.gz"

release="$scratch/release"
mkdir -p "$release"
if [ $# -ge 1 ]; then
  [ $# -eq 2 ] || fail "usage: $0 [DIST VERSION]"
  cp "$1/$asset" "$1/SHA256SUMS" "$release/"
  expected_version="tomte $2"
else
  stage="$scratch/stage/tomte-$target"
  mkdir -p "$stage"
  for bin in tomte tomted; do
    printf '#!/bin/sh\necho "%s 0.0.0-test"\n' "$bin" >"$stage/$bin"
    chmod 755 "$stage/$bin"
  done
  tar -czf "$release/$asset" -C "$scratch/stage" "tomte-$target"
  (cd "$release" && sha256sum "$asset" >SHA256SUMS)
  expected_version="tomte 0.0.0-test"
fi

# run NAME RELEASE_DIR [ENV...]: run install.sh with a fresh HOME; prints the install dir.
run() {
  name=$1 dir=$2
  shift 2
  home="$scratch/home-$name"
  mkdir -p "$home"
  env -i PATH="${TEST_PATH:-$PATH}" HOME="$home" TOMTE_DOWNLOAD_BASE="file://$dir" "$@" \
    sh "$installer" >"$scratch/$name.out" 2>"$scratch/$name.err"
}

# 1. Happy path: both binaries and the tm alias land in ~/.local/bin and run.
run ok "$release" || fail "install failed: $(cat "$scratch/ok.err")"
bin="$scratch/home-ok/.local/bin"
if ! [ -x "$bin/tomte" ] || ! [ -x "$bin/tomted" ]; then fail "binaries missing in $bin"; fi
[ "$(readlink "$bin/tm")" = "tomte" ] || fail "tm is not a symlink to tomte"
[ "$("$bin/tm" --version)" = "$expected_version" ] || fail "tm --version: $("$bin/tm" --version)"
grep -q "checksum ok" "$scratch/ok.err" || fail "no checksum confirmation"
[ -z "$(find "$bin" -name '.*')" ] || fail "staging files left in $bin"
pass "installs tomte, tomted and tm into ~/.local/bin"

# 2. Reinstalling over an existing install succeeds (tm symlink already present).
run ok "$release" || fail "reinstall failed: $(cat "$scratch/ok.err")"
pass "reinstall over an existing install"

# 3. TOMTE_INSTALL_DIR is honored.
custom="$scratch/custom/bin"
run custom "$release" TOMTE_INSTALL_DIR="$custom" || fail "custom dir: $(cat "$scratch/custom.err")"
if ! [ -x "$custom/tomte" ] || ! [ -L "$custom/tm" ]; then fail "nothing installed in TOMTE_INSTALL_DIR"; fi
[ ! -e "$scratch/home-custom/.local/bin" ] || fail "installed into ~/.local/bin despite TOMTE_INSTALL_DIR"
pass "TOMTE_INSTALL_DIR"

# expect_refusal NAME RELEASE_DIR MESSAGE [ENV...]: install must fail, say MESSAGE, install nothing.
expect_refusal() {
  name=$1 dir=$2 message=$3
  shift 3
  if run "$name" "$dir" "$@"; then fail "$name: install succeeded"; fi
  grep -q "$message" "$scratch/$name.err" || fail "$name: expected '$message', got: $(cat "$scratch/$name.err")"
  [ ! -e "$scratch/home-$name/.local/bin" ] || fail "$name: created ~/.local/bin"
}

# 4. A tarball that does not match SHA256SUMS is never unpacked or installed.
tampered="$scratch/tampered"
mkdir -p "$tampered"
cp "$release/SHA256SUMS" "$tampered/"
cp "$release/$asset" "$tampered/"
printf 'x' >>"$tampered/$asset"
expect_refusal tampered "$tampered" "checksum mismatch"
pass "rejects a tarball that fails SHA-256 verification"

# 5. SHA256SUMS without an entry for this target is a refusal, not a skipped check.
noentry="$scratch/noentry"
mkdir -p "$noentry"
cp "$release/$asset" "$noentry/"
grep -v "$asset" "$release/SHA256SUMS" >"$noentry/SHA256SUMS" || true
expect_refusal noentry "$noentry" "no entry for $asset"
pass "rejects a SHA256SUMS without an entry for the asset"

# 6. A missing tarball is a download failure.
missing="$scratch/missing"
mkdir -p "$missing"
cp "$release/SHA256SUMS" "$missing/"
expect_refusal missing "$missing" "download failed"
pass "fails on a missing tarball"

# 7. Unsupported architecture and OS are refused before downloading.
fakebin="$scratch/fakebin"
mkdir -p "$fakebin"
# shellcheck disable=SC2016 # $1 belongs to the fake uname
printf '#!/bin/sh\ncase "$1" in -s) echo Linux ;; -m) echo riscv64 ;; esac\n' >"$fakebin/uname"
chmod 755 "$fakebin/uname"
TEST_PATH="$fakebin:$PATH" expect_refusal arch "$release" "unsupported architecture"
# shellcheck disable=SC2016
printf '#!/bin/sh\ncase "$1" in -s) echo Darwin ;; -m) echo arm64 ;; esac\n' >"$fakebin/uname"
TEST_PATH="$fakebin:$PATH" expect_refusal os "$release" "unsupported OS"
pass "refuses unsupported architecture and OS"

printf 'all install.sh tests passed\n'
