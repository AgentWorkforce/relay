import { randomBytes } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { tmpdir } from 'node:os';
import { spawn as spawnProcess } from 'node:child_process';
import * as childProcess from 'node:child_process';
import { createServer } from 'node:net';
import { spawnLoginPty, type LoginPtyProcess } from './login-pty.js';

export interface AuthSshRuntime {
  fetch: typeof fetch;
  loadSSH2: () => Promise<typeof import('ssh2') | null>;
  createAskpassScript: (password: string) => string;
  buildSystemSshArgs: (options: {
    host: string;
    port: number;
    username: string;
    localPort?: number;
    remotePort?: number;
  }) => string[];
  /**
   * True when `ssh` is OpenSSH 9.9 or newer and `ssh -Q kex` lists
   * {@link MLKEM768X25519_SHA256}. The interactive session does not use ssh2.
   */
  systemOpenSshOffersMlkem768x25519: () => Promise<boolean>;
  /**
   * Probe one ssh executable and return its path. The session spawns this path
   * so a later PATH change cannot start a different client.
   */
  probeSystemOpenSsh?: () => Promise<ProbedOpenSsh | null>;
  /** Absolute path of the ssh client that passed {@link probeSystemOpenSsh}. */
  sshExecutable?: string;
  /**
   * Run ssh on a local PTY so it can read the terminal size. Used when the
   * process has a TTY. Tests supply a fake.
   */
  spawnLoginPty?: (
    file: string,
    args: string[],
    options: { cwd?: string; env?: NodeJS.ProcessEnv; columns: number; rows: number }
  ) => LoginPtyProcess;
  spawnProcess: typeof spawnProcess;
  createServer: typeof createServer;
  setTimeout: typeof setTimeout;
}

/**
 * Hybrid ML-KEM-768 / X25519 key exchange from OpenSSH 9.9.
 * OpenSSH spells this name; nothing here implements the KEM.
 */
export const MLKEM768X25519_SHA256 = 'mlkem768x25519-sha256';

/**
 * OpenSSH 9.9 (2024-09-19) is the first release that offers
 * `mlkem768x25519-sha256`. 10.0 later made it the default.
 */
export const MIN_OPENSSH_MLKEM_KEX = { major: 9, minor: 9 } as const;

/**
 * `^name` is OpenSSH's marker (since 8.1) for "put these names at the head
 * of the default KexAlgorithms list". The rest of the client's default list
 * stays, so a peer that does not offer the hybrid can still connect.
 */
export const PREFERRED_KEX_ALGORITHMS_OPTION = `KexAlgorithms=^${MLKEM768X25519_SHA256}`;

export async function loadSSH2(): Promise<typeof import('ssh2') | null> {
  try {
    return await import('ssh2');
  } catch {
    return null;
  }
}

/** Message thrown when the local OpenSSH client cannot offer the hybrid KEX. */
export const OPENSSH_MLKEM_KEX_REQUIRED =
  'System OpenSSH does not offer mlkem768x25519-sha256. ' +
  'Install OpenSSH 9.9 or newer, the first release that offers it, ' +
  'and confirm `ssh -Q kex` lists mlkem768x25519-sha256.';

export interface AskpassProgram {
  /** File OpenSSH should execute via SSH_ASKPASS. */
  entryName: string;
  files: Array<{ name: string; contents: string }>;
}

function quoteCmdArg(value: string): string {
  return `"${value.replace(/"/g, '""')}"`;
}

/**
 * Files for an SSH_ASKPASS helper that prints `password` and nothing else.
 * Windows OpenSSH cannot execute a `#!/bin/sh` script, so that platform gets
 * a `.cmd` launcher plus a Node script. The password is not placed on the
 * command line.
 *
 * @param platform - `process.platform` value that selects the helper shape
 * @param password - Sandbox password the helper writes to stdout
 * @param nodePath - Absolute path to the Node executable used on Windows
 * @returns Program entry name and the files to write beside it
 */
