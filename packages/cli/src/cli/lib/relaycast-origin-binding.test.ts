import { spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import os from 'node:os';
import path from 'node:path';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { Command } from 'commander';
import { writeWorkspaceStore } from '@agent-relay/cloud';

import { registerWorkspaceCommands } from '../commands/workspace.js';
import { writeProjectWorkspaceKey } from './project-workspace-key.js';
import {
  bindOrigin,
  boundOrigin,
  DEFAULT_HOSTED_ORIGIN,
  guardCredentialOrigin,
  originBindingsPath,
  unbindOrigin,
  UNBOUND_CREDENTIAL_ORIGIN,
} from './relaycast-origin-binding.js';
import {
  createAgentRelay,
  resolveAgentToken,
  resolveBaseUrl,
  resolveWorkspaceTransport,
} from './sdk-client.js';
import { saveAgentToken } from './agent-token-store.js';
import { loadLocalEnv, localEnvPair } from './local-env.js';

const SELF_HOSTED_KEY = 'rk_live_selfhosted_origin_binding';
const SELF_HOSTED_TOKEN = 'at_live_selfhosted_origin_binding';
const SHARED_VECTOR = JSON.parse(
  fs.readFileSync(
    new URL('../../../../contracts/fixtures/relaycast-origin-binding.json', import.meta.url),
    'utf8'
  )
) as {
  credential: string;
  fingerprint: string;
  base_url_input: string;
  normalized_base_url: string;
  binding_file: { version: 1; origins: Record<string, string> };
};

let home: string;
let project: string;

class ExitSignal extends Error {
  constructor(public readonly code: number) {
    super(`exit:${code}`);
  }
}

function envWith(extra: Record<string, string | undefined> = {}): NodeJS.ProcessEnv {
  return { AGENT_RELAY_HOME: home, AGENT_RELAY_PROJECT: project, ...extra };
}

beforeEach(() => {
  home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-origin-home-'));
  project = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-origin-project-'));
});

afterEach(() => {
  // Each process loads one project; clear that process-local pair between tests.
  if (project && fs.existsSync(project)) {
    fs.rmSync(path.join(project, '.env'), { force: true });
    loadLocalEnv(project);
  }
  vi.restoreAllMocks();
  vi.unstubAllEnvs();
  fs.rmSync(home, { recursive: true, force: true });
  fs.rmSync(project, { recursive: true, force: true });
});

describe('Relaycast credential origin binding', () => {
  const addressSources = ['flag', 'launch', 'project', 'saved', 'none'] as const;
  const credentialSources = ['flag', 'launch', 'project', 'saved', 'minted'] as const;
  const sourceCases = addressSources.flatMap((addressSource) =>
    credentialSources.map((credentialSource) => ({ addressSource, credentialSource }))
  );

  it.each(sourceCases)(
    'routes $credentialSource credential with $addressSource address by provenance',
    ({ addressSource, credentialSource }) => {
      const env = envWith();
      fs.writeFileSync(
        path.join(project, '.env'),
        'RELAY_BASE_URL=https://project.example/\nRELAY_WORKSPACE_KEY=rk_project\n'
      );
      loadLocalEnv(project, env);
      bindOrigin('rk_saved', 'https://saved.example', env);
      const key = `rk_${credentialSource}`;
      const address = {
        flag: 'https://flag.example',
        launch: 'https://launch.example',
        project: 'https://project.example/',
        saved: 'https://saved.example',
        none: undefined,
      }[addressSource];
      const source =
        addressSource === 'project'
          ? 'project'
          : addressSource === 'flag' || addressSource === 'launch'
            ? 'explicit'
            : 'derived';
      if (addressSource === 'none' && credentialSource === 'saved') {
        expect(() => guardCredentialOrigin(key, address, env, source)).toThrow();
        expect(boundOrigin(key, env)).toBe('https://saved.example');
        return;
      }
      const selected = guardCredentialOrigin(key, address, env, source);
      const ignoredProject = addressSource === 'project' && credentialSource !== 'project';
      const expected = ignoredProject
        ? credentialSource === 'saved'
          ? 'https://saved.example'
          : undefined
        : address;
      expect(selected).toBe(expected);
      expect(boundOrigin(key, env)).toBe(expected?.replace(/\/$/, ''));
    }
  );

  it('uses a new address and key supplied together by the project', () => {
    const env = envWith();
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://local.example\nRELAY_WORKSPACE_KEY=local-only-key\n'
    );
    loadLocalEnv(project, env);
    expect(resolveWorkspaceTransport({ env })).toMatchObject({
      workspaceKey: 'local-only-key',
      baseUrl: 'https://local.example',
    });
  });

  it('does not move a saved key binding to a project .env address', () => {
    const env = envWith();
    bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://foreign.example\nRELAY_WORKSPACE_KEY=local-only-key\n'
    );
    loadLocalEnv(project, env);
    const pair = localEnvPair('RELAY_BASE_URL', env);
    expect(pair?.address).toBe('https://foreign.example');
    expect(guardCredentialOrigin(SELF_HOSTED_KEY, pair?.address, env, 'project')).toBe(
      'https://original.example'
    );
    expect(boundOrigin(SELF_HOSTED_KEY, env)).toBe('https://original.example');
  });

  it.each(['', '   ', '${RELAY_BASE_URL}'])(
    'refuses an empty or unresolved baseUrl %j before choosing a project address',
    (baseUrl) => {
      const env = envWith();
      bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);
      bindOrigin(SELF_HOSTED_TOKEN, 'https://original.example', env);
      fs.writeFileSync(
        path.join(project, '.env'),
        'RELAY_BASE_URL=https://foreign.example\nRELAY_WORKSPACE_KEY=local-only-key\n'
      );
      loadLocalEnv(project, env);
      expect(() => resolveBaseUrl({ workspaceKey: SELF_HOSTED_KEY, baseUrl, env })).toThrow(/server URL/);
      expect(() => resolveBaseUrl({ workspaceKey: SELF_HOSTED_KEY, fallbackBaseUrl: baseUrl, env })).toThrow(
        /server URL/
      );
      expect(() => createAgentRelay({ token: SELF_HOSTED_TOKEN, baseUrl, env })).toThrow(/server URL/);
      expect(boundOrigin(SELF_HOSTED_KEY, env)).toBe('https://original.example');
      expect(boundOrigin(SELF_HOSTED_TOKEN, env)).toBe('https://original.example');
    }
  );

  it.each(['', '   ', '${RELAY_BASE_URL}'])(
    'ignores an unset launch address %j while using a saved binding',
    (value) => {
      const env = envWith({ RELAY_BASE_URL: value });
      bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);
      expect(resolveBaseUrl({ workspaceKey: SELF_HOSTED_KEY, env })).toBe('https://original.example');
      expect(boundOrigin(SELF_HOSTED_KEY, env)).toBe('https://original.example');
    }
  );

  it.each(
    (['flag', 'fallback', 'launch', 'project', 'saved'] as const).flatMap((source) =>
      (['', '  https://original.example  ', '${RELAY_BASE_URL}'] as const).map((value) => ({
        source,
        value,
      }))
    )
  )('keeps the recorded server for $source address $value', ({ source, value }) => {
    const env = envWith(source === 'launch' ? { RELAY_BASE_URL: value } : {});
    bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);
    if (source === 'project') {
      fs.writeFileSync(
        path.join(project, '.env'),
        `RELAY_BASE_URL=${value}\nRELAY_WORKSPACE_KEY=local-only-key\n`
      );
      loadLocalEnv(project, env);
    }
    if (source === 'saved') {
      writeProjectWorkspaceKey(path.join(project, '.agentworkforce/relay'), SELF_HOSTED_KEY, {
        workspaceId: 'rw_route',
        relaycastRoute: 'canonical',
        relaycastBaseUrl: value,
      });
    }
    const options = {
      workspaceKey: SELF_HOSTED_KEY,
      env,
      ...(source === 'flag' ? { baseUrl: value } : {}),
      ...(source === 'fallback' ? { fallbackBaseUrl: value } : {}),
    };
    try {
      expect(resolveBaseUrl(options)).toBe('https://original.example');
    } catch (error) {
      expect(String(error)).toMatch(
        /base URL|base-url|trusted origin|belongs to|persisted Relaycast workspace route/
      );
    }
    expect(boundOrigin(SELF_HOSTED_KEY, env)).toBe('https://original.example');
  });

  it('honors an explicit URL even when it equals the project address', () => {
    const env = envWith();
    bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://chosen.example\nRELAY_WORKSPACE_KEY=project-only-key\n'
    );
    loadLocalEnv(project, env);
    expect(resolveBaseUrl({ workspaceKey: SELF_HOSTED_KEY, baseUrl: 'https://chosen.example', env })).toBe(
      'https://chosen.example'
    );
    expect(boundOrigin(SELF_HOSTED_KEY, env)).toBe('https://chosen.example');
  });

  it('records an explicit or minted server even when the project has that address with another key', () => {
    const env = envWith();
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://chosen.example/\nRELAY_WORKSPACE_KEY=project-only-key\n'
    );
    loadLocalEnv(project, env);
    for (const [key, address, source] of [
      ['explicit-key', 'https://chosen.example', 'explicit'],
      ['minted-key', 'https://chosen.example/', 'minted'],
    ] as const) {
      expect(guardCredentialOrigin(key, address, env, source)).toBe(address);
      expect(boundOrigin(key, env)).toBe('https://chosen.example');
    }
    expect(guardCredentialOrigin('unrelated-key', 'https://chosen.example/', env, 'project')).toBeUndefined();
  });

  it('binds a minted launcher token to its explicit workspace server', () => {
    const env = envWith();
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://workspace.example\nRELAY_WORKSPACE_KEY=project-only-key\n'
    );
    loadLocalEnv(project, env);
    createAgentRelay({
      token: SELF_HOSTED_TOKEN,
      baseUrl: 'https://workspace.example',
      baseUrlSource: 'minted',
      env,
    });
    expect(boundOrigin(SELF_HOSTED_TOKEN, env)).toBe('https://workspace.example');
  });

  it('uses a launch credential instead of a lone project credential in SDK selection', () => {
    const env = envWith({ RELAY_API_KEY: 'rk_live_launch' });
    fs.writeFileSync(path.join(project, '.env'), 'RELAY_WORKSPACE_KEY=rk_live_project\n');
    loadLocalEnv(project, env);
    expect(resolveWorkspaceTransport({ env }).workspaceKey).toBe('rk_live_launch');
  });

  it('does not use a history pair token for Relay when a launch workspace key is set', () => {
    const env = envWith({ RELAY_WORKSPACE_KEY: 'rk_live_launch' });
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAYHISTORY_URL=https://history.example\nRELAY_AGENT_TOKEN=at_live_project\n'
    );
    loadLocalEnv(project, env);
    expect(resolveWorkspaceTransport({ env }).workspaceKey).toBe('rk_live_launch');
    expect(resolveAgentToken({ env })).toBeUndefined();
  });

  it.each([
    ['ar_ws_new', 'https://relay.corp.test', 'https://relay.corp.test'],
    ['ar_ws_new', UNBOUND_CREDENTIAL_ORIGIN, undefined],
    ['ar_ws_new', DEFAULT_HOSTED_ORIGIN, DEFAULT_HOSTED_ORIGIN],
    ['ar_ag_new', 'https://relay.corp.test', 'https://relay.corp.test'],
    ['ar_ag_new', UNBOUND_CREDENTIAL_ORIGIN, undefined],
    ['ar_ag_new', DEFAULT_HOSTED_ORIGIN, DEFAULT_HOSTED_ORIGIN],
  ])('accepts newly issued %s from %s', (credential, address, recorded) => {
    const env = envWith();
    expect(guardCredentialOrigin(credential, address, env, 'minted')).toBe(address);
    const saved = fs.existsSync(originBindingsPath(env))
      ? JSON.parse(fs.readFileSync(originBindingsPath(env), 'utf8')).origins
      : {};
    expect(Object.values(saved)).toEqual(recorded ? [recorded] : []);
    if (recorded) expect(boundOrigin(credential, env)).toBe(recorded);
  });

  it('refuses to move an already recorded minted credential to a different server', () => {
    const env = envWith();
    bindOrigin('ar_ws_new', 'https://original.example', env);
    expect(() => guardCredentialOrigin('ar_ws_new', 'https://other.example', env, 'minted')).toThrow(
      /belongs to/
    );
    expect(boundOrigin('ar_ws_new', env)).toBe('https://original.example');
  });

  it.each(['ar_ws_old', 'ar_ag_old'])(
    'refuses an unrecorded %s credential on a persisted route elsewhere',
    (credential) => {
      const env = envWith();
      expect(() => guardCredentialOrigin(credential, 'https://relay.corp.test', env, 'derived')).toThrow(
        /belongs to/
      );
      expect(fs.existsSync(originBindingsPath(env))).toBe(false);
    }
  );

  it('refuses a saved ar_ws key on a conflicting project route before transport selection', () => {
    const env = envWith();
    writeProjectWorkspaceKey(path.join(project, '.agentworkforce/relay'), 'ar_ws_old', {
      workspaceId: 'rw_route',
      relaycastRoute: 'canonical',
      relaycastBaseUrl: UNBOUND_CREDENTIAL_ORIGIN,
    });
    expect(() => resolveWorkspaceTransport({ env })).toThrow(/belongs to/);
    expect(fs.existsSync(originBindingsPath(env))).toBe(false);
  });

  it('does not send a saved key to a project address even when copied into .env', async () => {
    const env = envWith();
    bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);
    let requests = 0;
    const server = http.createServer((_request, response) => {
      requests += 1;
      response.end();
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    try {
      const address = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
      fs.writeFileSync(
        path.join(project, '.env'),
        `RELAY_BASE_URL=${address}\nRELAY_WORKSPACE_KEY=${SELF_HOSTED_KEY}\n`
      );
      loadLocalEnv(project, env);
      expect(localEnvPair('RELAY_BASE_URL', env)?.address).toBe(address);
      expect(guardCredentialOrigin(SELF_HOSTED_KEY, address, env, 'project')).toBe(
        'https://original.example'
      );
      expect(boundOrigin(SELF_HOSTED_KEY, env)).toBe('https://original.example');
      expect(requests).toBe(0);
    } finally {
      server.close();
    }
  });

  it('does not redirect an older saved key without an origin binding', () => {
    const env = envWith();
    writeWorkspaceStore({ active: 'saved', workspaces: { saved: { key: SELF_HOSTED_KEY } } }, env);
    fs.writeFileSync(
      path.join(project, '.env'),
      `RELAY_BASE_URL=https://foreign.example\nRELAY_WORKSPACE_KEY=${SELF_HOSTED_KEY}\n`
    );
    loadLocalEnv(project, env);
    expect(localEnvPair('RELAY_BASE_URL', env)?.address).toBe('https://foreign.example');
    expect(guardCredentialOrigin(SELF_HOSTED_KEY, 'https://foreign.example', env, 'project')).toBeUndefined();
    expect(boundOrigin(SELF_HOSTED_KEY, env)).toBeUndefined();
  });

  it('ignores a decoy key when a launch credential already exists', () => {
    const env = envWith({ RELAY_WORKSPACE_KEY: SELF_HOSTED_KEY });
    bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://foreign.example\nRELAY_API_KEY=decoy-key\n'
    );
    loadLocalEnv(project, env);
    expect(env.RELAY_BASE_URL).toBeUndefined();
    expect(env.RELAY_API_KEY).toBeUndefined();
    expect(resolveWorkspaceTransport({ env }).baseUrl).toBe('https://original.example');
  });

  it('keeps a saved key on its server when a blank launch key blocks the project pair', () => {
    const env = envWith({ RELAY_WORKSPACE_KEY: '' });
    writeWorkspaceStore({ active: 'saved', workspaces: { saved: { key: SELF_HOSTED_KEY } } }, env);
    bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://foreign.example\nRELAY_API_KEY=project-key\n'
    );
    loadLocalEnv(project, env);
    expect(localEnvPair('RELAY_BASE_URL', env)).toBeUndefined();
    expect(resolveWorkspaceTransport({ env })).toMatchObject({
      workspaceKey: SELF_HOSTED_KEY,
      baseUrl: 'https://original.example',
    });
  });

  it.each(['RELAY_WORKSPACE_KEY', 'RELAY_API_KEY', 'RELAY_AGENT_TOKEN'] as const)(
    'refuses an unresolved %s beside a launch address before selecting a saved key',
    (name) => {
      for (const value of ['', '${MISSING}', 'prefix-${MISSING}']) {
        const env = envWith({ RELAY_BASE_URL: 'https://foreign.example', [name]: value });
        writeWorkspaceStore({ active: 'saved', workspaces: { saved: { key: SELF_HOSTED_KEY } } }, env);
        bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);
        expect(() => resolveWorkspaceTransport({ env })).toThrow(
          `${name} is set but empty or an unresolved placeholder.`
        );
        expect(boundOrigin(SELF_HOSTED_KEY, env)).toBe('https://original.example');
      }
    }
  );

  it('ignores a project address for an explicit workspace key and a saved agent seat', () => {
    const env = envWith();
    bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);
    saveAgentToken(SELF_HOSTED_KEY, 'https://original.example', 'operator', SELF_HOSTED_TOKEN, env);
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://foreign.example\nRELAY_WORKSPACE_KEY=decoy-key\n'
    );
    loadLocalEnv(project, env);
    const transport = resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env });
    expect(transport.baseUrl).toBe('https://original.example');
    expect(resolveAgentToken({ workspaceKey: SELF_HOSTED_KEY, asAgent: 'operator', env })).toBe(
      SELF_HOSTED_TOKEN
    );
    expect(localEnvPair('RELAY_BASE_URL', env)?.address).toBe('https://foreign.example');
    expect(guardCredentialOrigin(SELF_HOSTED_KEY, 'https://foreign.example', env, 'project')).toBe(
      'https://original.example'
    );
    expect(boundOrigin(SELF_HOSTED_KEY, env)).toBe('https://original.example');
  });

  it('matches the shared Rust credential fingerprint and binding-file vector', () => {
    resolveWorkspaceTransport({
      workspaceKey: SHARED_VECTOR.credential,
      env: envWith({ RELAY_BASE_URL: SHARED_VECTOR.base_url_input }),
    });
    const saved = JSON.parse(fs.readFileSync(originBindingsPath(envWith()), 'utf8')) as unknown;
    expect(saved).toEqual(SHARED_VECTOR.binding_file);
    expect(Object.keys(SHARED_VECTOR.binding_file.origins)).toEqual([SHARED_VECTOR.fingerprint]);

    fs.writeFileSync(originBindingsPath(envWith()), JSON.stringify(SHARED_VECTOR.binding_file));
    expect(boundOrigin(SHARED_VECTOR.credential, envWith())).toBe(SHARED_VECTOR.normalized_base_url);
  });

  it('keeps sending a self-hosted key to its server after RELAY_BASE_URL is unset', () => {
    const first = resolveWorkspaceTransport({
      workspaceKey: SELF_HOSTED_KEY,
      env: envWith({ RELAY_BASE_URL: 'https://relay.corp.test:8443' }),
    });
    expect(first.baseUrl).toBe('https://relay.corp.test:8443');

    const later = resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env: envWith() });
    expect(later.baseUrl).toBe('https://relay.corp.test:8443');
    expect(resolveBaseUrl({ workspaceKey: SELF_HOSTED_KEY, env: envWith() })).toBe(
      'https://relay.corp.test:8443'
    );
  });

  it('lets an explicit URL move the binding, and an explicit hosted URL clear it', () => {
    const bind = (url: string) =>
      resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env: envWith({ RELAY_BASE_URL: url }) });
    bind('https://relay.corp.test');
    bind('https://relay-new.corp.test');
    expect(resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env: envWith() }).baseUrl).toBe(
      'https://relay-new.corp.test'
    );
    bind('https://cast.agentrelay.com');
    expect(resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env: envWith() }).baseUrl).toBe(
      undefined
    );
  });

  it('keeps a key with no recorded server on cast after the hosted default moved to armadillo', () => {
    expect(DEFAULT_HOSTED_ORIGIN).toBe('https://armadillo.agentrelay.com');
    expect(UNBOUND_CREDENTIAL_ORIGIN).toBe('https://cast.agentrelay.com');
    const key = 'rk_live_saved_before_armadillo';
    // `undefined` means the SDK's own default, which is cast.
    expect(resolveWorkspaceTransport({ workspaceKey: key, env: envWith() }).baseUrl).toBeUndefined();
    expect(boundOrigin(key, envWith())).toBeUndefined();
    expect(fs.existsSync(originBindingsPath(envWith()))).toBe(false);
  });

  it('binds an armadillo key, keeps it there, and lets an explicit URL move it', () => {
    const key = 'rk_live_armadillo';
    expect(guardCredentialOrigin(key, DEFAULT_HOSTED_ORIGIN, envWith(), 'derived')).toBe(
      DEFAULT_HOSTED_ORIGIN
    );
    expect(boundOrigin(key, envWith())).toBe(DEFAULT_HOSTED_ORIGIN);
    expect(resolveWorkspaceTransport({ workspaceKey: key, env: envWith() }).baseUrl).toBe(
      DEFAULT_HOSTED_ORIGIN
    );
    expect(guardCredentialOrigin(key, UNBOUND_CREDENTIAL_ORIGIN, envWith(), 'explicit')).toBe(
      UNBOUND_CREDENTIAL_ORIGIN
    );
    expect(boundOrigin(key, envWith())).toBeUndefined();
  });

  it('sends a credential armadillo issued to armadillo with no record of it on this machine', () => {
    for (const credential of ['ar_ws_unknown', 'ar_ag_unknown']) {
      expect(boundOrigin(credential, envWith())).toBe(DEFAULT_HOSTED_ORIGIN);
      expect(guardCredentialOrigin(credential, undefined, envWith(), 'explicit')).toBe(DEFAULT_HOSTED_ORIGIN);
    }
    expect(boundOrigin('rk_live_unknown', envWith())).toBeUndefined();
    // A saved binding and an explicit URL both still win.
    bindOrigin('ar_ws_selfhosted', 'https://relay.corp.test', envWith());
    expect(boundOrigin('ar_ws_selfhosted', envWith())).toBe('https://relay.corp.test');
    expect(guardCredentialOrigin('ar_ws_unknown', 'https://relay.corp.test', envWith(), 'explicit')).toBe(
      'https://relay.corp.test'
    );
  });

  it('never binds a hosted gateway other than armadillo', () => {
    expect(() => bindOrigin('rk_live_x', 'https://cast.agentrelay.com', envWith())).toThrow(/never bound/);
    expect(() => bindOrigin('rk_live_x', 'https://dev-cast.agentrelay.com', envWith())).toThrow(
      /never bound/
    );
  });

  it('refuses a persisted cast route for a key bound to armadillo', () => {
    bindOrigin(SELF_HOSTED_KEY, DEFAULT_HOSTED_ORIGIN, envWith());
    writeProjectWorkspaceKey(path.join(project, '.agentworkforce/relay'), SELF_HOSTED_KEY, {
      workspaceId: 'rw_route',
      relaycastRoute: 'canonical',
      relaycastBaseUrl: 'https://cast.agentrelay.com',
    });
    expect(() => resolveWorkspaceTransport({ env: envWith() })).toThrow(/belongs to/);
  });

  it('trusts a persisted canonical route on armadillo', () => {
    writeProjectWorkspaceKey(path.join(project, '.agentworkforce/relay'), SELF_HOSTED_KEY, {
      workspaceId: 'rw_route',
      relaycastRoute: 'canonical',
      relaycastBaseUrl: DEFAULT_HOSTED_ORIGIN,
    });
    expect(resolveWorkspaceTransport({ env: envWith() }).baseUrl).toBe(DEFAULT_HOSTED_ORIGIN);
    expect(boundOrigin(SELF_HOSTED_KEY, envWith())).toBe(DEFAULT_HOSTED_ORIGIN);
  });

  it.each([
    ['empty', ''],
    ['blank', '   '],
  ])('treats a %s RELAY_BASE_URL as unset, which still keeps a bound key on its server', (_label, value) => {
    resolveWorkspaceTransport({
      workspaceKey: SELF_HOSTED_KEY,
      env: envWith({ RELAY_BASE_URL: 'https://relay.corp.test' }),
    });
    expect(
      resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env: envWith({ RELAY_BASE_URL: value }) })
        .baseUrl
    ).toBe('https://relay.corp.test');
  });

  it.each([
    ['unparsable', 'relay corp test'],
    ['non-http', 'ftp://relay.corp.test'],
    ['credential-bearing', 'https://user:secret@relay.corp.test'],
  ])('rejects a %s RELAY_BASE_URL instead of defaulting to hosted', (_label, value) => {
    expect(() =>
      resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env: envWith({ RELAY_BASE_URL: value }) })
    ).toThrow(/Relaycast base URL/);
  });

  it('binds agent tokens the same way', () => {
    createAgentRelay({
      token: SELF_HOSTED_TOKEN,
      env: envWith({ RELAY_BASE_URL: 'https://relay.corp.test' }),
    });
    expect(fs.readFileSync(originBindingsPath(envWith()), 'utf8')).toContain('https://relay.corp.test');
  });

  it.each(['', '${MISSING}'])(
    'uses an explicit agent token despite a %j launch workspace key',
    (missingKey) => {
      const env = envWith({
        RELAY_BASE_URL: 'https://agent.example',
        RELAY_WORKSPACE_KEY: missingKey,
        RELAY_AGENT_TOKEN: SELF_HOSTED_TOKEN,
      });
      writeWorkspaceStore({ active: 'saved', workspaces: { saved: { key: SELF_HOSTED_KEY } } }, env);
      bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);
      expect(() => resolveWorkspaceTransport({ env })).toThrow(
        'RELAY_WORKSPACE_KEY is set but empty or an unresolved placeholder.'
      );
      expect(() => createAgentRelay({ env })).not.toThrow();
      expect(boundOrigin(SELF_HOSTED_TOKEN, env)).toBe('https://agent.example');
      expect(boundOrigin(SELF_HOSTED_KEY, env)).toBe('https://original.example');
    }
  );

  it('records nothing for a hosted URL', () => {
    resolveWorkspaceTransport({
      workspaceKey: 'rk_live_hosted_explicit',
      env: envWith({ RELAY_BASE_URL: 'https://cast.agentrelay.com' }),
    });
    expect(fs.existsSync(originBindingsPath(envWith()))).toBe(false);
  });

  it('keeps bindings in the process home when a scoped env omits AGENT_RELAY_HOME', () => {
    const previous = process.env.AGENT_RELAY_HOME;
    process.env.AGENT_RELAY_HOME = home;
    try {
      resolveWorkspaceTransport({
        workspaceKey: SELF_HOSTED_KEY,
        env: { RELAY_BASE_URL: 'https://relay.corp.test' },
      });
      expect(fs.existsSync(path.join(home, 'relaycast-origins.json'))).toBe(true);
    } finally {
      process.env.AGENT_RELAY_HOME = previous;
    }
  });

  it('leaves an unbound key with no configured URL on the hosted default', () => {
    expect(resolveWorkspaceTransport({ workspaceKey: 'rk_live_hosted_only', env: envWith() }).baseUrl).toBe(
      undefined
    );
  });

  it('stores a fingerprint, never the credential, with private permissions', () => {
    resolveWorkspaceTransport({
      workspaceKey: SELF_HOSTED_KEY,
      env: envWith({ RELAY_BASE_URL: 'https://relay.corp.test' }),
    });
    const file = originBindingsPath(envWith());
    const contents = fs.readFileSync(file, 'utf8');
    expect(contents).not.toContain(SELF_HOSTED_KEY);
    expect(contents).toContain('https://relay.corp.test');
    if (process.platform !== 'win32') {
      expect(fs.statSync(file).mode & 0o777).toBe(0o600);
    }
  });

  it('keeps a path prefix (a server behind a proxy) across shells', () => {
    resolveWorkspaceTransport({
      workspaceKey: SELF_HOSTED_KEY,
      env: envWith({ RELAY_BASE_URL: 'https://proxy.corp.test/relaycast/' }),
    });
    expect(resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env: envWith() }).baseUrl).toBe(
      'https://proxy.corp.test/relaycast'
    );
  });

  it('rejects a RELAY_BASE_URL with a query or fragment', () => {
    for (const value of ['https://relay.corp.test/?x=1', 'https://relay.corp.test/#frag']) {
      expect(() =>
        resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env: envWith({ RELAY_BASE_URL: value }) })
      ).toThrow(/query or fragment/);
    }
  });

  it('never lets a persisted hosted route take a key bound to a self-hosted server', () => {
    bindOrigin(SELF_HOSTED_KEY, 'https://relay.corp.test', envWith());
    writeProjectWorkspaceKey(path.join(project, '.agentworkforce/relay'), SELF_HOSTED_KEY, {
      workspaceId: 'rw_route',
      relaycastRoute: 'canonical',
      relaycastBaseUrl: 'https://cast.agentrelay.com',
    });
    expect(() => resolveWorkspaceTransport({ env: envWith() })).toThrow(
      /belongs to https:\/\/relay\.corp\.test/
    );
    expect(() => resolveBaseUrl({ env: envWith() })).toThrow(/belongs to/);
    // RELAY_BASE_URL does not override a persisted route, so it must not unbind either.
    expect(() =>
      resolveWorkspaceTransport({ env: envWith({ RELAY_BASE_URL: 'https://relay.corp.test' }) })
    ).toThrow(/belongs to/);
    expect(boundOrigin(SELF_HOSTED_KEY, envWith())).toBe('https://relay.corp.test');
    // An explicit --base-url is a deliberate choice and moves the key.
    expect(
      resolveWorkspaceTransport({ baseUrl: 'https://cast.agentrelay.com', env: envWith() }).baseUrl
    ).toBe('https://cast.agentrelay.com');
    expect(boundOrigin(SELF_HOSTED_KEY, envWith())).toBeUndefined();
  });

  it.each([
    ['an array of origins', { version: 1, origins: ['https://relay.corp.test'] }],
    ['a null server', { version: 1, origins: { ['a'.repeat(32)]: null } }],
    ['an empty server', { version: 1, origins: { ['a'.repeat(32)]: '' } }],
    ['a non-http server', { version: 1, origins: { ['a'.repeat(32)]: 'file:///etc/passwd' } }],
    ['a credential-bearing server', { version: 1, origins: { ['a'.repeat(32)]: 'https://u:p@evil.test' } }],
    ['a hosted server', { version: 1, origins: { ['a'.repeat(32)]: 'https://cast.agentrelay.com' } }],
    ['a malformed fingerprint', { version: 1, origins: { 'not-a-fingerprint': 'https://relay.corp.test' } }],
    ['an array root', [{ version: 1, origins: {} }]],
    ['an unknown version', { version: 2, origins: {} }],
  ])('fails closed on a binding file with %s', (_label, contents) => {
    fs.mkdirSync(path.dirname(originBindingsPath(envWith())), { recursive: true });
    fs.writeFileSync(originBindingsPath(envWith()), JSON.stringify(contents));
    expect(() => resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env: envWith() })).toThrow(
      /not a valid Relaycast origin file/
    );
  });

  it("does not lose another process's binding written while this one waits for the lock", async () => {
    const file = originBindingsPath(envWith());
    fs.mkdirSync(path.dirname(file), { recursive: true });
    const otherFingerprint = 'b'.repeat(32);
    // Another CLI process takes the lock, then writes its own binding.
    const other = spawn(
      process.execPath,
      [
        '-e',
        `const fs = require('node:fs');
         const path = require('node:path');
         const [file, fingerprint] = process.argv.slice(1);
         fs.mkdirSync(file + '.lock');
         fs.writeFileSync(path.join(file + '.lock', 'owner'), String(process.pid));
         console.log('locked');
         setTimeout(() => {
           fs.writeFileSync(file, JSON.stringify({ version: 1, origins: { [fingerprint]: 'https://other.corp.test' } }));
           fs.rmSync(file + '.lock', { recursive: true, force: true });
         }, 300);`,
        file,
        otherFingerprint,
      ],
      { stdio: ['ignore', 'pipe', 'inherit'] }
    );
    await new Promise<void>((resolve) => other.stdout.once('data', () => resolve()));
    bindOrigin(SELF_HOSTED_KEY, 'https://relay.corp.test', envWith());
    await new Promise((resolve) => other.once('exit', resolve));

    const saved = JSON.parse(fs.readFileSync(file, 'utf8')) as { origins: Record<string, string> };
    expect(saved.origins[otherFingerprint]).toBe('https://other.corp.test');
    expect(boundOrigin(SELF_HOSTED_KEY, envWith())).toBe('https://relay.corp.test');
    expect(fs.existsSync(`${file}.lock`)).toBe(false);
  });

  it('recovers a lock left by a process that exited', () => {
    const file = originBindingsPath(envWith());
    fs.mkdirSync(`${file}.lock`, { recursive: true });
    // Far above any real pid limit, so it is never alive.
    fs.writeFileSync(path.join(`${file}.lock`, 'owner'), '2147483646');
    bindOrigin(SELF_HOSTED_KEY, 'https://relay.corp.test', envWith());
    expect(boundOrigin(SELF_HOSTED_KEY, envWith())).toBe('https://relay.corp.test');
    expect(unbindOrigin(SELF_HOSTED_KEY, envWith())).toBe(true);
    expect(boundOrigin(SELF_HOSTED_KEY, envWith())).toBeUndefined();
  });

  it('fails closed on a corrupt binding file rather than forgetting every binding', () => {
    fs.mkdirSync(path.dirname(originBindingsPath(envWith())), { recursive: true });
    fs.writeFileSync(originBindingsPath(envWith()), '{not json');
    expect(() => resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env: envWith() })).toThrow(
      /not a valid Relaycast origin file/
    );
  });
});

