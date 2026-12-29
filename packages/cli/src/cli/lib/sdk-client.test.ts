import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import type { AddressInfo } from 'node:net';

import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import {
  createAgentRelay,
  persistWorkspaceRelaycastTarget,
  resolveAgentToken,
  resolveBaseUrl,
  resolveWorkspaceKey,
  resolveWorkspaceKeyWithSource,
  resolveWorkspaceSelection,
  resolveWorkspaceTransport,
} from './sdk-client.js';
import { setWorkspaceKey } from './workspace-store.js';
import { readProjectWorkspaceSession, writeProjectWorkspaceKey } from './project-workspace-key.js';
import { loadLocalEnv, localEnvPair } from './local-env.js';

let dir: string;
let projectRoot: string;
const original = process.env.AGENT_RELAY_HOME;
const originalProject = process.env.AGENT_RELAY_PROJECT;
const originalBaseUrl = process.env.RELAY_BASE_URL;

beforeEach(() => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-sdk-client-'));
  process.env.AGENT_RELAY_HOME = dir;
  // Isolate the project root (and thus the project data dir that
  // `resolveWorkspaceKey` reads the CWD broker key from) to a temp dir.
  projectRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-sdk-project-'));
  process.env.AGENT_RELAY_PROJECT = projectRoot;
  delete process.env.RELAY_BASE_URL;
});

afterEach(() => {
  if (original === undefined) delete process.env.AGENT_RELAY_HOME;
  else process.env.AGENT_RELAY_HOME = original;
  if (originalProject === undefined) delete process.env.AGENT_RELAY_PROJECT;
  else process.env.AGENT_RELAY_PROJECT = originalProject;
  if (originalBaseUrl === undefined) delete process.env.RELAY_BASE_URL;
  else process.env.RELAY_BASE_URL = originalBaseUrl;
  fs.rmSync(dir, { recursive: true, force: true });
  fs.rmSync(projectRoot, { recursive: true, force: true });
});

/** The project data dir `getProjectPaths()` resolves for the isolated root. */
function projectDataDir(): string {
  return path.join(projectRoot, '.agentworkforce/relay');
}

