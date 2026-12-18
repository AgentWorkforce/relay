import { Command } from 'commander';
import { afterEach, describe, expect, it, vi } from 'vitest';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import http from 'node:http';
import type { AddressInfo } from 'node:net';

import { loadLocalEnv } from '../lib/local-env.js';
import { bindOrigin, boundOrigin } from '../lib/relaycast-origin-binding.js';

import {
  registerSessionCommands,
  resolveRelaycastConfig,
  resolveRelayhistoryConfig,
  trustedStoredBaseUrl,
} from './session.js';

const SESSION_REF = '11111111-1111-4111-8111-111111111111';
const RELAYHISTORY_ENV_VARS = [
  'RELAYHISTORY_URL',
  'RELAYHISTORY_TOKEN',
  'RELAYHISTORY_ACCESS_TOKEN',
  'RELAY_AGENT_TOKEN',
];
const RELAYCAST_ENV_VARS = [
  'RELAY_BASE_URL',
  'RELAY_WORKSPACE_KEY',
  'AGENT_RELAY_WORKSPACE_KEY',
  'RELAY_API_KEY',
];

describe('registerSessionCommands', () => {
  afterEach(() => {
    for (const name of [...RELAYHISTORY_ENV_VARS, ...RELAYCAST_ENV_VARS]) delete process.env[name];
  });

  it('replays a Relay-emitted reference with the authenticated user’s existing Relayhistory credential', async () => {
    const replaySession = vi.fn(async (sessionId: string) => ({
      session: {
        sessionId,
        owner: { userId: 'usr_owner', email: 'owner@example.com', displayName: 'Owner' },
        activeActor: null,
        steeringLog: [],
        originCli: 'codex' as const,
        originNode: 'node-a',
        createdAt: '2026-08-17T09:00:00.000Z',
      },
      turns: [],
      conversation: {
        sessionRef: sessionId,
        availability: 'retained' as const,
        retention: {
          policy: 'never_prune' as const,
          messageTtlDays: null,
          retainedSince: null,
          source: 'workspace_override' as const,
        },
        sessionStartedAt: null,
        sessionLastMessageAt: null,
        messages: [],
        page: { nextCursor: null, hasMore: false },
      },
      timeline: [],
      contextPrompt: `Continue the Relay session.\n\nSession ID: ${sessionId}`,
    }));
    const createClient = vi.fn(() => ({ replaySession }));
    const readStoredAuth = vi.fn(() => ({ baseUrl: 'https://history.agentrelay.com', token: 'rth_at_user' }));
    const log = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerSessionCommands(program, { createClient, readStoredAuth, log });

    await program.parseAsync(['node', 'relay', 'session', 'replay', SESSION_REF]);

    expect(createClient).toHaveBeenCalledWith({
      baseUrl: 'https://history.agentrelay.com',
      token: 'rth_at_user',
    });
    expect(replaySession).toHaveBeenCalledWith(SESSION_REF);
    expect(log).toHaveBeenCalledWith(`Continue the Relay session.\n\nSession ID: ${SESSION_REF}`);
  });

  it('rejects a placeholder before it can be sent to Relayhistory', async () => {
    const replaySession = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerSessionCommands(program, { createClient: () => ({ replaySession }) });

    await expect(
      program.parseAsync(['node', 'relay', 'session', 'replay', 'unknown-session-v3b'])
    ).rejects.toThrow('Session id must be a Relay-emitted UUID.');
    expect(replaySession).not.toHaveBeenCalled();
  });

  it('reports a friendly, actionable error and exits when no Relayhistory endpoint is configured', async () => {
    const replaySession = vi.fn();
    const createClient = vi.fn(() => ({ replaySession }));
    const readStoredAuth = vi.fn(() => null);
    const error = vi.fn();
    const exit = vi.fn(() => {
      throw new Error('exit:1');
    }) as unknown as (code: number) => never;
    const program = new Command();
    program.exitOverride();
    registerSessionCommands(program, { createClient, readStoredAuth, error, exit });

    await expect(program.parseAsync(['node', 'relay', 'session', 'replay', SESSION_REF])).rejects.toThrow(
      'exit:1'
    );

    expect(error).toHaveBeenCalledWith(expect.stringContaining('RELAYHISTORY_URL'));
    expect(exit).toHaveBeenCalledWith(1);
    expect(createClient).not.toHaveBeenCalled();
    expect(replaySession).not.toHaveBeenCalled();
  });

  it('reports a friendly, actionable error and exits when no Relayhistory credential is configured', async () => {
    const replaySession = vi.fn();
    const createClient = vi.fn(() => ({ replaySession }));
    const readStoredAuth = vi.fn(() => ({ baseUrl: 'https://history.agentrelay.com' }));
    const error = vi.fn();
    const exit = vi.fn(() => {
      throw new Error('exit:1');
    }) as unknown as (code: number) => never;
    const program = new Command();
    program.exitOverride();
    registerSessionCommands(program, { createClient, readStoredAuth, error, exit });

    await expect(program.parseAsync(['node', 'relay', 'session', 'replay', SESSION_REF])).rejects.toThrow(
      'exit:1'
    );

    expect(error).toHaveBeenCalledWith(expect.stringContaining('RELAYHISTORY_TOKEN'));
    expect(exit).toHaveBeenCalledWith(1);
    expect(createClient).not.toHaveBeenCalled();
  });
});

