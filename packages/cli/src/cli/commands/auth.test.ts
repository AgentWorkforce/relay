import { Command } from 'commander';
import { describe, expect, it, vi } from 'vitest';

import { leaseArguments, registerAuthCommands, type AuthDependencies } from './auth.js';

class Exit extends Error {
  constructor(readonly code: number) {
    super(`exit ${code}`);
  }
}

function harness(overrides: Partial<AuthDependencies> = {}) {
  const run = vi.fn((_file: string, _args: string[]) => 0);
  const error = vi.fn();
  const deps: Partial<AuthDependencies> = {
    relayNodePath: () => '/opt/relay/bin/agent-relay-node',
    relayNodeExplicit: () => false,
    desktopProbe: () => null,
    isUsable: () => true,
    run,
    error,
    exit: ((code: number) => {
      throw new Exit(code);
    }) as AuthDependencies['exit'],
    ...overrides,
  };
  const program = new Command();
  program.exitOverride();
  registerAuthCommands(program, deps);
  return { program, run, error };
}

async function exitCode(program: Command, argv: string[]): Promise<number> {
  try {
    await program.parseAsync(argv, { from: 'user' });
  } catch (err) {
    if (err instanceof Exit) return err.code;
    throw err;
  }
  return -1;
}

describe('relay auth lease', () => {
  it('hands every argument to the core unchanged', async () => {
    const { program, run } = harness();
    const args = ['--provider', 'gcp', '--scope', 'prod:readonly', '--ttl', '600', '--format', 'json'];
    expect(await exitCode(program, ['auth', 'lease', ...args])).toBe(0);
    expect(run).toHaveBeenCalledWith('/opt/relay/bin/agent-relay-node', ['auth', 'lease', ...args]);
  });

  it('passes --help, --list and --revoke through', async () => {
    for (const args of [['--help'], ['--list'], ['--revoke', 'cl_1']]) {
      const { program, run } = harness();
      await exitCode(program, ['auth', 'lease', ...args]);
      expect(run).toHaveBeenCalledWith('/opt/relay/bin/agent-relay-node', ['auth', 'lease', ...args]);
    }
  });

  it("exits with the core's status, such as 3 for an owner approval", async () => {
    const { program } = harness({ run: vi.fn(() => 3) });
    expect(await exitCode(program, ['auth', 'lease', '--target', 'gcp:prod:write'])).toBe(3);
  });

  it('names the missing core instead of running it', async () => {
    const { program, run, error } = harness({ isUsable: () => false });
    expect(await exitCode(program, ['auth', 'lease', '--list'])).toBe(1);
    expect(run).not.toHaveBeenCalled();
    expect(String(error.mock.calls[0][0])).toContain('/opt/relay/bin/agent-relay-node');
  });

  it("falls back to the desktop app's helper when the CLI installed no core", async () => {
    const probe = '/home/me/.local/lib/agent-relay/usr/lib/agent-relay/agent-relay-probe';
    const { program, run } = harness({
      isUsable: (file) => file === probe,
      desktopProbe: () => probe,
    });
    expect(await exitCode(program, ['auth', 'lease', '--list'])).toBe(0);
    expect(run).toHaveBeenCalledWith(probe, ['auth', 'lease', '--list']);
  });

  it('never replaces an explicit AGENT_RELAY_NODE_PATH with another binary', async () => {
    const { program, run } = harness({
      isUsable: () => false,
      relayNodeExplicit: () => true,
      desktopProbe: () => '/elsewhere/agent-relay-probe',
    });
    expect(await exitCode(program, ['auth', 'lease', '--list'])).toBe(1);
    expect(run).not.toHaveBeenCalled();
  });

  it('keeps a leading end-of-options marker', async () => {
    const { program, run } = harness();
    await exitCode(program, ['auth', 'lease', '--', '--revoke', 'cl_1']);
    expect(run).toHaveBeenCalledWith('/opt/relay/bin/agent-relay-node', [
      'auth',
      'lease',
      '--',
      '--revoke',
      'cl_1',
    ]);
  });

  it('reads the arguments after auth lease from the raw list', () => {
    expect(leaseArguments(['node', 'relay', '--json', 'auth', 'lease', '--', '-x'], ['-x'])).toEqual([
      '--',
      '-x',
    ]);
    expect(leaseArguments([], ['--list'])).toEqual(['--list']);
  });
});