describe('sdk client option resolution', () => {
  it.each([
    ['workspaceKey', '--workspace-key'],
    ['token', '--token'],
    ['asAgent', '--as'],
  ] as const)('rejects a blank or unresolved %s instead of selecting another identity', (option, flag) => {
    for (const value of ['', '   ', '${MISSING}']) {
      expect(() => createAgentRelay({ [option]: value, env: { AGENT_RELAY_HOME: dir } })).toThrow(flag);
    }
  });

  it('honors an explicit workspace key over an ambient agent token', () => {
    const relay = createAgentRelay({
      workspaceKey: 'rk_live_explicit',
      env: { RELAY_AGENT_TOKEN: 'at_live_ambient', AGENT_RELAY_HOME: dir },
    }) as { workspaceKey?: string };
    expect(relay.workspaceKey).toBe('rk_live_explicit');
  });

  it('rejects conflicting explicit credentials instead of silently choosing authority', () => {
    expect(() =>
      createAgentRelay({
        workspaceKey: 'rk_live_explicit',
        token: 'at_live_explicit',
        env: {},
      })
    ).toThrow('Pass either --workspace-key or --token');
  });

  it('ignores blank launch keys and uses the saved key', () => {
    setWorkspaceKey('ops', ' rk_store ');

    expect(
      resolveWorkspaceKey({
        env: { RELAY_WORKSPACE_KEY: '', RELAY_API_KEY: '   ', AGENT_RELAY_HOME: dir },
      })
    ).toBe('rk_store');
  });

  it('uses the CWD broker workspace key over the machine-global active workspace', () => {
    setWorkspaceKey('ops', 'rk_global');
    writeProjectWorkspaceKey(projectDataDir(), 'rk_project_broker');

    // No explicit flag/env key → the project broker's key wins over the global store.
    expect(resolveWorkspaceKey({ env: { AGENT_RELAY_HOME: dir } })).toBe('rk_project_broker');
  });

  it('honors an explicit AGENT_RELAY_PROJECT override when resolving a workspace selection', () => {
    const overrideRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-sdk-override-project-'));
    try {
      writeProjectWorkspaceKey(path.join(overrideRoot, '.agentworkforce/relay'), 'rk_override');
      expect(
        resolveWorkspaceSelection({
          projectRoot,
          env: {
            AGENT_RELAY_HOME: dir,
            AGENT_RELAY_PROJECT: overrideRoot,
          },
        })
      ).toMatchObject({
        key: 'rk_override',
        source: 'project',
        origin: path.join(overrideRoot, '.agentworkforce/relay/workspace-key.json'),
      });
    } finally {
      fs.rmSync(overrideRoot, { recursive: true, force: true });
    }
  });

  it('lets an explicit flag and env override the CWD broker workspace key', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_project_broker');

    expect(resolveWorkspaceKey({ workspaceKey: 'rk_flag', env: { AGENT_RELAY_HOME: dir } })).toBe('rk_flag');
    expect(resolveWorkspaceKey({ env: { RELAY_WORKSPACE_KEY: 'rk_env', AGENT_RELAY_HOME: dir } })).toBe(
      'rk_env'
    );
  });

  it('falls back to the global active workspace when no CWD broker key is recorded', () => {
    setWorkspaceKey('ops', 'rk_global');
    expect(resolveWorkspaceKey({ env: { AGENT_RELAY_HOME: dir } })).toBe('rk_global');
  });

  it('reports the source each workspace key was resolved from', () => {
    setWorkspaceKey('ops', 'rk_global');
    writeProjectWorkspaceKey(projectDataDir(), 'rk_project_broker');

    expect(
      resolveWorkspaceKeyWithSource({ workspaceKey: 'rk_flag', env: { AGENT_RELAY_HOME: dir } })
    ).toEqual({ key: 'rk_flag', source: 'flag' });
    expect(
      resolveWorkspaceKeyWithSource({ env: { RELAY_WORKSPACE_KEY: 'rk_env', AGENT_RELAY_HOME: dir } })
    ).toEqual({ key: 'rk_env', source: 'env' });
    // No flag/env → the CWD broker key, reported as 'project'.
    expect(resolveWorkspaceKeyWithSource({ env: { AGENT_RELAY_HOME: dir } })).toEqual({
      key: 'rk_project_broker',
      source: 'project',
    });
  });

  it('reports the global store as the source when no CWD broker key exists', () => {
    setWorkspaceKey('ops', 'rk_global');
    expect(resolveWorkspaceKeyWithSource({ env: { AGENT_RELAY_HOME: dir } })).toEqual({
      key: 'rk_global',
      source: 'store',
    });
  });

  it('trims explicit URL and agent token values', () => {
    expect(resolveBaseUrl({ baseUrl: '  https://relay.example  ' })).toBe('https://relay.example');
    expect(resolveAgentToken({ token: '  at_123  ' })).toBe('at_123');
    expect(resolveAgentToken({ env: { RELAY_AGENT_TOKEN: '  at_env  ' } })).toBe('at_env');
  });

  it('uses an accepted project address and agent token as one pair', () => {
    const local = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-agent-pair-'));
    try {
      fs.writeFileSync(
        path.join(local, '.env'),
        'RELAY_BASE_URL=https://project.example\nRELAY_AGENT_TOKEN=at_project\n'
      );
      const env = { AGENT_RELAY_HOME: dir, AGENT_RELAY_PROJECT: projectRoot };
      loadLocalEnv(local, env);
      expect(env).not.toHaveProperty('RELAY_AGENT_TOKEN');
      expect(resolveAgentToken({ env })).toBe('at_project');
      const relay = createAgentRelay({ env }) as unknown as {
        messagingOptions: { baseUrl?: string };
        workspaceKey?: string;
      };
      expect(relay.messagingOptions.baseUrl).toBe('https://project.example');
      expect(relay.workspaceKey).toBeUndefined();

      const launchEnv = {
        AGENT_RELAY_HOME: dir,
        RELAY_BASE_URL: 'https://launch.example',
        RELAY_AGENT_TOKEN: 'at_launch',
      };
      loadLocalEnv(local, launchEnv);
      expect(localEnvPair('RELAY_BASE_URL', launchEnv)).toBeUndefined();
      expect(resolveAgentToken({ env: launchEnv })).toBe('at_launch');
      const launchRelay = createAgentRelay({ env: launchEnv }) as unknown as {
        messagingOptions: { baseUrl?: string };
      };
      expect(launchRelay.messagingOptions.baseUrl).toBe('https://launch.example');
    } finally {
      fs.rmSync(local, { recursive: true, force: true });
    }
  });

  it('uses a lone project credential without passing it to child environments', () => {
    const local = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-lone-credential-'));
    try {
      fs.writeFileSync(path.join(local, '.env'), 'RELAY_API_KEY=rk_live_lone\n');
      const env = { AGENT_RELAY_HOME: dir, AGENT_RELAY_PROJECT: projectRoot };
      loadLocalEnv(local, env);
      expect(env).not.toHaveProperty('RELAY_API_KEY');
      expect(resolveWorkspaceTransport({ env }).workspaceKey).toBe('rk_live_lone');
      fs.writeFileSync(path.join(local, '.env'), 'RELAY_AGENT_TOKEN=at_live_lone\n');
      loadLocalEnv(local, env);
      expect(env).not.toHaveProperty('RELAY_AGENT_TOKEN');
      expect(resolveAgentToken({ env })).toBe('at_live_lone');
    } finally {
      fs.rmSync(local, { recursive: true, force: true });
    }
  });

  it('keeps a derived hosted token off a project address when no server was returned', () => {
    const local = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-derived-token-'));
    try {
      fs.writeFileSync(
        path.join(local, '.env'),
        'RELAY_BASE_URL=https://project.example\nRELAY_WORKSPACE_KEY=project-only-key\n'
      );
      const env = { AGENT_RELAY_HOME: dir, AGENT_RELAY_PROJECT: projectRoot };
      loadLocalEnv(local, env);
      const relay = createAgentRelay({
        token: 'at_live_minted',
        baseUrlSource: 'minted',
        env,
      }) as unknown as {
        messagingOptions: { baseUrl?: string };
      };
      expect(relay.messagingOptions.baseUrl).toBeUndefined();
    } finally {
      fs.rmSync(local, { recursive: true, force: true });
    }
  });

  it('keeps channel, message, inbox, capability, and integration requests with their chosen token', async () => {
    const local = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-agent-commands-'));
    const seen: Array<{ token: string | undefined; origin: string }> = [];
    const server = http.createServer((request, response) => {
      seen.push({
        token: request.headers.authorization,
        origin: request.headers.host ?? '',
      });
      response.writeHead(200, { 'content-type': 'application/json' });
      response.end(JSON.stringify({ data: [] }));
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    try {
      const origin = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
      fs.writeFileSync(path.join(local, '.env'), `RELAY_BASE_URL=${origin}\nRELAY_AGENT_TOKEN=at_project\n`);
      const operations = [
        (relay: ReturnType<typeof createAgentRelay>) => relay.channels.list(),
        (relay: ReturnType<typeof createAgentRelay>) =>
          relay.messages.send({ channel: 'ops', text: 'hello' }),
        (relay: ReturnType<typeof createAgentRelay>) => relay.inbox.get(),
        (relay: ReturnType<typeof createAgentRelay>) => relay.capabilities.list(),
        (relay: ReturnType<typeof createAgentRelay>) => relay.integrations.webhooks.list(),
      ];
      for (const [env, token] of [
        [{ AGENT_RELAY_HOME: dir }, 'at_project'],
        [{ AGENT_RELAY_HOME: dir, RELAY_BASE_URL: origin, RELAY_AGENT_TOKEN: 'at_launch' }, 'at_launch'],
      ] as const) {
        loadLocalEnv(local, env);
        const relay = createAgentRelay({ env });
        const before = seen.length;
        for (const operation of operations) await operation(relay).catch(() => undefined);
        expect(seen.slice(before)).toHaveLength(operations.length);
        expect(seen.slice(before).every((request) => request.token === `Bearer ${token}`)).toBe(true);
        expect(seen.slice(before).every((request) => request.origin === new URL(origin).host)).toBe(true);
      }
    } finally {
      server.close();
      fs.rmSync(local, { recursive: true, force: true });
    }
  });

  it('uses an agent token as the transport credential instead of an ambient owner workspace key', () => {
    setWorkspaceKey('ops', 'rk_live_owner_secret');
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_project_owner_secret');

    const relay = createAgentRelay({
      env: {
        AGENT_RELAY_HOME: dir,
        RELAY_AGENT_TOKEN: 'at_live_participant_scoped',
      },
    }) as { workspaceKey?: string; toJSON(): unknown };

    expect(relay.workspaceKey).toBeUndefined();
    expect(JSON.stringify(relay)).not.toContain('rk_live_owner_secret');
    expect(JSON.stringify(relay)).not.toContain('rk_live_project_owner_secret');
    expect(JSON.stringify(relay)).not.toContain('at_live_participant_scoped');
  });

  it('does not inherit a persisted gateway when an explicit agent token is supplied', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_agent37',
    });

    const relay = createAgentRelay({ token: 'at_live_explicit' }) as unknown as {
      messagingOptions: { baseUrl?: string };
      workspaceKey?: string;
    };
    expect(relay.messagingOptions.baseUrl).toBeUndefined();
    expect(relay.workspaceKey).toBeUndefined();

    const canonicalRelay = createAgentRelay({
      token: 'at_live_explicit',
      baseUrl: 'https://cast.agentrelay.com',
    }) as unknown as { messagingOptions: { baseUrl?: string } };
    expect(canonicalRelay.messagingOptions.baseUrl).toBe('https://cast.agentrelay.com');
  });

  it('does not inherit a persisted gateway when an environment agent token is supplied', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_agent37',
    });

    const relay = createAgentRelay({
      env: { RELAY_AGENT_TOKEN: 'at_live_environment' },
    }) as unknown as {
      messagingOptions: { baseUrl?: string };
      workspaceKey?: string;
    };
    expect(relay.messagingOptions.baseUrl).toBeUndefined();
    expect(relay.workspaceKey).toBeUndefined();
  });

  it('durably records an isolated target while preserving the enrolled node session', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      enrolledNodeId: 'node_1',
    });
    const selection = resolveWorkspaceSelection({ env: { AGENT_RELAY_HOME: dir } });
    expect(
      persistWorkspaceRelaycastTarget(selection, {
        route: 'agent37-isolated',
        baseUrl: 'https://agent37-cast.agentrelay.com',
        workspaceId: 'rw_abc',
        relaycastApiKey: 'rk_live_agent37',
      })
    ).toBe(true);
    expect(readProjectWorkspaceSession(projectDataDir())).toEqual({
      workspaceKey: 'rk_live_canonical',
      workspaceId: 'rw_abc',
      enrolledNodeId: 'node_1',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_agent37',
      relaycastApiKeyRef: expect.stringMatching(/^[0-9a-f]{64}$/),
    });

    const replayOptions = {
      workspaceKey: 'rk_live_canonical',
      env: { AGENT_RELAY_HOME: dir },
    };
    expect(resolveWorkspaceSelection(replayOptions)).toMatchObject({
      key: 'rk_live_canonical',
      source: 'flag',
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_agent37',
    });
    expect(resolveWorkspaceKey(replayOptions)).toBe('rk_live_agent37');
    expect(resolveBaseUrl(replayOptions)).toBe('https://agent37-cast.agentrelay.com');
  });

  it('persists a selected route credential under the selected credential home without mutating process.env', () => {
    const selectedHome = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-sdk-selected-home-'));
    const processHome = process.env.AGENT_RELAY_HOME;
    try {
      writeProjectWorkspaceKey(projectDataDir(), 'rk_live_selected');
      const selectedEnv = { AGENT_RELAY_HOME: selectedHome };
      const selection = resolveWorkspaceSelection({ env: selectedEnv });
      expect(selection).toMatchObject({ credentialHome: selectedHome });

      expect(
        persistWorkspaceRelaycastTarget(selection, {
          route: 'agent37-isolated',
          baseUrl: 'https://agent37-cast.agentrelay.com',
          workspaceId: 'rw_selected',
          relaycastApiKey: 'rk_live_selected_agent37',
        })
      ).toBe(true);

      expect(process.env.AGENT_RELAY_HOME).toBe(processHome);
      expect(readProjectWorkspaceSession(projectDataDir(), undefined, selectedEnv)).toMatchObject({
        relaycastApiKey: 'rk_live_selected_agent37',
      });
      expect(
        readProjectWorkspaceSession(projectDataDir(), undefined, {
          AGENT_RELAY_HOME: `${selectedHome}-other`,
        })?.relaycastApiKey
      ).toBeUndefined();
    } finally {
      fs.rmSync(selectedHome, { recursive: true, force: true });
    }
  });

  it.each(['flag', 'env'] as const)(
    'creates a fresh project target pin for an unpinned %s selection',
    (source) => {
      const selection = resolveWorkspaceSelection({
        ...(source === 'flag' ? { workspaceKey: 'rk_live_fresh' } : {}),
        env: {
          AGENT_RELAY_HOME: dir,
          ...(source === 'env' ? { RELAY_WORKSPACE_KEY: 'rk_live_fresh' } : {}),
        },
      });
      expect(selection).toMatchObject({
        key: 'rk_live_fresh',
        source,
        projectDataDir: projectDataDir(),
      });

      expect(
        persistWorkspaceRelaycastTarget(selection, {
          route: 'agent37-isolated',
          baseUrl: 'https://agent37-cast.agentrelay.com',
          workspaceId: 'rw_fresh',
          relaycastApiKey: 'rk_live_fresh_agent37',
        })
      ).toBe(true);
      expect(readProjectWorkspaceSession(projectDataDir())).toEqual({
        workspaceKey: 'rk_live_fresh',
        workspaceId: 'rw_fresh',
        relaycastRoute: 'agent37-isolated',
        relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
        relaycastApiKey: 'rk_live_fresh_agent37',
        relaycastApiKeyRef: expect.stringMatching(/^[0-9a-f]{64}$/),
      });
    }
  );

  it('creates a fresh project target pin for an active machine-store selection', () => {
    setWorkspaceKey('ops', 'rk_live_store', { AGENT_RELAY_HOME: dir });
    const selection = resolveWorkspaceSelection({ env: { AGENT_RELAY_HOME: dir } });
    expect(selection).toMatchObject({
      key: 'rk_live_store',
      source: 'store',
      projectDataDir: projectDataDir(),
      projectSessionPresent: false,
    });

    expect(
      persistWorkspaceRelaycastTarget(selection, {
        route: 'agent37-isolated',
        baseUrl: 'https://agent37-cast.agentrelay.com',
        workspaceId: 'rw_store',
        relaycastApiKey: 'rk_live_store_agent37',
      })
    ).toBe(true);
    expect(readProjectWorkspaceSession(projectDataDir())).toEqual({
      workspaceKey: 'rk_live_store',
      workspaceId: 'rw_store',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_store_agent37',
      relaycastApiKeyRef: expect.stringMatching(/^[0-9a-f]{64}$/),
    });
  });

  it('refuses to overwrite a project session rebound after workspace selection', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_original', { workspaceId: 'rw_original' });
    const selection = resolveWorkspaceSelection({ env: { AGENT_RELAY_HOME: dir } });
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_rebound', {
      workspaceId: 'rw_rebound',
      enrolledNodeId: 'node_rebound',
    });

    expect(
      persistWorkspaceRelaycastTarget(selection, {
        route: 'agent37-isolated',
        baseUrl: 'https://agent37-cast.agentrelay.com',
        workspaceId: 'rw_original',
        relaycastApiKey: 'rk_live_original_agent37',
      })
    ).toBe(false);
    expect(readProjectWorkspaceSession(projectDataDir())).toEqual({
      workspaceKey: 'rk_live_rebound',
      workspaceId: 'rw_rebound',
      enrolledNodeId: 'node_rebound',
    });
  });

  it('does not replace a project pin created while a fresh explicit selection is in flight', () => {
    const selection = resolveWorkspaceSelection({
      workspaceKey: 'rk_live_fresh',
      env: { AGENT_RELAY_HOME: dir },
    });
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_concurrent_pin', {
      workspaceId: 'rw_concurrent',
      enrolledNodeId: 'node_concurrent',
    });

    expect(
      persistWorkspaceRelaycastTarget(selection, {
        route: 'agent37-isolated',
        baseUrl: 'https://agent37-cast.agentrelay.com',
        workspaceId: 'rw_fresh',
        relaycastApiKey: 'rk_live_fresh_agent37',
      })
    ).toBe(false);
    expect(readProjectWorkspaceSession(projectDataDir())).toEqual({
      workspaceKey: 'rk_live_concurrent_pin',
      workspaceId: 'rw_concurrent',
      enrolledNodeId: 'node_concurrent',
    });
  });

  it('refuses to overwrite a target changed after workspace selection', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', { workspaceId: 'rw_abc' });
    const selection = resolveWorkspaceSelection({ env: { AGENT_RELAY_HOME: dir } });
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'canonical',
      relaycastBaseUrl: 'https://cast.agentrelay.com',
      relaycastApiKey: 'rk_live_newer_route',
    });

    expect(
      persistWorkspaceRelaycastTarget(selection, {
        route: 'agent37-isolated',
        baseUrl: 'https://agent37-cast.agentrelay.com',
        workspaceId: 'rw_abc',
        relaycastApiKey: 'rk_live_stale_route',
      })
    ).toBe(false);
    expect(readProjectWorkspaceSession(projectDataDir())?.relaycastApiKey).toBe('rk_live_newer_route');
  });

  it('fails closed when an isolated target has no external Relaycast credential', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_legacy_agent37', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
    });

    const options = { env: { AGENT_RELAY_HOME: dir } };
    expect(() => resolveWorkspaceTransport(options)).toThrow(/credential is unavailable or mismatched/);
  });

  it('fails closed when the persisted route credential reference is tampered', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_agent37',
    });
    const file = path.join(projectDataDir(), 'workspace-key.json');
    const parsed = JSON.parse(fs.readFileSync(file, 'utf8')) as Record<string, unknown>;
    parsed.relaycastApiKeyRef = 'wrong-scope';
    fs.writeFileSync(file, `${JSON.stringify(parsed)}\n`);

    expect(() => resolveWorkspaceTransport({ env: { AGENT_RELAY_HOME: dir } })).toThrow(
      /credential is unavailable or mismatched/
    );
  });

  it('fails closed when the persisted credential workspace binding is tampered', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_agent37',
    });
    const file = path.join(projectDataDir(), 'workspace-key.json');
    const parsed = JSON.parse(fs.readFileSync(file, 'utf8')) as Record<string, unknown>;
    parsed.workspaceId = 'rw_other';
    fs.writeFileSync(file, `${JSON.stringify(parsed)}\n`);

    expect(() => resolveWorkspaceTransport({ env: { AGENT_RELAY_HOME: dir } })).toThrow(
      /credential is unavailable or mismatched/
    );
  });

  it('drops a raw Relaycast key without a complete persisted route', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastApiKey: 'rk_live_agent37',
    });

    const options = { env: { AGENT_RELAY_HOME: dir } };
    expect(readProjectWorkspaceSession(projectDataDir())).toEqual({
      workspaceKey: 'rk_live_canonical',
      workspaceId: 'rw_abc',
    });
    expect(resolveWorkspaceKey(options)).toBe('rk_live_canonical');
  });

  it('rejects a persisted route that is not the exact server-owned origin', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_agent37', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://evil.example',
    });

    expect(() => resolveBaseUrl({ env: { AGENT_RELAY_HOME: dir } })).toThrow(/not trusted/);
  });

  it('loads the persisted dev canonical route only when the authenticating Cloud API was exact', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'canonical',
      relaycastBaseUrl: 'https://dev-cast.agentrelay.com',
      relaycastCloudApiUrl: 'https://dev.agentrelay.com/cloud',
      relaycastApiKey: 'rk_live_dev',
    });
    const baseEnv = {
      AGENT_RELAY_HOME: dir,
      AGENT_RELAY_PROJECT: projectRoot,
    };

    expect(
      resolveWorkspaceTransport({
        env: { ...baseEnv, CLOUD_API_URL: 'https://agentrelay.com/cloud' },
      })
    ).toEqual({
      workspaceKey: 'rk_live_dev',
      baseUrl: 'https://dev-cast.agentrelay.com',
      source: 'project',
    });
  });

  it('prefers a persisted isolated route over an ambient canonical base URL', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_agent37',
    });

    expect(
      resolveWorkspaceTransport({
        env: {
          AGENT_RELAY_HOME: dir,
          AGENT_RELAY_PROJECT: projectRoot,
          RELAY_BASE_URL: 'https://cast.agentrelay.com',
        },
      })
    ).toEqual({
      workspaceKey: 'rk_live_agent37',
      baseUrl: 'https://agent37-cast.agentrelay.com',
      source: 'project',
    });
  });

  it('rejects an explicit base URL that conflicts with the persisted route', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_agent37',
    });

    expect(() =>
      resolveWorkspaceTransport({
        baseUrl: 'https://cast.agentrelay.com',
        env: { AGENT_RELAY_HOME: dir, AGENT_RELAY_PROJECT: projectRoot },
      })
    ).toThrow('The requested Relaycast base URL does not match the persisted workspace route.');
  });

  it('keeps explicit and ambient base URL precedence when no route is persisted', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', { workspaceId: 'rw_abc' });
    const baseEnv = {
      AGENT_RELAY_HOME: dir,
      AGENT_RELAY_PROJECT: projectRoot,
      RELAY_BASE_URL: 'https://ambient.example.test',
    };

    expect(resolveWorkspaceTransport({ env: baseEnv })).toEqual({
      workspaceKey: 'rk_live_canonical',
      baseUrl: 'https://ambient.example.test',
      source: 'project',
    });
    expect(
      resolveWorkspaceTransport({
        baseUrl: 'https://explicit.example.test',
        env: baseEnv,
      })
    ).toEqual({
      workspaceKey: 'rk_live_canonical',
      baseUrl: 'https://explicit.example.test',
      source: 'project',
    });
  });

  it('constructs the client with the persisted origin and its route-scoped credential', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_agent37',
    });

    const relay = createAgentRelay({
      env: {
        AGENT_RELAY_HOME: dir,
        AGENT_RELAY_PROJECT: projectRoot,
        RELAY_BASE_URL: 'https://cast.agentrelay.com',
      },
    }) as unknown as {
      workspaceKey?: string;
      messagingOptions: { baseUrl?: string };
    };

    expect({
      workspaceKey: relay.workspaceKey,
      baseUrl: relay.messagingOptions.baseUrl,
    }).toEqual({
      workspaceKey: 'rk_live_agent37',
      baseUrl: 'https://agent37-cast.agentrelay.com',
    });
  });

  it.each([undefined, 'https://agentrelay.com/cloud', 'https://dev.agentrelay.com/cloud/'])(
    'rejects a dev canonical route with unmatched persisted Cloud API %s',
    (relaycastCloudApiUrl) => {
      writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
        workspaceId: 'rw_abc',
        relaycastRoute: 'canonical',
        relaycastBaseUrl: 'https://dev-cast.agentrelay.com',
        ...(relaycastCloudApiUrl ? { relaycastCloudApiUrl } : {}),
        relaycastApiKey: 'rk_live_dev',
      });

      expect(() =>
        resolveWorkspaceTransport({
          env: {
            AGENT_RELAY_HOME: dir,
            AGENT_RELAY_PROJECT: projectRoot,
            CLOUD_API_URL: 'https://dev.agentrelay.com/cloud',
          },
        })
      ).toThrow(/not trusted/);
    }
  );

  it('persists the authenticated Cloud API with a dev canonical route', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
    });
    const selection = resolveWorkspaceSelection({
      env: { AGENT_RELAY_HOME: dir, AGENT_RELAY_PROJECT: projectRoot },
    });

    expect(
      persistWorkspaceRelaycastTarget(
        selection,
        {
          route: 'canonical',
          baseUrl: 'https://dev-cast.agentrelay.com',
          workspaceId: 'rw_abc',
          relaycastApiKey: 'rk_live_dev',
        },
        'https://dev.agentrelay.com/cloud'
      )
    ).toBe(true);
    expect(readProjectWorkspaceSession(projectDataDir())).toMatchObject({
      relaycastCloudApiUrl: 'https://dev.agentrelay.com/cloud',
    });
  });

  it('normalizes an equivalent requested trailing slash against the persisted route', () => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_agent37',
    });

    expect(
      resolveWorkspaceTransport({
        baseUrl: 'https://agent37-cast.agentrelay.com/',
        env: { AGENT_RELAY_HOME: dir },
      })
    ).toEqual({
      workspaceKey: 'rk_live_agent37',
      baseUrl: 'https://agent37-cast.agentrelay.com',
      source: 'project',
    });
  });

  it.each([
    'https://agent37-cast.agentrelay.com/path',
    'https://agent37-cast.agentrelay.com?query=1',
    'https://agent37-cast.agentrelay.com#fragment',
    'https://user:pass@agent37-cast.agentrelay.com',
    'https://agent37-cast.agentrelay.com:443',
    'https://agent37-cast.agentrelay.com:444',
    'https://agent37-cast.agentrelay.com/%2e%2e',
    'https://agent37-cast.agentrelay.com.attacker.example',
  ])('rejects an unsafe requested URL before pairing it with a persisted route-scoped key', (baseUrl) => {
    writeProjectWorkspaceKey(projectDataDir(), 'rk_live_canonical', {
      workspaceId: 'rw_abc',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_agent37',
    });

    expect(() => resolveWorkspaceTransport({ baseUrl, env: { AGENT_RELAY_HOME: dir } })).toThrow(
      /trusted origin|does not match/
    );
  });
});
