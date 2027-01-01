import { randomUUID } from 'node:crypto';
import { withStoreLock } from './store-lock.js';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import fs from 'node:fs';
import fsp from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';

import {
  IDENTITY_ENV_KEYS,
  cloudIdentityEnv,
  cloudIdentityFingerprint,
  clearStoredIdentity,
  identityFilePath,
  identityRevision,
  normalizeCloudIdentity,
  readStoredIdentity,
  readStoredIdentitySync,
  resolveCloudIdentity,
  shouldPersistResolvedCloudIdentity,
  writeStoredIdentity,
  type CloudIdentity,
} from './identity.js';

const IDENTITY: CloudIdentity = {
  userId: 'usr_abc123',
  email: 'will@agentrelay.com',
  name: 'Will',
  organizationId: 'org_xyz789',
  organizationSlug: 'agentworkforce',
  organizationName: 'Agent Workforce',
  organizationRole: 'owner',
  workspaceId: 'ws_123',
  apiUrl: 'https://api.agentrelay.com',
  updatedAt: '2026-07-25T00:00:00.000Z',
};

let dataDir: string;
let env: NodeJS.ProcessEnv;

beforeEach(async () => {
  dataDir = await fsp.mkdtemp(path.join(os.tmpdir(), 'relay-identity-'));
  env = { AGENT_RELAY_DATA_DIR: dataDir };
});

afterEach(async () => {
  await fsp.rm(dataDir, { recursive: true, force: true });
});

describe('normalizeCloudIdentity', () => {
  it('requires a usable userId', () => {
    expect(normalizeCloudIdentity({ email: 'a@b.com' })).toBeNull();
    expect(normalizeCloudIdentity({ userId: '   ' })).toBeNull();
    expect(normalizeCloudIdentity(null)).toBeNull();
    expect(normalizeCloudIdentity('usr_1')).toBeNull();
  });

  it('drops fields carrying control characters rather than truncating them', () => {
    const normalized = normalizeCloudIdentity({
      userId: 'usr_1',
      email: 'evil\r\nX-Inject: bad',
      organizationSlug: 'ok-slug',
      apiUrl: 'https://api.agentrelay.com',
    });

    expect(normalized).toMatchObject({ userId: 'usr_1', organizationSlug: 'ok-slug' });
    expect(normalized?.email).toBeUndefined();
  });

  it('rejects an identity whose userId itself is unsafe', () => {
    expect(normalizeCloudIdentity({ userId: 'usr\n1', apiUrl: 'https://x' })).toBeNull();
  });

  it('caps long values', () => {
    const normalized = normalizeCloudIdentity({
      userId: 'u'.repeat(500),
      apiUrl: 'https://api.agentrelay.com',
    });
    expect(normalized?.userId).toHaveLength(128);
  });
});

describe('identityFilePath', () => {
  it('honors AGENT_RELAY_DATA_DIR', () => {
    expect(identityFilePath(env)).toBe(path.join(dataDir, 'cloud-identity.json'));
  });

  it('falls back to the shared relay data dir', () => {
    expect(identityFilePath({})).toBe(
      path.join(os.homedir(), '.agentworkforce/relay', 'cloud-identity.json')
    );
  });
});

