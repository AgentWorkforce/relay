import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { build } from 'esbuild';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';

const SOURCE = path.resolve(import.meta.dirname, '..');

describe.skipIf(process.platform === 'win32')('bundled into another program', () => {
  let dir: string;

  beforeEach(() => {
    dir = fs.mkdtempSync(path.join(os.tmpdir(), 'cb-bundle-'));
  });

  afterEach(() => {
    fs.rmSync(dir, { recursive: true, force: true });
  });

  it("asks for its own release, not the one in the host's package.json", { timeout: 60_000 }, async () => {
    // A copy, so that it can be given a new version as a release does, and built.
    const copy = path.join(dir, 'core-bridge');
    for (const name of ['src', 'scripts', 'tsconfig.json', 'tsconfig.type-tests.json']) {
      fs.cpSync(path.join(SOURCE, name), path.join(copy, name), { recursive: true });
    }
    const manifest = JSON.parse(fs.readFileSync(path.join(SOURCE, 'package.json'), 'utf8')) as object;
    fs.writeFileSync(path.join(copy, 'package.json'), JSON.stringify({ ...manifest, version: '99.1.2' }));
    fs.symlinkSync(path.resolve(SOURCE, '../../node_modules'), path.join(copy, 'node_modules'));
    execFileSync('npm', ['run', 'build'], { cwd: copy, stdio: 'pipe' });

    const host = path.join(dir, 'host');
    fs.mkdirSync(path.join(host, 'node_modules/@agent-relay'), { recursive: true });
    fs.symlinkSync(copy, path.join(host, 'node_modules/@agent-relay/core-bridge'));
    fs.writeFileSync(path.join(host, 'package.json'), '{"version":"0.1.0","type":"module"}');
    const outfile = path.join(host, 'bin/plugin.js');
    await build({
      stdin: {
        contents: `
          import { ensureObserveBinary } from '@agent-relay/core-bridge/install';
          const download = async (url) => { console.log(url); throw new Error('offline'); };
          await ensureObserveBinary({
            env: {},
            home: ${JSON.stringify(dir)},
            platform: { platform: 'linux', arch: 'x64', musl: false },
            download,
          });`,
        resolveDir: host,
      },
      bundle: true,
      platform: 'node',
      format: 'esm',
      outfile,
      logLevel: 'silent',
    });

    expect(execFileSync(process.execPath, [outfile], { encoding: 'utf8' }).trim()).toBe(
      'https://github.com/AgentWorkforce/relay/releases/download/v99.1.2/agent-relay-node-99.1.2-linux-x64.sha256'
    );
  });
});
