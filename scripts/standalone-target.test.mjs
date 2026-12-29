import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { canRunStandaloneTarget } from './standalone-target.mjs';

test('artifact execution requires a matching host and target', () => {
  assert.equal(canRunStandaloneTarget('bun-linux-arm64', 'linux', 'x64'), false);
  assert.equal(canRunStandaloneTarget('bun-linux-arm64', 'linux', 'arm64'), true);
  assert.equal(canRunStandaloneTarget('bun-linux-x64', 'linux', 'x64'), true);
  assert.equal(canRunStandaloneTarget('bun-darwin-x64', 'darwin', 'arm64'), false);
  assert.equal(canRunStandaloneTarget('bun-darwin-x64', 'darwin', 'arm64', true), true);
  assert.equal(canRunStandaloneTarget('bun-darwin-arm64', 'darwin', 'arm64'), true);
  assert.equal(canRunStandaloneTarget('bun-windows-x64', 'linux', 'x64'), false);
  assert.equal(canRunStandaloneTarget('bun-windows-x64', 'win32', 'x64'), true);
});

test('release workflows provide the target and artifact to the runtime check', () => {
  const fastPath = fs.readFileSync(new URL('../.github/workflows/fast-path.yml', import.meta.url), 'utf8');
  assert.match(fastPath, /verify-standalone-runtime-config\.mjs --target "\$TARGET" "\$BIN"/);
  assert.match(fastPath, /TARGET: \$\{\{ matrix\.target \}\}/);
  assert.match(fastPath, /BIN: release-binaries\/\$\{\{ matrix\.binary_name \}\}/);
  const publish = fs.readFileSync(new URL('../.github/workflows/publish.yml', import.meta.url), 'utf8');
  assert.match(
    publish,
    /TARGET: \$\{\{ matrix\.target \}\}\r?\n +BINARY_NAME: \$\{\{ matrix\.binary_name \}\}\r?\n +run: node scripts\/verify-standalone-runtime-config\.mjs --target "\$TARGET" "release-binaries\/\$\{BINARY_NAME\}"/
  );
});

test('the runtime check rejects a missing artifact and reports an incompatible target', () => {
  const script = fileURLToPath(new URL('./verify-standalone-runtime-config.mjs', import.meta.url));
  const root = fileURLToPath(new URL('../', import.meta.url));
  const missing = spawnSync(process.execPath, [script, '--target', 'bun-darwin-arm64'], {
    cwd: root,
    encoding: 'utf8',
  });
  assert.notEqual(missing.status, 0);
  assert.match(missing.stderr, /artifact path/);
  const incompatibleTarget = process.platform === 'win32' ? 'bun-linux-x64' : 'bun-windows-x64';
  const skipped = spawnSync(
    process.execPath,
    [script, '--target', incompatibleTarget, 'scripts/standalone-target.test.mjs'],
    { cwd: root, encoding: 'utf8' }
  );
  assert.equal(skipped.status, 0, skipped.stderr);
  assert.ok(skipped.stdout.includes(`Skipped executing ${incompatibleTarget}`));
});
