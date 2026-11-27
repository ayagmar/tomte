# Releasing Tomte

`.github/workflows/release.yml` builds and publishes a release. The version is
written in two places, `Cargo.toml` (`workspace.package.version` and the
`tomte-core` requirement in `workspace.dependencies`) and
`npm/tomte/package.json`. `scripts/check-release-versions.sh` fails CI when they
disagree, and fails the release when the tag does not match.

## Assets

Each release carries, for `x86_64-unknown-linux-musl` and
`aarch64-unknown-linux-musl`:

- `tomte-<target>.tar.gz`, holding `tomte-<target>/{tomte,tomted,README.md}`
  (static binaries built with `cargo build --release --locked`)
- `SHA256SUMS`, covering every tarball

Asset names carry no version, so `install.sh` can use
`releases/latest/download/`. Do not mark a release as a prerelease: GitHub
excludes prereleases from `latest`, and the default `install.sh` would 404.

## Dry run

Run the `release` workflow by hand (Actions > release > Run workflow). It builds
both targets, writes `SHA256SUMS`, runs `scripts/test-install.sh` against the
real tarballs, and runs `cargo publish --dry-run` and `npm publish --dry-run`.
Nothing is published, even when the run is started on a tag: the publish jobs
require a tag `push` event.

These verify jobs run on every trigger with `contents: read` and no secrets. The
publish jobs (`publish-github`, `publish-crates`, `publish-npm`) start only after
all of them pass, and each registry token is passed only to the step that uses it.

## Cutting a release

1. Set the version in `Cargo.toml` (both places) and `npm/tomte/package.json`,
   run `cargo update --workspace` to refresh `Cargo.lock`, check that
   `scripts/check-release-versions.sh` passes, and merge to `main`.
2. Tag `main` and push the tag: `git tag v0.0.1 && git push origin v0.0.1`.
3. The workflow creates the GitHub Release, then publishes to crates.io
   (`cargo publish --workspace --locked`, in dependency order) if the
   `CARGO_REGISTRY_TOKEN` secret is set, and to npm (`npm publish --provenance`)
   if `NPM_TOKEN` is set. A missing token skips that publish with a warning.

crates.io and npm refuse to overwrite a published version. If a publish job
fails after another one succeeded, fix the cause and re-run only the failed job.

## Local checks

```sh
scripts/check-release-versions.sh
shellcheck install.sh scripts/*.sh
scripts/test-install.sh            # fake binaries; or: scripts/test-install.sh DIST 0.0.1
(cd npm/tomte && npm test && npm pack --dry-run)
cargo package --workspace --locked --list
```