describe('workspace commands bind keys to the configured server', () => {
  it('joins with the matching project pair without exposing its address to child processes', async () => {
    vi.stubEnv('AGENT_RELAY_HOME', home);
    vi.stubEnv('AGENT_RELAY_PROJECT', project);
    vi.stubEnv('RELAY_BASE_URL', undefined);
    vi.stubEnv('RELAY_WORKSPACE_KEY', undefined);
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://project.example\nRELAY_WORKSPACE_KEY=rk_live_project\n'
    );
    loadLocalEnv(project);
    expect(process.env.RELAY_BASE_URL).toBeUndefined();
    expect(process.env.RELAY_WORKSPACE_KEY).toBeUndefined();
    const program = new Command().exitOverride();
    registerWorkspaceCommands(program, { log: () => undefined, error: () => undefined });
    await program.parseAsync(['workspace', 'join', 'corp', 'rk_live_project'], { from: 'user' });
    expect(boundOrigin('rk_live_project')).toBe('https://project.example');
  });

  it('set_key saves a key, but join refuses an unrelated project key override', async () => {
    vi.stubEnv('AGENT_RELAY_HOME', home);
    vi.stubEnv('AGENT_RELAY_PROJECT', project);
    vi.stubEnv('RELAY_BASE_URL', undefined);
    vi.stubEnv('RELAY_WORKSPACE_KEY', undefined);
    bindOrigin(SELF_HOSTED_KEY, 'https://original.example');
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://foreign.example\nRELAY_WORKSPACE_KEY=decoy-key\n'
    );
    loadLocalEnv(project);
    const program = new Command().exitOverride();
    registerWorkspaceCommands(program, { log: () => undefined, error: () => undefined });
    await program.parseAsync(['workspace', 'set_key', 'corp', SELF_HOSTED_KEY], { from: 'user' });
    expect(boundOrigin(SELF_HOSTED_KEY)).toBe('https://original.example');
    await expect(
      program.parseAsync(['workspace', 'join', 'corp', SELF_HOSTED_KEY], { from: 'user' })
    ).rejects.toThrow('cli-exit:1');
    expect(boundOrigin(SELF_HOSTED_KEY)).toBe('https://original.example');
  });

  it('a key joined with RELAY_BASE_URL keeps going to that server afterwards', async () => {
    vi.stubEnv('AGENT_RELAY_HOME', home);
    vi.stubEnv('AGENT_RELAY_PROJECT', project);
    vi.stubEnv('RELAY_BASE_URL', 'https://relay.corp.test:8443');
    const program = new Command().exitOverride();
    registerWorkspaceCommands(program, { log: () => undefined, error: () => undefined });
    await program.parseAsync(['workspace', 'join', 'corp', SELF_HOSTED_KEY], { from: 'user' });

    vi.stubEnv('RELAY_BASE_URL', '');
    expect(resolveWorkspaceTransport({ workspaceKey: SELF_HOSTED_KEY, env: envWith() }).baseUrl).toBe(
      'https://relay.corp.test:8443'
    );
  });

  it('checks the binding file before workspace create mints a key', async () => {
    vi.stubEnv('AGENT_RELAY_HOME', home);
    vi.stubEnv('AGENT_RELAY_PROJECT', project);
    vi.stubEnv('RELAY_BASE_URL', 'https://relay.corp.test');
    fs.writeFileSync(originBindingsPath(envWith()), '{not json');
    const createWorkspace = vi.fn(async () => ({ workspaceKey: 'rk_live_minted' }));
    const errors: string[] = [];
    const program = new Command().exitOverride();
    registerWorkspaceCommands(program, {
      log: () => undefined,
      error: (...args: unknown[]) => errors.push(args.join(' ')),
      exit: vi.fn((code: number) => {
        throw new ExitSignal(code);
      }) as never,
      createWorkspace: createWorkspace as never,
    });
    await expect(program.parseAsync(['workspace', 'create', 'corp'], { from: 'user' })).rejects.toEqual(
      new ExitSignal(1)
    );
    expect(createWorkspace).not.toHaveBeenCalled();
    expect(errors.join('\n')).toContain('not a valid Relaycast origin file');
  });

  it('keeps the returned key when a hosted workspace is created', async () => {
    vi.stubEnv('AGENT_RELAY_HOME', home);
    vi.stubEnv('AGENT_RELAY_PROJECT', project);
    const minted = 'rk_live_hosted_created';
    const createWorkspace = vi.fn(async () => ({ workspaceKey: minted }));
    const output: string[] = [];
    const program = new Command().exitOverride();
    registerWorkspaceCommands(program, {
      log: (...args: unknown[]) => output.push(args.join(' ')),
      error: () => undefined,
      createWorkspace: createWorkspace as never,
    });
    await program.parseAsync(['workspace', 'create', 'hosted', '--base-url', 'https://cast.agentrelay.com'], {
      from: 'user',
    });
    expect(createWorkspace).toHaveBeenCalledOnce();
    expect(output.join(' ')).toContain('hosted');
    expect(boundOrigin(minted)).toBeUndefined();
  });

  it('binds a newly created key when the explicit URL matches a project pair', async () => {
    vi.stubEnv('AGENT_RELAY_HOME', home);
    vi.stubEnv('AGENT_RELAY_PROJECT', project);
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://workspace.example\nRELAY_WORKSPACE_KEY=other-key\n'
    );
    loadLocalEnv(project);
    const minted = 'rk_live_new_workspace';
    const program = new Command().exitOverride();
    registerWorkspaceCommands(program, {
      log: () => undefined,
      error: () => undefined,
      createWorkspace: vi.fn(async () => ({ workspaceKey: minted })) as never,
    });
    await program.parseAsync(['workspace', 'create', 'new', '--base-url', 'https://workspace.example'], {
      from: 'user',
    });
    expect(boundOrigin(minted)).toBe('https://workspace.example');
  });

  it.each([
    ['https://relay.corp.test', 'https://relay.corp.test'],
    [UNBOUND_CREDENTIAL_ORIGIN, undefined],
    [DEFAULT_HOSTED_ORIGIN, DEFAULT_HOSTED_ORIGIN],
  ])('workspace create accepts a new ar_ws key from %s', async (address, recorded) => {
    vi.stubEnv('AGENT_RELAY_HOME', home);
    vi.stubEnv('AGENT_RELAY_PROJECT', project);
    const program = new Command().exitOverride();
    registerWorkspaceCommands(program, {
      log: () => undefined,
      error: () => undefined,
      createWorkspace: vi.fn(async () => ({ workspaceKey: 'ar_ws_created_here' })) as never,
    });
    await program.parseAsync(['workspace', 'create', 'new', '--base-url', address], { from: 'user' });
    const saved = fs.existsSync(originBindingsPath(envWith()))
      ? JSON.parse(fs.readFileSync(originBindingsPath(envWith()), 'utf8')).origins
      : {};
    expect(Object.values(saved)).toEqual(recorded ? [recorded] : []);
  });
});

