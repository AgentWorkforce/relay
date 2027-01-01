import { inspect } from 'node:util';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const relaycastMocks = vi.hoisted(() => {
  const createWorkspace = vi.fn();
  const relayCast = vi.fn().mockImplementation(function (config: Record<string, unknown>) {
    return {
      config,
      agents: {
        list: vi.fn(async () => []),
        get: vi.fn(),
        register: vi.fn(),
        update: vi.fn(),
        delete: vi.fn(),
        presence: vi.fn(async () => []),
      },
      channels: {
        list: vi.fn(async () => []),
        get: vi.fn(),
      },
      messages: {
        list: vi.fn(async () => []),
        get: vi.fn(),
        thread: vi.fn(),
        reactions: vi.fn(async () => []),
      },
    };
  });

  return { createWorkspace, relayCast };
});

vi.mock('@relaycast/sdk', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@relaycast/sdk')>();
  relaycastMocks.relayCast.createWorkspace = relaycastMocks.createWorkspace;
  return { ...actual, RelayCast: relaycastMocks.relayCast };
});

import { AgentRelay } from '../index.js';
import { relaycastTelemetryOptions } from '../relaycast-telemetry.js';

describe('AgentRelay workspace setup', () => {
  beforeEach(() => {
    vi.stubEnv('AGENT_RELAY_TELEMETRY_DISABLED', '');
    vi.stubEnv('DO_NOT_TRACK', '');
    vi.stubEnv('AGENT_RELAY_ORIGIN_ACTOR', '');
    vi.stubEnv('AGENT_RELAY_USER_ID', '');
    vi.stubEnv('AGENT_RELAY_MACHINE_ID', '');
    vi.stubEnv('AGENT_RELAY_ORG_ID', '');
    vi.stubEnv('AGENT_RELAY_ORG_SLUG', '');
    vi.stubEnv('CLOUD_API_ACCESS_TOKEN', '');
    vi.stubEnv('AGENT_RELAY_HARNESS', '');
    vi.stubEnv('AGENT_RELAY_ORCHESTRATOR_HARNESS', '');
    vi.stubEnv('RELAYCAST_HARNESS', '');
    vi.stubEnv('X_RELAYCAST_HARNESS', '');
    vi.stubEnv('AGENT_RELAY_DISTINCT_ID', '');
  });

  afterEach(() => {
    relaycastMocks.createWorkspace.mockReset();
    relaycastMocks.relayCast.mockClear();
    vi.unstubAllEnvs();
    vi.unstubAllGlobals();
  });

  it('creates a workspace and initializes messaging with its workspace key', async () => {
    relaycastMocks.createWorkspace.mockResolvedValue({
      workspaceKey: 'rk_live_created',
      workspaceName: 'Ops',
    });

    const relay = await AgentRelay.createWorkspace({
      name: 'Ops',
      baseUrl: 'https://api.example.test',
    });

    expect(relaycastMocks.createWorkspace).toHaveBeenCalledWith('Ops', {
      baseUrl: 'https://api.example.test',
    });
    expect(relay.workspaceKey).toBe('rk_live_created');
    expect(relaycastMocks.relayCast).toHaveBeenCalledWith({
      apiKey: 'rk_live_created',
      baseUrl: 'https://api.example.test',
    });
  });

  it('throws a typed transport_error when the response lacks a workspace key', async () => {
    relaycastMocks.createWorkspace.mockResolvedValue({ workspaceName: 'Ops' });

    await expect(AgentRelay.createWorkspace({ name: 'Ops' })).rejects.toMatchObject({
      name: 'RelayError',
      code: 'transport_error',
      retryable: false,
    });
  });

  it('accepts workspaceKey without requiring an apiKey option', async () => {
    const relay = new AgentRelay({
      workspaceKey: 'rk_live_existing',
      baseUrl: 'https://api.example.test',
    });

    expect(relay.workspaceKey).toBe('rk_live_existing');
    expect(relaycastMocks.relayCast).toHaveBeenCalledWith({
      apiKey: 'rk_live_existing',
      baseUrl: 'https://api.example.test',
    });
  });

  it('uses an agent token as the only Relaycast transport credential', () => {
    const relay = new AgentRelay({
      agentToken: 'at_live_participant_scoped',
      baseUrl: 'https://api.example.test',
    });

    expect(relay.workspaceKey).toBeUndefined();
    expect(relaycastMocks.relayCast).toHaveBeenCalledWith({
      apiKey: 'at_live_participant_scoped',
      baseUrl: 'https://api.example.test',
    });
  });

  it('redacts credentials from JSON, object spread, and Node inspection', () => {
    const relay = new AgentRelay({
      workspaceKey: 'rk_live_owner_marker',
      agentToken: 'at_live_agent_marker',
      observerToken: 'ot_live_observer_marker',
      baseUrl: 'https://user:password@example.test',
    });

    const rendered = [
      JSON.stringify(relay),
      JSON.stringify({ ...relay }),
      inspect(relay),
      inspect({ ...relay }),
    ].join('\n');

    expect(rendered).not.toContain('rk_live_owner_marker');
    expect(rendered).not.toContain('at_live_agent_marker');
    expect(rendered).not.toContain('ot_live_observer_marker');
    expect(rendered).not.toContain('password');
    expect(JSON.parse(JSON.stringify(relay))).toEqual({
      type: 'AgentRelay',
      authenticated: true,
    });
  });

  it('passes explicit Relaycast telemetry through existing workspace clients', () => {
    const relay = new AgentRelay({
      workspaceKey: 'rk_live_existing',
      baseUrl: 'https://api.example.test',
      originActor: 'agent-relay-cli/agent/claude-code',
      agentRelayDistinctId: 'distinct_test',
    });

    expect(relay.workspaceKey).toBe('rk_live_existing');
    expect(relaycastMocks.relayCast).toHaveBeenCalledWith({
      apiKey: 'rk_live_existing',
      baseUrl: 'https://api.example.test',
      originActor: 'agent-relay-cli/agent/claude-code',
      agentRelayDistinctId: 'distinct_test',
    });
  });

  it('passes Relaycast telemetry through createWorkspace bootstrap and clients', async () => {
    relaycastMocks.createWorkspace.mockResolvedValue({
      workspaceKey: 'rk_live_created',
      workspaceName: 'Ops',
    });

    const relay = await AgentRelay.createWorkspace({
      name: 'Ops',
      baseUrl: 'https://api.example.test',
      originActor: 'agent-relay-cli/agent/claude-code',
      agentRelayDistinctId: 'distinct_test',
    });

    expect(relaycastMocks.createWorkspace).toHaveBeenCalledWith('Ops', {
      baseUrl: 'https://api.example.test',
      agentRelayDistinctId: 'distinct_test',
    });
    expect(relay.workspaceKey).toBe('rk_live_created');
    expect(relaycastMocks.relayCast).toHaveBeenCalledWith({
      apiKey: 'rk_live_created',
      baseUrl: 'https://api.example.test',
      originActor: 'agent-relay-cli/agent/claude-code',
      agentRelayDistinctId: 'distinct_test',
    });
  });

  it('uses Relaycast telemetry from environment variables when options omit it', () => {
    vi.stubEnv('AGENT_RELAY_ORIGIN_ACTOR', 'agent-relay-cli/agent/claude-code');
    vi.stubEnv('AGENT_RELAY_DISTINCT_ID', 'distinct_test');

    const relay = new AgentRelay({
      workspaceKey: 'rk_live_existing',
      baseUrl: 'https://api.example.test',
    });

    expect(relay.workspaceKey).toBe('rk_live_existing');
    expect(relaycastMocks.relayCast).toHaveBeenCalledWith({
      apiKey: 'rk_live_existing',
      baseUrl: 'https://api.example.test',
      originActor: 'agent-relay-cli/agent/claude-code',
      agentRelayDistinctId: 'distinct_test',
    });
  });

  it('suppresses inherited and explicit analytics hints when opted out', () => {
    expect(
      relaycastTelemetryOptions(
        { agentRelayUserId: 'usr_explicit' },
        {
          AGENT_RELAY_USER_ID: 'usr_inherited',
          DO_NOT_TRACK: '1',
          AGENT_RELAY_TELEMETRY_DISABLED: '0',
        }
      )
    ).toEqual({});
  });

  it('does not forward local A identity hints for delegated B credentials', () => {
    expect(
      relaycastTelemetryOptions(
        { agentRelayUserId: 'usr_A' },
        {
          AGENT_RELAY_USER_ID: 'usr_A',
          AGENT_RELAY_ORG_ID: 'org_A',
          CLOUD_API_ACCESS_TOKEN: 'synthetic-B',
        }
      )
    ).toEqual({});
  });

  it('keeps delegated actor and machine dimensions without stale local people', () => {
    expect(
      relaycastTelemetryOptions(
        {
          originActor: 'agent-relay-cli/agent/claude',
          agentRelayMachineId: 'machine',
          agentRelayUserId: 'usr_A',
          agentRelayDistinctId: 'usr_A',
          agentRelayOrgId: 'org_A',
        },
        {
          CLOUD_API_ACCESS_TOKEN: 'synthetic-B',
        }
      )
    ).toEqual({ originActor: 'agent-relay-cli/agent/claude', agentRelayMachineId: 'machine' });
  });

  it('does not turn a durable machine dimension into a person hint', () => {
    expect(relaycastTelemetryOptions({}, { AGENT_RELAY_MACHINE_ID: 'machine' })).toEqual({
      agentRelayMachineId: 'machine',
    });
  });

  it('does not require a Node process global for SDK client construction', () => {
    const originalProcess = globalThis.process;
    vi.stubGlobal('process', undefined);

    try {
      expect(relaycastTelemetryOptions()).toEqual({});
      const relay = new AgentRelay({
        workspaceKey: 'rk_live_existing',
        baseUrl: 'https://api.example.test',
      });

      expect(relay.workspaceKey).toBe('rk_live_existing');
      expect(relaycastMocks.relayCast).toHaveBeenCalledWith({
        apiKey: 'rk_live_existing',
        baseUrl: 'https://api.example.test',
      });
    } finally {
      vi.stubGlobal('process', originalProcess);
    }
  });
});
