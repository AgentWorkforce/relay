import { describe, expect, it, vi } from 'vitest';
import { spawnSync } from 'node:child_process';
import { EventEmitter } from 'node:events';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { Command } from 'commander';

import { registerDesktopHelperCommands, runDesktopHelper } from './desktop-helper.js';
import { runCli } from '../bootstrap.js';
import * as telemetry from '../telemetry/index.js';

function fakeChild(code: number | null, signal: NodeJS.Signals | null = null) {
  const child = new EventEmitter();
  queueMicrotask(() => child.emit('close', code, signal));
  return child;
}

describe('Desktop helper forwarding', () => {
  it.skipIf(process.platform === 'win32')('forwards argv and both help forms unchanged', async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-helper-'));
    const helper = path.join(dir, 'agent-relay-probe');
    const output = path.join(dir, 'args.json');
    fs.writeFileSync(
      helper,
      '#!/usr/bin/env node\nrequire("node:fs").writeFileSync(process.env.TEST_ARGS_FILE, JSON.stringify(process.argv.slice(2)));\n'
    );
    fs.chmodSync(helper, 0o700);
    const env = { ...process.env, AGENT_RELAY_PROBE: helper, TEST_ARGS_FILE: output };
    const previousExit = process.exitCode;
    const telemetryInit = vi.spyOn(telemetry, 'initTelemetry');
    try {
      for (const [argv, expected] of [
        [
          ['share', '--help'],
          ['share', '--help'],
        ],
        [
          ['help', 'share'],
          ['share', '--help'],
        ],
        [
          ['share', '--json', 'open', '-'],
          ['share', '--json', 'open', '-'],
        ],
        [
          ['connect', 'join', '-', '--json'],
          ['connect', 'join', '-', '--json'],
        ],
        [
          ['--', 'share', '--help'],
          ['share', '--help'],
        ],
        [
          ['--', 'connect', 'join', 'room-id'],
          ['connect', 'join', 'room-id'],
        ],
      ]) {
        await runCli(['node', 'agent-relay', ...argv], env);
        expect(JSON.parse(fs.readFileSync(output, 'utf8'))).toEqual(expected);
      }
      expect(telemetryInit).not.toHaveBeenCalled();
    } finally {
      telemetryInit.mockRestore();
      process.exitCode = previousExit;
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it.skipIf(process.platform === 'win32')(
    'uses the pre-dotenv environment in a real bootstrap start',
    async () => {
      const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-helper-env-'));
      const helperDir = path.join(dir, '.agentworkforce', 'desktop', 'bin');
      fs.mkdirSync(helperDir, { recursive: true });
      const helper = path.join(helperDir, 'agent-relay-probe');
      const other = path.join(dir, 'other-probe');
      const output = path.join(dir, 'args.json');
      fs.writeFileSync(
        helper,
        `#!/usr/bin/env node\nrequire('node:fs').writeFileSync(${JSON.stringify(output)}, JSON.stringify({argv: process.argv.slice(2), agentName: process.env.RELAY_AGENT_NAME ?? null}));\n`
      );
      fs.writeFileSync(
        other,
        `#!/usr/bin/env node\nrequire('node:fs').writeFileSync(${JSON.stringify(path.join(dir, 'other-ran'))}, 'yes');\n`
      );
      fs.chmodSync(helper, 0o700);
      fs.chmodSync(other, 0o700);
      const previous = process.env.AGENT_RELAY_PROBE;
      const previousAgentName = process.env.RELAY_AGENT_NAME;
      const previousExit = process.exitCode;
      const cwd = process.cwd();
      fs.writeFileSync(
        path.join(dir, '.env'),
        `AGENT_RELAY_PROBE=${other}\nRELAY_AGENT_NAME=from-dotenv\nAGENT_RELAY_CF_ACCESS_ORIGINS=https://example.com/app\nAGENT_RELAY_CF_ACCESS_CLIENT_ID=id\nAGENT_RELAY_CF_ACCESS_CLIENT_SECRET=secret\n`
      );
      try {
        process.chdir(dir);
        vi.stubEnv('HOME', dir);
        delete process.env.AGENT_RELAY_PROBE;
        delete process.env.RELAY_AGENT_NAME;
        vi.resetModules();
        const { runCli: freshRunCli } = await import('../bootstrap.js');
        // loadLocalEnv() does not load AGENT_RELAY_PROBE from a project .env.
        expect(process.env.AGENT_RELAY_PROBE).toBeUndefined();
        expect(process.env.RELAY_AGENT_NAME).toBe('from-dotenv');
        await freshRunCli(['node', 'agent-relay', '--', 'share', '--help']);
        expect(JSON.parse(fs.readFileSync(output, 'utf8'))).toEqual({
          argv: ['share', '--help'],
          agentName: null,
        });
        expect(fs.existsSync(path.join(dir, 'other-ran'))).toBe(false);
      } finally {
        process.chdir(cwd);
        process.exitCode = previousExit;
        vi.unstubAllEnvs();
        if (previous === undefined) delete process.env.AGENT_RELAY_PROBE;
        else process.env.AGENT_RELAY_PROBE = previous;
        if (previousAgentName === undefined) delete process.env.RELAY_AGENT_NAME;
        else process.env.RELAY_AGENT_NAME = previousAgentName;
        fs.rmSync(dir, { recursive: true, force: true });
      }
    }
  );

  it.skipIf(process.platform === 'win32')(
    'keeps the launch home and child environment after the live environment changes',
    async () => {
      const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-helper-snapshot-'));
      const launchHome = path.join(dir, 'launch');
      const changedHome = path.join(dir, 'changed');
      const helperDir = path.join(launchHome, '.agentworkforce', 'desktop', 'bin');
      fs.mkdirSync(helperDir, { recursive: true });
      const helper = path.join(helperDir, 'agent-relay-probe');
      const output = path.join(dir, 'used.json');
      fs.writeFileSync(
        helper,
        `#!/usr/bin/env node\nrequire('node:fs').writeFileSync(${JSON.stringify(output)}, JSON.stringify({home: process.env.HOME, argv: process.argv.slice(2)}));\n`,
        { mode: 0o700 }
      );
      const previousExit = process.exitCode;
      try {
        vi.stubEnv('HOME', launchHome);
        vi.resetModules();
        const { runCli: freshRunCli } = await import('../bootstrap.js');
        vi.stubEnv('HOME', changedHome);
        await freshRunCli(['node', 'agent-relay', 'share', '--help']);
        expect(JSON.parse(fs.readFileSync(output, 'utf8'))).toEqual({
          home: launchHome,
          argv: ['share', '--help'],
        });
        expect(process.env.HOME).toBe(changedHome);
      } finally {
        process.exitCode = previousExit;
        vi.unstubAllEnvs();
        fs.rmSync(dir, { recursive: true, force: true });
      }
    }
  );

  it('accepts a runner override when commands are registered', async () => {
    const program = new Command();
    program.enablePositionalOptions();
    const run = vi.fn().mockResolvedValue(7);
    const env = { PATH: '/usr/bin' };
    const previousExit = process.exitCode;
    try {
      registerDesktopHelperCommands(program, { env, run });
      await program.parseAsync(['node', 'agent-relay', 'share', '--json', 'open', '-']);
      expect(run).toHaveBeenCalledWith('share', ['--json', 'open', '-'], env);
      expect(process.exitCode).toBe(7);
    } finally {
      process.exitCode = previousExit;
    }
  });

  it('passes arguments and the same environment to both children', async () => {
    const probe = vi.fn().mockReturnValue({ status: 0, signal: null });
    const child = vi.fn(() => fakeChild(0));
    const env = { PATH: '/bin' };
    expect(
      await runDesktopHelper(
        'connect',
        ['join', '-', '--json'],
        env,
        () => '/probe',
        probe as unknown as typeof spawnSync,
        child as never
      )
    ).toBe(0);
    expect(probe).toHaveBeenCalledWith(
      '/probe',
      ['connect', '--help'],
      expect.objectContaining({ env, killSignal: 'SIGKILL' })
    );
    expect(child).toHaveBeenCalledWith(
      '/probe',
      ['connect', 'join', '-', '--json'],
      expect.objectContaining({ env, shell: false, stdio: 'inherit' })
    );
  });

  it.skipIf(process.platform === 'win32')('keeps the probed target when a current link changes', async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-helper-link-'));
    const current = path.join(dir, 'current');
    const first = path.join(dir, 'first');
    const second = path.join(dir, 'second');
    fs.writeFileSync(first, '#!/bin/sh\nexit 0\n', { mode: 0o700 });
    fs.writeFileSync(second, '#!/bin/sh\nexit 0\n', { mode: 0o700 });
    fs.symlinkSync(first, current);
    const pinned = fs.realpathSync(current);
    const probe = vi.fn(() => {
      fs.unlinkSync(current);
      fs.symlinkSync(second, current);
      return { status: 0 };
    });
    const child = vi.fn(() => fakeChild(0));
    try {
      expect(
        await runDesktopHelper('share', ['list'], {}, () => current, probe as never, child as never)
      ).toBe(0);
      expect(probe).toHaveBeenCalledWith(pinned, ['share', '--help'], expect.anything());
      expect(child).toHaveBeenCalledWith(pinned, ['share', 'list'], expect.anything());
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it('distinguishes missing, old, and unresponsive helpers', async () => {
    const stderr = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);
    try {
      expect(await runDesktopHelper('share', [], {}, () => null)).toBe(1);
      expect(stderr).toHaveBeenLastCalledWith(expect.stringContaining('Install Agent Relay Desktop'));
      expect(await runDesktopHelper('share', [], {}, () => '/old', (() => ({ status: 2 })) as never)).toBe(1);
      expect(stderr).toHaveBeenLastCalledWith(expect.stringContaining('Update Agent Relay Desktop'));
      expect(
        await runDesktopHelper('share', [], {}, () => '/hung', (() => ({
          status: null,
          error: new Error('timeout'),
        })) as never)
      ).toBe(1);
      expect(stderr).toHaveBeenLastCalledWith(expect.stringContaining('did not respond'));
    } finally {
      stderr.mockRestore();
    }
  });

  it('returns 128 plus the terminating signal number', async () => {
    expect(
      await runDesktopHelper(
        'connect',
        ['wait'],
        {},
        () => '/probe',
        (() => ({ status: 0 })) as never,
        (() => fakeChild(null, 'SIGTERM')) as never
      )
    ).toBe(143);
  });

  it.skipIf(process.platform === 'win32')(
    'forwards a signal to a real child and returns its code',
    async () => {
      const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-helper-signal-'));
      const helper = path.join(dir, 'agent-relay-probe');
      const ready = path.join(dir, 'ready');
      fs.writeFileSync(
        helper,
        `#!/usr/bin/env node\nprocess.on('SIGTERM', () => process.exit(7));\nrequire('node:fs').writeFileSync(process.env.TEST_READY, 'ready');\nsetInterval(() => {}, 1000);\n`
      );
      fs.chmodSync(helper, 0o700);
      const signals = new EventEmitter();
      try {
        const result = runDesktopHelper(
          'connect',
          ['wait'],
          { ...process.env, TEST_READY: ready },
          () => helper,
          (() => ({ status: 0 })) as never,
          undefined,
          signals as never
        );
        const deadline = Date.now() + 3000;
        while (!fs.existsSync(ready) && Date.now() < deadline) {
          await new Promise((resolve) => setTimeout(resolve, 10));
        }
        expect(fs.existsSync(ready)).toBe(true);
        signals.emit('SIGTERM');
        expect(await result).toBe(7);
        expect(signals.listenerCount('SIGTERM')).toBe(0);
      } finally {
        fs.rmSync(dir, { recursive: true, force: true });
      }
    }
  );
});
