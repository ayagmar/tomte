#!/bin/sh
# Fails when the release version is not the same everywhere it is written:
# every workspace crate, the npm wrapper, and (if given) the release tag.
#
#   scripts/check-release-versions.sh          # CI: crates and npm agree
#   scripts/check-release-versions.sh v0.0.1   # release: the tag agrees too
set -eu

cd "$(dirname "$0")/.."

versions=$(cargo metadata --no-deps --locked --format-version 1 | node -e '
  const m = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
  for (const p of m.packages) {
    console.log(p.name + " " + p.version);
    // Internal path dependencies, reported as "<dep> req <requirement>".
    for (const d of p.dependencies) if (d.path) console.log(d.name + " req " + d.req);
  }
')

expected=$(printf '%s\n' "$versions" | awk '$1 == "tomte" { print $2 }')
[ -n "$expected" ] || { echo "no tomte crate in the workspace" >&2; exit 1; }

status=0
printf '%s\n' "$versions" | while read -r name kind req; do
  if [ "$kind" = "req" ]; then
    # Internal crates are published together, so the requirement must pin this exact version.
    [ "$req" = "=$expected" ] || { echo "dependency $name requires $req, expected =$expected" >&2; exit 1; }
  else
    [ "$kind" = "$expected" ] || { echo "crate $name is $kind, tomte is $expected" >&2; exit 1; }
  fi
done || status=1

npm_version=$(node -p 'require("./npm/tomte/package.json").version')
[ "$npm_version" = "$expected" ] \
  || { echo "npm/tomte/package.json is $npm_version, crates are $expected" >&2; status=1; }

if [ $# -ge 1 ]; then
  [ "$1" = "v$expected" ] || { echo "tag $1 does not match crate version v$expected" >&2; status=1; }
fi

[ "$status" -eq 0 ] && echo "release version $expected is consistent"
exit "$status"