export function renderAskpassProgram(
  platform: NodeJS.Platform,
  password: string,
  nodePath: string
): AskpassProgram {
  if (platform === 'win32') {
    return {
      entryName: 'askpass.cmd',
      files: [
        {
          name: 'askpass.js',
          contents: `process.stdout.write(${JSON.stringify(`${password}\n`)});\n`,
        },
        {
          name: 'askpass.cmd',
          contents: `@echo off\r\n${quoteCmdArg(nodePath)} ${quoteCmdArg('%~dp0askpass.js')}\r\n`,
        },
      ],
    };
  }

  const escaped = password.replace(/'/g, `'\"'\"'`);
  return {
    entryName: 'askpass',
    files: [{ name: 'askpass', contents: `#!/bin/sh\nprintf '%s\\n' '${escaped}'\n` }],
  };
}

/**
 * Directories this process created for askpass helpers, keyed by the absolute
 * directory and valued by the temp root recorded at creation. Recursive
 * cleanup is limited to these, even if the process temp directory later changes.
 */
const helperAskpassDirs = new Map<string, string>();

/**
 * Windows commands that lock the askpass helper, and the temp directory used
 * when the helper is created. Tests replace these because a Node ESM export
 * cannot be spied on. Not part of the package entry.
 */
export const askpassCommands = {
  execFileSync: childProcess.execFileSync.bind(childProcess) as typeof childProcess.execFileSync,
  tempDirectory: (): string => tmpdir(),
};

function windowsSystemBinary(name: string): string {
  const root = process.env.SystemRoot?.trim() || 'C:\\Windows';
  if (!/^[A-Za-z]:[\\/]/.test(root)) {
    throw new Error('Could not find Windows system tools to protect the askpass helper');
  }
  return path.win32.join(root, 'System32', name);
}

function currentWindowsUserSid(): string {
  const output = askpassCommands.execFileSync(
    windowsSystemBinary('whoami.exe'),
    ['/user', '/fo', 'csv', '/nh'],
    {
      encoding: 'utf8',
      windowsHide: true,
    }
  );
  const match = String(output).match(/"(S-\d-\d+(?:-\d+)+)"/);
  if (!match) {
    throw new Error('Could not determine the current Windows user for the askpass helper');
  }
  return match[1];
}

/**
 * Remove inherited ACEs and grant only `sid`. A directory grant is inherited
 * by files created inside it. icacls is execFile, not a shell.
 */
function grantCurrentUserOnly(target: string, sid: string, directory: boolean): void {
  const permission = directory ? '(OI)(CI)F' : '(F)';
  askpassCommands.execFileSync(
    windowsSystemBinary('icacls.exe'),
    [target, '/inheritance:r', '/grant:r', `*${sid}:${permission}`],
    { stdio: 'ignore', windowsHide: true }
  );
}

function trackedAskpassDir(dir: string): string | null {
  const resolved = path.resolve(dir);
  const tempRoot = helperAskpassDirs.get(resolved);
  if (!tempRoot) return null;
  if (path.dirname(resolved) !== tempRoot) return null;
  if (!path.basename(resolved).startsWith('ar-askpass-')) return null;
  return resolved;
}

/**
 * Create a temporary SSH_ASKPASS helper that echoes the given password.
 * Returns the program path. Caller must pass it to {@link cleanupAskpassScript}.
 *
 * @param password - Sandbox password the helper writes to stdout
 * @returns Path of the program to assign to SSH_ASKPASS
 */
export function createAskpassScript(password: string): string {
  const tempRoot = path.resolve(askpassCommands.tempDirectory());
  const dir = path.resolve(
    path.join(tempRoot, `ar-askpass-${process.pid}-${Date.now()}-${randomBytes(4).toString('hex')}`)
  );
  fs.mkdirSync(dir, { mode: 0o700 });
  try {
    // mkdir honors umask. chmod makes the directory owner-only even when umask is 0.
    fs.chmodSync(dir, 0o700);
    // chmod does not change a Windows ACL. Lock the directory before any password bytes are written.
    const windowsSid = process.platform === 'win32' ? currentWindowsUserSid() : null;
    if (windowsSid) grantCurrentUserOnly(dir, windowsSid, true);
    const program = renderAskpassProgram(process.platform, password, process.execPath);
    for (const file of program.files) {
      const filePath = path.join(dir, file.name);
      const mode = file.name.endsWith('.js') ? 0o600 : 0o700;
      if (windowsSid) {
        // One exclusive descriptor. Writing the path again after this open is a
        // race, and a path write does not carry the private mode.
        const fd = fs.openSync(filePath, 'wx', 0o600);
        try {
          fs.fchmodSync(fd, mode);
          grantCurrentUserOnly(filePath, windowsSid, false);
          fs.writeSync(fd, file.contents);
        } finally {
          fs.closeSync(fd);
        }
      } else {
        // 'wx' fails if the name already exists, so a replacement cannot receive the password.
        fs.writeFileSync(filePath, file.contents, { mode: 0o600, flag: 'wx' });
        // The Unix helper is executed. The Node script is only read. Neither is group- or world-readable.
        fs.chmodSync(filePath, mode);
      }
    }
    helperAskpassDirs.set(dir, tempRoot);
    return path.join(dir, program.entryName);
  } catch (err) {
    try {
      fs.rmSync(dir, { recursive: true, force: true });
    } catch {
      // The write error is the one callers see. The directory is already gone when this succeeds.
    }
    throw err;
  }
}

/**
 * Remove an askpass helper created by {@link createAskpassScript}.
 * Removal errors are ignored so a completed login is not failed by cleanup.
 * Only a directory this helper created, directly under the temp root recorded
 * at creation, is removed as a tree. Any other path is removed as a single file.
 * A failed tree removal keeps that record so a later call can try again.
 *
 * @param askpassPath - Path returned by {@link createAskpassScript}, or any other path
 * @returns Nothing
 */
export function cleanupAskpassScript(askpassPath: string): void {
  const dir = path.resolve(path.dirname(askpassPath));
  const tracked = trackedAskpassDir(dir);
  if (tracked) {
    try {
      fs.rmSync(tracked, { recursive: true, force: true });
    } catch {
      // Keep the record. A later cleanup can still remove the password file.
      return;
    }
    helperAskpassDirs.delete(tracked);
    return;
  }
  try {
    fs.rmSync(askpassPath, { force: true });
  } catch {
    // Best-effort. A busy file must not fail a login that already finished.
  }
}

/**
 * True when `versionText` is OpenSSH {@link MIN_OPENSSH_MLKEM_KEX} or newer
 * and `kexQueryText` (`ssh -Q kex`) lists {@link MLKEM768X25519_SHA256}.
 * Accepts the portable banner (`OpenSSH_9.9p1`) and the native Windows banner
 * (`OpenSSH_for_Windows_9.9p2`). A newer version string is not enough: a build
 * can omit the algorithm.
 *
 * @param versionText - Combined stdout and stderr from `ssh -V`
 * @param kexQueryText - Output of `ssh -Q kex`
 * @returns Whether this OpenSSH build offers mlkem768x25519-sha256
 */
export function opensshOffersMlkem768x25519(versionText: string, kexQueryText: string): boolean {
  const match = /OpenSSH_(?:for_Windows_)?(\d+)\.(\d+)/.exec(versionText);
  if (!match) return false;
  const major = Number(match[1]);
  const minor = Number(match[2]);
  const versionOffers =
    major > MIN_OPENSSH_MLKEM_KEX.major ||
    (major === MIN_OPENSSH_MLKEM_KEX.major && minor >= MIN_OPENSSH_MLKEM_KEX.minor);
  if (!versionOffers) return false;
  const offered = kexQueryText
    .split(/[\s,]+/)
    .map((token) => token.trim())
    .filter((token) => token.length > 0);
  return offered.includes(MLKEM768X25519_SHA256);
}

interface CapturedSshOutput {
  stdout: string;
  stderr: string;
  /** `null` when the process was killed by a signal or never started. */
  code: number | null;
  error: Error | null;
}

function captureSshOutput(
  spawn: typeof spawnProcess,
  command: string,
  args: string[]
): Promise<CapturedSshOutput> {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (result: CapturedSshOutput) => {
      if (settled) return;
      settled = true;
      resolve(result);
    };

    let stdout = '';
    let stderr = '';
    let child: ReturnType<typeof spawnProcess>;
    try {
      child = spawn(command, args, { stdio: ['ignore', 'pipe', 'pipe'] });
    } catch (err) {
      finish({
        stdout: '',
        stderr: '',
        code: null,
        error: err instanceof Error ? err : new Error(String(err)),
      });
      return;
    }

    const append = (target: 'stdout' | 'stderr', chunk: Buffer | string) => {
      const text = typeof chunk === 'string' ? chunk : chunk.toString('utf8');
      if (target === 'stdout') stdout += text;
      else stderr += text;
    };
    child.stdout?.on('data', (chunk: Buffer | string) => append('stdout', chunk));
    child.stderr?.on('data', (chunk: Buffer | string) => append('stderr', chunk));
    child.on('error', (err) => {
      finish({ stdout, stderr, code: null, error: err });
    });
    child.on('close', (code: number | null) => {
      finish({
        stdout,
        stderr,
        code,
        error: code === 0 ? null : new Error(`ssh exited with code ${code}`),
      });
    });
  });
}

