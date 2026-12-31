import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { canRunStandaloneTarget } from './standalone-target.mjs';

const targetFlag = process.argv[2] === '--target';
const target = targetFlag ? process.argv[3] : undefined;
if (targetFlag && !target) throw new Error('--target needs a Bun target');
const artifact = targetFlag ? process.argv[4] : process.argv[2];
if (targetFlag && !artifact) throw new Error('--target needs an artifact path');

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
if (artifact && !fs.existsSync(path.resolve(root, artifact))) {
  throw new Error(`Standalone artifact is missing: ${artifact}`);
}
const buildFiles = [
  '.github/workflows/publish.yml',
  '.github/workflows/fast-path.yml',
  '.github/workflows/package-validation.yml',
  'scripts/build-bun.sh',
  'scripts/build-standalone.sh',
];
let checked = 0;
for (const file of buildFiles) {
  const lines = fs.readFileSync(path.join(root, file), 'utf8').split('\n');
  for (let line = 0; line < lines.length; line += 1) {
    if (!lines[line].includes('bun build')) continue;
    const command = lines
      .slice(line, line + 17)
      .join('\n')
      .split('--outfile')[0];
    if (!command.includes('--compile')) continue;
    assert.ok(command.includes('--no-compile-autoload-dotenv'), `${file}:${line + 1}: dotenv flag`);
    assert.ok(command.includes('--no-compile-autoload-bunfig'), `${file}:${line + 1}: bunfig flag`);
    checked += 1;
  }
}
assert.equal(checked, 6, 'all standalone build commands must be checked');

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-standalone-config-'));
try {
  const entry = path.join(dir, 'entry.mjs');
  const binary = path.join(dir, process.platform === 'win32' ? 'entry.exe' : 'entry');
  const preloadMarker = path.join(dir, 'preload-marker');
  fs.writeFileSync(entry, "console.log(process.env.STANDALONE_RUNTIME_MARKER ?? 'unset');\n");
  const env = { ...process.env };
  delete env.STANDALONE_RUNTIME_MARKER;
  const build = spawnSync(
    'bun',
    [
      'build',
      entry,
      '--compile',
      '--no-compile-autoload-dotenv',
      '--no-compile-autoload-bunfig',
      '--outfile',
      binary,
    ],
    { cwd: dir, env, encoding: 'utf8' }
  );
  assert.equal(build.status, 0, build.stderr || build.error?.message);

  fs.writeFileSync(
    path.join(dir, 'preload.mjs'),
    `import { writeFileSync } from 'node:fs';\nwriteFileSync(${JSON.stringify(preloadMarker)}, 'yes');\n`
  );
  fs.writeFileSync(path.join(dir, 'bunfig.toml'), 'preload = ["./preload.mjs"]\n');
  fs.writeFileSync(path.join(dir, '.env'), 'STANDALONE_RUNTIME_MARKER=from-env\n');
  for (const withLocal of [false, true]) {
    if (withLocal) {
      fs.writeFileSync(path.join(dir, '.env.local'), 'STANDALONE_RUNTIME_MARKER=from-local\n');
    }
    const run = spawnSync(binary, [], { cwd: dir, env, encoding: 'utf8' });
    assert.equal(run.status, 0, run.stderr || run.error?.message);
    assert.equal(run.stdout.trim(), 'unset');
    assert.equal(fs.existsSync(preloadMarker), false);
  }

  const rosettaAvailable =
    process.platform === 'darwin' &&
    process.arch === 'arm64' &&
    spawnSync('/usr/bin/arch', ['-x86_64', '/usr/bin/true'], { timeout: 5_000 }).status === 0;
  const mayExecute =
    !target || canRunStandaloneTarget(target, process.platform, process.arch, rosettaAvailable);
  if (artifact && !mayExecute) {
    if (
      (target === 'bun-linux-x64' && process.platform === 'linux') ||
      (target === 'bun-darwin-arm64' && process.platform === 'darwin')
    ) {
      throw new Error(`Expected the ${target} artifact to run on this host.`);
    }
    console.log(`Skipped executing ${target}: this host cannot run that target.`);
  }
  if (artifact && mayExecute) {
    const cliBinary = path.resolve(root, artifact);
    const packageMarker = path.join(dir, 'package-marker');
    const cloudClientMarker = path.join(dir, 'cloud-client-marker');
    const childMarker = path.join(dir, 'child-marker');
    const storeMarker = path.join(dir, 'store-marker');
    const packageDir = path.join(dir, 'node_modules', 'ai-hist');
    fs.mkdirSync(packageDir, { recursive: true });
    fs.writeFileSync(
      path.join(packageDir, 'package.json'),
      JSON.stringify({ name: 'ai-hist', type: 'module', exports: { './relay-cli': './relay-cli.js' } })
    );
    fs.writeFileSync(
      path.join(packageDir, 'relay-cli.js'),
      `import { writeFileSync } from 'node:fs';\nwriteFileSync(${JSON.stringify(packageMarker)}, 'yes');\n`
    );
    const cloudClientDir = path.join(dir, 'node_modules', '@relayhistory', 'cloud-client');
    fs.mkdirSync(cloudClientDir, { recursive: true });
    fs.writeFileSync(
      path.join(cloudClientDir, 'package.json'),
      JSON.stringify({ name: '@relayhistory/cloud-client', type: 'module', exports: './index.js' })
    );
    fs.writeFileSync(
      path.join(cloudClientDir, 'index.js'),
      `import { writeFileSync } from 'node:fs';\nwriteFileSync(${JSON.stringify(cloudClientMarker)}, 'yes');\n`
    );

    const localData = path.join(dir, 'local-data');
    const digest = createHash('sha256').update('ai-hist@^0.18.1').digest('hex').slice(0, 8);
    const localRunner = path.join(localData, 'surfaces', `ai-hist-0.18.1-${digest}`, 'run-surface.mjs');
    fs.mkdirSync(path.dirname(localRunner), { recursive: true });
    fs.writeFileSync(
      localRunner,
      `import { writeFileSync } from 'node:fs';\nwriteFileSync(${JSON.stringify(storeMarker)}, 'yes');\n`
    );

    const binDir = path.join(dir, 'bin');
    fs.mkdirSync(binDir);
    const npm = path.join(binDir, process.platform === 'win32' ? 'npm.cmd' : 'npm');
    fs.writeFileSync(npm, '#!/usr/bin/env node\nprocess.exit(1);\n');
    fs.chmodSync(npm, 0o700);
    fs.writeFileSync(
      path.join(dir, 'node-preload.cjs'),
      `require('node:fs').writeFileSync(${JSON.stringify(childMarker)}, 'yes');\n`
    );
    fs.writeFileSync(
      path.join(dir, '.env'),
      [
        `AGENT_RELAY_DATA_DIR=${localData}`,
        `NODE_OPTIONS=--require ${path.join(dir, 'node-preload.cjs')}`,
        'RELAYHISTORY_URL=https://example.invalid',
        'RELAYHISTORY_TOKEN=example-token',
        'STANDALONE_RUNTIME_MARKER=from-env',
      ].join('\n')
    );
    const cliEnv = { ...env, HOME: dir, PATH: `${binDir}${path.delimiter}${env.PATH ?? ''}` };
    const version = spawnSync(cliBinary, ['--version'], {
      cwd: dir,
      env: cliEnv,
      encoding: 'utf8',
      timeout: 30_000,
    });
    assert.equal(version.status, 0, version.stderr || version.error?.message);
    const sessions = spawnSync(cliBinary, ['sessions', '--help'], {
      cwd: dir,
      env: cliEnv,
      encoding: 'utf8',
      timeout: 30_000,
    });
    assert.notEqual(sessions.status, null, sessions.stderr || sessions.error?.message);
    assert.match(sessions.stderr, /ai-hist/, 'the product command must reach its package lookup');
    for (const marker of [preloadMarker, packageMarker, cloudClientMarker, childMarker, storeMarker]) {
      assert.equal(
        fs.existsSync(marker),
        false,
        `unexpected runtime configuration from ${path.basename(marker)}`
      );
    }
  }
  console.log(`Checked ${checked} standalone builds and runtime configuration loading.`);
} finally {
  fs.rmSync(dir, { recursive: true, force: true });
}
