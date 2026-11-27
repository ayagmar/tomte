#!/bin/sh
# Install Tomte release binaries on Linux.
#
#   curl -fsSL https://raw.githubusercontent.com/ayagmar/tomte/main/install.sh | sh
#
# Environment:
#   TOMTE_VERSION       release tag to install, such as v0.0.1 (default: latest)
#   TOMTE_INSTALL_DIR   where tomte, tomted and the tm alias go (default: ~/.local/bin)
#   TOMTE_DOWNLOAD_BASE base URL holding the tarball and SHA256SUMS (testing only)
#
# The tarball is checked against the release's SHA256SUMS before it is unpacked.
set -eu

REPO="ayagmar/tomte"

say() { printf 'tomte-install: %s\n' "$*" >&2; }
die() { say "error: $*"; exit 1; }

need() { command -v "$1" >/dev/null 2>&1 || die "'$1' is required but not found"; }

tmp=""
staged=""
cleanup() {
  if [ -n "$staged" ]; then rm -f -- "$staged"; fi
  if [ -n "$tmp" ]; then rm -rf -- "$tmp"; fi
}

detect_target() {
  os=$(uname -s)
  [ "$os" = "Linux" ] || die "unsupported OS '$os'; Tomte release binaries are Linux only"
  arch=$(uname -m)
  case "$arch" in
    x86_64 | amd64) echo "x86_64-unknown-linux-musl" ;;
    aarch64 | arm64) echo "aarch64-unknown-linux-musl" ;;
    *) die "unsupported architecture '$arch'; supported: x86_64, aarch64" ;;
  esac
}

main() {
  need curl
  need tar
  need sha256sum
  need mktemp

  target=$(detect_target)
  asset="tomte-$target.tar.gz"
  version="${TOMTE_VERSION:-latest}"

  if [ -n "${TOMTE_DOWNLOAD_BASE:-}" ]; then
    base="$TOMTE_DOWNLOAD_BASE"
  elif [ "$version" = "latest" ]; then
    base="https://github.com/$REPO/releases/latest/download"
  else
    base="https://github.com/$REPO/releases/download/$version"
  fi

  if [ -n "${TOMTE_INSTALL_DIR:-}" ]; then
    install_dir="$TOMTE_INSTALL_DIR"
  else
    [ -n "${HOME:-}" ] || die "HOME is not set; set TOMTE_INSTALL_DIR"
    install_dir="$HOME/.local/bin"
  fi

  trap cleanup EXIT
  # Exiting runs the EXIT trap, so an interrupt still cleans up and stops.
  trap 'exit 130' INT TERM
  tmp=$(mktemp -d)

  say "downloading $asset ($version)"
  curl -fsSL --proto '=https,file' -o "$tmp/$asset" "$base/$asset" \
    || die "download failed: $base/$asset"
  curl -fsSL --proto '=https,file' -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" \
    || die "download failed: $base/SHA256SUMS"

  expected=$(awk -v f="$asset" '$2 == f || $2 == "*" f { print $1; exit }' "$tmp/SHA256SUMS")
  [ -n "$expected" ] || die "SHA256SUMS has no entry for $asset"
  actual=$(sha256sum "$tmp/$asset" | awk '{ print $1 }')
  [ "$expected" = "$actual" ] \
    || die "checksum mismatch for $asset: expected $expected, got $actual"
  say "checksum ok"

  mkdir "$tmp/unpacked"
  tar -xzf "$tmp/$asset" -C "$tmp/unpacked"
  src="$tmp/unpacked/tomte-$target"
  for bin in tomte tomted; do
    [ -f "$src/$bin" ] || die "$asset does not contain $bin"
  done

  mkdir -p "$install_dir"
  # Stage each binary in a fresh private file beside the destination, then rename,
  # so a running binary is never half-written and no predictable name is reused.
  for bin in tomte tomted; do
    staged=$(mktemp "$install_dir/.$bin.XXXXXX")
    cat "$src/$bin" >"$staged"
    chmod 755 "$staged"
    mv -f "$staged" "$install_dir/$bin"
    staged=""
  done
  ln -sf tomte "$install_dir/tm"

  say "installed tomte, tomted and tm into $install_dir"
  case ":${PATH:-}:" in
    *":$install_dir:"*) ;;
    *) say "note: $install_dir is not on PATH; add it to your shell profile" ;;
  esac
  "$install_dir/tomte" --version
}

main "$@"