export interface ProbedOpenSsh {
  /** Absolute path of the ssh client that was executed for the probe. */
  executable: string;
  offersMlkem768x25519: boolean;
}

function sshCommandNames(env: NodeJS.ProcessEnv): string[] {
  if (process.platform !== 'win32') return ['ssh'];
  const extensions = (env.PATHEXT || '.COM;.EXE;.BAT;.CMD').split(';').filter((ext) => ext.length > 0);
  return extensions.map((ext) => `ssh${ext}`);
}

/**
 * Find the ssh client `spawn('ssh')` would execute.
 *
 * @param env - Environment whose PATH is searched. Defaults to `process.env`.
 * @returns Absolute path, or null when ssh is not on PATH
 */
export function resolveSshExecutable(env: NodeJS.ProcessEnv = process.env): string | null {
  const pathEnv = env.PATH ?? env.Path ?? '';
  const mode = process.platform === 'win32' ? fs.constants.F_OK : fs.constants.X_OK;
  for (const dir of pathEnv.split(path.delimiter)) {
    // POSIX execvp treats an empty PATH entry as the current directory.
    // Windows CreateProcess does not, so an empty entry stays skipped there.
    const candidateDir = !dir && process.platform !== 'win32' ? '.' : dir;
    if (!candidateDir) continue;
    for (const name of sshCommandNames(env)) {
      const candidate = path.join(candidateDir, name);
      try {
        fs.accessSync(candidate, mode);
        // A directory named ssh is searchable, so X_OK is not enough.
        // stat follows a symlink and accepts one that points at a regular file.
        if (!fs.statSync(candidate).isFile()) continue;
        return path.resolve(candidate);
      } catch {
        // Keep searching PATH.
      }
    }
  }
  return null;
}

