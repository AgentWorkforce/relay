import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { afterEach, expect, it, vi } from 'vitest';

import { ensureManagedCli, installEnvironment, safeNpmInstall } from './managed-cli-install.js';
import type { ToolContext } from './agent-tools-mcp.js';

const folders: string[] = [];
afterEach(() => {
  for (const folder of folders) fs.rmSync(folder, { recursive: true, force: true });
  folders.length = 0;
});

it('keeps package settings and project launchers out of the install environment', () => {
  const clean = installEnvironment({
    PATH: ['/project/node_modules/.bin', '/usr/bin', '/parent/node_modules/.bin'].join(path.delimiter),
    npm_config_registry: 'https://example.invalid',
    NPM_CONFIG_SCRIPT_SHELL: '/project/shell',
    NODE_OPTIONS: '--require /project/preload.js',
    HOME: '/home/person',
  });
  expect(clean.PATH).toBe('/usr/bin');
  expect(clean.HOME).toBe('/home/person');
  expect(clean.npm_config_registry).toBeUndefined();
  expect(clean.NPM_CONFIG_SCRIPT_SHELL).toBeUndefined();
  expect(clean.NODE_OPTIONS).toBeUndefined();
});

it('uses an absolute npm prefix even when the configured folder is relative', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-relative-prefix-'));
  folders.push(home);
  const absolute = path.join(home, 'installed');
  const relative = path.relative(process.cwd(), absolute);
  const run = vi.fn((_binary: string, args: string[], options: { cwd: string }) => {
    expect(options.cwd).toBe(absolute);
    expect(args[args.indexOf('--prefix') + 1]).toBe(absolute);
    return Buffer.alloc(0);
  });
  safeNpmInstall(
    relative,
    'agent-relay@18.23.0',
    { home, projectRoot: path.join(home, 'project'), env: {} },
    { npm: process.execPath, run: run as never }
  );
  expect(run).toHaveBeenCalledOnce();
});

it('does not save a temporary Node executable for MCP', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-temporary-node-'));
  folders.push(home);
  expect(() =>
    ensureManagedCli({ home, projectRoot: path.join(home, 'project'), env: {} }, '18.23.0', {
      node: path.join(home, '_npx', 'copy', 'node'),
    })
  ).toThrow('temporary or project folder');
});

it('installs an exact CLI version privately and repairs a changed Node path', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-managed-cli-'));
  folders.push(home);
  const ctx: ToolContext = {
    home,
    projectRoot: path.join(home, 'project'),
    env: {
      AGENT_RELAY_HOME: path.join(home, 'relay'),
      PATH: [path.join(home, 'project', 'node_modules', '.bin'), path.join(home, 'system-bin')].join(
        path.delimiter
      ),
      npm_config_registry: 'https://example.invalid',
    },
  };
  const run = vi.fn((_command: string, args: string[], options: { env: NodeJS.ProcessEnv; cwd: string }) => {
    expect(args).toContain('agent-relay@18.23.0');
    expect(options.env.npm_config_registry).toBeUndefined();
    expect(options.env.PATH).toBe(path.join(home, 'system-bin'));
    expect(options.cwd).toMatch(/[/\\]cli[/\\]\.18\.23\.0-/);
    const packageRoot = path.join(options.cwd, 'node_modules', 'agent-relay');
    fs.mkdirSync(path.join(packageRoot, 'dist', 'cli'), { recursive: true });
    fs.writeFileSync(
      path.join(packageRoot, 'package.json'),
      JSON.stringify({ name: 'agent-relay', version: '18.23.0' })
    );
    fs.writeFileSync(path.join(packageRoot, 'dist', 'cli', 'index.js'), '');
    return Buffer.alloc(0);
  });
  const firstNode = path.join(home, 'old-node');
  const secondNode = path.join(home, 'new-node');
  const verify = vi.fn(() => Buffer.alloc(0));
  const first = ensureManagedCli(ctx, '18.23.0', {
    node: firstNode,
    npm: process.execPath,
    run: run as never,
    verify: verify as never,
  });
  expect(first.command).toBe(firstNode);
  expect(first.args[0]).toBe(
    path.join(home, 'relay', 'cli', '18.23.0', 'node_modules', 'agent-relay', 'dist', 'cli', 'index.js')
  );
  const repaired = ensureManagedCli(ctx, '18.23.0', {
    node: secondNode,
    npm: process.execPath,
    run: run as never,
    verify: verify as never,
  });
  expect(repaired.command).toBe(secondNode);
  expect(run).toHaveBeenCalledTimes(1);
  expect(verify).toHaveBeenCalledTimes(1);
});

