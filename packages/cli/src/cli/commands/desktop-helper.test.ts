import { describe, expect, it, vi } from 'vitest';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { runDesktopHelper } from './desktop-helper.js';
import { runCli } from '../bootstrap.js';

describe('Desktop helper forwarding', () => {
  it.skipIf(process.platform === 'win32')(
    'forwards help and mixed option positions before Commander parses them',
    async () => {
      const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-helper-'));
      const helper = path.join(dir, 'agent-relay-probe');
      const output = path.join(dir, 'args.json');
      fs.writeFileSync(
        helper,
        '#!/usr/bin/env node\nrequire("node:fs").writeFileSync(process.env.TEST_ARGS_FILE, JSON.stringify(process.argv.slice(2)));\n'
      );
      fs.chmodSync(helper, 0o700);
      vi.stubEnv('AGENT_RELAY_PROBE', helper);
      vi.stubEnv('TEST_ARGS_FILE', output);
      const previousExit = process.exitCode;
      try {
        for (const argv of [
          ['share', '--help'],
          ['share', '--json', 'open', '-'],
          ['connect', 'join', '-', '--json'],
        ]) {
          await runCli(['node', 'agent-relay', ...argv]);
          expect(JSON.parse(fs.readFileSync(output, 'utf8'))).toEqual(argv);
        }
      } finally {
        process.exitCode = previousExit;
        vi.unstubAllEnvs();
        fs.rmSync(dir, { recursive: true, force: true });
      }
    }
  );
  it.each([
    ['share', ['--help']],
    ['share', ['--json', 'open', '-']],
    ['connect', ['join', '-', '--json']],
    ['connect', ['--json', 'wait', '--timeout', '30']],
  ] as const)('passes %s argv through unchanged', (verb, args) => {
    const spawn = vi.fn().mockReturnValue({ status: 0, signal: null });
    expect(
      runDesktopHelper(verb, [...args], () => '/installed/probe', spawn as unknown as typeof spawnSync)
    ).toBe(0);
    expect(spawn).toHaveBeenNthCalledWith(
      2,
      '/installed/probe',
      [verb, ...args],
      expect.objectContaining({ shell: false, stdio: 'inherit' })
    );
  });

  it('distinguishes a missing helper from an old helper', () => {
    const spawn = vi.fn().mockReturnValue({ status: 2, signal: null });
    const stderr = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);
    try {
      expect(runDesktopHelper('share', [], () => null, spawn as unknown as typeof spawnSync)).toBe(1);
      expect(stderr).toHaveBeenLastCalledWith(expect.stringContaining('Install Agent Relay Desktop'));
      expect(runDesktopHelper('share', [], () => '/old/probe', spawn as unknown as typeof spawnSync)).toBe(1);
      expect(stderr).toHaveBeenLastCalledWith(expect.stringContaining('Update Agent Relay Desktop'));
    } finally {
      stderr.mockRestore();
    }
  });

  it('reports a help timeout or spawn error as an unresponsive Desktop', () => {
    const stderr = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);
    try {
      for (const response of [
        { status: null, signal: 'SIGTERM', error: new Error('timed out') },
        { status: null, signal: null, error: new Error('ENOENT') },
      ]) {
        const spawn = vi.fn().mockReturnValue(response);
        expect(
          runDesktopHelper('share', [], () => '/installed/probe', spawn as unknown as typeof spawnSync)
        ).toBe(1);
        expect(stderr).toHaveBeenLastCalledWith(
          expect.stringContaining('Agent Relay Desktop did not respond')
        );
      }
    } finally {
      stderr.mockRestore();
    }
  });

  it('returns 128 plus the terminating signal number', () => {
    const spawn = vi
      .fn()
      .mockReturnValueOnce({ status: 0, signal: null })
      .mockReturnValueOnce({ status: null, signal: 'SIGTERM' });
    expect(
      runDesktopHelper('connect', ['wait'], () => '/installed/probe', spawn as unknown as typeof spawnSync)
    ).toBe(143);
  });
});