/**
 * Probe one ssh executable. `ssh -V` writes to stderr. `ssh -Q kex` writes one
 * algorithm name per line on stdout. The returned path is the client that was
 * executed, so the session can spawn that file instead of searching PATH again.
 *
 * @param spawn - Process spawner. Defaults to `node:child_process` spawn.
 * @param resolveCommand - Resolves the ssh executable. Defaults to a PATH search.
 * @returns The probed client, or null when no ssh executable can be found
 */
export async function probeSystemOpenSsh(
  spawn: typeof spawnProcess = spawnProcess,
  resolveCommand: (env?: NodeJS.ProcessEnv) => string | null = resolveSshExecutable
): Promise<ProbedOpenSsh | null> {
  const executable = resolveCommand();
  if (!executable) return null;
  const version = await captureSshOutput(spawn, executable, ['-V']);
  if (version.code !== 0 || version.error) {
    return { executable, offersMlkem768x25519: false };
  }
  const kex = await captureSshOutput(spawn, executable, ['-Q', 'kex']);
  if (kex.code !== 0 || kex.error) {
    return { executable, offersMlkem768x25519: false };
  }
  return {
    executable,
    offersMlkem768x25519: opensshOffersMlkem768x25519(
      `${version.stderr}\n${version.stdout}`,
      `${kex.stdout}\n${kex.stderr}`
    ),
  };
}

