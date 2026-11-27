# Tomte

Tomte (`tomte`, alias `tm`) is an evidence-driven change authorization engine
that employs coding agents. It is pre-release: `0.0.1` ships the CLI and daemon
skeletons while the Slice 1 core lands. See [docs/plan/s1.md](docs/plan/s1.md);
releases are described in [docs/release.md](docs/release.md).

## Install

Linux only (x86_64 and aarch64). `install.sh` and the npm package install the
GitHub Release binaries `tomte`, `tomted` and the `tm` alias, and check the
release tarball against the release's `SHA256SUMS` before unpacking it.

```sh
# Static binaries into ~/.local/bin (override with TOMTE_INSTALL_DIR)
curl -fsSL https://raw.githubusercontent.com/ayagmar/tomte/main/install.sh | sh

# npm wrapper that downloads the same release binaries
npm install -g tomte

# Build from source
cargo install --locked tomte tomted
```

`install.sh` reads `TOMTE_VERSION` (a tag such as `v0.0.1`; default: latest
release) and `TOMTE_INSTALL_DIR`. `cargo install` builds `tomte` and `tomted`
from the crates.io sources instead; it does not download or check the release
tarball, and it does not create the `tm` alias.

## License

Licensed under either of MIT or Apache-2.0, at your option.
