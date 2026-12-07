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
 * Wrap the remote command with a visible checkpoint so the user sees proof
 * the ssh pipeline reached the sandbox before the provider CLI takes over
 * the terminal. Without this, claude/codex enter alt-screen immediately and
 * the user sees zero output — indistinguishable from a hang.
 *
 * The printf runs before the exec that launches the provider CLI, so the
 * user gets one visible line ("launching provider CLI…") right before
 * alt-screen engages. When the provider CLI later exits and the alt-screen
 * tears down, this line remains in scrollback as a breadcrumb.
 */
export function wrapWithLaunchCheckpoint(command: string): string {
  // Escape single quotes for inclusion in the printf argument.
  return `printf '\\033[2m[agent-relay] launching provider CLI…\\033[0m\\n' >&2; ${command}`;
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
  if (sshExecutable) {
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

function noteProviderOutput(
  text: string,
  state: { buffer: string; authDetected: boolean; enabled: boolean },
  watch: SessionWatch
): { authDetected: boolean; errorMessage: string | null } {
  if (!state.enabled || state.authDetected) {
    return { authDetected: state.authDetected, errorMessage: null };
  }
  state.buffer += text;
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
      const state = { buffer: '', authDetected: false, enabled: false };
      const finish = (result: InteractiveSessionResult) => {
        if (settled) return;
        settled = true;
        if (timer !== undefined) clearTimeout(timer);
        resolve(result);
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
        const noted = noteProviderOutput(data, state, watch);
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

      // Match successPatterns only on output that arrives after this write.
      // The ssh2 shell() path did the same: it wrote the provider command,
      // discarded the buffer, and then enabled matching, so a MOTD already
      // received could not count. Output delivered by this write is still
      // before that point.
      try {
        pty.write(shellInvocation);
      } catch (error) {
        onIoError(asError(error));
      }
      state.buffer = '';
      state.enabled = true;

      const releaseStdin = bindLocalStdin((data) => {
        if (state.authDetected && (data.charCodeAt(0) === 0x1b || data.charCodeAt(0) === 0x03)) {
          try {
            pty.kill('SIGTERM');
          } catch {
            // already exited
          }
          return;
        }
        pty.write(data);
      }, onIoError);
      release = () => {
        releaseStdin();
        process.stdout.off('resize', onResize);
      };

      timer = watch.setTimeout(() => {
        try {
          pty.kill('SIGTERM');
        } catch {
          // already exited
        }
        watch.io.error(color.red(`Authentication timed out after ${Math.floor(watch.timeoutMs / 1000)}s`));
        finish({ exitCode: null, exitSignal: 'SIGTERM', authDetected: false });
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
      const state = { buffer: '', authDetected: false, enabled: false };
      const finish = (result: InteractiveSessionResult) => {
        if (settled) return;
        settled = true;
        if (timer !== undefined) clearTimeout(timer);
        resolve(result);
      };
      const onIoError = (error: Error) => {
        dbg('ssh-stdin-error', { message: error.message });
        queueMicrotask(() => {
          if (settled) return;
          const code = child.exitCode;
          const signal = child.signalCode;
          if (typeof code === 'number' || signal) {
            finish({
              exitCode: typeof code === 'number' ? code : null,
              exitSignal: signal ? String(signal) : null,
              authDetected: state.authDetected,
            });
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
        const noted = noteProviderOutput(text, state, watch);
        if (!noted.errorMessage) return;
        watch.io.error(color.red(noted.errorMessage));
        try {
          child.kill('SIGTERM');
        } catch {
          // already exited
        }
        finish({ exitCode: 1, exitSignal: null, authDetected: false });
      };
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
      state.enabled = true;
      release = bindLocalStdin((data) => {
        child.stdin?.write(data);
      }, onIoError);

      timer = watch.setTimeout(() => {
        try {
          child.kill('SIGTERM');
        } catch {
          // already exited
        }
        watch.io.error(color.red(`Authentication timed out after ${Math.floor(watch.timeoutMs / 1000)}s`));
        finish({ exitCode: null, exitSignal: 'SIGTERM', authDetected: false });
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
