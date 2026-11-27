# tomte (npm)

npm wrapper for [Tomte](https://github.com/ayagmar/tomte), an evidence-driven
change authorization engine for coding agents. Linux x64 and arm64 only.

```sh
npm install -g tomte
tomte --version   # also available as `tm`; the daemon is `tomted`
```

On install (or on first run, if install scripts were skipped) the package
downloads the matching `v<version>` release tarball from GitHub Releases and
checks it against the release's `SHA256SUMS` before unpacking. A mismatch
aborts without installing anything.

Licensed under either of MIT or Apache-2.0, at your option.
