'use strict';
// Black-box tests of the npm wrapper: a copy of the package runs against a
// local HTTP "release" with fake binaries, under a temporary HOME.

const test = require('node:test');
const assert = require('node:assert');
const { createHash } = require('node:crypto');
const { execFileSync, spawn } = require('node:child_process');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');

const PKG = path.join(__dirname, '..');
const TARGET = { x64: 'x86_64-unknown-linux-musl', arm64: 'aarch64-unknown-linux-musl' }[process.arch];
const ASSET = `tomte-${TARGET}.tar.gz`;

function makeRelease(dir) {
  const stage = path.join(dir, 'stage', `tomte-${TARGET}`);
  fs.mkdirSync(stage, { recursive: true });
  for (const bin of ['tomte', 'tomted']) {
    fs.writeFileSync(path.join(stage, bin), `#!/bin/sh\necho "${bin} 0.0.0-test $*"\nexit 3\n`, { mode: 0o755 });
  }
  const release = path.join(dir, 'release');
  fs.mkdirSync(release);
  execFileSync('tar', ['-czf', path.join(release, ASSET), '-C', path.join(dir, 'stage'), `tomte-${TARGET}`]);
  const sha = createHash('sha256').update(fs.readFileSync(path.join(release, ASSET))).digest('hex');
  fs.writeFileSync(path.join(release, 'SHA256SUMS'), `${sha}  ${ASSET}\n`);
  return release;
}

function serve(root) {
  const server = http.createServer((req, res) => {
    const file = path.join(root, path.basename(req.url));
    if (!fs.existsSync(file)) return res.writeHead(404).end();
    res.writeHead(200).end(fs.readFileSync(file));
  });
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server)));
}

function copyPackage(dir) {
  const pkg = path.join(dir, 'pkg');
  for (const entry of ['package.json', 'bin', 'lib']) {
    fs.cpSync(path.join(PKG, entry), path.join(pkg, entry), { recursive: true });
  }
  return pkg;
}

// Runs a bin shim asynchronously so the in-process HTTP server can answer.
function runBin(pkg, bin, base, args) {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'tomte-home-'));
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [path.join(pkg, 'bin', bin), ...args], {
      env: { PATH: process.env.PATH, HOME: home, TOMTE_DOWNLOAD_BASE: base },
    });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (d) => (stdout += d));
    child.stderr.on('data', (d) => (stderr += d));
    child.on('exit', (status) => {
      fs.rmSync(home, { recursive: true, force: true });
      resolve({ status, stdout, stderr });
    });
  });
}

async function withRelease(mutate, fn) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tomte-npm-test-'));
  const release = makeRelease(dir);
  mutate(release);
  const server = await serve(release);
  try {
    await fn(copyPackage(dir), `http://127.0.0.1:${server.address().port}`);
  } finally {
    server.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

// Catches: binary not downloaded on first run, args or exit code not passed
// through, or the shim writing to stdout (tomted reserves it for protocol output).
test('first run installs the verified binary and passes args, exit code and stdout through', async () => {
  await withRelease(() => {}, async (pkg, base) => {
    const first = await runBin(pkg, 'tomted.js', base, ['--x']);
    assert.strictEqual(first.stdout, 'tomted 0.0.0-test --x\n', first.stderr);
    assert.strictEqual(first.status, 3);
    assert.match(first.stderr, /downloading/);

    // Catches native/ keeping mkdtemp's 0700 mode, which breaks global installs for other users.
    const mode = (p) => fs.statSync(p).mode & 0o777;
    const native = path.join(pkg, 'native');
    assert.strictEqual(mode(native), 0o755);
    assert.strictEqual(mode(path.join(native, `tomte-${TARGET}`)), 0o755);
    for (const bin of ['tomte', 'tomted']) {
      assert.strictEqual(mode(path.join(native, `tomte-${TARGET}`, bin)), 0o755);
    }

    const again = await runBin(pkg, 'tomte.js', base, ['--version']);
    assert.strictEqual(again.stdout, 'tomte 0.0.0-test --version\n');
    assert.doesNotMatch(again.stderr, /downloading/, 'second run must reuse the installed binary');
  });
});

// Catches the checksum check being skipped or applied after unpacking.
test('a tarball that fails SHA-256 verification is never installed', async () => {
  await withRelease((release) => fs.appendFileSync(path.join(release, ASSET), 'x'), async (pkg, base) => {
    const r = await runBin(pkg, 'tomte.js', base, ['--version']);
    assert.strictEqual(r.status, 1);
    assert.match(r.stderr, /checksum mismatch/);
    assert.strictEqual(r.stdout, '');
    assert.ok(!fs.existsSync(path.join(pkg, 'native')), 'native/ must not exist after a failed check');
  });
});

// Catches a missing SHA256SUMS entry being treated as "nothing to check".
test('a SHA256SUMS without an entry for the asset is refused', async () => {
  await withRelease((release) => fs.writeFileSync(path.join(release, 'SHA256SUMS'), ''), async (pkg, base) => {
    const r = await runBin(pkg, 'tomte.js', base, []);
    assert.strictEqual(r.status, 1);
    assert.match(r.stderr, /no entry for/);
    assert.ok(!fs.existsSync(path.join(pkg, 'native')));
  });
});
