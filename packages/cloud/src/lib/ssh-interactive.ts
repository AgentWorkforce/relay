/**
 * SSH Interactive Session — reusable SSH+PTY runner.
 *
 * Powers both `agent-relay auth <provider>` and `agent-relay cloud connect <provider>`,
 * and is published from `@agent-relay/cloud` so other CLIs can drive the same flow.
 *
 * The session uses the system OpenSSH client. ssh2 1.17.0 is the newest
 * published release, and its documented key-exchange list does not include
 * mlkem768x25519-sha256, so this session does not load ssh2.
 */

import { spawn as spawnProcess } from 'node:child_process';
import { findMatchingError, stripAnsiCodes, type ErrorPattern } from '@agent-relay/config/cli-auth-config';
import {
  cleanupAskpassScript,
  createAskpassScript,
  buildSystemSshArgs,
  probeSystemOpenSsh,
  systemOpenSshOffersMlkem768x25519,
  OPENSSH_MLKEM_KEX_REQUIRED,
  type AuthSshRuntime,
} from './ssh-runtime.js';
import { spawnLoginPty } from './login-pty.js';

// ── Types ────────────────────────────────────────────────────────────────────

export interface SshConnectionInfo {
  host: string;
  port: number;
  user: string;
  password: string;
}

export interface InteractiveSessionOptions {
  ssh: SshConnectionInfo;
  remoteCommand: string;
  successPatterns: RegExp[];
  errorPatterns: ErrorPattern[];
  timeoutMs: number;
  io: { log: (...args: unknown[]) => void; error: (...args: unknown[]) => void };
  tunnelPort?: number;
  runtime?: Partial<AuthSshRuntime>;
}

export interface InteractiveSessionResult {
  exitCode: number | null;
  exitSignal: string | null;
  authDetected: boolean;
}

// ── Debug (env-gated) ────────────────────────────────────────────────────────

const DEBUG = process.env.AGENT_RELAY_DEBUG_SSH === '1';
function dbg(event: string, fields: Record<string, unknown> = {}): void {
  if (!DEBUG) return;
  const ts = new Date().toISOString();
  const parts = Object.entries(fields)
    .map(([k, v]) => `${k}=${typeof v === 'string' ? JSON.stringify(v) : v}`)
    .join(' ');
  process.stderr.write(`[ssh-debug ${ts}] ${event}${parts ? ' ' + parts : ''}\n`);
}

// ── Helpers ──────────────────────────────────────────────────────────────────

const color = {
  green: (s: string) => `\x1b[32m${s}\x1b[0m`,
  yellow: (s: string) => `\x1b[33m${s}\x1b[0m`,
  red: (s: string) => `\x1b[31m${s}\x1b[0m`,
  dim: (s: string) => `\x1b[2m${s}\x1b[0m`,
};

// ── Main function ────────────────────────────────────────────────────────────

/** Node's setTimeout delay is a signed 32-bit integer. Larger values fire in about 1ms. */
const MAX_TIMER_MS = 2_147_483_647;
const DEFAULT_SESSION_TIMEOUT_MS = 300_000;

/**
 * Turn a caller-supplied timeout into a delay Node will actually wait for.
 *
 * @param value - Requested timeout in milliseconds
 * @returns A positive integer no larger than {@link MAX_TIMER_MS}
 */
function normalizeSessionTimeoutMs(value: number): number {
  if (!Number.isFinite(value) || value <= 0) return DEFAULT_SESSION_TIMEOUT_MS;
  return Math.min(MAX_TIMER_MS, Math.max(1, Math.floor(value)));
}

const DEFAULT_RUNTIME: Pick<
  AuthSshRuntime,
  | 'createAskpassScript'
  | 'buildSystemSshArgs'
  | 'systemOpenSshOffersMlkem768x25519'
  | 'spawnProcess'
  | 'spawnLoginPty'
  | 'setTimeout'
