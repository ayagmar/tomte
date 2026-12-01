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
publish jobs start only after all of them pass: `publish-github` uses
`github.token` (`contents: write`), while `publish-crates` and `publish-npm`
run in the tag-restricted `release` GitHub Environment and authenticate via
GitHub OIDC Trusted Publishing with no long-lived registry tokens.

## Trusted Publishing setup (one-time bootstrap)

Both crates.io and npm require a package to exist on the registry once before a
Trusted Publisher can be bound to it:

1. Create the GitHub `release` environment (Settings -> Environments -> `release`)
   with custom deployment policies allowing only tags matching `v*` (no branches).
2. Publish the initial `0.0.1` version manually once (for crates.io:
   `tomte-core`, `tomted`, `tomte`; for npm: `@ayagmar/tomte`).
3. Configure Trusted Publishing on both registries pointing to owner `ayagmar`,
   repository `tomte`, workflow `release.yml`, environment `release`:
   - crates.io: crate Settings -> Trusted Publishing -> GitHub (for each of
     `tomte-core`, `tomted`, `tomte`).
   - npmjs.com: package Settings -> Trusted Publisher -> GitHub Actions (for
     `@ayagmar/tomte`). Note that npm requires a first OIDC publish within 2 days of
     configuring a trusted publisher, or the link must be re-saved.
4. Revoke any temporary bootstrap token and any pre-existing
   `CARGO_REGISTRY_TOKEN` or `NPM_TOKEN` at crates.io and npmjs.com, and delete
   those secrets from the GitHub repository if present.
5. Use the next version (e.g. `0.0.2`) for the first automated tag-triggered
   OIDC release so the workflow does not attempt to overwrite the bootstrapped
   `0.0.1` version.

## Cutting a release

1. Set the version in `Cargo.toml` (all three places: `workspace.package.version`
   and the `tomte-core` / `tomted` entries in `workspace.dependencies`) and
   `npm/tomte/package.json`, run `cargo update --workspace` to refresh
   `Cargo.lock`, check that `scripts/check-release-versions.sh` passes, and
   merge to `main`.
2. Tag `main` and push the tag: `git tag v0.0.2 && git push origin v0.0.2`.
3. The workflow creates the GitHub Release, then publishes to crates.io via
   `rust-lang/crates-io-auth-action` OIDC (`cargo publish --workspace --locked`,
   short-lived token auto-revoked on job end) and to npm via native OIDC
   (enforcing `npm >= 11.5.1`, `npm publish --access public --provenance`).

crates.io and npm refuse to overwrite a published version. Before retrying a
failed publish job (especially a multi-crate workspace publish), check the
authoritative state on crates.io and npmjs.com to see which packages already
landed, and only retry or publish the remaining ones.

## Local checks

```sh
scripts/check-release-versions.sh
shellcheck install.sh scripts/*.sh
scripts/test-install.sh            # fake binaries; or: scripts/test-install.sh DIST 0.0.1
(cd npm/tomte && npm test && npm pack --dry-run)
cargo package --workspace --locked --list
```
