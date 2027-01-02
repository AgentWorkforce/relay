import fs from 'node:fs';
import { spawn } from 'node:child_process';
import os from 'node:os';
import path from 'node:path';
import ts from 'typescript';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import * as windowsCredentialDirectory from './credential-directory-windows.js';

import {
  type RelaycastCredential,
  claimPreparation,
  readWorkspaceStore,
  readRelaycastCredential,
  relaycastCredentialRef,
  relaycastCredentialStorePath,
  resolveActiveWorkspaceKey,
  setActiveWorkspace,
  setWorkspaceKey,
  workspaceStorePath,
  writeRelaycastCredential,
} from './workspace-store.js';

let dir: string;
const original = process.env.AGENT_RELAY_HOME;

beforeEach(() => {
  // The Windows ACL validator deliberately rejects the runner's shared temp
  // directory. Real credentials live below the user's profile, so exercise
  // the concurrent-writer path at that same boundary on Windows.
  const parent = process.platform === 'win32' ? os.homedir() : os.tmpdir();
  dir = fs.mkdtempSync(path.join(parent, 'relay-ws-'));
  process.env.AGENT_RELAY_HOME = dir;
});

afterEach(() => {
  if (original === undefined) delete process.env.AGENT_RELAY_HOME;
  else process.env.AGENT_RELAY_HOME = original;
  fs.rmSync(dir, { recursive: true, force: true });
});

