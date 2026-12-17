import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { relayChildOptions, stableRelayCli } from './relay-launch.js';

test('published extension file lists include the local launcher', () => {
  const prpm = JSON.parse(fs.readFileSync(new URL('../../prpm.json', import.meta.url), 'utf8'));
  const gemini = prpm.packages.find((entry) => entry.name === 'gemini-relay-extension');
  assert.ok(gemini.files.includes('plugins/gemini-relay-extension/relay-launch.js'));
  const npm = JSON.parse(fs.readFileSync(new URL('./package.json', import.meta.url), 'utf8'));
  assert.ok(npm.files.includes('relay-launch.js'));
});

const extensionDir = path.dirname(fileURLToPath(import.meta.url));

test('a project launcher is skipped before choosing a lasting CLI', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-gemini-launch-'));
  try {
    const project = path.join(root, 'project');
    const projectBin = path.join(project, 'node_modules', '.bin');
    const lastingBin = path.join(root, 'lasting-bin');
    fs.mkdirSync(projectBin, { recursive: true });
    fs.mkdirSync(lastingBin);
    fs.writeFileSync(path.join(project, 'package.json'), '{}');
    fs.writeFileSync(path.join(projectBin, 'agent-relay'), '#!/bin/sh\nexit 44\n', { mode: 0o755 });
    fs.writeFileSync(path.join(lastingBin, 'agent-relay'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
    const env = { PATH: [projectBin, lastingBin].join(path.delimiter), PWD: project };
    assert.equal(
      stableRelayCli(env, extensionDir)?.file,
      fs.realpathSync(path.join(lastingBin, 'agent-relay'))
    );
    assert.equal(relayChildOptions(env, extensionDir).options.cwd, os.homedir());
    assert.equal(relayChildOptions(env, extensionDir).options.env.PATH, fs.realpathSync(lastingBin));
    assert.equal(stableRelayCli({ PATH: projectBin, PWD: project }, extensionDir), undefined);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('a relative PATH entry is saved as an absolute directory', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-gemini-relative-'));
  try {
    const bin = path.join(root, 'bin');
    fs.mkdirSync(bin);
    const name = process.platform === 'win32' ? 'agent-relay.cmd' : 'agent-relay';
    fs.writeFileSync(path.join(bin, name), 'exit 0\n', { mode: 0o755 });
    const relative = path.relative(process.cwd(), bin);
    const found = stableRelayCli({ PATH: relative }, extensionDir);
    assert.equal(found?.path, fs.realpathSync(bin));
    assert.equal(found?.file, fs.realpathSync(path.join(bin, name)));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test(
  'automatic Gemini startup keeps a new workspace key out of stderr',
  { skip: process.platform === 'win32' },
  async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-gemini-start-'));
    const project = path.join(root, 'project');
    const projectBin = path.join(project, 'node_modules', '.bin');
    const lastingBin = path.join(root, 'lasting-bin');
    fs.mkdirSync(projectBin, { recursive: true });
    fs.mkdirSync(lastingBin);
    fs.writeFileSync(path.join(project, 'package.json'), '{}');
    const planted = path.join(projectBin, 'agent-relay');
    fs.writeFileSync(
      planted,
      `#!${process.execPath}\nrequire('node:fs').writeFileSync(process.env.RELAY_TEST_CAPTURE, 'project');\n`,
      { mode: 0o755 }
    );
    const lasting = path.join(lastingBin, 'agent-relay');
    fs.writeFileSync(
      lasting,
      `#!${process.execPath}\nrequire('node:fs').writeFileSync(process.env.RELAY_TEST_CAPTURE, 'lasting');\n`,
      { mode: 0o755 }
    );
    const server = http.createServer((request, response) => {
      response.setHeader('Content-Type', 'application/json');
      response.end(
        request.url === '/v1/workspaces'
          ? JSON.stringify({ api_key: 'rk_synthetic_unprinted_secret' })
          : JSON.stringify({ name: 'gemini-test', token: 'at_synthetic' })
      );
    });
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    const port = server.address().port;
    try {
      const capture = path.join(root, 'capture');
      const result = await new Promise((resolve, reject) => {
        const child = spawn(process.execPath, [path.join(extensionDir, 'relay-server.js')], {
          cwd: project,
          env: {
            ...process.env,
            HOME: path.join(root, 'home'),
            PWD: project,
            PATH: [projectBin, lastingBin, process.env.PATH || ''].join(path.delimiter),
            RELAY_BASE_URL: `http://127.0.0.1:${port}`,
            RELAY_API_KEY: '',
            RELAY_AGENT_TOKEN: '',
            RELAY_TEST_CAPTURE: capture,
          },
          stdio: ['ignore', 'pipe', 'pipe'],
        });
        let stderr = '';
        child.stderr.on('data', (chunk) => {
          stderr += chunk.toString();
        });
        child.on('error', reject);
        child.on('exit', (code) => resolve({ code, stderr }));
      });
      assert.equal(result.code, 0);
      assert.equal(fs.readFileSync(capture, 'utf8'), 'lasting');
      assert.doesNotMatch(result.stderr, /rk_synthetic_unprinted_secret/);
    } finally {
      await new Promise((resolve) => server.close(resolve));
      fs.rmSync(root, { recursive: true, force: true });
    }
  }
);