describe('shouldPersistResolvedCloudIdentity', () => {
  const current = {
    delegatedCredentials: false,
    revisionBeforeAuth: 'rev-A',
    revisionAfterAuth: 'rev-A',
    revisionNow: 'rev-A',
    resolvedAccessToken: 'token-A',
    resolvedApiUrl: 'https://cloud.test',
    storedAccessToken: 'token-A',
    storedApiUrl: 'https://cloud.test',
  };

  it('keeps a stable local login', () => {
    expect(shouldPersistResolvedCloudIdentity(current)).toBe(true);
  });

  it('accepts the revision rotated by this command when it had no stored login', () => {
    expect(
      shouldPersistResolvedCloudIdentity({
        ...current,
        loginRevision: 'rev-login',
        revisionBeforeAuth: '',
        revisionAfterAuth: 'rev-login',
        revisionNow: 'rev-login',
        resolvedAccessToken: 'token-B',
        storedAccessToken: 'token-B',
      })
    ).toBe(true);
  });

  it('accepts a command-owned re-login but rejects any subsequent change', () => {
    const retry = { ...current, loginRevision: 'rev-retry', revisionNow: 'rev-retry' };
    expect(shouldPersistResolvedCloudIdentity(retry)).toBe(true);
    expect(shouldPersistResolvedCloudIdentity({ ...retry, revisionNow: 'rev-logout' })).toBe(false);
  });

  it('rejects an old token sampled before another process changes the revision', () => {
    expect(
      shouldPersistResolvedCloudIdentity({
        ...current,
        revisionAfterAuth: 'rev-B',
        revisionNow: 'rev-B',
      })
    ).toBe(false);
  });

  it('rejects a logout between credential selection and the whoami response', () => {
    expect(shouldPersistResolvedCloudIdentity({ ...current, revisionNow: 'rev-B' })).toBe(false);
  });

  it('rejects a delegated credential and a credential file that no longer matches', () => {
    expect(shouldPersistResolvedCloudIdentity({ ...current, delegatedCredentials: true })).toBe(false);
    expect(
      shouldPersistResolvedCloudIdentity({
        ...current,
        storedAccessToken: 'token-B',
      })
    ).toBe(false);
  });
});