/**
 * Probe the system `ssh` client.
 *
 * @param spawn - Process spawner. Defaults to `node:child_process` spawn.
 * @param resolveCommand - Resolves the ssh executable. Defaults to a PATH search.
 * @returns Whether that executable is OpenSSH 9.9 or newer and `ssh -Q kex` lists the hybrid KEX
 */
export async function systemOpenSshOffersMlkem768x25519(
  spawn: typeof spawnProcess = spawnProcess,
  resolveCommand?: (env?: NodeJS.ProcessEnv) => string | null
): Promise<boolean> {
  const probed = await probeSystemOpenSsh(spawn, resolveCommand);
  return probed?.offersMlkem768x25519 === true;
}

/**
 * Build SSH args common to both auth and connect commands.
 *
 * `mlkem768x25519-sha256` is placed first. The other algorithms stay at
 * OpenSSH's defaults via the `^` prefix. Host-key checking stays disabled
 * (`StrictHostKeyChecking=no`).
 */
export function buildSystemSshArgs(options: {
  host: string;
  port: number;
  username: string;
  localPort?: number;
  remotePort?: number;
}): string[] {
  const args = [
    '-o',
    'StrictHostKeyChecking=no',
    '-o',
    'UserKnownHostsFile=/dev/null',
    '-o',
    'LogLevel=ERROR',
    '-o',
    // Command-line options win over ~/.ssh/config, so a Host entry that
    // enables ForwardAgent cannot hand the local agent to the sandbox.
    'ForwardAgent=no',
    '-o',
    // A running ControlMaster skips key exchange, so KexAlgorithms would not
    // apply. `none` turns multiplexing off for this session only.
    'ControlPath=none',
    '-o',
    PREFERRED_KEX_ALGORITHMS_OPTION,
    '-p',
    String(options.port),
  ];
  if (options.localPort && options.remotePort) {
    // Remote target is the IPv4 loopback, not the hostname `localhost`.
    // Daytona resolves `localhost` to ::1, while the provider CLI binds its
    // OAuth callback on 127.0.0.1 only. The ssh2 path dialed 127.0.0.1 for
    // the same reason; this is the system-ssh equivalent.
    // `localhost:` is the local bind address. Without it, GatewayPorts=yes
    // listens on every interface. The remote target stays 127.0.0.1.
    args.push('-L', `localhost:${options.localPort}:127.0.0.1:${options.remotePort}`);
  }
  return args;
}

export const DEFAULT_SSH_RUNTIME: AuthSshRuntime = {
  fetch: (input: Parameters<typeof fetch>[0], init?: Parameters<typeof fetch>[1]) => fetch(input, init),
  loadSSH2,
  createAskpassScript,
  buildSystemSshArgs,
  systemOpenSshOffersMlkem768x25519: () => systemOpenSshOffersMlkem768x25519(),
  probeSystemOpenSsh: () => probeSystemOpenSsh(),
  spawnLoginPty,
  spawnProcess,
  createServer,
  setTimeout,
};
