'use strict';
// Downloads the release tarball matching this package's version, checks it
// against the release's SHA256SUMS, and unpacks it into native/.
// Logs go to stderr: tomted reserves stdout for protocol output.

const { createHash } = require('node:crypto');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const REPO = 'ayagmar/tomte';
const { version } = require('../package.json');
const PKG_DIR = path.join(__dirname, '..');
const NATIVE_DIR = path.join(PKG_DIR, 'native');
const BINARIES = ['tomte', 'tomted'];

const TARGETS = {
  x64: 'x86_64-unknown-linux-musl',
  arm64: 'aarch64-unknown-linux-musl',
};

function target() {
  const t = process.platform === 'linux' ? TARGETS[process.arch] : undefined;
  if (!t) {
    throw new Error(`unsupported platform ${process.platform}-${process.arch}; Tomte ships Linux x64 and arm64`);
  }
  return t;
}

function binaryPath(name) {
  return path.join(NATIVE_DIR, `tomte-${target()}`, name);
}

function installed() {
  return BINARIES.every((b) => fs.existsSync(binaryPath(b)));
}

async function download(url) {
  const res = await fetch(url);
  if (!res.ok) throw new Error(`download failed: ${url} (HTTP ${res.status})`);
  return Buffer.from(await res.arrayBuffer());
}

function expectedSha256(sums, asset) {
  for (const line of sums.split('\n')) {
    const [hash, file] = line.trim().split(/\s+/);
    if (file === asset || file === `*${asset}`) return hash;
  }
  throw new Error(`SHA256SUMS has no entry for ${asset}`);
}

async function install() {
  if (installed()) return;
  const t = target();
  const asset = `tomte-${t}.tar.gz`;
  const base = process.env.TOMTE_DOWNLOAD_BASE || `https://github.com/${REPO}/releases/download/v${version}`;

  process.stderr.write(`tomte: downloading ${asset} (v${version})\n`);
  const [tarball, sums] = await Promise.all([download(`${base}/${asset}`), download(`${base}/SHA256SUMS`)]);
  const expected = expectedSha256(sums.toString('utf8'), asset);
  const actual = createHash('sha256').update(tarball).digest('hex');
  if (expected !== actual) {
    throw new Error(`checksum mismatch for ${asset}: expected ${expected}, got ${actual}`);
  }

  // Unpack into a private staging dir, then rename into place, so a concurrent
  // or interrupted install never leaves a half-written native/.
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'tomte-npm-'));
  const staging = fs.mkdtempSync(path.join(PKG_DIR, '.native-'));
  try {
    const file = path.join(tmp, asset);
    fs.writeFileSync(file, tarball);
    execFileSync('tar', ['-xzf', file, '-C', staging], { stdio: ['ignore', 'ignore', 'inherit'] });
    for (const b of BINARIES) {
      if (!fs.existsSync(path.join(staging, `tomte-${t}`, b))) throw new Error(`${asset} does not contain ${b}`);
    }
    // mkdtemp makes staging 0700. Open it up only now, after verification and
    // unpacking, so a global install is usable by every user.
    fs.chmodSync(path.join(staging, `tomte-${t}`), 0o755);
    for (const b of BINARIES) fs.chmodSync(path.join(staging, `tomte-${t}`, b), 0o755);
    fs.chmodSync(staging, 0o755);
    try {
      fs.renameSync(staging, NATIVE_DIR);
    } catch (err) {
      // Another process won the race; its copy passed the same check.
      if (!installed()) throw err;
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
    fs.rmSync(staging, { recursive: true, force: true });
  }
}

module.exports = { install, binaryPath };

if (require.main === module) {
  install().catch((err) => {
    process.stderr.write(`tomte: ${err.message}\n`);
    process.exitCode = 1;
  });
}