it('ignores an unfinished install and publishes only a verified staged package', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-staged-cli-'));
  folders.push(home);
  const prefix = path.join(home, 'relay', 'cli', '18.23.0');
  const oldEntry = path.join(prefix, 'node_modules', 'agent-relay', 'dist', 'cli', 'index.js');
  fs.mkdirSync(path.dirname(oldEntry), { recursive: true });
  fs.writeFileSync(oldEntry, 'incomplete');
  fs.writeFileSync(
    path.join(prefix, 'node_modules', 'agent-relay', 'package.json'),
    JSON.stringify({ name: 'agent-relay', version: '18.23.0' })
  );
  const ctx: ToolContext = {
    home,
    projectRoot: path.join(home, 'project'),
    env: { AGENT_RELAY_HOME: path.join(home, 'relay') },
  };
  let fail = true;
  const run = vi.fn((_command: string, _args: string[], options: { cwd: string }) => {
    const packageRoot = path.join(options.cwd, 'node_modules', 'agent-relay');
    fs.mkdirSync(path.join(packageRoot, 'dist', 'cli'), { recursive: true });
    fs.writeFileSync(
      path.join(packageRoot, 'package.json'),
      JSON.stringify({ name: 'agent-relay', version: '18.23.0' })
    );
    fs.writeFileSync(path.join(packageRoot, 'dist', 'cli', 'index.js'), 'console.log("18.23.0")');
    if (fail) throw new Error('interrupted');
    return Buffer.alloc(0);
  });
  const install = () =>
    ensureManagedCli(ctx, '18.23.0', { node: process.execPath, npm: process.execPath, run: run as never });
  expect(install).toThrow('Installing Relay for MCP failed');
  expect(fs.existsSync(path.join(prefix, '.ready'))).toBe(false);
  fail = false;
  const launch = install();
  expect(launch.args[0]).toBe(oldEntry);
  expect(fs.readFileSync(path.join(prefix, '.ready'), 'utf8')).toBe('18.23.0');
  expect(run).toHaveBeenCalledTimes(2);
  expect(install().args[0]).toBe(oldEntry);
  expect(run).toHaveBeenCalledTimes(2);
  expect(fs.readdirSync(path.dirname(prefix)).filter((name) => name.startsWith('.18.23.0-'))).toEqual([]);
});

it('continues when an old npm folder is busy and cleans it on a later no-install run', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-busy-cli-'));
  folders.push(home);
  const prefix = path.join(home, 'relay', 'cli', '18.23.0');
  fs.mkdirSync(path.dirname(prefix), { recursive: true });
  const abandoned = fs.mkdtempSync(path.join(path.dirname(prefix), '.18.23.0-'));
  const anotherVersion = fs.mkdtempSync(path.join(path.dirname(prefix), '.18.23.0-next.1-'));
  const ctx: ToolContext = {
    home,
    projectRoot: path.join(home, 'project'),
    env: { AGENT_RELAY_HOME: path.join(home, 'relay') },
  };
  const run = vi.fn((_command: string, _args: string[], options: { cwd: string }) => {
    const packageRoot = path.join(options.cwd, 'node_modules', 'agent-relay');
    fs.mkdirSync(path.join(packageRoot, 'dist', 'cli'), { recursive: true });
    fs.writeFileSync(
      path.join(packageRoot, 'package.json'),
      JSON.stringify({ name: 'agent-relay', version: '18.23.0' })
    );
    fs.writeFileSync(path.join(packageRoot, 'dist', 'cli', 'index.js'), '');
    return Buffer.alloc(0);
  });
  const realRemove = fs.rmSync.bind(fs);
  const remove = vi.spyOn(fs, 'rmSync').mockImplementation((file, options) => {
    if (String(file) === abandoned) {
      throw Object.assign(new Error('folder is busy'), { code: 'ENOTEMPTY' });
    }
    return realRemove(file, options);
  });
  const install = () =>
    ensureManagedCli(ctx, '18.23.0', {
      node: process.execPath,
      npm: process.execPath,
      run: run as never,
      verify: vi.fn(() => Buffer.alloc(0)) as never,
    });
  try {
    expect(install().args[0]).toContain(path.join(prefix, 'node_modules', 'agent-relay'));
    expect(fs.existsSync(abandoned)).toBe(true);
  } finally {
    remove.mockRestore();
  }
  expect(install().args[0]).toContain(path.join(prefix, 'node_modules', 'agent-relay'));
  expect(fs.existsSync(abandoned)).toBe(false);
  expect(fs.existsSync(anotherVersion)).toBe(true);
  expect(run).toHaveBeenCalledTimes(1);
});

