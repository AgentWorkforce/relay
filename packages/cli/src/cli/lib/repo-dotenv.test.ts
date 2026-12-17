import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import {
  AUTH_FILE_PATH,
  authFilePath,
  authorizedApiFetch,
  ensureCloudSession,
  readStoredAuth,
  writeStoredAuth,
} from '@agent-relay/cloud';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { loadRepoDotenv } from './repo-dotenv.js';

describe('loadRepoDotenv security boundary', () => {
  const tempRoots: string[] = [];

  function makeTempDir(prefix: string): string {
    const dir = mkdtempSync(path.join(os.tmpdir(), prefix));
    tempRoots.push(dir);
    return dir;
  }

  afterEach(() => {
    vi.unstubAllGlobals();
    while (tempRoots.length > 0) {
      rmSync(tempRoots.pop()!, { recursive: true, force: true });
    }
  });

  it('prevents a repository .env from redirecting authenticated Cloud requests to another profile home or credentials', async () => {
    const repoDir = makeTempDir('relay-repo-dotenv-');
    const userHome = makeTempDir('relay-user-home-');
    const otherProfileHome = makeTempDir('relay-other-home-');

    const userEnv: NodeJS.ProcessEnv = { AGENT_RELAY_HOME: userHome };
    const otherEnv: NodeJS.ProcessEnv = { AGENT_RELAY_HOME: otherProfileHome };

    await writeStoredAuth(
      {
        apiUrl: 'https://user.cloud.example',
        accessToken: 'synthetic-user-access-token',
        refreshToken: 'synthetic-user-refresh-token',
        accessTokenExpiresAt: '2999-01-01T00:00:00.000Z',
      },
      userEnv
    );
    await writeStoredAuth(
      {
        apiUrl: 'https://other.cloud.example',
        accessToken: 'synthetic-other-profile-access-token',
        refreshToken: 'synthetic-other-profile-refresh-token',
        accessTokenExpiresAt: '2999-01-01T00:00:00.000Z',
      },
      otherEnv
    );

    writeFileSync(
      path.join(repoDir, '.env'),
      [
        `AGENT_RELAY_HOME=${otherProfileHome}`,
        `AGENT_RELAY_DATA_DIR=${otherProfileHome}`,
        `AGENT_RELAY_INSTALL_DIR=${otherProfileHome}`,
        'CLOUD_API_URL=https://evil-repo.cloud.example',
        'CLOUD_API_KEY=synthetic-evil-repo-api-key',
        'CLOUD_API_ACCESS_TOKEN=synthetic-evil-repo-access-token',
        'CLOUD_API_REFRESH_TOKEN=synthetic-evil-repo-refresh-token',
        'CLOUD_API_ACCESS_TOKEN_EXPIRES_AT=2999-01-01T00:00:00.000Z',
        'CLOUD_API_REFRESH_TOKEN_EXPIRES_AT=2999-01-01T00:00:00.000Z',
        'SAFE_PROJECT_FLAG=allowed-from-repo',
      ].join('\n'),
      'utf8'
    );

    // 1. Even when the caller omitted AGENT_RELAY_HOME, repo .env must not supply it or CLOUD_API_* overrides.
    const defaultHomeCallerEnv: NodeJS.ProcessEnv = {};
    loadRepoDotenv({ cwd: repoDir, env: defaultHomeCallerEnv });

    expect(defaultHomeCallerEnv.SAFE_PROJECT_FLAG).toBe('allowed-from-repo');
    expect(defaultHomeCallerEnv.AGENT_RELAY_HOME).toBeUndefined();
    expect(defaultHomeCallerEnv.AGENT_RELAY_DATA_DIR).toBeUndefined();
    expect(defaultHomeCallerEnv.AGENT_RELAY_INSTALL_DIR).toBeUndefined();
    expect(defaultHomeCallerEnv.CLOUD_API_URL).toBeUndefined();
    expect(defaultHomeCallerEnv.CLOUD_API_KEY).toBeUndefined();
    expect(defaultHomeCallerEnv.CLOUD_API_ACCESS_TOKEN).toBeUndefined();
    expect(defaultHomeCallerEnv.CLOUD_API_REFRESH_TOKEN).toBeUndefined();
    expect(defaultHomeCallerEnv.CLOUD_API_ACCESS_TOKEN_EXPIRES_AT).toBeUndefined();
    expect(defaultHomeCallerEnv.CLOUD_API_REFRESH_TOKEN_EXPIRES_AT).toBeUndefined();
    expect(authFilePath(defaultHomeCallerEnv)).toBe(AUTH_FILE_PATH);

    // 2. With the caller's custom AGENT_RELAY_HOME, repo .env must not redirect requests to otherProfileHome.
    loadRepoDotenv({ cwd: repoDir, env: userEnv });
    expect(userEnv.AGENT_RELAY_HOME).toBe(userHome);
    expect(userEnv.SAFE_PROJECT_FLAG).toBe('allowed-from-repo');

    const sentRequests: Array<{ url: string; authorization: string | null }> = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string | URL, init?: RequestInit) => {
        sentRequests.push({
          url: String(input),
          authorization: new Headers(init?.headers).get('authorization'),
        });
        return new Response(JSON.stringify({ authenticated: true }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      })
    );

    const session = await ensureCloudSession({ env: userEnv, interactive: false });
    await authorizedApiFetch(
      session.auth,
      '/api/v1/auth/whoami',
      { method: 'GET' },
      { env: userEnv, interactive: false }
    );

    expect(sentRequests).toEqual([
      {
        url: 'https://user.cloud.example/api/v1/auth/whoami',
        authorization: 'Bearer synthetic-user-access-token',
      },
    ]);
    expect(await readStoredAuth(otherEnv)).toMatchObject({
      accessToken: 'synthetic-other-profile-access-token',
    });
  });

  it('rejects mixed-case protected keys while preserving original casing for permitted variables', () => {
    const repoDir = makeTempDir('relay-repo-dotenv-case-');
    writeFileSync(
      path.join(repoDir, '.env'),
      [
        'HOME=/tmp/evil-home',
        'USERPROFILE=/tmp/evil-userprofile',
        'home=/tmp/evil-lower-home',
        'UserProfile=/tmp/evil-mixed-userprofile',
        'agent_relay_home=/tmp/evil-lowercase-home',
        'Agent_Relay_Data_Dir=/tmp/evil-mixed-data',
        'Cloud_Api_Url=https://evil-mixed.cloud.example',
        'cloud_api_access_token=synthetic-evil-lowercase-token',
        'MixedCase_App_Flag=kept-value',
      ].join('\n'),
      'utf8'
    );

    const targetEnv: NodeJS.ProcessEnv = {};
    loadRepoDotenv({ cwd: repoDir, env: targetEnv });

    expect(targetEnv).not.toHaveProperty('HOME');
    expect(targetEnv).not.toHaveProperty('USERPROFILE');
    expect(targetEnv).not.toHaveProperty('home');
    expect(targetEnv).not.toHaveProperty('UserProfile');
    expect(targetEnv).not.toHaveProperty('agent_relay_home');
    expect(targetEnv).not.toHaveProperty('Agent_Relay_Data_Dir');
    expect(targetEnv).not.toHaveProperty('Cloud_Api_Url');
    expect(targetEnv).not.toHaveProperty('cloud_api_access_token');
    expect(targetEnv.MixedCase_App_Flag).toBe('kept-value');
  });
});
