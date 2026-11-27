'use strict';
// Runs a native Tomte binary, installing it first if postinstall was skipped
// (for example `npm install --ignore-scripts`, or pnpm's default).

const { spawn } = require('node:child_process');
const { install, binaryPath } = require('./install');

async function run(name) {
  await install();
  const child = spawn(binaryPath(name), process.argv.slice(2), { stdio: 'inherit' });
  for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
    process.on(sig, () => child.kill(sig));
  }
  child.on('error', (err) => {
    process.stderr.write(`tomte: cannot run ${name}: ${err.message}\n`);
    process.exitCode = 1;
  });
  child.on('exit', (code, signal) => {
    if (signal) {
      process.removeAllListeners(signal);
      process.kill(process.pid, signal);
    } else {
      process.exitCode = code;
    }
  });
}

module.exports = (name) =>
  run(name).catch((err) => {
    process.stderr.write(`tomte: ${err.message}\n`);
    process.exitCode = 1;
  });