describe('writeStoredIdentity / readStoredIdentity', () => {
  it('round-trips an identity with owner-only permissions', async () => {
    await writeStoredIdentity(IDENTITY, env);

    expect(await readStoredIdentity(env)).toEqual(IDENTITY);
    expect(readStoredIdentitySync(env)).toEqual(IDENTITY);

    const mode = fs.statSync(identityFilePath(env)).mode & 0o777;
    expect(mode).toBe(0o600);
  });

  it('removes hints if a concurrent logout rotates the revision during publication', async () => {
    const rotatingEnv = new Proxy(env, {
      set(target, key, value) {
        if (key === IDENTITY_ENV_KEYS.userId) {
          fs.writeFileSync(`${identityFilePath(env)}.generation`, 'rev-logout');
        }
        return Reflect.set(target, key, value);
      },
    });
    await writeStoredIdentity(IDENTITY, rotatingEnv);
    expect(await readStoredIdentity(env)).toBeNull();
    expect(env.AGENT_RELAY_USER_ID).toBeUndefined();
    expect(env.AGENT_RELAY_DISTINCT_ID).toBeUndefined();
  });

  it('leaves no temp file behind', async () => {
    await writeStoredIdentity(IDENTITY, env);
    expect(fs.readdirSync(dataDir).sort()).toEqual(['cloud-identity.json', 'cloud-identity.json.generation']);
  });

  it('refuses to persist an identity with no userId', async () => {
    await writeStoredIdentity({ ...IDENTITY, userId: '' }, env);
    expect(await readStoredIdentity(env)).toBeNull();
  });

  it('returns null for a missing or malformed file', async () => {
    expect(await readStoredIdentity(env)).toBeNull();

    await fsp.writeFile(identityFilePath(env), 'not json');
    expect(await readStoredIdentity(env)).toBeNull();
    expect(readStoredIdentitySync(env)).toBeNull();
  });

  it('invalidates readers even when a slow live owner prevents logout cleanup', async () => {
    await writeStoredIdentity(IDENTITY, env);
    const target = identityFilePath(env);
    const oldRevision = identityRevision(env);
    await withStoreLock(target, async () => {
      // The writer is still alive despite the old timestamp.
      fs.utimesSync(`${target}.lock`, 0, 0);
      const clearing = clearStoredIdentity(env);
      expect(readStoredIdentitySync(env)).toBeNull();
      await clearing;
      expect(fs.existsSync(target)).toBe(true);
      expect(fs.existsSync(`${target}.lock`)).toBe(true);
    });
    expect(identityRevision(env)).not.toBe(oldRevision);
    expect(await readStoredIdentity(env)).toBeNull();
    await writeStoredIdentity(IDENTITY, env, oldRevision);
    expect(readStoredIdentitySync(env)).toBeNull();
  });

  it('does not unlink a replacement identity during delayed cleanup', async () => {
    await writeStoredIdentity(IDENTITY, env);
    const target = identityFilePath(env);
    let clearing!: Promise<void>;
    await withStoreLock(target, async () => {
      clearing = clearStoredIdentity(env);
      fs.writeFileSync(`${target}.generation`, 'new-login');
      fs.writeFileSync(
        target,
        JSON.stringify({ ...IDENTITY, userId: 'usr_B', _analyticsRevision: 'new-login' })
      );
    });
    await clearing;
    expect(readStoredIdentitySync(env)?.userId).toBe('usr_B');
  });

  it('leaves a replacement lock intact when an earlier owner releases', async () => {
    const target = identityFilePath(env);
    const lock = `${target}.lock`;
    await withStoreLock(target, async (assertOwned) => {
      await fsp.rename(lock, `${lock}.old`);
      await fsp.mkdir(path.join(lock, 'replacement'), { recursive: true });
      await expect(assertOwned()).rejects.toThrow('Lost cloud store lock');
    });
    expect(fs.readdirSync(lock)).toEqual(['replacement']);
  });

  it('cannot reclaim a renewed lease using an earlier expiry observation', async () => {
    const target = identityFilePath(env);
    const lock = `${target}.lock`;
    await withStoreLock(target, async (assertOwned) => {
      const old = path.join(lock, fs.readdirSync(lock)[0]);
      fs.utimesSync(old, 0, 0);
      fs.utimesSync(lock, 0, 0);
      const lstat = fsp.lstat.bind(fsp);
      let renewed = false;
      const probe = vi.spyOn(fsp, 'lstat').mockImplementation((async (file) => {
        const snapshot = await lstat(file);
        if (file === old && !renewed) {
          const clock = vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 16 * 60_000);
          try {
            await assertOwned();
            renewed = true;
          } finally {
            clock.mockRestore();
          }
        }
        return snapshot;
      }) as typeof fsp.lstat);
      try {
        await expect(withStoreLock(target, async () => true, { timeoutMs: 100 })).rejects.toThrow(
          'Timed out'
        );
        expect(renewed).toBe(true);
        expect(fs.existsSync(old)).toBe(false);
        await assertOwned();
      } finally {
        probe.mockRestore();
      }
    });
  });

  it('protects a live refresh across a backwards clock correction', async () => {
    const target = identityFilePath(env);
    const lock = `${target}.lock`;
    await withStoreLock(target, async (assertOwned) => {
      const marker = path.join(lock, fs.readdirSync(lock)[0]);
      const future = new Date(Date.now() + 60 * 60_000);
      fs.utimesSync(marker, future, future);
      fs.utimesSync(lock, future, future);
      await expect(withStoreLock(target, async () => true, { timeoutMs: 75 })).rejects.toThrow('Timed out');
      await assertOwned();
      expect(fs.statSync(marker).mtimeMs).toBeLessThanOrEqual(Date.now() + 1000);
    });
  });

  it('recovers an expired lease when an unrelated process reused the PID', async () => {
    const target = identityFilePath(env);
    const lock = `${target}.lock`;
    const marker = path.join(lock, `${process.pid}-${randomUUID()}`);
    fs.mkdirSync(marker, { recursive: true });
    fs.utimesSync(marker, 0, 0);
    fs.utimesSync(lock, 0, 0);
    await withStoreLock(target, async () => true, { timeoutMs: 500 });
    expect(fs.existsSync(lock)).toBe(false);
  });

  it('recovers an abandoned empty lock from a previous client', async () => {
    const target = identityFilePath(env);
    fs.mkdirSync(`${target}.lock`);
    fs.utimesSync(`${target}.lock`, 0, 0);
    await withStoreLock(target, async () => true, { timeoutMs: 500 });
    expect(fs.existsSync(`${target}.lock`)).toBe(false);
  });

  it('clears the stored identity', async () => {
    await writeStoredIdentity(IDENTITY, env);
    await clearStoredIdentity(env);
    expect(await readStoredIdentity(env)).toBeNull();
  });

  it('removes the cached account even if its revision cannot be rotated', async () => {
    const file = identityFilePath(env);
    fs.writeFileSync(file, JSON.stringify(IDENTITY));
    fs.mkdirSync(`${file}.generation`);
    await clearStoredIdentity(env);
    expect(fs.existsSync(file)).toBe(false);
  });

  it('clearing a missing identity is not an error', async () => {
    await expect(clearStoredIdentity(env)).resolves.toBeUndefined();
  });
});

