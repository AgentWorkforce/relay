import { execFileSync } from 'node:child_process';
import { EventEmitter } from 'node:events';
import type { spawn as Spawn } from 'node:child_process';
import fs from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { describe, expect, it, vi } from 'vitest';

import {
  MLKEM768X25519_SHA256,
  buildSystemSshArgs,
  cleanupAskpassScript,
  askpassCommands,
  createAskpassScript,
  opensshOffersMlkem768x25519,
  probeSystemOpenSsh,
  renderAskpassProgram,
  resolveSshExecutable,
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
    expect(args).toContain('ControlPath=none');
    expect(args.some((arg) => arg.startsWith('HostKeyAlgorithms'))).toBe(false);
    expect(args).toContain('localhost:1455:127.0.0.1:1455');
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

const useNamedSsh = () => 'ssh';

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
    await expect(systemOpenSshOffersMlkem768x25519(spawn, useNamedSsh)).resolves.toBe(true);
  });

  it('returns false when ssh cannot be started', async () => {
    const spawn = fakeSshSpawn({
      '-V': { error: Object.assign(new Error('spawn ssh ENOENT'), { code: 'ENOENT' }) },
    });
    await expect(systemOpenSshOffersMlkem768x25519(spawn, useNamedSsh)).resolves.toBe(false);
  });

  it('rejects a nonzero version exit before accepting the banner', async () => {
    const spawn = fakeSshSpawn({
      '-V': { stderr: 'OpenSSH_9.9p1\n', code: 1 },
      '-Q kex': { stdout: `${MLKEM768X25519_SHA256}\n` },
    });
    await expect(systemOpenSshOffersMlkem768x25519(spawn, useNamedSsh)).resolves.toBe(false);
  });

  it('rejects a nonzero kex-query exit before accepting the algorithm list', async () => {
    const spawn = fakeSshSpawn({
      '-V': { stderr: 'OpenSSH_9.9p1\n' },
      '-Q kex': { stdout: `${MLKEM768X25519_SHA256}\n`, code: 2 },
    });
    await expect(systemOpenSshOffersMlkem768x25519(spawn, useNamedSsh)).resolves.toBe(false);
  });

  it('returns the ssh executable it probed', async () => {
    const seen: string[] = [];
    const spawn = ((command: string, args: readonly string[]) => {
      seen.push(`${command} ${args.join(' ')}`);
      const child = new EventEmitter();
      const stdout = new EventEmitter();
      const stderr = new EventEmitter();
      Object.assign(child, { stdout, stderr, kill: () => true });
      queueMicrotask(() => {
        if (args[0] === '-V') stderr.emit('data', 'OpenSSH_9.9p1\n');
        if (args[0] === '-Q') stdout.emit('data', `${MLKEM768X25519_SHA256}\n`);
        child.emit('close', 0);
      });
      return child;
    }) as typeof Spawn;

    await expect(probeSystemOpenSsh(spawn, () => '/opt/openssh/bin/ssh')).resolves.toEqual({
      executable: '/opt/openssh/bin/ssh',
      offersMlkem768x25519: true,
    });
    expect(seen).toEqual(['/opt/openssh/bin/ssh -V', '/opt/openssh/bin/ssh -Q kex']);
  });
});

function runAskpass(program: string): string {
  // execFile, not a shell. A Windows .cmd entry would need cmd.exe /c, which
  // would hand the helper path to a shell. Run the Node script instead.
  if (program.endsWith('.cmd')) {
    return execFileSync(process.execPath, [path.join(path.dirname(program), 'askpass.js')], {
      encoding: 'utf8',
    });
  }
  return execFileSync(program, { encoding: 'utf8' });
}

