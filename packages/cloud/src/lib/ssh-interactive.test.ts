import { EventEmitter } from 'node:events';
import type { ChildProcess } from 'node:child_process';
import { PassThrough } from 'node:stream';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, describe, it, expect, vi } from 'vitest';

import { CLI_AUTH_CONFIG } from '@agent-relay/config/cli-auth-config';

import {
  formatShellInvocation,
  LAUNCH_CHECKPOINT_MARKER,
  runInteractiveSession,
  wrapWithLaunchCheckpoint,
} from './ssh-interactive.js';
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
    expect(wrapped).not.toContain(LAUNCH_CHECKPOINT_MARKER);
    expect(wrapped).toContain("'[agent-rel'");
    expect(wrapped).toContain("'ay] provider cli ready'");
  });

  it('prints the recognition marker on stdout and keeps the visible line on stderr', () => {
    const wrapped = wrapWithLaunchCheckpoint('true');
    expect(wrapped).toMatch(/^printf '%s%s\\n' '\[agent-rel' 'ay\] provider cli ready'; /);
    expect(wrapped.indexOf('>&2')).toBeGreaterThan(wrapped.indexOf(';'));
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
    expect(args).toContain('localhost:1455:127.0.0.1:1455');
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
      onData?.(`${LAUNCH_CHECKPOINT_MARKER}\r\nYou are authenticated\r\n`);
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
      expect(sawSuccess()).toBe(false);
      onData?.(`Login successful\r\n${LAUNCH_CHECKPOINT_MARKER}Login successful\r\n`);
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
        stdout.emit('data', Buffer.from(`Login successful\n${LAUNCH_CHECKPOINT_MARKER}\nLogin successful\n`));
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
        stdout.emit('data', Buffer.from(`${LAUNCH_CHECKPOINT_MARKER}\nLogin successful\n`));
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
      stdout.emit('data', Buffer.from(`${LAUNCH_CHECKPOINT_MARKER}\nLogin successful\n`));
      await Promise.resolve();
      expect(settled).toBe(false);
      expect(stdoutWrite.mock.calls.some((call) => String(call[0]).includes('Login successful'))).toBe(true);

      child.emit('close', 0, null);
      await expect(pending).resolves.toMatchObject({ authDetected: true, exitCode: 0 });
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('probes the ssh executable the session will launch', async () => {
    const spawned: string[] = [];
    const spawn = vi.fn((command: string, args: string[]) => {
      spawned.push(`${command} ${args[0] ?? ''}`);
      const child = new EventEmitter() as ChildProcess;
      child.stdout = new EventEmitter() as ChildProcess['stdout'];
      child.stderr = new EventEmitter() as ChildProcess['stderr'];
      child.stdin = fakeStdin();
      child.kill = () => true;
      queueMicrotask(() => {
        if (args[0] === '-V') child.stderr?.emit('data', 'OpenSSH_9.9p1\n');
        if (args[0] === '-Q') child.stdout?.emit('data', `${MLKEM768X25519_SHA256}\n`);
        if (args[0] === '-V' || args[0] === '-Q') child.emit('close', 0, null);
      });
      return child;
    });
    const { opts } = createSession({ spawn, sshExecutable: '/opt/old/ssh' });
    delete (opts.runtime as { systemOpenSshOffersMlkem768x25519?: unknown })
      .systemOpenSshOffersMlkem768x25519;

    const pending = runInteractiveSession(opts);
    for (let i = 0; i < 8 && spawn.mock.calls.length < 3; i += 1) {
      await Promise.resolve();
    }
    const session = spawn.mock.results.at(-1)?.value as ChildProcess;
    session.emit('close', 0, null);
    await pending;

    expect(spawned.slice(0, 3)).toEqual(['/opt/old/ssh -V', '/opt/old/ssh -Q', '/opt/old/ssh -o']);
  });

  it('refuses an explicit ssh executable that does not offer the hybrid kex', async () => {
    const spawn = vi.fn((_command: string, args: string[]) => {
      const child = new EventEmitter() as ChildProcess;
      child.stdout = new EventEmitter() as ChildProcess['stdout'];
      child.stderr = new EventEmitter() as ChildProcess['stderr'];
      queueMicrotask(() => {
        if (args[0] === '-V') child.stderr?.emit('data', 'OpenSSH_9.8p1\n');
        child.emit('close', 0, null);
      });
      return child;
    });
    const { opts } = createSession({ spawn, sshExecutable: '/opt/old/ssh' });
    delete (opts.runtime as { systemOpenSshOffersMlkem768x25519?: unknown })
      .systemOpenSshOffersMlkem768x25519;

    await expect(runInteractiveSession(opts)).rejects.toThrow(/mlkem768x25519-sha256/);
    expect(spawn.mock.calls.every((call) => call[0] === '/opt/old/ssh')).toBe(true);
    expect(spawn.mock.calls.some((call) => (call[1] as string[]).includes('-tt'))).toBe(false);
  });

  it('matches provider success when a UTF-8 character is split across chunks', async () => {
    const stdout = new PassThrough();
    const child = new EventEmitter() as ChildProcess;
    const stdin = fakeStdin();
    const bytes = Buffer.from(`${LAUNCH_CHECKPOINT_MARKER}\nLogin\u00A0successful\n`, 'utf8');
    const splitAt = bytes.indexOf(0xc2);
    stdin.write = vi.fn(() => {
      queueMicrotask(() => {
        stdout.write(bytes.subarray(0, splitAt + 1));
        stdout.write(bytes.subarray(splitAt + 1));
        child.emit('close', 0, null);
      });
      return true;
    }) as ChildProcess['stdin'] extends { write: infer W } ? W : never;
    child.stdin = stdin;
    child.stdout = stdout as unknown as ChildProcess['stdout'];
    child.stderr = new PassThrough() as unknown as ChildProcess['stderr'];
    child.kill = () => true;
    const spawn = vi.fn(() => child);
    const { opts } = createSession({ spawn, timeoutMs: 60_000 });
    opts.successPatterns = CLI_AUTH_CONFIG.anthropic.successPatterns;
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      await expect(runInteractiveSession(opts)).resolves.toMatchObject({ authDetected: true, exitCode: 0 });
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('joins a launch marker that arrives in two chunks before matching', async () => {
    const stdout = new EventEmitter();
    const child = new EventEmitter() as ChildProcess;
    child.stdin = fakeStdin();
    child.stdout = stdout as ChildProcess['stdout'];
    child.stderr = new EventEmitter() as ChildProcess['stderr'];
    child.kill = () => true;
    const spawn = vi.fn(() => child);
    const { opts } = createSession({ spawn, timeoutMs: 60_000 });
    opts.successPatterns = [/authenticated/i];
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      const pending = runInteractiveSession(opts);
      await Promise.resolve();
      stdout.emit('data', Buffer.from('You are authenticated\n'));
      stdout.emit('data', Buffer.from(LAUNCH_CHECKPOINT_MARKER.slice(0, 8)));
      stdout.emit('data', Buffer.from(`${LAUNCH_CHECKPOINT_MARKER.slice(8)}\nYou are authenticated\n`));
      child.emit('close', 0, null);
      await expect(pending).resolves.toMatchObject({ authDetected: true });
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('does not report a timeout after the provider has already signed in', async () => {
    const stdout = new EventEmitter();
    const child = new EventEmitter() as ChildProcess;
    child.stdin = fakeStdin();
    child.stdout = stdout as ChildProcess['stdout'];
    child.stderr = new EventEmitter() as ChildProcess['stderr'];
    child.kill = vi.fn(() => true);
    let scheduled: (() => void) | undefined;
    const setTimeoutFn = ((fn: () => void) => {
      scheduled = fn;
      return 1 as unknown as ReturnType<typeof setTimeout>;
    }) as typeof setTimeout;
    const spawn = vi.fn(() => child);
    const { opts } = createSession({ spawn, timeoutMs: 60_000, setTimeout: setTimeoutFn });
    opts.successPatterns = CLI_AUTH_CONFIG.anthropic.successPatterns;
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      const pending = runInteractiveSession(opts);
      await Promise.resolve();
      stdout.emit('data', Buffer.from(`${LAUNCH_CHECKPOINT_MARKER}\nLogin successful\n`));
      await Promise.resolve();
      scheduled?.();
      expect(opts.io.error).not.toHaveBeenCalled();
      expect(child.kill).not.toHaveBeenCalled();
      child.emit('close', 0, null);
      await expect(pending).resolves.toMatchObject({ authDetected: true, exitCode: 0 });
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('waits for close when stdin errors after ssh has exited', async () => {
    const stdout = new EventEmitter();
    const child = new EventEmitter() as ChildProcess & { exitCode: number | null };
    const stdin = fakeStdin();
    child.stdin = stdin;
    child.stdout = stdout as ChildProcess['stdout'];
    child.stderr = new EventEmitter() as ChildProcess['stderr'];
    child.kill = vi.fn(() => true);
    child.exitCode = null;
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
      child.exitCode = 0;
      stdin.emit('error', Object.assign(new Error('write EPIPE'), { code: 'EPIPE' }));
      await Promise.resolve();
      expect(settled).toBe(false);
      stdout.emit('data', Buffer.from(`${LAUNCH_CHECKPOINT_MARKER}\nLogin successful\n`));
      await Promise.resolve();
      expect(settled).toBe(false);
      child.emit('close', 0, null);
      await expect(pending).resolves.toMatchObject({ authDetected: true, exitCode: 0 });
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('types an arrow key after login and leaves on a lone Escape', async () => {
    Object.defineProperty(process.stdin, 'isTTY', { configurable: true, value: true });
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: true });
    const writes: string[] = [];
    const kill = vi.fn();
    let onData: ((data: string) => void) | undefined;
    let onExit: ((status: { exitCode: number | null; signal: string | null }) => void) | undefined;
    const spawnLoginPty = vi.fn(() => ({
      write: (data: string) => writes.push(data),
      resize: () => {},
      onData: (listener: (data: string) => void) => {
        onData = listener;
      },
      onExit: (listener: (status: { exitCode: number | null; signal: string | null }) => void) => {
        onExit = listener;
      },
      kill,
    }));
    const holds: Array<() => void> = [];
    const setTimeoutFn = ((fn: () => void, ms?: number) => {
      if (ms === 100) holds.push(fn);
      return holds.length as unknown as ReturnType<typeof setTimeout>;
    }) as typeof setTimeout;
    const { opts } = createSession({ setTimeout: setTimeoutFn });
    opts.runtime = { ...opts.runtime, spawnLoginPty };
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      const pending = runInteractiveSession(opts);
      await Promise.resolve();
      onData?.(`${LAUNCH_CHECKPOINT_MARKER}\nYou are authenticated\n`);
      process.stdin.emit('data', '\u001b[A');
      expect(writes).toContain('\u001b[A');
      expect(kill).not.toHaveBeenCalled();
      process.stdin.emit('data', '\u001b');
      expect(kill).not.toHaveBeenCalled();
      process.stdin.emit('data', '[');
      expect(kill).not.toHaveBeenCalled();
      process.stdin.emit('data', 'A');
      expect(writes).toContain('\u001b[A');
      expect(writes).not.toContain('\u001b');
      expect(kill).not.toHaveBeenCalled();
      process.stdin.emit('data', '\u001b');
      process.stdin.emit('data', '[A');
      expect(writes).toContain('\u001b[A');
      expect(writes).not.toContain('\u001b');
      expect(kill).not.toHaveBeenCalled();
      holds.at(-1)?.();
      expect(kill).not.toHaveBeenCalled();
      process.stdin.emit('data', '\u001b');
      expect(kill).not.toHaveBeenCalled();
      holds.at(-1)?.();
      expect(kill).toHaveBeenCalledWith('SIGTERM');
      expect(writes).not.toContain('\u001b');
      onExit?.({ exitCode: 0, signal: null });
      await expect(pending).resolves.toMatchObject({ authDetected: true, exitCode: 0 });
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('ends a pipe session on Ctrl+C after login and forwards that key before login', async () => {
    const stdout = new EventEmitter();
    const child = new EventEmitter() as ChildProcess;
    const stdin = fakeStdin();
    child.stdin = stdin;
    child.stdout = stdout as ChildProcess['stdout'];
    child.stderr = new EventEmitter() as ChildProcess['stderr'];
    child.kill = vi.fn(() => true);
    const spawn = vi.fn(() => child);
    const { opts } = createSession({ spawn, timeoutMs: 60_000 });
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      const pending = runInteractiveSession(opts);
      await Promise.resolve();
      const write = stdin.write as ReturnType<typeof vi.fn>;
      process.stdin.emit('data', '\u0003');
      expect(write).toHaveBeenCalledWith('\u0003');
      const writesAfterPreLogin = write.mock.calls.length;
      stdout.emit('data', Buffer.from(`${LAUNCH_CHECKPOINT_MARKER}\nYou are authenticated\n`));
      process.stdin.emit('data', '\u0003');
      expect(write.mock.calls.length).toBe(writesAfterPreLogin);
      expect(child.kill).toHaveBeenCalledWith('SIGTERM');
      child.emit('close', 0, null);
      await expect(pending).resolves.toMatchObject({ authDetected: true, exitCode: 0 });
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('forwards a pipe-mode arrow key that arrives as Escape and then the rest', async () => {
    const stdout = new EventEmitter();
    const child = new EventEmitter() as ChildProcess;
    const stdin = fakeStdin();
    child.stdin = stdin;
    child.stdout = stdout as ChildProcess['stdout'];
    child.stderr = new EventEmitter() as ChildProcess['stderr'];
    child.kill = vi.fn(() => true);
    const holds: Array<() => void> = [];
    const setTimeoutFn = ((fn: () => void, ms?: number) => {
      if (ms === 100) holds.push(fn);
      return holds.length as unknown as ReturnType<typeof setTimeout>;
    }) as typeof setTimeout;
    const spawn = vi.fn(() => child);
    const { opts } = createSession({ spawn, timeoutMs: 60_000, setTimeout: setTimeoutFn });
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      const pending = runInteractiveSession(opts);
      await Promise.resolve();
      stdout.emit('data', Buffer.from(`${LAUNCH_CHECKPOINT_MARKER}\nYou are authenticated\n`));
      process.stdin.emit('data', '\u001b');
      expect(child.kill).not.toHaveBeenCalled();
      process.stdin.emit('data', '[A');
      expect(stdin.write).toHaveBeenCalledWith('\u001b[A');
      expect(stdin.write).not.toHaveBeenCalledWith('\u001b');
      holds.at(-1)?.();
      expect(child.kill).not.toHaveBeenCalled();
      child.emit('close', 0, null);
      await expect(pending).resolves.toMatchObject({ authDetected: true, exitCode: 0 });
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('ends the session when Ctrl+C shares an event with other bytes and does not forward that event', async () => {
    const stdout = new EventEmitter();
    const child = new EventEmitter() as ChildProcess;
    const stdin = fakeStdin();
    child.stdin = stdin;
    child.stdout = stdout as ChildProcess['stdout'];
    child.stderr = new EventEmitter() as ChildProcess['stderr'];
    child.kill = vi.fn(() => true);
    const spawn = vi.fn(() => child);
    const { opts } = createSession({ spawn, timeoutMs: 60_000 });
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      const pending = runInteractiveSession(opts);
      await Promise.resolve();
      const write = stdin.write as ReturnType<typeof vi.fn>;
      process.stdin.emit('data', 'x\u0003');
      expect(write).toHaveBeenCalledWith('x\u0003');
      const writesAfterPreLogin = write.mock.calls.length;
      stdout.emit('data', Buffer.from(`${LAUNCH_CHECKPOINT_MARKER}\nYou are authenticated\n`));
      process.stdin.emit('data', 'left\u0003right');
      expect(write.mock.calls.length).toBe(writesAfterPreLogin);
      expect(write).not.toHaveBeenCalledWith('left\u0003right');
      expect(child.kill).toHaveBeenCalledWith('SIGTERM');
      child.emit('close', 0, null);
      await expect(pending).resolves.toMatchObject({ authDetected: true, exitCode: 0 });
    } finally {
      stdoutWrite.mockRestore();
    }
  });

  it('ends a PTY session when Ctrl+C shares an event with other bytes', async () => {
    Object.defineProperty(process.stdin, 'isTTY', { configurable: true, value: true });
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: true });
    const writes: string[] = [];
    const kill = vi.fn();
    let onData: ((data: string) => void) | undefined;
    let onExit: ((status: { exitCode: number | null; signal: string | null }) => void) | undefined;
    const spawnLoginPty = vi.fn(() => ({
      write: (data: string) => writes.push(data),
      resize: () => {},
      onData: (listener: (data: string) => void) => {
        onData = listener;
      },
      onExit: (listener: (status: { exitCode: number | null; signal: string | null }) => void) => {
        onExit = listener;
      },
      kill,
    }));
    const { opts } = createSession();
    opts.runtime = { ...opts.runtime, spawnLoginPty };
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      const pending = runInteractiveSession(opts);
      await Promise.resolve();
      onData?.(`${LAUNCH_CHECKPOINT_MARKER}\nYou are authenticated\n`);
      process.stdin.emit('data', '\u001b[A');
      expect(writes).toContain('\u001b[A');
      expect(kill).not.toHaveBeenCalled();
      process.stdin.emit('data', 'left\u0003right');
      expect(writes).not.toContain('left\u0003right');
      expect(kill).toHaveBeenCalledWith('SIGTERM');
      onExit?.({ exitCode: 0, signal: null });
      await expect(pending).resolves.toMatchObject({ authDetected: true, exitCode: 0 });
    } finally {
      stdoutWrite.mockRestore();
    }
  });
});