describe('resolveCloudIdentity', () => {
  it('prefers the current local login over inherited correlation hints', async () => {
    await writeStoredIdentity(IDENTITY, env);

    const resolved = resolveCloudIdentity({
      ...env,
      [IDENTITY_ENV_KEYS.userId]: 'usr_from_env',
      [IDENTITY_ENV_KEYS.organizationId]: 'org_from_env',
    });

    expect(resolved?.userId).toBe(IDENTITY.userId);
    expect(resolved?.organizationId).toBe(IDENTITY.organizationId);
  });

  it('falls back to the file when no env identity is published', async () => {
    await writeStoredIdentity(IDENTITY, env);
    expect(resolveCloudIdentity(env)?.userId).toBe(IDENTITY.userId);
  });

  it('does not credit local A when delegated Cloud credentials select B', async () => {
    await writeStoredIdentity(IDENTITY, env);
    expect(resolveCloudIdentity({ ...env, CLOUD_API_ACCESS_TOKEN: 'synthetic-B' })).toBeNull();
  });

  it('returns null when the user is not logged in', () => {
    expect(resolveCloudIdentity(env)).toBeNull();
  });

  it('ignores a malformed env user id instead of trusting it', async () => {
    await writeStoredIdentity(IDENTITY, env);
    const resolved = resolveCloudIdentity({
      ...env,
      [IDENTITY_ENV_KEYS.userId]: 'usr\n1',
    });
    // Falls through to the file rather than propagating an unsafe value.
    expect(resolved?.userId).toBe(IDENTITY.userId);
  });
});

describe('cloudIdentityEnv', () => {
  it('publishes every known field', () => {
    expect(cloudIdentityEnv(IDENTITY)).toEqual({
      AGENT_RELAY_USER_ID: 'usr_abc123',
      AGENT_RELAY_ORG_ID: 'org_xyz789',
      AGENT_RELAY_ORG_SLUG: 'agentworkforce',
      AGENT_RELAY_CLOUD_WORKSPACE_ID: 'ws_123',
    });
  });

  it('omits unset fields and handles no identity', () => {
    expect(cloudIdentityEnv({ userId: 'usr_1', apiUrl: '', updatedAt: '' })).toEqual({
      AGENT_RELAY_USER_ID: 'usr_1',
    });
    expect(cloudIdentityEnv(null)).toEqual({});
  });
});

describe('cloudIdentityFingerprint', () => {
  it('changes when the org changes so identify is re-issued', () => {
    const a = cloudIdentityFingerprint(IDENTITY);
    const b = cloudIdentityFingerprint({ ...IDENTITY, organizationId: 'org_other' });
    expect(a).not.toBe(b);
  });

  it('changes when the email changes', () => {
    expect(cloudIdentityFingerprint(IDENTITY)).not.toBe(
      cloudIdentityFingerprint({ ...IDENTITY, email: 'other@agentrelay.com' })
    );
  });

  it('is stable across unrelated changes so identify is skipped', () => {
    expect(cloudIdentityFingerprint(IDENTITY)).toBe(
      cloudIdentityFingerprint({ ...IDENTITY, updatedAt: '2030-01-01T00:00:00.000Z' })
    );
  });

  it('is undefined without an identity', () => {
    expect(cloudIdentityFingerprint(null)).toBeUndefined();
  });
});