describe('createAskpassScript', () => {
  it('prints a password that contains shell quotes', () => {
    const password = `a'b`;
    const program = createAskpassScript(password);
    try {
      if (process.platform === 'win32') {
        const acl = execFileSync('icacls.exe', [program], { encoding: 'utf8', windowsHide: true });
        expect(acl).not.toMatch(/Everyone|Authenticated Users|BUILTIN\\Users/i);
      } else {
        expect(fs.statSync(program).mode & 0o077).toBe(0);
        expect(fs.statSync(path.dirname(program)).mode & 0o077).toBe(0);
      }
      expect(runAskpass(program)).toBe(`${password}\n`);
    } finally {
      try {
        cleanupAskpassScript(program);
      } catch {
        // Cleanup is best-effort for the caller too.
      }
      expect(fs.existsSync(program)).toBe(false);
    }
  });

  it('keeps the password out of the Windows launcher and prints it from the node script', () => {
    const password = `p&ass% "word`;
    const program = renderAskpassProgram('win32', password, process.execPath);
    const dir = fs.mkdtempSync(path.join(tmpdir(), 'ar-askpass-win-'));
    try {
      for (const file of program.files) {
        fs.writeFileSync(path.join(dir, file.name), file.contents, { mode: 0o700 });
      }
      const entry = path.join(dir, program.entryName);
      const launcher = fs.readFileSync(entry, 'utf8');
      expect(entry.endsWith('askpass.cmd')).toBe(true);
      expect(launcher).not.toContain(password);
      expect(launcher).toContain('"%~dp0askpass.js"');
      expect(launcher).toContain(`"${process.execPath.replace(/"/g, '""')}"`);
      expect(execFileSync(process.execPath, [path.join(dir, 'askpass.js')], { encoding: 'utf8' })).toBe(
        `${password}\n`
      );
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it('gives the Windows helper an owner-only ACL before the password is written', () => {
    const descriptor = Object.getOwnPropertyDescriptor(process, 'platform');
    const events: string[] = [];
    const exec = vi.spyOn(askpassCommands, 'execFileSync').mockImplementation((file, args) => {
      const argv = [String(file), ...((args as readonly string[] | undefined) ?? [])];
      expect(argv.join(' ')).not.toContain('secret-password');
      if (String(file).endsWith('whoami.exe')) {
        events.push('whoami');
        return '"DESKTOP\\user","S-1-5-21-1-1001"\n';
      }
      expect(String(file).endsWith('icacls.exe')).toBe(true);
      expect(argv).toContain('/inheritance:r');
      expect(argv).toContain('/grant:r');
      const grant = argv[argv.length - 1];
      events.push(`icacls ${grant}`);
      return '';
    });
    const pathWrite = vi.spyOn(fs, 'writeFileSync');
    const originalWrite = fs.writeSync.bind(fs);
    const write = vi.spyOn(fs, 'writeSync').mockImplementation((fd, data, position, encoding) => {
      events.push('write');
      return originalWrite(fd, data, position, encoding);
    });
    let program: string | undefined;
    try {
      Object.defineProperty(process, 'platform', { ...descriptor, value: 'win32' });
      program = createAskpassScript('secret-password');
      expect(events[0]).toBe('whoami');
      expect(events[1]).toBe('icacls *S-1-5-21-1-1001:(OI)(CI)F');
      expect(events).toContain('icacls *S-1-5-21-1-1001:(F)');
      const jsGrant = events.indexOf('icacls *S-1-5-21-1-1001:(F)');
      const jsWrite = events.indexOf('write');
      expect(jsGrant).toBeGreaterThan(events.indexOf('icacls *S-1-5-21-1-1001:(OI)(CI)F'));
      expect(jsWrite).toBeGreaterThan(jsGrant);
      expect(String(write.mock.calls[0]?.[1])).toContain('secret-password');
      expect(pathWrite).not.toHaveBeenCalled();
    } finally {
      exec.mockRestore();
      pathWrite.mockRestore();
      write.mockRestore();
      if (descriptor) Object.defineProperty(process, 'platform', descriptor);
      if (program) cleanupAskpassScript(program);
    }
  });

  it('removes the helper directory when a file write fails', () => {
    const before = new Set(fs.readdirSync(tmpdir()).filter((name) => name.startsWith('ar-askpass-')));
    const write = vi.spyOn(fs, 'writeFileSync').mockImplementation(() => {
      throw new Error('disk full');
    });
    const writeFd = vi.spyOn(fs, 'writeSync').mockImplementation(() => {
      throw new Error('disk full');
    });
    try {
      expect(() => createAskpassScript('secret-password')).toThrow(/disk full/);
    } finally {
      write.mockRestore();
      writeFd.mockRestore();
    }
    const leftover = fs
      .readdirSync(tmpdir())
      .filter((name) => name.startsWith('ar-askpass-') && !before.has(name));
    expect(leftover).toEqual([]);
  });

  it('does not recursively remove an unrelated ar-askpass directory', () => {
    const dir = path.join(tmpdir(), `ar-askpass-unrelated-${process.pid}-${Date.now()}`);
    fs.mkdirSync(dir, { mode: 0o700 });
    fs.chmodSync(dir, 0o700);
    fs.writeFileSync(path.join(dir, 'keep.txt'), 'keep', { mode: 0o600, flag: 'wx' });
    fs.writeFileSync(path.join(dir, 'askpass'), 'not-ours', { mode: 0o600, flag: 'wx' });
    try {
      expect(() => cleanupAskpassScript(path.join(dir, 'askpass'))).not.toThrow();
      expect(fs.existsSync(dir)).toBe(true);
      expect(fs.readFileSync(path.join(dir, 'keep.txt'), 'utf8')).toBe('keep');
      expect(fs.existsSync(path.join(dir, 'askpass'))).toBe(false);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it('ignores a removal error and deletes the password file on a later cleanup', () => {
    const program = createAskpassScript('pw');
    const dir = path.dirname(program);
    const remove = vi.spyOn(fs, 'rmSync').mockImplementation(() => {
      throw new Error('busy');
    });
    try {
      expect(() => cleanupAskpassScript(program)).not.toThrow();
      expect(fs.existsSync(dir)).toBe(true);
    } finally {
      remove.mockRestore();
    }
    cleanupAskpassScript(program);
    expect(fs.existsSync(dir)).toBe(false);
  });

  it('removes the helper from the temp directory recorded at creation', () => {
    const program = createAskpassScript('pw');
    const dir = path.dirname(program);
    const previous = askpassCommands.tempDirectory;
    askpassCommands.tempDirectory = () => path.join(tmpdir(), 'moved-temp-root');
    try {
      cleanupAskpassScript(program);
      expect(fs.existsSync(dir)).toBe(false);
    } finally {
      askpassCommands.tempDirectory = previous;
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe('resolveSshExecutable', () => {
  it('skips a directory named ssh and keeps a symlink to an executable', () => {
    if (process.platform === 'win32') return;
    const root = fs.mkdtempSync(path.join(tmpdir(), 'ar-ssh-path-'));
    const directory = path.join(root, 'dir');
    const real = path.join(root, 'real');
    const link = path.join(root, 'link');
    try {
      fs.mkdirSync(directory);
      fs.mkdirSync(path.join(directory, 'ssh'));
      fs.mkdirSync(real);
      fs.writeFileSync(path.join(real, 'ssh'), '#!/bin/sh\n', { mode: 0o755 });
      fs.mkdirSync(link);
      fs.symlinkSync(path.join(real, 'ssh'), path.join(link, 'ssh'));
      expect(resolveSshExecutable({ PATH: `${directory}${path.delimiter}${link}` })).toBe(
        path.resolve(path.join(link, 'ssh'))
      );
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  it('treats an empty POSIX PATH entry as the current directory', () => {
    if (process.platform === 'win32') return;
    const cwd = fs.mkdtempSync(path.join(tmpdir(), 'ar-ssh-cwd-'));
    const later = fs.mkdtempSync(path.join(tmpdir(), 'ar-ssh-later-'));
    const previous = process.cwd();
    try {
      fs.writeFileSync(path.join(cwd, 'ssh'), '#!/bin/sh\n');
      fs.chmodSync(path.join(cwd, 'ssh'), 0o755);
      fs.writeFileSync(path.join(later, 'ssh'), '#!/bin/sh\n');
      fs.chmodSync(path.join(later, 'ssh'), 0o755);
      process.chdir(cwd);
      expect(resolveSshExecutable({ PATH: `${path.delimiter}${later}` })).toBe(
        path.resolve(process.cwd(), 'ssh')
      );
    } finally {
      process.chdir(previous);
      fs.rmSync(cwd, { recursive: true, force: true });
      fs.rmSync(later, { recursive: true, force: true });
    }
  });
});