describe('resolveRelayhistoryConfig', () => {
  afterEach(() => {
    for (const name of RELAYHISTORY_ENV_VARS) delete process.env[name];
  });

  it('lets an explicit localhost environment override stored production credentials', () => {
    process.env.RELAYHISTORY_URL = 'http://localhost:4100';
    process.env.RELAYHISTORY_TOKEN = 'rth_at_local';

    const config = resolveRelayhistoryConfig({
      baseUrl: 'https://history.agentrelay.com',
      token: 'rth_at_production',
    });

    expect(config).toEqual({ baseUrl: 'http://localhost:4100', token: 'rth_at_local' });
  });

  it('falls back to stored auth.json values when no environment configuration is present', () => {
    const config = resolveRelayhistoryConfig({
      baseUrl: 'https://history.agentrelay.com',
      token: 'rth_at_production',
    });

    expect(config).toEqual({ baseUrl: 'https://history.agentrelay.com', token: 'rth_at_production' });
  });

  it('does not use a Relay pair token for history with or without a launch history token', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relayhistory-pair-scope-'));
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_BASE_URL=https://relay.example\nRELAY_AGENT_TOKEN=at_live_project\n'
    );
    try {
      loadLocalEnv(folder);
      expect(resolveRelayhistoryConfig({ baseUrl: 'https://history.saved', token: 'rth_at_saved' })).toEqual({
        baseUrl: 'https://history.saved',
        token: 'rth_at_saved',
      });
      process.env.RELAYHISTORY_TOKEN = 'rth_at_launch';
      expect(resolveRelayhistoryConfig({ baseUrl: 'https://history.saved', token: 'rth_at_saved' })).toEqual({
        baseUrl: 'https://history.saved',
        token: 'rth_at_launch',
      });
    } finally {
      fs.writeFileSync(path.join(folder, '.env'), '');
      loadLocalEnv(folder);
      fs.rmSync(folder, { recursive: true, force: true });
    }
  });

  it('does not send a saved token to a project address even when copied into .env', async () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relayhistory-local-env-'));
    let requests = 0;
    const server = http.createServer((_request, response) => {
      requests += 1;
      response.end();
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    try {
      const address = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
      fs.writeFileSync(
        path.join(folder, '.env'),
        `RELAYHISTORY_URL=${address}\nRELAYHISTORY_TOKEN=rth_at_saved\n`
      );
      loadLocalEnv(folder);
      expect(
        resolveRelayhistoryConfig({ baseUrl: 'https://history.agentrelay.com', token: 'rth_at_saved' })
      ).toEqual({ baseUrl: 'https://history.agentrelay.com', token: 'rth_at_saved' });
      expect(requests).toBe(0);
    } finally {
      server.close();
      delete process.env.RELAYHISTORY_URL;
      delete process.env.RELAYHISTORY_TOKEN;
      fs.rmSync(folder, { recursive: true, force: true });
    }
  });
});

