import { EventEmitter } from 'node:events';
import type { ChildProcess } from 'node:child_process';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, describe, it, expect, vi } from 'vitest';

import { CLI_AUTH_CONFIG } from '@agent-relay/config/cli-auth-config';

import { formatShellInvocation, runInteractiveSession, wrapWithLaunchCheckpoint } from './ssh-interactive.js';
import { MLKEM768X25519_SHA256 } from './ssh-runtime.js';

function fakeStdin(): ChildProcess['stdin'] {
  const stdin = new EventEmitter() as ChildProcess['stdin'];
  stdin.write = vi.fn(() => true) as ChildProcess['stdin'] extends { write: infer W } ? W : never;
  return stdin;
}

function exitingChild(code: number | null, signal: NodeJS.Signals | null = null): ChildProcess {
  const child = new EventEmitter() as ChildProcess;
  child.stdin = fakeStdin();
  child.kill = () => true;
  queueMicrotask(() => {
    child.emit('exit', code, signal);
    child.emit('close', code, signal);
  });
  return child;
}

function missingAskpassPath(): string {
  return path.join(
    tmpdir(),
    `ar-askpass-missing-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`
  );
}

function createSession(options?: {
  offersMlkem?: boolean;
  exitCode?: number | null;
  exitSignal?: NodeJS.Signals | null;
  timeoutMs?: number;
  spawn?: ReturnType<typeof vi.fn>;
  setTimeout?: typeof setTimeout;
  sshExecutable?: string;
}) {
  const loadSSH2 = vi.fn(async () => {
    throw new Error('ssh2 must not be loaded for this session');
  });
  const exitCode = options?.exitCode === undefined ? 0 : options.exitCode;
  const spawnProcess = options?.spawn ?? vi.fn(() => exitingChild(exitCode, options?.exitSignal ?? null));
  const askpassPath = missingAskpassPath();
  const createAskpassScript = vi.fn(() => askpassPath);
  const opts = {
    ssh: { host: 'sandbox.example', port: 2222, user: 'daytona', password: 'secret' },
    remoteCommand: 'claude',
    successPatterns: [/authenticated/i],
    errorPatterns: [],
    timeoutMs: options?.timeoutMs ?? 5000,
    io: { log: vi.fn(), error: vi.fn() },
    runtime: {
      loadSSH2,
      createAskpassScript,
      systemOpenSshOffersMlkem768x25519: async () => options?.offersMlkem ?? true,
      ...(options?.sshExecutable ? { sshExecutable: options.sshExecutable } : {}),
      spawnProcess,
      ...(options?.setTimeout ? { setTimeout: options.setTimeout } : {}),
    },
  };
  return { opts, loadSSH2, spawnProcess, createAskpassScript, askpassPath };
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
  const ttyDescriptors = {
    stdin: Object.getOwnPropertyDescriptor(process.stdin, 'isTTY'),
    stdout: Object.getOwnPropertyDescriptor(process.stdout, 'isTTY'),
  };

  beforeEach(() => {
    Object.defineProperty(process.stdin, 'isTTY', { configurable: true, value: false });
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: false });
  });

  afterEach(() => {
    if (ttyDescriptors.stdin) Object.defineProperty(process.stdin, 'isTTY', ttyDescriptors.stdin);
    else delete (process.stdin as { isTTY?: boolean }).isTTY;
    if (ttyDescriptors.stdout) Object.defineProperty(process.stdout, 'isTTY', ttyDescriptors.stdout);
    else delete (process.stdout as { isTTY?: boolean }).isTTY;
  });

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
    expect(args).toContain('ForwardAgent=no');
    expect(args).toContain('ControlPath=none');
    expect(args).toContain('-tt');
    expect(args.at(-1)).toBe('daytona@sandbox.example');
    expect(args.join(' ')).not.toContain('claude');
    expect(args.join(' ')).not.toContain('launching provider CLI');
    const child = spawnProcess.mock.results[0]?.value as ChildProcess;
    expect(child.stdin?.write).toHaveBeenCalledWith(
      formatShellInvocation(wrapWithLaunchCheckpoint('claude'))
    );
    expect(result.authDetected).toBe(false);
    expect(result.exitCode).toBe(0);
  });

  it('spawns the ssh executable recorded by the probe', async () => {
    const { opts, spawnProcess } = createSession({ sshExecutable: '/opt/openssh/bin/ssh' });

    await runInteractiveSession(opts);

    expect(spawnProcess.mock.calls[0]?.[0]).toBe('/opt/openssh/bin/ssh');
  });

  it('refuses to start when OpenSSH does not offer mlkem768x25519-sha256', async () => {
    const spawnProcess = vi.fn();
    const { opts, loadSSH2 } = createSession({ offersMlkem: false, spawn: spawnProcess });

    await expect(runInteractiveSession(opts)).rejects.toThrow(/mlkem768x25519-sha256/);
    expect(loadSSH2).not.toHaveBeenCalled();
    expect(spawnProcess).not.toHaveBeenCalled();
  });

  it('reports a nonzero ssh exit without treating it as authentication', async () => {
    const { opts } = createSession({ exitCode: 1 });
    const result = await runInteractiveSession(opts);
    expect(result.authDetected).toBe(false);
    expect(result.exitCode).toBe(1);
  });

  it('keeps a null exit code when ssh is killed by a signal', async () => {
    const { opts } = createSession({ exitCode: null, exitSignal: 'SIGTERM' });
    const result = await runInteractiveSession(opts);
    expect(result.exitCode).toBeNull();
    expect(result.exitSignal).toBe('SIGTERM');
    expect(result.authDetected).toBe(false);
  });

  it('clamps the timeout to Node’s timer limit and reports that delay', async () => {
    const child = new EventEmitter() as ChildProcess;
    child.stdin = fakeStdin();
    child.kill = vi.fn(() => true);
    const spawn = vi.fn(() => child);
    let scheduled: (() => void) | undefined;
    let delay = 0;
    const setTimeoutFn = ((fn: () => void, ms?: number) => {
      scheduled = fn;
      delay = ms ?? 0;
      return 0 as unknown as ReturnType<typeof setTimeout>;
    }) as typeof setTimeout;
    const { opts } = createSession({ timeoutMs: 2_147_483_648, spawn, setTimeout: setTimeoutFn });

    const pending = runInteractiveSession(opts);
    await Promise.resolve();
    await Promise.resolve();
    expect(delay).toBe(2_147_483_647);
    scheduled?.();
    const result = await pending;

    expect(result.authDetected).toBe(false);
    expect(opts.io.error).toHaveBeenCalledWith(expect.stringContaining('2147483s'));
  });

  it('uses the default timeout when the requested value is not a positive finite number', async () => {
    let delay = 0;
    const setTimeoutFn = ((_: () => void, ms?: number) => {
      delay = ms ?? 0;
      return 0 as unknown as ReturnType<typeof setTimeout>;
    }) as typeof setTimeout;
    const { opts } = createSession({ timeoutMs: Number.NaN, setTimeout: setTimeoutFn });

    await runInteractiveSession(opts);

    expect(delay).toBe(300_000);
  });

  it('finishes the session when ssh stdin emits EPIPE', async () => {
    const child = new EventEmitter() as ChildProcess;
    const stdin = fakeStdin();
    stdin.write = vi.fn(() => {
      queueMicrotask(() => stdin.emit('error', Object.assign(new Error('write EPIPE'), { code: 'EPIPE' })));
      return true;
    }) as ChildProcess['stdin'] extends { write: infer W } ? W : never;
    child.stdin = stdin;
    child.kill = vi.fn(() => true);
    const spawn = vi.fn(() => child);
    const { opts } = createSession({ spawn, timeoutMs: 60_000 });

    const result = await runInteractiveSession(opts);

    expect(result.authDetected).toBe(false);
    expect(result.exitCode).toBe(1);
  });

  it('pauses stdin on release only when it was not already flowing', async () => {
    const stdin = process.stdin;
    const previous = Object.getOwnPropertyDescriptor(stdin, 'readableFlowing');
    const pause = vi.spyOn(stdin, 'pause').mockImplementation(() => stdin);
    Object.defineProperty(stdin, 'readableFlowing', { configurable: true, get: () => true });
    try {
      const { opts } = createSession();
      await runInteractiveSession(opts);
      expect(pause).not.toHaveBeenCalled();
    } finally {
      pause.mockRestore();
      if (previous) Object.defineProperty(stdin, 'readableFlowing', previous);
      else delete (stdin as { readableFlowing?: boolean | null }).readableFlowing;
    }

    const pauseAgain = vi.spyOn(stdin, 'pause').mockImplementation(() => stdin);
    Object.defineProperty(stdin, 'readableFlowing', { configurable: true, get: () => null });
    try {
      const { opts } = createSession();
      await runInteractiveSession(opts);
      expect(pauseAgain).toHaveBeenCalled();
    } finally {
      pauseAgain.mockRestore();
      if (previous) Object.defineProperty(stdin, 'readableFlowing', previous);
      else delete (stdin as { readableFlowing?: boolean | null }).readableFlowing;
    }
  });

  it('detects provider authentication from the output and forwards the window size', async () => {
    Object.defineProperty(process.stdin, 'isTTY', { configurable: true, value: true });
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: true });
    const columns = Object.getOwnPropertyDescriptor(process.stdout, 'columns');
    const rows = Object.getOwnPropertyDescriptor(process.stdout, 'rows');
    Object.defineProperty(process.stdout, 'columns', { configurable: true, value: 100 });
    Object.defineProperty(process.stdout, 'rows', { configurable: true, value: 40 });
    const writes: string[] = [];
    const resizes: Array<{ columns: number; rows: number }> = [];
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    let onData: ((data: string) => void) | undefined;
    let onExit: ((status: { exitCode: number | null; signal: string | null }) => void) | undefined;
    const spawnLoginPty = vi.fn(() => ({
      write: (data: string) => writes.push(data),
      resize: (cols: number, nextRows: number) => resizes.push({ columns: cols, rows: nextRows }),
      onData: (listener: (data: string) => void) => {
        onData = listener;
      },
      onExit: (listener: (status: { exitCode: number | null; signal: string | null }) => void) => {
        onExit = listener;
      },
      kill: vi.fn(),
    }));
    const { opts, spawnProcess } = createSession();
    opts.runtime = { ...opts.runtime, spawnLoginPty };

    try {
      const pending = runInteractiveSession(opts);
      await Promise.resolve();
      onData?.('You are authenticated\r\n');
      process.stdout.emit('resize');
      onExit?.({ exitCode: 0, signal: null });
      const result = await pending;

      expect(spawnProcess).not.toHaveBeenCalled();
      expect(spawnLoginPty).toHaveBeenCalledWith(
        'ssh',
        expect.any(Array),
        expect.objectContaining({ columns: 100, rows: 40 })
      );
      const args = spawnLoginPty.mock.calls[0]?.[1] as string[];
      expect(args).toContain('ControlPath=none');
      expect(args).toContain(`KexAlgorithms=^${MLKEM768X25519_SHA256}`);
      expect(args.join(' ')).not.toContain('claude');
      expect(writes[0]).toBe(formatShellInvocation(wrapWithLaunchCheckpoint('claude')));
      expect(resizes).toEqual([{ columns: 100, rows: 40 }]);
      expect(result.authDetected).toBe(true);
      expect(result.exitCode).toBe(0);
    } finally {
      stdoutWrite.mockRestore();
      if (columns) Object.defineProperty(process.stdout, 'columns', columns);
      else delete (process.stdout as { columns?: number }).columns;
      if (rows) Object.defineProperty(process.stdout, 'rows', rows);
      else delete (process.stdout as { rows?: number }).rows;
    }
  });

  it('ignores a last-login banner and output that arrives before the command is written', async () => {
    Object.defineProperty(process.stdin, 'isTTY', { configurable: true, value: true });
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: true });
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    let onData: ((data: string) => void) | undefined;
    let onExit: ((status: { exitCode: number | null; signal: string | null }) => void) | undefined;
    const spawnLoginPty = vi.fn(() => ({
      write: () => {
        // Still before pattern matching is enabled.
        onData?.('Login successful\r\n');
      },
      resize: () => {},
      onData: (listener: (data: string) => void) => {
        onData = listener;
      },
      onExit: (listener: (status: { exitCode: number | null; signal: string | null }) => void) => {
        onExit = listener;
      },
      kill: vi.fn(),
    }));
    const { opts } = createSession();
    opts.successPatterns = CLI_AUTH_CONFIG.anthropic.successPatterns;
    opts.runtime = { ...opts.runtime, spawnLoginPty };

    try {
      const pending = runInteractiveSession(opts);
      await Promise.resolve();
      const sawSuccess = () =>
        stdoutWrite.mock.calls.some((call) => String(call[0]).includes('Authentication successful'));
      onData?.('Last successful login: Mon Dec 7 from 10.0.0.1\r\n');
      expect(sawSuccess()).toBe(false);
      onData?.('Login successful\r\n');
      expect(sawSuccess()).toBe(true);
      onExit?.({ exitCode: 0, signal: null });
      await expect(pending).resolves.toMatchObject({ authDetected: true, exitCode: 0 });
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('uses an injected OpenSSH probe when no executable was already chosen', async () => {
    const probe = vi.fn(async () => ({
      executable: '/opt/bin/ssh',
      offersMlkem768x25519: true,
    }));
    const { opts, spawnProcess } = createSession();
    const runtime = { ...opts.runtime } as typeof opts.runtime & {
      systemOpenSshOffersMlkem768x25519?: unknown;
      probeSystemOpenSsh?: () => Promise<{ executable: string; offersMlkem768x25519: boolean } | null>;
    };
    delete runtime.systemOpenSshOffersMlkem768x25519;
    runtime.probeSystemOpenSsh = probe;
    opts.runtime = runtime;

    await runInteractiveSession(opts);

    expect(probe).toHaveBeenCalledOnce();
    expect(spawnProcess).toHaveBeenCalledWith('/opt/bin/ssh', expect.any(Array), expect.any(Object));
  });

  it('reads provider success text from a pipe when there is no local terminal', async () => {
    const stdout = new EventEmitter();
    const child = new EventEmitter() as ChildProcess;
    const stdin = fakeStdin();
    stdin.write = vi.fn(() => {
      queueMicrotask(() => {
        stdout.emit('data', Buffer.from('Last successful login: Mon Dec 7 from 10.0.0.1\n'));
        stdout.emit('data', Buffer.from('Login successful\n'));
        child.emit('exit', 0, null);
        child.emit('close', 0, null);
      });
      return true;
    }) as ChildProcess['stdin'] extends { write: infer W } ? W : never;
    child.stdin = stdin;
    child.stdout = stdout as ChildProcess['stdout'];
    child.stderr = new EventEmitter() as ChildProcess['stderr'];
    child.kill = vi.fn(() => true);
    const spawn = vi.fn(() => child);
    const { opts } = createSession({ spawn, timeoutMs: 60_000 });
    opts.successPatterns = CLI_AUTH_CONFIG.anthropic.successPatterns;
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      const result = await runInteractiveSession(opts);
      expect(result).toMatchObject({ authDetected: true, exitCode: 0 });
      expect(stdoutWrite).toHaveBeenCalledWith(expect.stringContaining('Last successful login'));
      expect(String(stdin.write.mock.calls[0]?.[0])).toBe(
        formatShellInvocation(wrapWithLaunchCheckpoint('claude'))
      );
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('falls back to a pipe when the local terminal module is missing', async () => {
    Object.defineProperty(process.stdin, 'isTTY', { configurable: true, value: true });
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: true });
    const stdout = new EventEmitter();
    const child = new EventEmitter() as ChildProcess;
    const stdin = fakeStdin();
    stdin.write = vi.fn(() => {
      queueMicrotask(() => {
        stdout.emit('data', Buffer.from('Login successful\n'));
        child.emit('exit', 0, null);
        child.emit('close', 0, null);
      });
      return true;
    }) as ChildProcess['stdin'] extends { write: infer W } ? W : never;
    child.stdin = stdin;
    child.stdout = stdout as ChildProcess['stdout'];
    child.stderr = new EventEmitter() as ChildProcess['stderr'];
    child.kill = vi.fn(() => true);
    const spawn = vi.fn(() => child);
    const { opts } = createSession({ spawn, timeoutMs: 60_000 });
    opts.successPatterns = CLI_AUTH_CONFIG.anthropic.successPatterns;
    opts.runtime = {
      ...opts.runtime,
      spawnLoginPty: () => {
        throw new Error("Could not open a local terminal for ssh (Cannot find module 'node-pty')");
      },
    };
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      const result = await runInteractiveSession(opts);
      expect(spawn).toHaveBeenCalledOnce();
      expect(result.authDetected).toBe(true);
      expect(opts.io.log).toHaveBeenCalledWith(expect.stringContaining('window size will not be forwarded'));
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('reads a success line written in the same turn that ssh exits', async () => {
    const stdout = new EventEmitter();
    const child = new EventEmitter() as ChildProcess;
    child.stdin = fakeStdin();
    child.stdout = stdout as ChildProcess['stdout'];
    child.stderr = new EventEmitter() as ChildProcess['stderr'];
    child.kill = vi.fn(() => true);
    const spawn = vi.fn(() => child);
    const { opts } = createSession({ spawn, timeoutMs: 60_000 });
    opts.successPatterns = CLI_AUTH_CONFIG.anthropic.successPatterns;
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      let settled = false;
      const pending = runInteractiveSession(opts).then((result) => {
        settled = true;
        return result;
      });
      await Promise.resolve();

      child.emit('exit', 0, null);
      stdout.emit('data', Buffer.from('Login successful\n'));
      await Promise.resolve();
      expect(settled).toBe(false);
      expect(stdoutWrite.mock.calls.some((call) => String(call[0]).includes('Login successful'))).toBe(true);

      child.emit('close', 0, null);
      await expect(pending).resolves.toMatchObject({ authDetected: true, exitCode: 0 });
    } finally {
      stdoutWrite.mockRestore();
    }
  });
});
