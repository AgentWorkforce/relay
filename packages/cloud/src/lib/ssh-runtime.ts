import fs from 'node:fs';
import path from 'node:path';
import { tmpdir } from 'node:os';
import { spawn as spawnProcess } from 'node:child_process';
import { createServer } from 'node:net';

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

/**
 * Create a temporary SSH_ASKPASS helper script that echoes the given password.
 * Returns the script path. Caller must clean up.
 */
export function createAskpassScript(password: string): string {
  const askpassPath = path.join(tmpdir(), `ar-askpass-${process.pid}-${Date.now()}`);
  const escaped = password.replace(/'/g, "'\"'\"'");
  fs.writeFileSync(askpassPath, `#!/bin/sh\nprintf '%s\\n' '${escaped}'\n`, { mode: 0o700 });
  return askpassPath;
}

/**
 * True when `versionText` is OpenSSH {@link MIN_OPENSSH_MLKEM_KEX} or newer
 * and `kexQueryText` (`ssh -Q kex`) lists {@link MLKEM768X25519_SHA256}.
 * A newer version string is not enough: a build can omit the algorithm.
 */
export function opensshOffersMlkem768x25519(versionText: string, kexQueryText: string): boolean {
  const match = /OpenSSH_(\d+)\.(\d+)/.exec(versionText);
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
  error: Error | null;
}

function captureSshOutput(spawn: typeof spawnProcess, args: string[]): Promise<CapturedSshOutput> {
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
      child = spawn('ssh', args, { stdio: ['ignore', 'pipe', 'pipe'] });
    } catch (err) {
      finish({
        stdout: '',
        stderr: '',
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
      finish({ stdout, stderr, error: err });
    });
    child.on('close', () => {
      finish({ stdout, stderr, error: null });
    });
  });
}

/**
 * Probe the system `ssh` client. `ssh -V` writes to stderr. `ssh -Q kex`
 * writes one algorithm name per line on stdout.
 */
export async function systemOpenSshOffersMlkem768x25519(
  spawn: typeof spawnProcess = spawnProcess
): Promise<boolean> {
  const version = await captureSshOutput(spawn, ['-V']);
  if (version.error) return false;
  const kex = await captureSshOutput(spawn, ['-Q', 'kex']);
  if (kex.error) return false;
  return opensshOffersMlkem768x25519(`${version.stderr}\n${version.stdout}`, `${kex.stdout}\n${kex.stderr}`);
}

/**
 * Build SSH args common to both auth and connect commands.
 *
 * `mlkem768x25519-sha256` is placed first. The other algorithms stay at
 * OpenSSH's defaults via the `^` prefix. Host-key checking is intentionally
 * unchanged (`StrictHostKeyChecking=no`).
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
    PREFERRED_KEX_ALGORITHMS_OPTION,
    '-p',
    String(options.port),
  ];
  if (options.localPort && options.remotePort) {
    // Remote target is the IPv4 loopback, not the hostname `localhost`.
    // Daytona resolves `localhost` to ::1, while the provider CLI binds its
    // OAuth callback on 127.0.0.1 only. The ssh2 path dialed 127.0.0.1 for
    // the same reason; this is the system-ssh equivalent.
    args.push('-L', `${options.localPort}:127.0.0.1:${options.remotePort}`);
  }
  return args;
}

export const DEFAULT_SSH_RUNTIME: AuthSshRuntime = {
  fetch: (input: Parameters<typeof fetch>[0], init?: Parameters<typeof fetch>[1]) => fetch(input, init),
  loadSSH2,
  createAskpassScript,
  buildSystemSshArgs,
  systemOpenSshOffersMlkem768x25519: () => systemOpenSshOffersMlkem768x25519(),
  spawnProcess,
  createServer,
  setTimeout,
};