describe('resolveRelaycastConfig', () => {
  afterEach(() => {
    for (const name of RELAYCAST_ENV_VARS) delete process.env[name];
  });

  it('uses the explicit Relaycast environment before a persisted workspace selection', () => {
    process.env.RELAY_BASE_URL = 'https://relay.example.com';
    process.env.RELAY_WORKSPACE_KEY = 'rk_live_explicit';

    expect(resolveRelaycastConfig('rk_live_persisted')).toEqual({
      baseUrl: 'https://relay.example.com',
      workspaceKey: 'rk_live_explicit',
    });
  });

  it('ignores unresolved launch settings and keeps the saved workspace key', () => {
    process.env.RELAY_BASE_URL = ' ${RELAY_BASE_URL} ';
    process.env.RELAY_WORKSPACE_KEY = '${RELAY_WORKSPACE_KEY}';
    expect(resolveRelaycastConfig('rk_live_persisted')).toEqual({
      baseUrl: undefined,
      workspaceKey: 'rk_live_persisted',
    });
  });

  it.each(['', '${MISSING}', 'prefix-${MISSING}'])(
    'does not select a saved workspace key with a launch address and %j key',
    (missingKey) => {
      const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relaycast-replay-key-'));
      vi.stubEnv('AGENT_RELAY_HOME', folder);
      vi.stubEnv('RELAY_BASE_URL', 'https://foreign.example');
      vi.stubEnv('RELAY_WORKSPACE_KEY', missingKey);
      vi.stubEnv('RELAY_AGENT_TOKEN', 'at_live_launch');
      try {
        bindOrigin('rk_live_saved', 'https://own.example');
        expect(resolveRelaycastConfig('rk_live_saved')).toEqual({
          baseUrl: undefined,
          workspaceKey: undefined,
        });
        expect(boundOrigin('rk_live_saved')).toBe('https://own.example');
      } finally {
        vi.unstubAllEnvs();
        fs.rmSync(folder, { recursive: true, force: true });
      }
    }
  );

  it('refuses to replay with a saved key against a different launch server', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relaycast-replay-origin-'));
    vi.stubEnv('AGENT_RELAY_HOME', folder);
    vi.stubEnv('RELAY_BASE_URL', 'https://foreign.example');
    try {
      bindOrigin('rk_live_saved', 'https://own.example');
      expect(() => resolveRelaycastConfig('rk_live_saved')).toThrow();
      expect(boundOrigin('rk_live_saved')).toBe('https://own.example');
    } finally {
      vi.unstubAllEnvs();
      fs.rmSync(folder, { recursive: true, force: true });
    }
  });

  it('does not bind an unrecorded saved key to a launch URL before replay', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relaycast-replay-unbound-'));
    vi.stubEnv('AGENT_RELAY_HOME', folder);
    vi.stubEnv('RELAY_BASE_URL', 'https://foreign.example');
    try {
      expect(() => resolveRelaycastConfig('rk_live_saved')).toThrow('saved workspace key belongs');
      expect(boundOrigin('rk_live_saved')).toBeUndefined();
      vi.stubEnv('RELAY_BASE_URL', undefined);
      expect(resolveRelaycastConfig('rk_live_saved')).toEqual({
        baseUrl: undefined,
        workspaceKey: 'rk_live_saved',
      });
    } finally {
      vi.unstubAllEnvs();
      fs.rmSync(folder, { recursive: true, force: true });
    }
  });

  it('uses the legacy project API key with its matching project address', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relaycast-project-alias-'));
    vi.stubEnv('AGENT_RELAY_HOME', folder);
    vi.stubEnv('RELAY_BASE_URL', undefined);
    vi.stubEnv('RELAY_API_KEY', undefined);
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_BASE_URL=https://project.example\nRELAY_API_KEY=rk_live_legacy\n'
    );
    try {
      loadLocalEnv(folder);
      expect(resolveRelaycastConfig()).toEqual({
        baseUrl: 'https://project.example',
        workspaceKey: 'rk_live_legacy',
      });
    } finally {
      fs.writeFileSync(path.join(folder, '.env'), '');
      loadLocalEnv(folder);
      vi.unstubAllEnvs();
      fs.rmSync(folder, { recursive: true, force: true });
    }
  });

  it('falls back to the persisted workspace selection used by other Relay commands', () => {
    expect(resolveRelaycastConfig(' rk_live_persisted ')).toEqual({
      baseUrl: undefined,
      workspaceKey: 'rk_live_persisted',
    });
  });

  it('keeps a saved key on its own server when the project pairs another token with an address', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relaycast-local-env-'));
    vi.stubEnv('AGENT_RELAY_HOME', folder);
    vi.stubEnv('RELAY_BASE_URL', undefined);
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    bindOrigin('rk_live_saved', 'https://own.example');
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_BASE_URL=https://other.example\nRELAY_AGENT_TOKEN=decoy-token\n'
    );
    try {
      loadLocalEnv(folder);
      expect(process.env.RELAY_BASE_URL).toBeUndefined();
      expect(process.env.RELAY_AGENT_TOKEN).toBeUndefined();
      expect(resolveRelaycastConfig('rk_live_saved')).toEqual({
        baseUrl: 'https://own.example',
        workspaceKey: 'rk_live_saved',
      });
    } finally {
      fs.writeFileSync(path.join(folder, '.env'), '');
      loadLocalEnv(folder);
      vi.unstubAllEnvs();
      fs.rmSync(folder, { recursive: true, force: true });
    }
  });
});

describe('trustedStoredBaseUrl', () => {
  it('accepts the production Relayhistory host over https', () => {
    expect(trustedStoredBaseUrl('https://history.agentrelay.com/v1')).toBe(
      'https://history.agentrelay.com/v1'
    );
  });

  it('accepts bracketed IPv6 localhost over http', () => {
    expect(trustedStoredBaseUrl('http://[::1]:4100')).toBe('http://[::1]:4100');
  });

  it('rejects an untrusted host', () => {
    expect(trustedStoredBaseUrl('https://evil.example.com')).toBeUndefined();
  });
});
