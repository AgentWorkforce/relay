import { execFileSync } from 'node:child_process';
import { EventEmitter } from 'node:events';
import type { spawn as Spawn } from 'node:child_process';
import fs from 'node:fs';
import { describe, expect, it } from 'vitest';

import {
  MLKEM768X25519_SHA256,
  buildSystemSshArgs,
  cleanupAskpassScript,
  createAskpassScript,
  opensshOffersMlkem768x25519,
  renderAskpassProgram,
  systemOpenSshOffersMlkem768x25519,
} from './ssh-runtime.js';

/**
 * First name in a KexAlgorithms option. OpenSSH's `^` prefix places that
 * name at the head of the default list; `+` and `-` are the other modifiers.
 */
function firstKexAlgorithm(args: readonly string[]): string {
  const option = args.find((arg) => arg.startsWith('KexAlgorithms='));
  expect(option, 'KexAlgorithms argument').toBeDefined();
  const value = option!.slice('KexAlgorithms='.length);
  const names = (
    value.startsWith('^') || value.startsWith('+') || value.startsWith('-') ? value.slice(1) : value
  )
    .split(',')
    .filter((name) => name.length > 0);
  return names[0] ?? '';
}

describe('buildSystemSshArgs', () => {
  it('puts mlkem768x25519-sha256 first in KexAlgorithms', () => {
    const args = buildSystemSshArgs({
      host: 'sandbox.example',
      port: 2222,
      username: 'daytona',
      localPort: 1455,
      remotePort: 1455,
    });

    expect(firstKexAlgorithm(args)).toBe(MLKEM768X25519_SHA256);
    expect(args).toContain(`KexAlgorithms=^${MLKEM768X25519_SHA256}`);
  });

  it('keeps host-key checking disabled and forwards to the IPv4 loopback', () => {
    const args = buildSystemSshArgs({
      host: 'sandbox.example',
      port: 22,
      username: 'daytona',
      localPort: 1455,
      remotePort: 1455,
    });

    expect(args).toContain('StrictHostKeyChecking=no');
    expect(args).toContain('UserKnownHostsFile=/dev/null');
    expect(args).toContain('ForwardAgent=no');
    expect(args.some((arg) => arg.startsWith('HostKeyAlgorithms'))).toBe(false);
    expect(args).toContain('1455:127.0.0.1:1455');
  });
});

describe('opensshOffersMlkem768x25519', () => {
  const withAlgorithm = ['sntrup761x25519-sha512', MLKEM768X25519_SHA256, 'curve25519-sha256'].join('\n');

  it('accepts OpenSSH 9.9 when ssh -Q kex lists the algorithm', () => {
    expect(opensshOffersMlkem768x25519('OpenSSH_9.9p1, OpenSSL 3.4.0 22 Oct 2024', withAlgorithm)).toBe(true);
  });

  it('accepts OpenSSH 10 when ssh -Q kex lists the algorithm', () => {
    expect(opensshOffersMlkem768x25519('OpenSSH_10.0p2', withAlgorithm)).toBe(true);
  });

  it('rejects OpenSSH 9.8 and older, which do not offer the algorithm', () => {
    expect(opensshOffersMlkem768x25519('OpenSSH_9.8p1', withAlgorithm)).toBe(false);
    expect(
      opensshOffersMlkem768x25519(
        'OpenSSH_9.6p1 Ubuntu-3ubuntu13.20, OpenSSL 3.0.13 30 Jan 2024',
        'sntrup761x25519-sha512@openssh.com\ncurve25519-sha256\n'
      )
    ).toBe(false);
  });

  it('rejects a 9.9 build whose kex query omits the algorithm', () => {
    expect(
      opensshOffersMlkem768x25519(
        'OpenSSH_9.9p1',
        'sntrup761x25519-sha512\ncurve25519-sha256\nmlkem768nistp256-sha256\n'
      )
    ).toBe(false);
  });

  it('rejects a version string that is not OpenSSH', () => {
    expect(opensshOffersMlkem768x25519('Dropbear_2024.85', withAlgorithm)).toBe(false);
  });

  it('accepts the native Windows banner when the kex list has the algorithm', () => {
    expect(opensshOffersMlkem768x25519('OpenSSH_for_Windows_9.9p2, LibreSSL 3.8.2', withAlgorithm)).toBe(
      true
    );
  });

  it('rejects a Windows build older than 9.9 before trusting its kex list', () => {
    expect(opensshOffersMlkem768x25519('OpenSSH_for_Windows_9.8p1', withAlgorithm)).toBe(false);
  });
});