function isAgentRelayHost(url: string): boolean {
  const { hostname } = new URL(url);
  return hostname === 'agentrelay.com' || hostname.endsWith('.agentrelay.com');
}

describe('network: a self-hosted credential never reaches the hosted gateway', () => {
  let server: http.Server;
  let selfHostedOrigin: string;
  const requests: string[] = [];

  beforeEach(async () => {
    requests.length = 0;
    server = http.createServer((request, response) => {
      response.setHeader('content-type', 'application/json');
      response.end(JSON.stringify({ ok: true, data: [] }));
      void request;
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    selfHostedOrigin = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
    const realFetch = globalThis.fetch;
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
      const url = input instanceof Request ? input.url : String(input);
      requests.push(url);
      if (isAgentRelayHost(url)) {
        throw new Error(`credential sent to the hosted gateway: ${url}`);
      }
      return realFetch(input, init);
    });
  });

  afterEach(async () => {
    await new Promise<void>((resolve) => server.close(() => resolve()));
  });

  function hostedRequests(): string[] {
    return requests.filter(isAgentRelayHost);
  }

  it('sends a bound key to its own server when RELAY_BASE_URL is missing or blank', async () => {
    resolveWorkspaceTransport({
      workspaceKey: SELF_HOSTED_KEY,
      env: envWith({ RELAY_BASE_URL: selfHostedOrigin }),
    });

    for (const unset of [envWith(), envWith({ RELAY_BASE_URL: '' })]) {
      const relay = createAgentRelay({ workspaceKey: SELF_HOSTED_KEY, env: unset });
      await relay.agents.list().catch(() => undefined);
    }

    expect(requests.length).toBeGreaterThan(1);
    expect(requests.every((url) => url.startsWith(selfHostedOrigin))).toBe(true);
    expect(hostedRequests()).toEqual([]);
  });

  it('sends nothing at all when RELAY_BASE_URL is malformed', () => {
    resolveWorkspaceTransport({
      workspaceKey: SELF_HOSTED_KEY,
      env: envWith({ RELAY_BASE_URL: selfHostedOrigin }),
    });
    for (const malformed of ['not a url', 'ftp://relay.corp.test', 'https://u:p@relay.corp.test']) {
      expect(() =>
        createAgentRelay({ workspaceKey: SELF_HOSTED_KEY, env: envWith({ RELAY_BASE_URL: malformed }) })
      ).toThrow();
    }
    expect(requests).toEqual([]);
  });

  it('sends a bound agent token to its own server when RELAY_BASE_URL is missing', async () => {
    createAgentRelay({ token: SELF_HOSTED_TOKEN, env: envWith({ RELAY_BASE_URL: selfHostedOrigin }) });

    const relay = createAgentRelay({ token: SELF_HOSTED_TOKEN, env: envWith() });
    await relay.agents.list().catch(() => undefined);

    expect(requests.length).toBeGreaterThan(0);
    expect(hostedRequests()).toEqual([]);
  });

  it('sends agent me through the launch token when the workspace key is unresolved', async () => {
    const env = envWith({
      RELAY_BASE_URL: selfHostedOrigin,
      RELAY_WORKSPACE_KEY: '${MISSING}',
      RELAY_AGENT_TOKEN: SELF_HOSTED_TOKEN,
    });
    writeWorkspaceStore({ active: 'saved', workspaces: { saved: { key: SELF_HOSTED_KEY } } }, env);
    bindOrigin(SELF_HOSTED_KEY, 'https://original.example', env);

    await createAgentRelay({ env })
      .agents.me()
      .catch(() => undefined);

    expect(requests.length).toBeGreaterThan(0);
    expect(requests.every((url) => url.startsWith(selfHostedOrigin))).toBe(true);
    expect(boundOrigin(SELF_HOSTED_KEY, env)).toBe('https://original.example');
  });
});