describe('workspace store', () => {
  it('stores keys, sets the first as active, and resolves the active key', () => {
    setWorkspaceKey('ops', 'rk_ops');
    expect(resolveActiveWorkspaceKey()).toBe('rk_ops');

    setWorkspaceKey('support', 'rk_support');
    expect(readWorkspaceStore().active).toBe('ops');

    setActiveWorkspace('support');
    expect(resolveActiveWorkspaceKey()).toBe('rk_support');
    expect(readWorkspaceStore().previous).toBe('ops');
  });

  it('records only genuine active-workspace changes', () => {
    setWorkspaceKey('ops', 'rk_ops');
    setActiveWorkspace('ops');
    expect(readWorkspaceStore().previous).toBeUndefined();

    setWorkspaceKey('support', 'rk_support');
    setActiveWorkspace('support');
    expect(readWorkspaceStore()).toMatchObject({ active: 'support', previous: 'ops' });

    setActiveWorkspace('support');
    expect(readWorkspaceStore()).toMatchObject({ active: 'support', previous: 'ops' });
  });

  it('throws when switching to an unknown workspace', () => {
    expect(() => setActiveWorkspace('nope')).toThrow(/Unknown workspace/);
  });

  it('writes the store with owner-only permissions', () => {
    setWorkspaceKey('ops', 'rk_ops');
    const mode = fs.statSync(workspaceStorePath()).mode & 0o777;
    expect(mode).toBe(0o600);
  });

  it.skipIf(process.platform === 'win32')(
    'rejects a credential parent that is group or world writable',
    () => {
      const originalMode = fs.statSync(dir).mode & 0o777;
      try {
        fs.chmodSync(dir, 0o777);
        expect(() =>
          writeRelaycastCredential('must-reject-insecure-parent', {
            workspaceId: 'rw_insecure_parent',
            route: 'canonical',
            baseUrl: 'https://relay.example',
            apiKey: 'rk_live_insecure_parent',
          })
        ).toThrow(/without group or other write permissions/);
      } finally {
        fs.chmodSync(dir, originalMode);
      }
    }
  );

  it.skipIf(process.platform === 'win32')('rejects a symlinked credential parent', () => {
    const target = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-ws-parent-target-'));
    const linkContainer = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-ws-parent-link-'));
    const link = path.join(linkContainer, 'home');
    fs.symlinkSync(target, link, 'dir');
    const previousHome = process.env.AGENT_RELAY_HOME;
    process.env.AGENT_RELAY_HOME = link;
    try {
      expect(() =>
        writeRelaycastCredential('must-reject-symlink-parent', {
          workspaceId: 'rw_symlink_parent',
          route: 'canonical',
          baseUrl: 'https://relay.example',
          apiKey: 'rk_live_symlink_parent',
        })
      ).toThrow(/without group or other write permissions/);
    } finally {
      if (previousHome === undefined) delete process.env.AGENT_RELAY_HOME;
      else process.env.AGENT_RELAY_HOME = previousHome;
      fs.rmSync(linkContainer, { recursive: true, force: true });
      fs.rmSync(target, { recursive: true, force: true });
    }
  });

  it.skipIf(process.platform === 'win32')(
    'rejects a writable ancestor above an otherwise private credential directory',
    () => {
      const shared = path.join(dir, 'shared');
      const privateDirectory = path.join(shared, 'private');
      fs.mkdirSync(privateDirectory, { recursive: true, mode: 0o700 });
      fs.chmodSync(shared, 0o777);
      try {
        expect(() =>
          writeRelaycastCredential(
            'unsafe-ancestor',
            {
              workspaceId: 'rw_private',
              route: 'canonical',
              baseUrl: 'https://relay.example',
              apiKey: 'rk_live_private',
            },
            { AGENT_RELAY_HOME: privateDirectory }
          )
        ).toThrow('unsafe ancestor');
        expect(fs.existsSync(path.join(privateDirectory, 'relaycast-credentials.json'))).toBe(false);
      } finally {
        fs.chmodSync(shared, 0o700);
      }
    }
  );

  it('starts the credential lock budget after slow Windows ACL validation', () => {
    const platform = process.platform;
    let now = Date.now();
    const clock = vi.spyOn(Date, 'now').mockImplementation(() => now);
    const acl = vi
      .spyOn(windowsCredentialDirectory, 'assertWindowsCredentialDirectory')
      .mockImplementation(() => {
        now += 11_000;
      });
    Object.defineProperty(process, 'platform', { configurable: true, value: 'win32' });
    try {
      writeRelaycastCredential('slow-private-acl', {
        workspaceId: 'rw_slow_private',
        route: 'canonical',
        baseUrl: 'https://relay.example',
        apiKey: 'test-credential',
      });
      expect(acl).toHaveBeenCalledOnce();
      expect(readRelaycastCredential('slow-private-acl')?.workspaceId).toBe('rw_slow_private');
      expect(fs.existsSync(`${relaycastCredentialStorePath()}.lock`)).toBe(false);
    } finally {
      Object.defineProperty(process, 'platform', { configurable: true, value: platform });
      acl.mockRestore();
      clock.mockRestore();
    }
  });

  it('still bounds lock contention after slow Windows ACL validation', () => {
    const platform = process.platform;
    const lock = `${relaycastCredentialStorePath()}.lock`;
    const ownerPath = path.join(lock, 'live-owner');
    fs.mkdirSync(lock, { mode: 0o700 });
    const owner = JSON.stringify({ version: 1, pid: process.pid, token: 'live-owner' });
    fs.writeFileSync(ownerPath, owner, { mode: 0o600 });
    let now = Date.now();
    const clock = vi.spyOn(Date, 'now').mockImplementation(() => {
      const result = now;
      now += 1_000;
      return result;
    });
    const acl = vi
      .spyOn(windowsCredentialDirectory, 'assertWindowsCredentialDirectory')
      .mockImplementation(() => {
        now += 11_000;
      });
    Object.defineProperty(process, 'platform', { configurable: true, value: 'win32' });
    try {
      expect(() =>
        writeRelaycastCredential('contended-after-acl', {
          workspaceId: 'rw_contended',
          route: 'canonical',
          baseUrl: 'https://relay.example',
          apiKey: 'test-credential',
        })
      ).toThrow('Timed out waiting for the Relaycast credential store lock.');
      expect(acl).toHaveBeenCalledOnce();
      expect(fs.readFileSync(ownerPath, 'utf8')).toBe(owner);
      expect(fs.existsSync(relaycastCredentialStorePath())).toBe(false);
    } finally {
      Object.defineProperty(process, 'platform', { configurable: true, value: platform });
      acl.mockRestore();
      clock.mockRestore();
    }
  });

  it('stores route credentials outside the project with a scoped reference', () => {
    const ref = relaycastCredentialRef(
      '/checkout/.agentworkforce/relay',
      'rw_abc',
      'agent37-isolated',
      'https://agent37-cast.agentrelay.com'
    );
    writeRelaycastCredential(ref, {
      workspaceId: 'rw_abc',
      route: 'agent37-isolated',
      baseUrl: 'https://agent37-cast.agentrelay.com',
      apiKey: 'rk_live_route',
    });
    expect(readRelaycastCredential(ref)).toMatchObject({ workspaceId: 'rw_abc', apiKey: 'rk_live_route' });
    expect(fs.statSync(relaycastCredentialStorePath()).mode & 0o777).toBe(0o600);
  });

  it(
    'preserves concurrent credential writes and never exposes a partial JSON read',
    async () => {
      writeRelaycastCredential('sentinel', {
        workspaceId: 'rw_sentinel',
        route: 'canonical',
        baseUrl: 'https://relay.example',
        apiKey: 'rk_live_sentinel',
      });
      const source = fs.readFileSync(new URL('./workspace-store.ts', import.meta.url), 'utf8');
      fs.writeFileSync(path.join(dir, 'package.json'), JSON.stringify({ type: 'module' }));
      // The parent write above validates the real directory ACL once. This
      // fixture isolates the file-lock protocol: otherwise each of the ten
      // child processes starts PowerShell for every write and the test measures
      // process-start contention instead of credential-store atomicity.
      fs.writeFileSync(
        path.join(dir, 'credential-directory-windows.js'),
        'export function assertWindowsCredentialDirectory() {}\n'
      );
      const worker = path.join(dir, 'workspace-store-worker.mjs');
      fs.writeFileSync(
        worker,
        `${
          ts.transpileModule(source, {
            compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ES2022 },
          }).outputText
        }\n${[
          'const mode = process.argv[2];',
          'const id = process.argv[3] ?? "reader";',
          'if (mode === "reader") {',
          '  for (let index = 0; index < 500; index += 1) {',
          '    if (!readRelaycastCredential("sentinel")) process.exit(3);',
          '  }',
          '  process.exit(0);',
          '}',
          'for (let index = 0; index < 12; index += 1) {',
          '  writeRelaycastCredential(`${id}-${index}`, { workspaceId: `${id}-${index}`, route: "canonical", baseUrl: "https://relay.example", apiKey: `rk_live_${id}_${index}` });',
          '}',
          'process.exit(0);',
        ].join('\n')}`,
        { mode: 0o600 }
      );

      const run = (mode: 'reader' | 'writer', id: string): Promise<void> =>
        new Promise((resolve, reject) => {
          const child = spawn(process.execPath, [worker, mode, id], {
            env: {
              AGENT_RELAY_HOME: dir,
              NODE_ENV: 'test',
              ...(process.env.SystemRoot ? { SystemRoot: process.env.SystemRoot } : {}),
            },
            stdio: ['ignore', 'ignore', 'pipe'],
          });
          let stderr = '';
          child.stderr.on('data', (chunk: Buffer) => {
            stderr += chunk.toString();
          });
          child.once('error', reject);
          child.once('exit', (code) => {
            if (code === 0) resolve();
            else reject(new Error(`credential ${mode} worker ${id} exited ${code}: ${stderr}`));
          });
        });

      const results = await Promise.allSettled([
        ...Array.from({ length: 8 }, (_, index) => run('writer', `writer-${index}`)),
        run('reader', 'reader-a'),
        run('reader', 'reader-b'),
      ]);
      const failed = results.find((result): result is PromiseRejectedResult => result.status === 'rejected');
      if (failed) throw failed.reason;

      const stored = JSON.parse(fs.readFileSync(relaycastCredentialStorePath(), 'utf8')) as {
        credentials: Record<string, RelaycastCredential>;
      };
      expect(Object.keys(stored.credentials)).toHaveLength(1 + 8 * 12);
      expect(stored.credentials.sentinel.apiKey).toBe('rk_live_sentinel');
      expect(readRelaycastCredential('writer-7-11')?.apiKey).toBe('rk_live_writer-7_11');
    },
    process.platform === 'win32' ? 120_000 : 30_000
  );

  it('reclaims a stale credential lock left by an exited writer', () => {
    const lock = `${relaycastCredentialStorePath()}.lock`;
    const token = 'dead-owner-token';
    fs.mkdirSync(lock, { recursive: true, mode: 0o700 });
    fs.writeFileSync(path.join(lock, token), JSON.stringify({ version: 1, pid: 999_999_999, token }), {
      mode: 0o600,
      flag: 'wx',
    });
    const staleAt = new Date(Date.now() - 60_000);
    fs.utimesSync(lock, staleAt, staleAt);

    writeRelaycastCredential('after-stale-lock', {
      workspaceId: 'rw_after_stale',
      route: 'canonical',
      baseUrl: 'https://relay.example',
      apiKey: 'rk_live_after_stale',
    });

    expect(readRelaycastCredential('after-stale-lock')?.apiKey).toBe('rk_live_after_stale');
    expect(fs.existsSync(lock)).toBe(false);
  });

  it('refuses to inspect or clean a stale credential lock symlink', () => {
    const lock = `${relaycastCredentialStorePath()}.lock`;
    const outside = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-lock-target-'));
    try {
      const sentinel = path.join(outside, 'keep.txt');
      fs.writeFileSync(sentinel, 'keep');
      fs.symlinkSync(outside, lock, 'dir');
      const staleAt = new Date(Date.now() - 60_000);
      fs.lutimesSync(lock, staleAt, staleAt);

      expect(() =>
        writeRelaycastCredential('must-fail-closed', {
          workspaceId: 'rw_must_fail_closed',
          route: 'canonical',
          baseUrl: 'https://relay.example',
          apiKey: 'rk_live_must_fail_closed',
        })
      ).toThrow(/real directory/);
      expect(fs.readFileSync(sentinel, 'utf8')).toBe('keep');
    } finally {
      fs.rmSync(outside, { recursive: true, force: true });
    }
  });

  it('scopes route references to the selected endpoint', () => {
    expect(
      relaycastCredentialRef(
        '/checkout/.agentworkforce/relay',
        'rw_abc',
        'agent37-isolated',
        'https://one.example'
      )
    ).not.toBe(
      relaycastCredentialRef(
        '/checkout/.agentworkforce/relay',
        'rw_abc',
        'agent37-isolated',
        'https://two.example'
      )
    );
  });

  it.skipIf(process.platform === 'win32')(
    'uses the same credential reference through a symlinked project alias',
    () => {
      const checkout = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-project-target-'));
      const aliasRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-project-alias-'));
      const alias = path.join(aliasRoot, 'checkout');
      fs.symlinkSync(checkout, alias, 'dir');
      try {
        const canonicalDataDir = path.join(checkout, '.agentworkforce', 'relay');
        const aliasedDataDir = path.join(alias, '.agentworkforce', 'relay');
        expect(
          relaycastCredentialRef(canonicalDataDir, 'rw_alias', 'canonical', 'https://relay.example')
        ).toBe(relaycastCredentialRef(aliasedDataDir, 'rw_alias', 'canonical', 'https://relay.example'));
      } finally {
        fs.rmSync(aliasRoot, { recursive: true, force: true });
        fs.rmSync(checkout, { recursive: true, force: true });
      }
    }
  );

  it.runIf(process.platform === 'win32')(
    'uses the same credential reference across Windows path casing aliases',
    () => {
      const projectDataDir = path.join(dir, 'ProjectCase', '.agentworkforce', 'relay');
      const caseAliasDataDir = path.join(dir, 'PROJECTCASE', '.agentworkforce', 'relay');
      expect(fs.existsSync(projectDataDir)).toBe(false);
      expect(relaycastCredentialRef(projectDataDir, 'rw_case', 'canonical', 'https://relay.example')).toBe(
        relaycastCredentialRef(caseAliasDataDir, 'rw_case', 'canonical', 'https://relay.example')
      );
    }
  );

  it('rejects reserved object-property workspace names', () => {
    expect(() => setWorkspaceKey('__proto__', 'rk_bad')).toThrow(/Invalid workspace name/);
    expect(({} as Record<string, unknown>).polluted).toBeUndefined();
  });
});