> = {
  createAskpassScript,
  buildSystemSshArgs,
  systemOpenSshOffersMlkem768x25519: () => systemOpenSshOffersMlkem768x25519(),
  spawnProcess,
  spawnLoginPty,
  setTimeout,
};

/**
 * Format a remote command for a login shell's stdin.
 *
 * Wraps the command in `exec sh -c '…'` so the PTY closes cleanly when the
 * target CLI exits (no shell-teardown race with a TUI's alt-screen flush)
 * while still letting `sh` parse leading prefix assignments like
 * `PATH=/foo/bin claude`. A bare `exec PATH=… claude` does not work in zsh
 * because zsh's exec builtin treats `PATH=…` as the command name instead of
 * a prefix assignment.
 *
 * The line is written to an interactive login shell, not passed as an ssh
 * remote command. Daytona's sandbox only fills in the nvm-managed PATH
 * (`/usr/local/share/nvm/current/bin`, where `claude` and `codex` live) for
 * a shell session that sources its login files. An ssh exec request, even
 * with `-tt`, skips that setup and the CLI is not found.
 */
export function formatShellInvocation(command: string): string {
  const escaped = command.replace(/'/g, `'\\''`);
  return `exec sh -c '${escaped}'\n`;
}

/**
 * Text the shell prints when the launch checkpoint runs.
 * {@link wrapWithLaunchCheckpoint} splits this string in the command source,
 * so a shell that echoes the command does not already contain it.
 */
export const LAUNCH_CHECKPOINT_MARKER = '[agent-relay] provider cli ready';

/**
 * Wrap the remote command with a visible checkpoint so the user sees proof
 * the ssh pipeline reached the sandbox before the provider CLI takes over
 * the terminal. Without this, claude/codex enter alt-screen immediately and
 * the user sees zero output — indistinguishable from a hang.
 *
 * The printf runs before the exec that launches the provider CLI, so the
 * user gets one visible line ("launching provider CLI…") right before
 * alt-screen engages. When the provider CLI later exits and the alt-screen
 * tears down, this line remains in scrollback as a breadcrumb.
 *
 * A second printf writes {@link LAUNCH_CHECKPOINT_MARKER} to stdout. Provider
 * success is matched only on text after that line. The marker is assembled
 * from two pieces so the echoed command does not contain it.
 */
export function wrapWithLaunchCheckpoint(command: string): string {
  const marker = "printf '%s%s\\n' '[agent-rel' 'ay] provider cli ready'";
  const visible = "printf '\\033[2m[agent-relay] launching provider CLI…\\033[0m\\n' >&2";
  return `${marker}; ${visible}; ${command}`;
}

/**
 * How long a trailing Escape is held before it is the exit key.
 * An arrow can arrive as Escape in one stdin event and the rest in the next.
 * Those events are far closer than this hold. A lone Escape still ends the session.
 */
const LONE_ESCAPE_HOLD_MS = 100;

function isArrowParam(char: string): boolean {
  return (char >= '0' && char <= '9') || char === ';';
}

/**
 * Read an Escape sequence that starts at `start`.
 * A CSI or SS3 sequence that is still short one or more bytes is incomplete.
 * Anything else, including a finished arrow, is ordinary input.
 */
function classifyFromEscape(
  input: string,
  start: number
): { kind: 'incomplete' } | { kind: 'done'; end: number } {
  const second = start + 1;
  if (second >= input.length) return { kind: 'incomplete' };
  const intro = input[second];
  if (intro === '[') {
    let cursor = second + 1;
    while (cursor < input.length && isArrowParam(input[cursor] ?? '')) cursor += 1;
    if (cursor >= input.length) return { kind: 'incomplete' };
    return { kind: 'done', end: cursor + 1 };
  }
  if (intro === 'O') {
    if (second + 1 >= input.length) return { kind: 'incomplete' };
    return { kind: 'done', end: second + 2 };
  }
  return { kind: 'done', end: second + 1 };
}

/**
 * Separate bytes that are safe to forward from a trailing Escape that might
 * still be the start of an arrow. Ctrl+C is handled by the caller.
 */
function consumePostLoginKeys(input: string): { forward: string; pending: string } {
  let index = 0;
  while (index < input.length) {
    const escapeAt = input.indexOf('\u001b', index);
    if (escapeAt < 0) return { forward: input, pending: '' };
    const parsed = classifyFromEscape(input, escapeAt);
    if (parsed.kind === 'incomplete') {
      return { forward: input.slice(0, escapeAt), pending: input.slice(escapeAt) };
    }
    index = parsed.end;
  }
  return { forward: input, pending: '' };
}

function terminalSize(): { columns: number; rows: number } {
  const columns = process.stdout.columns;
  const rows = process.stdout.rows;
  return {
    columns: typeof columns === 'number' && columns > 0 ? columns : 80,
    rows: typeof rows === 'number' && rows > 0 ? rows : 24,
  };
}

/**
 * Copy the local keyboard to `write`. Remember whether stdin was flowing
 * before the data listener and `resume()`, and pause on release only when it
 * was not.
 */
function bindLocalStdin(write: (data: string) => void, onError: (error: Error) => void): () => void {
  const stdin = process.stdin;
  const wasRaw = (stdin as { isRaw?: boolean }).isRaw ?? false;
  const wasFlowing = stdin.readableFlowing === true;
  const onData = (data: Buffer | string) => {
    const text = typeof data === 'string' ? data : data.toString('utf8');
    try {
      write(text);
    } catch (error) {
      onError(error instanceof Error ? error : new Error(String(error)));
    }
  };
  const release = () => {
    stdin.off('data', onData);
    try {
      stdin.setRawMode?.(wasRaw);
    } catch {
      // stdin is not a TTY in tests and some CI jobs
    }
    if (!wasFlowing) stdin.pause();
  };
  try {
    stdin.on('data', onData);
    try {
      stdin.setRawMode?.(true);
    } catch {
      // stdin is not a TTY in tests and some CI jobs
    }
    stdin.resume();
  } catch (err) {
    release();
    throw err;
  }
  return release;
}

/**
 * Copy local input to `write`. Before login every byte is forwarded, including
 * Ctrl+C. After login, Ctrl+C ends the session immediately, including when it
 * shares an event with other bytes. That event is not forwarded. A lone Escape
 * ends the session only after {@link LONE_ESCAPE_HOLD_MS}, so an arrow that
 * starts with Escape in one event and finishes in the next is typed through.
 */
function bindPostLoginInput(
  write: (data: string) => void,
  onError: (error: Error) => void,
  isAuthenticated: () => boolean,
  onExit: () => void,
  schedule: typeof setTimeout
): () => void {
  let pending = '';
  let hold: ReturnType<typeof setTimeout> | undefined;
  let released = false;

  const clearHold = () => {
    if (hold === undefined) return;
    clearTimeout(hold);
    hold = undefined;
  };

  const armHold = () => {
    clearHold();
    hold = schedule(() => {
      hold = undefined;
      if (released) return;
      const held = pending;
      pending = '';
      if (held === '\u001b') {
        onExit();
        return;
      }
      if (!held) return;
      try {
        write(held);
      } catch (error) {
        onError(asError(error));
      }
    }, LONE_ESCAPE_HOLD_MS);
  };

  const push = (data: string) => {
    if (!isAuthenticated()) {
      clearHold();
      const text = pending + data;
      pending = '';
      write(text);
      return;
    }
    if (data.includes('\u0003')) {
      clearHold();
      pending = '';
      onExit();
      return;
    }
    clearHold();
    const decision = consumePostLoginKeys(pending + data);
    pending = '';
    if (decision.forward) write(decision.forward);
    if (decision.pending) {
      pending = decision.pending;
      armHold();
    }
  };

  const releaseStdin = bindLocalStdin(push, onError);
  return () => {
    released = true;
    clearHold();
    pending = '';
    releaseStdin();
  };
}

function asError(error: unknown): Error {
  return error instanceof Error ? error : new Error(String(error));
}

function isMissingLoginPty(error: unknown): boolean {
  return asError(error).message.startsWith('Could not open a local terminal for ssh');
}

/**
 * Run an interactive SSH session with a PTY via the system OpenSSH client.
 *
 * Requires OpenSSH 9.9 or newer, the first release that offers
 * mlkem768x25519-sha256, and requires `ssh -Q kex` to list that name.
 * The constructed arguments place it first in KexAlgorithms and leave the
 * rest of OpenSSH's default list in place.
 *
 * Host-key checking stays disabled (`StrictHostKeyChecking=no`). Preferring a
 * key-exchange algorithm does not authenticate the server. Restoring host-key
 * checks would change who can connect and is a separate defect.
 *
 * `authDetected` is a {@link InteractiveSessionOptions.successPatterns} match
 * on the provider's output. A shell exit code of 0 is not authentication:
 * the login shell stays up after a failed exec, and closing it with Ctrl+D
 * exits 0 even when nothing was authenticated.
 */
export async function runInteractiveSession(
  options: InteractiveSessionOptions
): Promise<InteractiveSessionResult> {
  const {
    ssh,
    successPatterns,
    errorPatterns,
    timeoutMs: requestedTimeoutMs,
    io,
    tunnelPort = 1455,
  } = options;
  const timeoutMs = normalizeSessionTimeoutMs(requestedTimeoutMs);
  const runtime = { ...DEFAULT_RUNTIME, ...options.runtime };

  let sshExecutable = runtime.sshExecutable;
  if (sshExecutable && !options.runtime?.systemOpenSshOffersMlkem768x25519) {
    const probed = await probeSystemOpenSsh(runtime.spawnProcess, () => sshExecutable ?? null);
    if (!probed?.offersMlkem768x25519 || !probed.executable) {
      throw new Error(OPENSSH_MLKEM_KEX_REQUIRED);
    }
    sshExecutable = probed.executable;
  } else if (sshExecutable) {
    const offersMlkem = await runtime.systemOpenSshOffersMlkem768x25519();
    if (!offersMlkem) throw new Error(OPENSSH_MLKEM_KEX_REQUIRED);
  } else if (options.runtime?.systemOpenSshOffersMlkem768x25519) {
    const offersMlkem = await runtime.systemOpenSshOffersMlkem768x25519();
    if (!offersMlkem) throw new Error(OPENSSH_MLKEM_KEX_REQUIRED);
    sshExecutable = 'ssh';
  } else {
    const probed = options.runtime?.probeSystemOpenSsh
      ? await options.runtime.probeSystemOpenSsh()
      : await probeSystemOpenSsh(runtime.spawnProcess);
    if (!probed?.offersMlkem768x25519 || !probed.executable) {
      throw new Error(OPENSSH_MLKEM_KEX_REQUIRED);
    }
    sshExecutable = probed.executable;
  }

  // Visible checkpoint, then the provider CLI, delivered to the login shell.
  const remoteCommand = wrapWithLaunchCheckpoint(options.remoteCommand);
  const shellInvocation = formatShellInvocation(remoteCommand);

  io.log(color.yellow('Starting interactive authentication...'));
  io.log(color.dim('Transport: system ssh'));
  io.log(color.dim('The provider CLI may take 5-15s to render its first screen after connecting.'));
  io.log(
    color.dim('A welcome / theme picker may appear before the sign-in step. Follow the on-screen prompts.')
  );
  io.log(color.dim('Wait for the CLI to render before pressing Ctrl+C.'));
  io.log('');

  let execResult: InteractiveSessionResult | null = null;
  let askpassPath: string | undefined;
  try {
    askpassPath = runtime.createAskpassScript(ssh.password);
    const sshArgs = runtime.buildSystemSshArgs({
      host: ssh.host,
      port: ssh.port,
      username: ssh.user,
      localPort: tunnelPort,
      remotePort: tunnelPort,
    });
    sshArgs.push('-tt');
    sshArgs.push(`${ssh.user}@${ssh.host}`);

    const sshEnv = {
      ...process.env,
      SSH_ASKPASS: askpassPath,
      SSH_ASKPASS_REQUIRE: 'force',
      DISPLAY: process.env.DISPLAY || ':0',
    };
    dbg('system-ssh-spawn', { host: ssh.host, port: ssh.port, executable: sshExecutable });

    const watch = {
      successPatterns,
      errorPatterns,
      timeoutMs,
      io,
      setTimeout: runtime.setTimeout,
    };
    const interactive = Boolean(process.stdin.isTTY && process.stdout.isTTY && runtime.spawnLoginPty);
    if (interactive) {
      try {
        execResult = await runLoginPty(
          runtime.spawnLoginPty!,
          sshExecutable,
          sshArgs,
          sshEnv,
          shellInvocation,
          watch
        );
      } catch (error) {
        if (!isMissingLoginPty(error)) throw error;
        io.log(
          color.dim(
            'Local terminal support is not available in this build, so the window size will not be forwarded.'
          )
        );
        execResult = await runLoginPipe(runtime, sshExecutable, sshArgs, sshEnv, shellInvocation, watch);
      }
    } else {
      execResult = await runLoginPipe(runtime, sshExecutable, sshArgs, sshEnv, shellInvocation, watch);
    }
  } catch (err) {
    const execError = asError(err);
    io.log('');
    io.error(color.red(`SSH error: ${execError.message}`));
    throw execError;
  } finally {
    if (askpassPath) {
      try {
        cleanupAskpassScript(askpassPath);
      } catch {
        // A removal error must not replace a completed login or the original failure.
      }
    }
  }

  return execResult ?? { exitCode: null, exitSignal: null, authDetected: false };
}

interface SessionWatch {
  successPatterns: RegExp[];
  errorPatterns: ErrorPattern[];
  timeoutMs: number;
  io: InteractiveSessionOptions['io'];
  setTimeout: typeof setTimeout;
}

interface ProviderMatchState {
  buffer: string;
  authDetected: boolean;
  /** Output is ignored until the login command has been written. */
  armed: boolean;
  /** Success and error patterns apply only after the launch marker. */
  seenLaunch: boolean;
}

function noteProviderOutput(
  text: string,
  state: ProviderMatchState,
  watch: SessionWatch
): { authDetected: boolean; errorMessage: string | null } {
  if (!state.armed || state.authDetected) {
    return { authDetected: state.authDetected, errorMessage: null };
  }
  state.buffer += text;
  if (!state.seenLaunch) {
    const at = state.buffer.indexOf(LAUNCH_CHECKPOINT_MARKER);
    if (at < 0) {
      const keep = LAUNCH_CHECKPOINT_MARKER.length - 1;
      if (state.buffer.length > keep) state.buffer = state.buffer.slice(-keep);
      return { authDetected: false, errorMessage: null };
    }
    state.seenLaunch = true;
    state.buffer = state.buffer.slice(at + LAUNCH_CHECKPOINT_MARKER.length);
  }
  if (state.buffer.length > 8192) state.buffer = state.buffer.slice(-8192);
  const clean = stripAnsiCodes(state.buffer);
  for (const pattern of watch.successPatterns) {
    if (pattern.test(clean)) {
      state.authDetected = true;
      process.stdout.write('\n');
      process.stdout.write(color.green('  ✓ Authentication successful!') + '\n');
      process.stdout.write(color.dim('  Press Escape or Ctrl+C to exit.') + '\n');
      process.stdout.write('\n');
      return { authDetected: true, errorMessage: null };
    }
  }
  const matched = findMatchingError(state.buffer, watch.errorPatterns);
  if (!matched) return { authDetected: false, errorMessage: null };
  const hint = matched.hint ? ` ${matched.hint}` : '';
  return { authDetected: false, errorMessage: matched.message + hint };
}

async function runLoginPty(
  openPty: NonNullable<AuthSshRuntime['spawnLoginPty']>,
  sshExecutable: string,
  sshArgs: string[],
  sshEnv: NodeJS.ProcessEnv,
  shellInvocation: string,
  watch: SessionWatch
): Promise<InteractiveSessionResult> {
  const size = terminalSize();
  const pty = openPty(sshExecutable, sshArgs, {
    cwd: process.cwd(),
    env: sshEnv,
    columns: size.columns,
    rows: size.rows,
  });
  let release = () => {};
  try {
    return await new Promise<InteractiveSessionResult>((resolve) => {
      let settled = false;
      let timer: ReturnType<typeof setTimeout> | undefined;
      let totalBytes = 0;
      const state: ProviderMatchState = { buffer: '', authDetected: false, armed: false, seenLaunch: false };
      const finish = (result: InteractiveSessionResult) => {
        if (settled) return;
        settled = true;
        if (timer !== undefined) clearTimeout(timer);
        resolve(result);
      };
      const note = (text: string) => {
        const noted = noteProviderOutput(text, state, watch);
        if (noted.authDetected && timer !== undefined) {
          clearTimeout(timer);
          timer = undefined;
        }
        return noted;
      };
      const onIoError = (error: Error) => {
        dbg('ssh-stdin-error', { message: error.message });
        queueMicrotask(() => {
          if (settled) return;
          try {
            pty.kill('SIGTERM');
          } catch {
            // already exited
          }
          finish({ exitCode: 1, exitSignal: null, authDetected: state.authDetected });
        });
      };

      pty.onData((data) => {
        totalBytes += data.length;
        process.stdout.write(data);
        const noted = note(data);
        if (noted.errorMessage) {
          watch.io.error(color.red(noted.errorMessage));
          try {
            pty.kill('SIGTERM');
          } catch {
            // already exited
          }
          finish({ exitCode: 1, exitSignal: null, authDetected: false });
        }
      });
      pty.onExit((status) => {
        if (totalBytes === 0 && !state.authDetected) {
          watch.io.log('');
          watch.io.error(
            color.red('No output received from the remote auth command before the session closed.')
          );
          watch.io.error(
            color.dim(
              '  This usually means the remote CLI failed to start. Re-run with AGENT_RELAY_DEBUG_SSH=1 for details.'
            )
          );
        }
        finish({
          exitCode: status.exitCode,
          exitSignal: status.signal,
          authDetected: state.authDetected,
        });
      });

      const onResize = () => {
        const next = terminalSize();
        try {
          pty.resize(next.columns, next.rows);
        } catch {
          // ssh has already exited
        }
      };
      process.stdout.on('resize', onResize);

      // Output delivered by this write is still before the launch marker.
      // Matching starts only after that marker, including text in the same chunk.
      try {
        pty.write(shellInvocation);
      } catch (error) {
        onIoError(asError(error));
      }
      state.buffer = '';
      state.seenLaunch = false;
      state.armed = true;

      const releaseStdin = bindPostLoginInput(
        (data) => {
          pty.write(data);
        },
        onIoError,
        () => state.authDetected,
        () => {
          try {
            pty.kill('SIGTERM');
          } catch {
            // already exited
          }
        },
        watch.setTimeout
      );
      release = () => {
        releaseStdin();
        process.stdout.off('resize', onResize);
      };

      timer = watch.setTimeout(() => {
        if (state.authDetected) return;
        try {
          pty.kill('SIGTERM');
        } catch {
          // already exited
        }
        watch.io.error(color.red(`Authentication timed out after ${Math.floor(watch.timeoutMs / 1000)}s`));
        finish({ exitCode: null, exitSignal: 'SIGTERM', authDetected: state.authDetected });
      }, watch.timeoutMs);
    });
  } finally {
    release();
  }
}

async function runLoginPipe(
  runtime: Pick<AuthSshRuntime, 'spawnProcess' | 'setTimeout'>,
  sshExecutable: string,
  sshArgs: string[],
  sshEnv: NodeJS.ProcessEnv,
  shellInvocation: string,
  watch: SessionWatch
): Promise<InteractiveSessionResult> {
  // No remote command: ssh requests a login shell. The provider command is
  // written to that shell so profile scripts run before exec. Stdout is piped
  // so successPatterns can be read, then forwarded to the terminal.
  const child = runtime.spawnProcess(sshExecutable, sshArgs, {
    stdio: ['pipe', 'pipe', 'pipe'],
    env: sshEnv,
  });
  let release = () => {};
  try {
    return await new Promise<InteractiveSessionResult>((resolve) => {
      let settled = false;
      let timer: ReturnType<typeof setTimeout> | undefined;
      const state: ProviderMatchState = { buffer: '', authDetected: false, armed: false, seenLaunch: false };
      const finish = (result: InteractiveSessionResult) => {
        if (settled) return;
        settled = true;
        if (timer !== undefined) clearTimeout(timer);
        resolve(result);
      };
      const note = (text: string) => {
        const noted = noteProviderOutput(text, state, watch);
        if (noted.authDetected && timer !== undefined) {
          clearTimeout(timer);
          timer = undefined;
        }
        return noted;
      };
      const onIoError = (error: Error) => {
        dbg('ssh-stdin-error', { message: error.message });
        queueMicrotask(() => {
          if (settled) return;
          const code = child.exitCode;
          const signal = child.signalCode;
          if (typeof code === 'number' || signal) {
            // stdout can still hold the success line. `close` settles after stdio ends.
            return;
          }
          try {
            child.kill('SIGTERM');
          } catch {
            // already exited
          }
          finish({ exitCode: 1, exitSignal: null, authDetected: state.authDetected });
        });
      };

      const forward = (stream: NodeJS.WriteStream, data: Buffer | string, match: boolean) => {
        const text = typeof data === 'string' ? data : data.toString('utf8');
        stream.write(text);
        if (!match) return;
        const noted = note(text);
        if (!noted.errorMessage) return;
        watch.io.error(color.red(noted.errorMessage));
        try {
          child.kill('SIGTERM');
        } catch {
          // already exited
        }
        finish({ exitCode: 1, exitSignal: null, authDetected: false });
      };
      // A streaming decoder keeps a character that arrives split across chunks.
      child.stdout?.setEncoding?.('utf8');
      child.stderr?.setEncoding?.('utf8');
      child.stdout?.on('data', (data: Buffer | string) => forward(process.stdout, data, true));
      child.stderr?.on('data', (data: Buffer | string) => forward(process.stderr, data, false));

      if (!child.stdin) {
        finish({ exitCode: 1, exitSignal: null, authDetected: false });
        return;
      }
      child.stdin.on('error', (error) => onIoError(asError(error)));
      try {
        child.stdin.write(shellInvocation);
      } catch (error) {
        onIoError(asError(error));
      }
      state.buffer = '';
      state.seenLaunch = false;
      state.armed = true;
      release = bindPostLoginInput(
        (data) => {
          child.stdin?.write(data);
        },
        onIoError,
        () => state.authDetected,
        () => {
          try {
            child.kill('SIGTERM');
          } catch {
            // already exited
          }
        },
        watch.setTimeout
      );

      timer = watch.setTimeout(() => {
        if (state.authDetected) return;
        try {
          child.kill('SIGTERM');
        } catch {
          // already exited
        }
        watch.io.error(color.red(`Authentication timed out after ${Math.floor(watch.timeoutMs / 1000)}s`));
        finish({ exitCode: null, exitSignal: 'SIGTERM', authDetected: state.authDetected });
      }, watch.timeoutMs);

      // `exit` can run before stdout is drained. A success line printed as ssh
      // exits would be missed, and Cloud would be told the login failed.
      // `close` runs after stdio has finished.
      child.on('close', (code, signal) => {
        finish({
          exitCode: code,
          exitSignal: signal ? String(signal) : null,
          authDetected: state.authDetected,
        });
      });
      child.on('error', (err) => {
        watch.io.error(color.red(`Failed to launch ssh: ${err.message}`));
        finish({ exitCode: 1, exitSignal: null, authDetected: false });
      });
    });
  } finally {
    release();
  }
}
