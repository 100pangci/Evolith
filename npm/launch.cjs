#!/usr/bin/env node
// SPDX-License-Identifier: MPL-2.0
// npm is only a distribution entrypoint; no agent functionality lives here.
const { spawnSync } = require('node:child_process');
const { dirname, join } = require('node:path');
const target = `evolith-${process.platform}-${process.arch}`;
const supported = ['linux-x64','linux-arm64','darwin-x64','darwin-arm64','win32-x64','win32-arm64'];
if (!supported.includes(`${process.platform}-${process.arch}`)) {
  console.error('Evolith does not have a native build for this platform.');
  process.exit(1);
}
let root;
try { root = dirname(require.resolve(`${target}/package.json`)); }
catch (_) {
  console.error(`Missing native distribution ${target}; reinstall Evolith with optional dependencies enabled.`);
  process.exit(1);
}
const executable = join(root, process.platform === 'win32' ? 'evolith.exe' : 'evolith');
const result = spawnSync(executable, process.argv.slice(2), { stdio: 'inherit', windowsHide: false });
if (result.error) { console.error(result.error.message); process.exit(1); }
if (result.signal) {
  process.kill(process.pid, result.signal);
} else {
  process.exit(result.status ?? 1);
}