function fakeSshSpawn(
  scripts: Record<string, { stdout?: string; stderr?: string; error?: Error; code?: number | null }>
): typeof Spawn {
  return ((command: string, args: readonly string[]) => {
    expect(command).toBe('ssh');
    const script = scripts[args.join(' ')] ?? { error: new Error(`unexpected ssh ${args.join(' ')}`) };
    const child = new EventEmitter();
    const stdout = new EventEmitter();
    const stderr = new EventEmitter();
    Object.assign(child, { stdout, stderr, kill: () => true });
    queueMicrotask(() => {
      if (script.error) {
        child.emit('error', script.error);
        return;
      }
      if (script.stdout) stdout.emit('data', script.stdout);
      if (script.stderr) stderr.emit('data', script.stderr);
      child.emit('close', script.code === undefined ? 0 : script.code);
    });
    return child;
  }) as typeof Spawn;
}

describe('systemOpenSshOffersMlkem768x25519', () => {
  it('reads the version from stderr and the kex list from stdout', async () => {
    const spawn = fakeSshSpawn({
      '-V': { stderr: 'OpenSSH_9.9p1, OpenSSL 3.4.0\n' },
      '-Q kex': { stdout: `sntrup761x25519-sha512\n${MLKEM768X25519_SHA256}\n` },
    });
    await expect(systemOpenSshOffersMlkem768x25519(spawn)).resolves.toBe(true);
  });

  it('returns false when ssh cannot be started', async () => {
    const spawn = fakeSshSpawn({
      '-V': { error: Object.assign(new Error('spawn ssh ENOENT'), { code: 'ENOENT' }) },
    });
    await expect(systemOpenSshOffersMlkem768x25519(spawn)).resolves.toBe(false);
  });

  it('rejects a nonzero version exit before accepting the banner', async () => {
    const spawn = fakeSshSpawn({
      '-V': { stderr: 'OpenSSH_9.9p1\n', code: 1 },
      '-Q kex': { stdout: `${MLKEM768X25519_SHA256}\n` },
    });
    await expect(systemOpenSshOffersMlkem768x25519(spawn)).resolves.toBe(false);
  });

  it('rejects a nonzero kex-query exit before accepting the algorithm list', async () => {
    const spawn = fakeSshSpawn({
      '-V': { stderr: 'OpenSSH_9.9p1\n' },
      '-Q kex': { stdout: `${MLKEM768X25519_SHA256}\n`, code: 2 },
    });
    await expect(systemOpenSshOffersMlkem768x25519(spawn)).resolves.toBe(false);
  });
});

describe('createAskpassScript', () => {
  it('prints a password that contains shell quotes', () => {
    const password = `a'b`;
    const program = createAskpassScript(password);
    try {
      expect(execFileSync(program, { encoding: 'utf8' })).toBe(`${password}\n`);
    } finally {
      cleanupAskpassScript(program);
      expect(fs.existsSync(program)).toBe(false);
    }
  });

  it('gives Windows a cmd launcher that does not put the password on the command line', () => {
    const password = `p&ass% "word`;
    const program = renderAskpassProgram('win32', password, 'C:\\Program Files\\nodejs\\node.exe');
    const cmd = program.files.find((file) => file.name === 'askpass.cmd');
    const js = program.files.find((file) => file.name === 'askpass.js');

    expect(program.entryName).toBe('askpass.cmd');
    expect(cmd?.contents).toContain('"C:\\Program Files\\nodejs\\node.exe"');
    expect(cmd?.contents).toContain('"%~dp0askpass.js"');
    expect(cmd?.contents).not.toContain(password);
    expect(js).toBeDefined();
    expect(execFileSync(process.execPath, ['-e', js!.contents], { encoding: 'utf8' })).toBe(`${password}\n`);
  });
});