describe('sandbox preparation records', () => {
  // Windows uses a PowerShell process query for each start marker. Allow time for
  // those native queries on slower CI runners.
  it('recovers a pending ID when its PID has been recycled', () => {
    const original = 'sbx_123e4567-e89b-42d3-a456-426614174000';
    const key = 'b'.repeat(64);
    claimPreparation(key, 'workspace', original, false);
    const file = path.join(dir, fs.readdirSync(dir)[0]);
    const record = JSON.parse(fs.readFileSync(file, 'utf8'));
    expect(record.ownerStart).toBeTruthy();
    fs.writeFileSync(file, JSON.stringify({ ...record, ownerStart: 'earlier-process' }));
    const resumed = claimPreparation(key, 'workspace', original, true);
    expect(resumed).toMatchObject({ sandboxId: original, resume: true });
    resumed?.release(true);
    expect(fs.readdirSync(dir)).toEqual([]);
  }, 30_000);

  it('compares the process start marker even when a PID liveness probe receives EPERM', () => {
    const original = 'sbx_123e4567-e89b-42d3-a456-426614174000';
    const key = 'c'.repeat(64);
    claimPreparation(key, 'workspace', original, false);
    const file = path.join(dir, fs.readdirSync(dir)[0]);
    const record = JSON.parse(fs.readFileSync(file, 'utf8'));
    expect(record.ownerStart).toBeTruthy();
    const permissionDenied = () => {
      throw Object.assign(new Error('operation not permitted'), { code: 'EPERM' });
    };
    const kill = vi.spyOn(process, 'kill');
    try {
      // A different process now owns the saved PID. Recover the original ID.
      fs.writeFileSync(file, JSON.stringify({ ...record, ownerStart: 'earlier-process' }));
      kill.mockImplementationOnce(permissionDenied);
      const resumed = claimPreparation(key, 'workspace', original, true);
      expect(resumed).toMatchObject({ sandboxId: original, resume: true });

      // Do not steal the claim if its live owner still has the same identity.
      kill.mockImplementationOnce(permissionDenied);
      expect(() => claimPreparation(key, 'workspace', original, true)).toThrow('still running');
      expect(JSON.parse(fs.readFileSync(file, 'utf8'))).toEqual(record);

      // A malformed marker cannot establish that the saved owner has exited.
      const malformed = { ...record, ownerStart: 123 };
      fs.writeFileSync(file, JSON.stringify(malformed));
      kill.mockImplementationOnce(permissionDenied);
      expect(() => claimPreparation(key, 'workspace', original, true)).toThrow('still running');

      expect(JSON.parse(fs.readFileSync(file, 'utf8'))).toEqual(malformed);

      // Nor when the original identity is unknown.
      fs.writeFileSync(file, JSON.stringify({ ...record, ownerStart: undefined }));
      kill.mockImplementationOnce(permissionDenied);
      expect(() => claimPreparation(key, 'workspace', original, true)).toThrow('still running');

      resumed?.release(true);
      expect(fs.readdirSync(dir)).toEqual([]);
    } finally {
      kill.mockRestore();
    }
  }, 30_000);

  it('excludes concurrent runs, recovers a dead owner and leaves unrelated explicit IDs alone', () => {
    const original = 'sbx_123e4567-e89b-42d3-a456-426614174000';
    const next = 'sbx_223e4567-e89b-42d3-a456-426614174000';
    const key = 'a'.repeat(64);
    const claim = (id: string, explicit = false) => claimPreparation(key, 'workspace', id, explicit);
    expect(claim(original)).toMatchObject({ sandboxId: original, resume: false });
    expect(() => claim(next)).toThrow('still running');
    expect(claim(next, true)).toBeUndefined();

    // A killed process never ran its finally block.
    const kill = vi.spyOn(process, 'kill').mockImplementationOnce(() => {
      throw Object.assign(new Error('no such process'), { code: 'ESRCH' });
    });
    try {
      const resumed = claim(next);
      expect(kill).toHaveBeenCalledWith(process.pid, 0);
      expect(resumed).toMatchObject({ sandboxId: original, resume: true });
      resumed?.release(false);
    } finally {
      kill.mockRestore();
    }
    const explicit = claim(original, true);
    expect(explicit?.resume).toBe(true);
    explicit?.release(true);
    expect(fs.readdirSync(dir)).toEqual([]);
  });
});
