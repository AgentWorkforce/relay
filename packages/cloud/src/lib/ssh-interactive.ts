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
import type { ErrorPattern } from '@agent-relay/config/cli-auth-config';
import {
  createAskpassScript,
  buildSystemSshArgs,
  systemOpenSshOffersMlkem768x25519,
  type AuthSshRuntime,
} from './ssh-runtime.js';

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
  yellow: (s: string) => `\x1b[33m${s}\x1b[0m`,
  red: (s: string) => `\x1b[31m${s}\x1b[0m`,
  dim: (s: string) => `\x1b[2m${s}\x1b[0m`,
};

// ── Main function ────────────────────────────────────────────────────────────

const DEFAULT_RUNTIME: Pick<
  AuthSshRuntime,
  | 'createAskpassScript'
  | 'buildSystemSshArgs'
  | 'systemOpenSshOffersMlkem768x25519'
  | 'spawnProcess'
  | 'setTimeout'
> = {
  createAskpassScript,
  buildSystemSshArgs,
  systemOpenSshOffersMlkem768x25519: () => systemOpenSshOffersMlkem768x25519(),
  spawnProcess,
  setTimeout,
};

/**
 * Format a remote command for execution inside an ssh2 shell() PTY.
 *
 * Wraps the command in `exec sh -c '…'` so the PTY closes cleanly when the
 * target CLI exits (no shell-teardown race with a TUI's alt-screen flush)
 * while still letting `sh` parse leading prefix assignments like
 * `PATH=/foo/bin claude`. A bare `exec PATH=… claude` does not work in zsh
 * because zsh's exec builtin treats `PATH=…` as the command name instead of
 * a prefix assignment.
 *
 * We intentionally use `shell()` rather than `exec(cmd, { pty })` because
 * Daytona's sandbox sshd only populates the full login-shell environment
 * (including nvm-managed PATH entries where `claude` / `codex` actually live)
 * for interactive shell sessions. An `exec` channel with a PTY gets a
 * stripped-down environment and the target CLI fails to start silently.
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

/**
 * Run an interactive SSH session with a PTY via the system OpenSSH client.
 *
 * Requires OpenSSH 9.9 or newer, the first release that offers
 * mlkem768x25519-sha256, and requires `ssh -Q kex` to list that name.
 * The constructed arguments place it first in KexAlgorithms and leave the
 * rest of OpenSSH's default list in place.
 *
 * Host-key checking is unchanged (`StrictHostKeyChecking=no`). Preferring a
 * key-exchange algorithm does not authenticate the server. Restoring host-key
 * checks would change who can connect and is a separate defect.
 *
 * `successPatterns` and `errorPatterns` stay on the options so callers keep
 * compiling. System ssh inherits the terminal, so this process does not see
 * the provider's output. `authDetected` follows the ssh client's exit status.
 */
export async function runInteractiveSession(
  options: InteractiveSessionOptions
): Promise<InteractiveSessionResult> {
  const { ssh, timeoutMs, io, tunnelPort = 1455 } = options;
  const runtime = { ...DEFAULT_RUNTIME, ...options.runtime };

  const offersMlkem = await runtime.systemOpenSshOffersMlkem768x25519();
  if (!offersMlkem) {
    throw new Error(
      'System OpenSSH does not offer mlkem768x25519-sha256. ' +
        'Install OpenSSH 9.9 or newer, the first release that offers it, ' +
        'and confirm `ssh -Q kex` lists mlkem768x25519-sha256.'
    );
  }

  // Visible checkpoint before the provider CLI takes the terminal.
  const remoteCommand = wrapWithLaunchCheckpoint(options.remoteCommand);

  io.log(color.yellow('Starting interactive authentication...'));
  io.log(color.dim('Transport: system ssh'));
  io.log(color.dim('The provider CLI may take 5-15s to render its first screen after connecting.'));
  io.log(
    color.dim('A welcome / theme picker may appear before the sign-in step. Follow the on-screen prompts.')
  );
  io.log(color.dim('Wait for the CLI to render before pressing Ctrl+C.'));
  io.log('');

  let execResult: InteractiveSessionResult | null = null;
  let execError: Error | null = null;

  const askpassPath = runtime.createAskpassScript(ssh.password);
  try {
    const sshArgs = runtime.buildSystemSshArgs({
      host: ssh.host,
      port: ssh.port,
      username: ssh.user,
      localPort: tunnelPort,
      remotePort: tunnelPort,
    });
    sshArgs.push('-tt');
    sshArgs.push(`${ssh.user}@${ssh.host}`);
    sshArgs.push(remoteCommand);

    dbg('system-ssh-spawn', { host: ssh.host, port: ssh.port });

    const child = runtime.spawnProcess('ssh', sshArgs, {
      stdio: 'inherit',
      env: {
        ...process.env,
        SSH_ASKPASS: askpassPath,
        SSH_ASKPASS_REQUIRE: 'force',
        DISPLAY: process.env.DISPLAY || ':0',
      },
    });

    execResult = await new Promise((resolve) => {
      let settled = false;
      let timer: ReturnType<typeof setTimeout> | undefined;
      const finish = (result: InteractiveSessionResult) => {
        if (settled) return;
        settled = true;
        if (timer !== undefined) clearTimeout(timer);
        resolve(result);
      };

      timer = runtime.setTimeout(() => {
        try {
          child.kill('SIGTERM');
        } catch {
          // ignore
        }
        io.error(color.red(`Authentication timed out after ${Math.floor(timeoutMs / 1000)}s`));
        finish({ exitCode: null, exitSignal: 'SIGTERM', authDetected: false });
      }, timeoutMs);

      child.on('exit', (code, signal) => {
        finish({
          exitCode: code,
          exitSignal: signal ? String(signal) : null,
          authDetected: code === 0,
        });
      });
      child.on('error', (err) => {
        io.error(color.red(`Failed to launch ssh: ${err.message}`));
        finish({ exitCode: 1, exitSignal: null, authDetected: false });
      });
    });
  } catch (err) {
    execError = err instanceof Error ? err : new Error(String(err));
    io.log('');
    io.error(color.red(`SSH error: ${execError.message}`));
  } finally {
    try {
      const fs = await import('node:fs');
      fs.unlinkSync(askpassPath);
    } catch {
      // ignore
    }
  }

  return {
    exitCode: execError ? 1 : (execResult?.exitCode ?? null),
    exitSignal: execResult?.exitSignal ?? null,
    authDetected: execError === null && execResult?.authDetected === true,
  };
}
