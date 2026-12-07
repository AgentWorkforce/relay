import { EventEmitter } from 'node:events';
import type { ChildProcess } from 'node:child_process';
import { describe, it, expect, vi } from 'vitest';

import { formatShellInvocation, runInteractiveSession, wrapWithLaunchCheckpoint } from './ssh-interactive.js';
import { MLKEM768X25519_SHA256 } from './ssh-runtime.js';

function exitingChild(code: number | null, signal: NodeJS.Signals | null = null): ChildProcess {
  const child = new EventEmitter() as ChildProcess;
  child.kill = () => true;
  queueMicrotask(() => child.emit('exit', code, signal));
  return child;
}

function createSession(options?: {
  offersMlkem?: boolean;
  exitCode?: number | null;
  spawn?: ReturnType<typeof vi.fn>;
}) {
  const loadSSH2 = vi.fn(async () => {
    throw new Error('ssh2 must not be loaded for this session');
  });
  const spawnProcess = options?.spawn ?? vi.fn(() => exitingChild(options?.exitCode ?? 0));
  const createAskpassScript = vi.fn(() => '/tmp/ar-askpass-test');
  const opts = {
    ssh: { host: 'sandbox.example', port: 2222, user: 'daytona', password: 'secret' },
    remoteCommand: 'claude',
    successPatterns: [/authenticated/i],
    errorPatterns: [],
    timeoutMs: 5000,
    io: { log: vi.fn(), error: vi.fn() },
    runtime: {
      loadSSH2,
      createAskpassScript,
      systemOpenSshOffersMlkem768x25519: async () => options?.offersMlkem ?? true,
      spawnProcess,
    },
  };
  return { opts, loadSSH2, spawnProcess, createAskpassScript };
}

describe('formatShellInvocation', () => {
  it("wraps the command in `exec sh -c '…'`", () => {
    expect(formatShellInvocation('claude')).toBe("exec sh -c 'claude'\n");
  });

  it('keeps leading env-var prefixes intact so sh can parse them', () => {
    expect(formatShellInvocation('PATH=/foo/bin claude')).toBe("exec sh -c 'PATH=/foo/bin claude'\n");
  });

  it('escapes single quotes in the command body', () => {
    expect(formatShellInvocation("echo 'hi'")).toBe("exec sh -c 'echo '\\''hi'\\'''\n");
  });

  it('never includes shell teardown suffixes', () => {
    expect(formatShellInvocation('claude').includes('; exit $?')).toBe(false);
  });

  it('ends with a single trailing newline', () => {
    expect(formatShellInvocation('claude').endsWith('\n')).toBe(true);
    expect(formatShellInvocation('claude').split('\n').length).toBe(2);
  });
});

describe('wrapWithLaunchCheckpoint', () => {
  it('prefixes the command with a visible stderr printf before it runs', () => {
    const wrapped = wrapWithLaunchCheckpoint('exec claude');
    expect(wrapped.startsWith("printf '")).toBe(true);
    expect(wrapped).toContain('launching provider CLI');
    expect(wrapped).toContain('>&2;');
    expect(wrapped.endsWith('exec claude')).toBe(true);
  });

  it('keeps the checkpoint on stderr so it does not pollute command output piping', () => {
    const wrapped = wrapWithLaunchCheckpoint('true');
    expect(wrapped).toMatch(/>&2\s*;/);
  });

  it('preserves env-var prefixes in the wrapped command', () => {
    const wrapped = wrapWithLaunchCheckpoint('PATH=/foo/bin exec claude');
    expect(wrapped.endsWith('PATH=/foo/bin exec claude')).toBe(true);
  });
});

describe('runInteractiveSession — system OpenSSH', () => {
  it('spawns ssh with mlkem768x25519-sha256 first and does not load ssh2', async () => {
    const { opts, loadSSH2, spawnProcess } = createSession();

    const result = await runInteractiveSession(opts);

    expect(loadSSH2).not.toHaveBeenCalled();
    expect(spawnProcess).toHaveBeenCalledTimes(1);
    expect(spawnProcess.mock.calls[0]?.[0]).toBe('ssh');
    const args = spawnProcess.mock.calls[0]?.[1] as string[];
    const kex = args.find((arg) => arg.startsWith('KexAlgorithms='));
    expect(kex).toBe(`KexAlgorithms=^${MLKEM768X25519_SHA256}`);
    expect(args).toContain('1455:127.0.0.1:1455');
    expect(args).toContain('StrictHostKeyChecking=no');
    expect(args.join(' ')).toContain('launching provider CLI');
    expect(result.authDetected).toBe(true);
    expect(result.exitCode).toBe(0);
  });

  it('refuses to start when OpenSSH does not offer mlkem768x25519-sha256', async () => {
    const spawnProcess = vi.fn();
    const { opts, loadSSH2 } = createSession({ offersMlkem: false, spawn: spawnProcess });

    await expect(runInteractiveSession(opts)).rejects.toThrow(/mlkem768x25519-sha256/);
    expect(loadSSH2).not.toHaveBeenCalled();
    expect(spawnProcess).not.toHaveBeenCalled();
  });

  it('reports auth from the ssh exit status', async () => {
    const { opts } = createSession({ exitCode: 1 });
    const result = await runInteractiveSession(opts);
    expect(result.authDetected).toBe(false);
    expect(result.exitCode).toBe(1);
  });
});