it.skipIf(process.platform === 'win32')('saves a stable Node symlink from the clean PATH', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-node-path-'));
  folders.push(home);
  const bin = path.join(home, 'bin');
  fs.mkdirSync(bin);
  const stableNode = path.join(bin, 'node');
  fs.symlinkSync(process.execPath, stableNode);
  const projectBin = path.join(home, 'project', 'bin');
  fs.mkdirSync(projectBin, { recursive: true });
  fs.symlinkSync(process.execPath, path.join(projectBin, 'node'));
  const ctx: ToolContext = {
    home,
    projectRoot: path.join(home, 'project'),
    env: { AGENT_RELAY_HOME: path.join(home, 'relay'), PATH: [projectBin, bin].join(path.delimiter) },
  };
  const run = vi.fn((_command: string, _args: string[], options: { cwd: string }) => {
    const packageRoot = path.join(options.cwd, 'node_modules', 'agent-relay');
    fs.mkdirSync(path.join(packageRoot, 'dist', 'cli'), { recursive: true });
    fs.writeFileSync(
      path.join(packageRoot, 'package.json'),
      JSON.stringify({ name: 'agent-relay', version: '18.23.0' })
    );
    fs.writeFileSync(path.join(packageRoot, 'dist', 'cli', 'index.js'), '');
    return Buffer.alloc(0);
  });
  const launch = ensureManagedCli(ctx, '18.23.0', {
    npm: process.execPath,
    run: run as never,
    verify: vi.fn(() => Buffer.alloc(0)) as never,
  });
  expect(launch.command).toBe(stableNode);
});

it('shows npm error codes without registry credentials', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-npm-error-'));
  folders.push(home);
  const ctx: ToolContext = {
    home,
    projectRoot: path.join(home, 'project'),
    env: { AGENT_RELAY_HOME: path.join(home, 'relay') },
  };
  const run = vi.fn(() => {
    throw Object.assign(new Error('npm failed'), {
      stderr: Buffer.from(
        'npm error code E404\nnpm error 404 GET https://user:private-secret@registry.example/pkg?token=private-secret\nnpm error token=private-secret\n'
      ),
    });
  });
  expect(() =>
    ensureManagedCli(ctx, '18.23.0', { node: process.execPath, npm: process.execPath, run: run as never })
  ).toThrow('npm error code E404');
  expect(() =>
    ensureManagedCli(ctx, '18.23.0', { node: process.execPath, npm: process.execPath, run: run as never })
  ).not.toThrow('private-secret');
});

it.skipIf(process.platform === 'win32')(
  'starts the installed npm outside the project with a clean environment',
  () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-safe-npm-'));
    folders.push(home);
    const project = path.join(home, 'project');
    const projectBin = path.join(project, 'node_modules', '.bin');
    const systemBin = path.join(home, 'system-bin');
    fs.mkdirSync(projectBin, { recursive: true });
    fs.mkdirSync(systemBin);
    fs.writeFileSync(path.join(project, '.npmrc'), 'registry=https://example.invalid\n');
    fs.writeFileSync(path.join(projectBin, 'npm'), '#!/bin/sh\nexit 77\n', { mode: 0o755 });
    fs.writeFileSync(
      path.join(systemBin, 'npm'),
      `#!${process.execPath}\n` +
        `const fs = require('node:fs');\n` +
        `fs.writeFileSync('observed.json', JSON.stringify({cwd: process.cwd(), path: process.env.PATH, registry: process.env.npm_config_registry, args: process.argv.slice(2)}));\n`,
      { mode: 0o755 }
    );
    const prefix = path.join(home, 'relay', 'cli', '18.23.0');
    safeNpmInstall(prefix, 'agent-relay@18.23.0', {
      home,
      projectRoot: project,
      env: {
        PATH: [projectBin, systemBin].join(path.delimiter),
        npm_config_registry: 'https://example.invalid',
      },
    });
    const observed = JSON.parse(fs.readFileSync(path.join(prefix, 'observed.json'), 'utf8'));
    expect(observed).toMatchObject({
      cwd: fs.realpathSync(prefix),
      path: systemBin,
      args: expect.arrayContaining(['agent-relay@18.23.0']),
    });
    expect(observed.registry).toBeUndefined();
  }
);
