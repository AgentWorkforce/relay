import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import os from 'node:os';
import path from 'node:path';

import { DEFAULT_AGENT_REGISTRATION_TIMEOUT_MS } from './lib/agent-registration.js';

type LoadOptions = {
  connectThrows?: boolean;
  forceEntrypoint?: boolean;
  persistedWorkspaceKey?: string;
  // Registration behavior in place before module load, for entrypoint tests.
  registerImpl?: RelayBehavior['registerImpl'];
  sharedSessionToolNames?: string[];
  workspaceSpawnResult?: Record<string, unknown>;
};

type RelayBehavior = {
  createWorkspaceImpl: (name: string) => Promise<Record<string, unknown>>;
  inboxImpl: (token: string) => Promise<unknown>;
  registerImpl: (input: { name: string; type?: string }) => Promise<{ name?: string; token: string }>;
  releaseImpl: (input: {
    name: string;
    reason?: string;
    deleteAgent?: boolean;
  }) => Promise<Record<string, unknown>>;
  sendImpl: (token: string, channel: string, text: string) => Promise<unknown>;
};

function assertToolsListDiscoversAndStripsMetadata(
  toolsList: { tools?: Array<Record<string, unknown>> } | undefined
) {
  expect(toolsList?.tools?.map((tool) => tool.name)).toEqual(
    expect.arrayContaining(['post_message', 'send_dm', 'check_inbox'])
  );
  for (const tool of toolsList?.tools ?? []) {
    expect(tool).not.toHaveProperty('execution');
    expect(tool).not.toHaveProperty('outputSchema');
    expect(tool).not.toHaveProperty('_meta');
  }
}

async function loadAgentRelayMcpModule(options: LoadOptions = {}) {
  vi.resetModules();

  const originalArgv = process.argv;
  if (options.forceEntrypoint) {
    process.argv = ['node', '/entry'];
    const realpathSync = vi.fn(() => '/entry');
    vi.doMock('node:fs', async (importOriginal) => {
      const actual = await importOriginal<typeof import('node:fs')>();
      return { ...actual, default: { ...actual, realpathSync }, realpathSync };
    });
  } else {
    // resetModules keeps mocks registered, so a later load would run as the entrypoint too.
    vi.doUnmock('node:fs');
  }

  const serverInstances: FakeMcpServer[] = [];
  const telemetryTrack = vi.fn();
  const telemetryInit = vi.fn();
  const telemetryShutdown = vi.fn(async () => undefined);
  // Returns a result object describing what the write changed beyond the key.
  const persistWorkspaceSession = vi.fn(() => ({}));
  const resolveWorkspaceSessionKey = vi.fn(() => options.persistedWorkspaceKey);
  const validateWorkspaceSessionName = vi.fn((name: string) => {
    const trimmed = name.trim();
    if (!trimmed) throw new Error('Workspace name is required.');
    return trimmed;
  });
  const relayInstances: Array<{
    config: Record<string, unknown>;
    registerOrRotate: ReturnType<typeof vi.fn>;
    agentsList: ReturnType<typeof vi.fn>;
    nodesList: ReturnType<typeof vi.fn>;
    spawn: ReturnType<typeof vi.fn>;
    release: ReturnType<typeof vi.fn>;
    as: ReturnType<typeof vi.fn>;
  }> = [];
  const agentClients: ReturnType<typeof createAgentClient>[] = [];
  const behavior: RelayBehavior = {
    createWorkspaceImpl: vi.fn(async () => ({
      workspaceKey: 'rk_live_created',
      workspaceName: 'Test Workspace',
    })),
    inboxImpl: vi.fn(async () => ({
      unreadChannels: [],
      mentions: [],
      unreadDms: [],
      recentReactions: [],
    })),
    registerImpl: options.registerImpl ?? vi.fn(async ({ name }) => ({ name, token: `at_live_${name}` })),
    releaseImpl: vi.fn(async (input) => ({
      name: input.name,
      released: true,
      deleted: Boolean(input.deleteAgent),
      reason: input.reason ?? null,
    })),
    sendImpl: vi.fn(async (_token, channel, text) => ({ id: 'msg_1', channel, text })),
  };

  class FakeTransport {}

  class FakeMcpServer {
    readonly options: unknown;
    readonly tools = new Map<
      string,
      { config: unknown; handler: (input: any, extra?: any) => Promise<any> }
    >();
    readonly prompts = new Map<string, { config: unknown; handler: () => Promise<any> }>();
    readonly resources = new Map<
      string,
      { uriOrTemplate: unknown; config: unknown; handler: (...args: any[]) => Promise<any> }
    >();
    readonly connect = vi.fn(async (_transport: unknown) => {
      if (options.connectThrows) {
        throw new Error('stdio connect failed');
      }
    });
    readonly server: {
      _requestHandlers: Map<string, (req: unknown, extra: unknown) => Promise<any>>;
      setRequestHandler: ReturnType<typeof vi.fn>;
      sendResourceUpdated: ReturnType<typeof vi.fn>;
    };
    listToolsHandler?: (req: unknown, extra: unknown) => Promise<{ tools?: Array<Record<string, unknown>> }>;

    constructor(_info: unknown, capabilities: unknown) {
      this.options = capabilities;
      this.server = {
        _requestHandlers: new Map([
          [
            'tools/list',
            // Derived from `this.tools` (populated by registerTool calls
            // made after this constructor runs, but before this handler is
            // invoked) so the response reflects every registered tool, not
            // just one hardcoded name. Each entry carries the same
            // execution/outputSchema/_meta fields the real MCP SDK exposes,
            // so tests can assert the production wrapper strips them.
            vi.fn(async () => ({
              tools: [...this.tools.entries()].map(([name, { config }]) => {
                const { title, description } = (config ?? {}) as {
                  title?: string;
                  description?: string;
                };
                return {
                  name,
                  title: title ?? name,
                  description: description ?? `Tool ${name}`,
                  execution: { hidden: true },
                  outputSchema: { type: 'object' },
                  _meta: { hidden: true },
                };
              }),
            })),
          ],
        ]),
        setRequestHandler: vi.fn(
          (schema: unknown, handler: (req: unknown, extra: unknown) => Promise<any>) => {
            const method =
              (schema as { method?: string; type?: string }).method ?? (schema as { type?: string }).type;
            if (method) {
              this.server._requestHandlers.set(method, handler);
            }
            if (method === 'tools/list') {
              this.listToolsHandler = handler;
            }
          }
        ),
        sendResourceUpdated: vi.fn(async (_payload: unknown) => undefined),
      };
      serverInstances.push(this);
    }

    registerTool(name: string, config: unknown, handler: (input: any, extra?: any) => Promise<any>): void {
      this.tools.set(name, { config, handler });
    }

    registerPrompt(name: string, config: unknown, handler: () => Promise<any>): void {
      this.prompts.set(name, { config, handler });
    }

    registerResource(
      name: string,
      uriOrTemplate: unknown,
      config: unknown,
      handler: (...args: any[]) => Promise<any>
    ): void {
      this.resources.set(name, { uriOrTemplate, config, handler });
    }
  }

  const createAgentClient = (token: string) => ({
    token,
    actions: {
      invoke: vi.fn(async (name: string, input: unknown) => ({
        invocationId: 'inv_1',
        actionName: name,
        input,
      })),
      getInvocation: vi.fn(async (name: string, invocationId: string) => ({
        invocationId,
        actionName: name,
        status: 'completed',
        output: { spawned: true, ready: true },
      })),
    },
    send: vi.fn(async (channel: string, text: string) => behavior.sendImpl(token, channel, text)),
    messages: vi.fn(async () => []),
    reply: vi.fn(async (messageId: string, text: string) => ({ id: 'reply_1', messageId, text })),
    thread: vi.fn(async () => ({ parent: {}, replies: [] })),
    dm: vi.fn(async (to: string, text: string) => ({ id: 'dm_1', to, text })),
    dms: {
      conversations: vi.fn(async () => []),
      messages: vi.fn(async () => []),
      createGroup: vi.fn(async () => ({ id: 'group_1' })),
      sendMessage: vi.fn(async () => ({ id: 'group_msg_1' })),
    },
    channels: {
      create: vi.fn(async (data: unknown) => data),
      list: vi.fn(async () => []),
      join: vi.fn(async () => ({})),
      leave: vi.fn(async () => ({})),
      invite: vi.fn(async () => ({})),
      setTopic: vi.fn(async (channel: string, topic: string) => ({ channel, topic })),
      archive: vi.fn(async () => ({})),
    },
    react: vi.fn(async () => ({})),
    unreact: vi.fn(async () => ({})),
    search: vi.fn(async () => []),
    inbox: vi.fn(async () => behavior.inboxImpl(token)),
    markRead: vi.fn(async () => ({})),
    readers: vi.fn(async () => []),
  });

  const RelayCast = vi.fn(function (this: unknown, config: Record<string, unknown>) {
    const registerOrRotate = vi.fn(async (input: { name: string; type?: string }) =>
      behavior.registerImpl(input)
    );
    const agentsList = vi.fn(async () => []);
    const nodesList = vi.fn(async () => [
      {
        name: 'node-a',
        status: 'online',
        capabilities: [{ name: 'spawn:codex' }],
      },
    ]);
    const spawn = vi.fn(async (input: unknown) => options.workspaceSpawnResult ?? { spawned: true, input });
    const release = vi.fn((input: { name: string; reason?: string; deleteAgent?: boolean }) =>
      behavior.releaseImpl(input)
    );
    const as = vi.fn((token: string) => {
      const client = createAgentClient(token);
      agentClients.push(client);
      return client;
    });
    relayInstances.push({ config, registerOrRotate, agentsList, nodesList, spawn, release, as });
    return {
      agents: {
        registerOrRotate,
        list: agentsList,
        spawn,
        release,
      },
      nodes: {
        list: nodesList,
      },
      as,
    };
  }) as any;
  RelayCast.createWorkspace = vi.fn((name: string) => behavior.createWorkspaceImpl(name));

  // The query_nodes tool constructs `new AgentRelay(...)` from @agent-relay/sdk
  // and calls `.nodes.list()`. AgentRelay wraps @relaycast/sdk internally, so
  // mocking only @relaycast/sdk leaves this path dependent on the two packages
  // resolving the SAME physical @relaycast/sdk copy. A fresh publish-time
  // `npm install` can nest a duplicate @relaycast/sdk under packages/sdk, at
  // which point AgentRelay's internal client is the real (unmocked) one and the
  // call escapes to a live HTTP request. Mock the direct boundary so the test is
  // independent of node_modules hoisting.
  const agentRelayNodesList = vi.fn(async (_query?: { capability?: string; name?: string }) => [
    {
      name: 'node-a',
      status: 'online',
      capabilities: [{ name: 'spawn:codex' }],
    },
  ]);
  const agentRelayMessagingCommands = {
    invoke: vi.fn(async (name: string, input: unknown) => ({
      invocationId: 'inv_1',
      actionName: name,
      input,
    })),
    getInvocation: vi.fn(async (name: string, invocationId: string) => ({
      invocationId,
      actionName: name,
      status: 'completed',
      output: { spawned: true, ready: true },
    })),
  };
  const agentRelayNodesGet = vi.fn(
    async (name: string) => (await agentRelayNodesList()).find((node) => node.name === name) ?? null
  );
  const agentRelayAgentsGet = vi.fn(async (): Promise<unknown> => {
    throw { status: 404 };
  });
  const agentRelayAgentsList = vi.fn(async (): Promise<Array<{ name: string }>> => []);
  const AgentRelayMock = vi.fn(function (this: unknown) {
    return {
      nodes: { list: agentRelayNodesList, get: agentRelayNodesGet },
      agents: { get: agentRelayAgentsGet, list: agentRelayAgentsList },
      messaging: {
        commands: agentRelayMessagingCommands,
      },
    };
  }) as any;

  vi.doMock('@modelcontextprotocol/sdk/server/mcp.js', () => ({
    McpServer: FakeMcpServer,
    ResourceTemplate: class ResourceTemplate {
      constructor(
        public readonly uriTemplate: string,
        public readonly options: { list?: unknown }
      ) {}
    },
  }));
  vi.doMock('@modelcontextprotocol/sdk/server/stdio.js', () => ({ StdioServerTransport: FakeTransport }));
  vi.doMock('@modelcontextprotocol/sdk/types.js', () => ({
    CallToolRequestSchema: { method: 'tools/call' },
    ListToolsRequestSchema: { method: 'tools/list' },
    SubscribeRequestSchema: { method: 'resources/subscribe' },
    UnsubscribeRequestSchema: { method: 'resources/unsubscribe' },
  }));
  vi.doMock('./mcp/shared-sessions-client.js', async (importOriginal) => {
    const actual = await importOriginal<typeof import('./mcp/shared-sessions-client.js')>();
    return {
      ...actual,
      SharedSessionsMcpClient: class SharedSessionsMcpClient {
        async listTools() {
          return (
            options.sharedSessionToolNames ?? [
              'search_shared_sessions',
              'get_shared_session',
              'get_shared_session_context',
            ]
          ).map((name) => ({ name, inputSchema: { type: 'object' as const } }));
        }

        async callTool(name: string) {
          throw new Error(`Unexpected shared-session tool call: ${name}`);
        }
      },
    };
  });
  vi.doMock('@relaycast/sdk', async () => ({
    ...(await vi.importActual<Record<string, unknown>>('@relaycast/sdk')),
    RelayCast,
    SDK_VERSION: 'test-sdk-version',
  }));
  vi.doMock('@agent-relay/sdk', async () => {
    const actual = await vi.importActual<Record<string, unknown>>('@agent-relay/sdk');
    // A real realtime client keeps reconnecting after its test ends, and a
    // reconnect's connect timeout then lands on a later test's fake clock.
    const createRealtimeClient = () => ({
      on: () => () => undefined,
      connect: () => undefined,
      disconnect: () => undefined,
    });
    return { ...actual, AgentRelay: AgentRelayMock, createRealtimeClient };
  });
  vi.doMock('./telemetry/index.js', () => ({
    initTelemetry: telemetryInit,
    shutdown: telemetryShutdown,
    track: telemetryTrack,
  }));
  vi.doMock('./lib/workspace-session.js', async (importOriginal) => ({
    persistWorkspaceSession,
    // The real formatter, not a copy, so the warning these tools return cannot
    // drift away from what the CLI prints for the same event.
    describeClearedEnrollment: (await importOriginal<typeof import('./lib/workspace-session.js')>())
      .describeClearedEnrollment,
    resolveWorkspaceSessionKey,
    validateWorkspaceSessionName,
  }));

  const mod = await import('./agent-relay-mcp.js');
  if (options.forceEntrypoint) {
    process.argv = originalArgv;
  }

  return {
    mod,
    mocks: {
      behavior,
      serverInstances,
      relayInstances,
      telemetryTrack,
      telemetryInit,
      telemetryShutdown,
      persistWorkspaceSession,
      resolveWorkspaceSessionKey,
      validateWorkspaceSessionName,
      RelayCast,
      FakeTransport,
      agentRelayMessagingCommands,
      agentRelayNodesList,
      agentRelayNodesGet,
      agentRelayAgentsGet,
      agentRelayAgentsList,
      agentClients,
    },
  };
}

beforeEach(() => {
  for (const name of [
    'RELAY_BASE_URL',
    'RELAY_WORKSPACE_KEY',
    'AGENT_RELAY_WORKSPACE_KEY',
    'RELAY_API_KEY',
    'RELAY_AGENT_TOKEN',
    'RELAYHISTORY_URL',
    'RELAYHISTORY_TOKEN',
    'RELAYHISTORY_ACCESS_TOKEN',
  ]) {
    vi.stubEnv(name, undefined);
  }
  vi.stubEnv('AGENT_RELAY_HARNESS', '');
  vi.stubEnv('AGENT_RELAY_ORCHESTRATOR_HARNESS', '');
  vi.stubEnv('RELAYCAST_HARNESS', '');
  vi.stubEnv('X_RELAYCAST_HARNESS', '');
  vi.stubEnv('AGENT_RELAY_DISTINCT_ID', '');
  vi.stubEnv('AGENT_RELAY_MACHINE_ID', '');
  vi.stubEnv('AGENT_RELAY_USER_ID', '');
  vi.stubEnv('AGENT_RELAY_ORG_ID', '');
  vi.stubEnv('AGENT_RELAY_ORG_SLUG', '');
  vi.stubEnv('AGENT_RELAY_USER_EMAIL', '');
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllEnvs();
  vi.unstubAllGlobals();
});

describe('agent-relay-mcp startup helpers', () => {
  // relay#1930 review (CodeRabbit): a retained spawn key is scoped to the
  // acting identity, so a key reused after register_agent moves the session
  // default starts that identity's own spawn instead of replaying the first.
  it('scopes a retained spawn idempotency key to the acting identity', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_scope',
      agentToken: 'at_live_fleet',
      agentName: 'orchestrator',
    });
    const server = mocks.serverInstances[0];
    const spawn = server.tools.get('spawn')!.handler;
    const input = { name: 'ScopedWorker', cli: 'codex', idempotency_key: 'same-key' };
    await spawn(input, { sessionId: 'mcp-session', requestId: 1 });
    await spawn(input, { sessionId: 'mcp-session', requestId: 2 });
    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledTimes(1);

    await server.tools.get('register_agent')!.handler({ name: 'WorkerB' });
    mocks.agentRelayMessagingCommands.invoke.mockResolvedValueOnce({
      invocationId: 'inv_scoped',
      actionName: 'spawn',
    });
    await spawn(input, { sessionId: 'mcp-session', requestId: 3 });
    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledTimes(2);
    // Three spawns through the real confirmation path; allow for a loaded host.
  }, 20_000);

  it('coalesces replayed MCP request ids without collapsing separate same-name spawns', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const spawn = mocks.serverInstances[0].tools.get('spawn')!.handler;

    const input = { name: 'ReplayWorker', cli: 'codex' };
    const extra = { sessionId: 'mcp-session', requestId: 41 };
    const [first, replay] = await Promise.all([spawn(input, extra), spawn(input, extra)]);

    expect(first).toEqual(replay);
    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledTimes(1);

    mocks.agentRelayMessagingCommands.getInvocation.mockResolvedValueOnce({
      invocationId: 'inv_2',
      actionName: 'spawn',
      status: 'failed',
      error: 'spawn_agent_name_in_use',
    });
    mocks.agentRelayMessagingCommands.invoke.mockResolvedValueOnce({
      invocationId: 'inv_2',
      actionName: 'spawn',
    });
    const collision = await spawn(input, { sessionId: 'mcp-session', requestId: 42 });
    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledTimes(2);
    expect(collision).toMatchObject({
      isError: true,
      structuredContent: { error: { code: 'spawn_failed', message: 'spawn_agent_name_in_use' } },
    });
  });

  it('keeps numeric and string JSON-RPC request ids distinct', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const spawn = mocks.serverInstances[0].tools.get('spawn')!.handler;
    const input = { name: 'TypedRequestIdWorker', cli: 'codex' };

    await Promise.all([
      spawn(input, { sessionId: 'mcp-session', requestId: 41 }),
      spawn(input, { sessionId: 'mcp-session', requestId: '41' }),
    ]);

    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledTimes(2);
  });

  it('reuses a completed spawn result only for an explicit idempotency key', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const spawn = mocks.serverInstances[0].tools.get('spawn')!.handler;
    const input = {
      name: 'LostResponseWorker',
      cli: 'codex',
      idempotency_key: 'spawn-lost-response-1',
    };

    const first = await spawn(input, { sessionId: 'mcp-session', requestId: 81 });
    const retry = await spawn(input, { sessionId: 'mcp-session', requestId: 82 });

    expect(retry).toEqual(first);
    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledTimes(1);
  });

  it('allows a keyed retry after an upstream request rejects', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const spawn = mocks.serverInstances[0].tools.get('spawn')!.handler;
    const input = {
      name: 'TransientFailureWorker',
      cli: 'codex',
      idempotency_key: 'transient-spawn-1',
    };
    mocks.agentRelayMessagingCommands.invoke.mockRejectedValueOnce(new Error('temporary network failure'));

    await expect(spawn(input, { sessionId: 'mcp-session', requestId: 83 })).rejects.toThrow(
      'temporary network failure'
    );
    await spawn(input, { sessionId: 'mcp-session', requestId: 84 });

    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledTimes(2);
  });

  it('allows a completed JSON-RPC request id to be reused for a later idempotency key', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const spawn = mocks.serverInstances[0].tools.get('spawn')!.handler;
    const extra = { sessionId: 'mcp-session', requestId: 99 };

    await spawn({ name: 'FirstWorker', cli: 'codex', idempotency_key: 'first-logical-spawn' }, extra);
    await spawn({ name: 'SecondWorker', cli: 'codex', idempotency_key: 'second-logical-spawn' }, extra);

    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledTimes(2);
  });

  it('refuses a workspace key that belongs to another server than this MCP session', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    await expect(
      mocks.serverInstances[0].tools.get('set_workspace_key')!.handler({ workspace_key: 'ar_ws_elsewhere' })
    ).rejects.toThrow(/belongs to https:\/\/armadillo\.agentrelay\.com/);
  });

  it('accepts only the project key when the MCP session uses its paired address', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    const { loadLocalEnv } = await import('./lib/local-env.js');
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-mcp-pair-'));
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_BASE_URL=https://project.example\nRELAY_WORKSPACE_KEY=rk_live_project\n'
    );
    try {
      loadLocalEnv(folder);
      mod.createAgentRelayMcpServer({
        workspaceKey: 'rk_live_project',
        baseUrl: 'https://project.example',
        baseUrlSource: 'project',
      });
      const setKey = mocks.serverInstances[0].tools.get('set_workspace_key')!.handler;
      await expect(setKey({ workspace_key: 'rk_live_other' })).rejects.toThrow(
        'only its matching workspace key can be set'
      );
      expect(mocks.persistWorkspaceSession).not.toHaveBeenCalled();
      await expect(setKey({ workspace_key: 'rk_live_project' })).resolves.toBeDefined();
    } finally {
      fs.writeFileSync(path.join(folder, '.env'), '');
      loadLocalEnv(folder);
      fs.rmSync(folder, { recursive: true, force: true });
    }
  });

  it('allows a different key when the project pair is not the selected session', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    const { loadLocalEnv } = await import('./lib/local-env.js');
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-mcp-unused-pair-'));
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_BASE_URL=https://project.example\nRELAY_WORKSPACE_KEY=rk_live_project\n'
    );
    try {
      loadLocalEnv(folder);
      mod.createAgentRelayMcpServer({ workspaceKey: 'rk_live_saved', baseUrl: 'https://own.example' });
      await expect(
        mocks.serverInstances[0].tools.get('set_workspace_key')!.handler({ workspace_key: 'rk_live_other' })
      ).resolves.toBeDefined();
    } finally {
      fs.writeFileSync(path.join(folder, '.env'), '');
      loadLocalEnv(folder);
      fs.rmSync(folder, { recursive: true, force: true });
    }
  });

  it('reuses a completed add_agent result only for an explicit idempotency key', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    await mocks.serverInstances[0].tools.get('set_workspace_key')!.handler({
      workspace_key: 'rk_live_workspace',
    });
    const addAgent = mocks.serverInstances[0].tools.get('add_agent')!.handler;
    const input = {
      name: 'LostResponseLegacyWorker',
      cli: 'codex',
      task: 'do the work',
      idempotency_key: 'add-agent-lost-response-1',
    };

    const first = await addAgent(input, { sessionId: 'mcp-session', requestId: 91 });
    const retry = await addAgent(input, { sessionId: 'mcp-session', requestId: 92 });

    expect(retry).toEqual(first);
    expect(mocks.relayInstances.at(-1)!.spawn).toHaveBeenCalledTimes(1);
  });

  it('coalesces a replayed DM request while separate identical messages remain distinct', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const sendDm = mocks.serverInstances[0].tools.get('send_dm')!.handler;
    const input = { to: 'cli-support-lead', text: 'same text' };

    await Promise.all([
      sendDm(input, { sessionId: 'mcp-session', requestId: 71 }),
      sendDm(input, { sessionId: 'mcp-session', requestId: 71 }),
    ]);
    expect(mocks.agentClients.reduce((count, client) => count + client.dm.mock.calls.length, 0)).toBe(1);

    await sendDm(input, { sessionId: 'mcp-session', requestId: 72 });
    expect(mocks.agentClients.reduce((count, client) => count + client.dm.mock.calls.length, 0)).toBe(2);
  });

  it('reuses a completed DM receipt only for an explicit idempotency key', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const sendDm = mocks.serverInstances[0].tools.get('send_dm')!.handler;
    const input = {
      to: 'cli-support-lead',
      text: 'retry after a lost response',
      idempotency_key: 'dm-lost-response-1',
    };

    const first = await sendDm(input, { sessionId: 'mcp-session', requestId: 73 });
    const retry = await sendDm(input, { sessionId: 'mcp-session', requestId: 74 });

    expect(retry).toEqual(first);
    expect(mocks.agentClients.reduce((count, client) => count + client.dm.mock.calls.length, 0)).toBe(1);
    expect(mocks.agentClients.flatMap((client) => client.dm.mock.calls)).toEqual([
      [input.to, input.text, expect.objectContaining({ idempotencyKey: input.idempotency_key })],
    ]);
  });

  it('parses startup options and helper flags from the environment', async () => {
    const { mod } = await loadAgentRelayMcpModule();
    vi.stubEnv('RELAY_WORKSPACE_KEY', 'rk_live_env');
    vi.stubEnv('RELAY_BASE_URL', 'https://relay.example.com///');
    vi.stubEnv('RELAY_AGENT_TOKEN', 'at_live_env');
    vi.stubEnv('RELAY_AGENT_NAME', '');
    vi.stubEnv('RELAY_CLAW_NAME', 'FallbackClaw');
    vi.stubEnv('RELAY_AGENT_TYPE', 'human');
    vi.stubEnv('RELAY_STRICT_AGENT_NAME', ' yes ');
    vi.stubEnv('RELAY_SKIP_BOOTSTRAP', '1');

    expect(mod.normalizeBaseUrl('https://relay.example.com///')).toBe('https://relay.example.com');
    expect(mod.normalizeBaseUrl(`https://relay.example.com${'/'.repeat(1000)}`)).toBe(
      'https://relay.example.com'
    );
    expect(mod.normalizeBaseUrl(undefined)).toBeUndefined();
    expect(mod.envFlagEnabled(' on ')).toBe(true);
    expect(mod.envFlagEnabled('0')).toBe(false);
    expect(mod.normalizeAgentType('agent')).toBe('agent');
    expect(mod.normalizeAgentType('robot')).toBeUndefined();
    expect(mod.optionsFromEnv()).toEqual({
      workspaceKey: 'rk_live_env',
      baseUrl: 'https://relay.example.com///',
      baseUrlSource: 'explicit',
      agentToken: 'at_live_env',
      agentName: 'FallbackClaw',
      agentType: 'human',
      strictAgentName: true,
      skipBootstrap: true,
    });
  });

  it('resumes the persisted project workspace when no workspace env is set', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule({
      persistedWorkspaceKey: 'rk_live_persisted',
    });
    vi.stubEnv('RELAY_WORKSPACE_KEY', '');
    vi.stubEnv('AGENT_RELAY_WORKSPACE_KEY', '');
    vi.stubEnv('RELAY_API_KEY', '');
    vi.stubEnv('RELAY_AGENT_TOKEN', '');
    vi.stubEnv('RELAY_AGENT_NAME', '');
    vi.stubEnv('RELAY_CLAW_NAME', '');

    expect(mod.optionsFromEnv()).toMatchObject({
      workspaceKey: 'rk_live_persisted',
      agentName: undefined,
      autoRegister: { cwd: process.cwd() },
    });
    expect(mocks.resolveWorkspaceSessionKey).toHaveBeenCalledTimes(1);
  });

  it('does not pair a persisted workspace with an unbound ambient agent token', async () => {
    const { mod } = await loadAgentRelayMcpModule({
      persistedWorkspaceKey: 'rk_live_persisted',
    });
    vi.stubEnv('RELAY_WORKSPACE_KEY', '');
    vi.stubEnv('AGENT_RELAY_WORKSPACE_KEY', '');
    vi.stubEnv('RELAY_API_KEY', '');
    vi.stubEnv('RELAY_AGENT_TOKEN', 'at_live_stale_workspace');
    vi.stubEnv('RELAY_AGENT_NAME', '');
    vi.stubEnv('RELAY_CLAW_NAME', '');

    expect(mod.optionsFromEnv()).toMatchObject({
      workspaceKey: 'rk_live_persisted',
      agentToken: undefined,
      agentName: undefined,
      autoRegister: { cwd: process.cwd() },
    });
  });

  it('names a blank launch agent token before resuming a saved workspace at a launch address', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule({
      persistedWorkspaceKey: 'rk_live_persisted',
    });
    vi.stubEnv('RELAY_BASE_URL', 'https://relay.example.com');
    vi.stubEnv('RELAY_AGENT_TOKEN', '   ');

    expect(() => mod.optionsFromEnv()).toThrow(
      'RELAY_AGENT_TOKEN is set but empty or an unresolved placeholder.'
    );
    expect(mocks.resolveWorkspaceSessionKey).not.toHaveBeenCalled();
  });

  it('keeps an agent token paired with an explicitly configured agent-relay workspace key', async () => {
    const { mod } = await loadAgentRelayMcpModule({
      persistedWorkspaceKey: 'rk_live_unrelated_persisted',
    });
    vi.stubEnv('RELAY_WORKSPACE_KEY', '');
    vi.stubEnv('AGENT_RELAY_WORKSPACE_KEY', 'rk_live_agent_env');
    vi.stubEnv('RELAY_API_KEY', '');
    vi.stubEnv('RELAY_AGENT_TOKEN', 'at_live_agent_env');

    expect(mod.optionsFromEnv()).toMatchObject({
      workspaceKey: 'rk_live_agent_env',
      agentToken: 'at_live_agent_env',
    });
  });

  it('trims workspace env values and falls through whitespace-only primary candidates', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule({
      persistedWorkspaceKey: 'rk_live_unrelated_persisted',
    });
    vi.stubEnv('RELAY_WORKSPACE_KEY', '   ');
    vi.stubEnv('AGENT_RELAY_WORKSPACE_KEY', ' rk_live_agent_env ');
    vi.stubEnv('RELAY_API_KEY', 'rk_live_legacy');
    vi.stubEnv('RELAY_AGENT_TOKEN', ' at_live_agent_env ');

    expect(mod.optionsFromEnv()).toMatchObject({
      workspaceKey: 'rk_live_agent_env',
      agentToken: 'at_live_agent_env',
    });
    expect(mocks.resolveWorkspaceSessionKey).not.toHaveBeenCalled();
  });
});

describe('createAgentRelayMcpServer', () => {
  it('registers owned tools, prompt text, fleet tools, and strips execution metadata from tools/list', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();

    mod.createAgentRelayMcpServer({ baseUrl: 'https://relay.example.com/' });
    const server = mocks.serverInstances[0];

    expect(server.tools.get('create_workspace')).toBeDefined();
    expect(server.tools.get('register_agent')).toBeDefined();
    expect(server.tools.get('list_agents')).toBeDefined();
    expect(server.tools.get('query_nodes')).toBeDefined();
    expect(server.tools.get('post_message')).toBeDefined();
    expect(server.tools.get('send_dm')).toBeDefined();
    expect(server.tools.get('check_inbox')).toBeDefined();
    expect(server.tools.get('add_agent')).toBeDefined();
    expect(server.tools.get('spawn')).toBeDefined();
    expect([...server.tools.keys()].filter((name) => name.includes('.'))).toEqual([]);
    expect([...server.resources.keys()]).toEqual([
      'inbox',
      'agents',
      'channels',
      'channel-messages',
      'message-thread',
      'dm-conversation',
    ]);
    expect(server.server._requestHandlers.has('resources/subscribe')).toBe(true);
    expect(server.server._requestHandlers.has('resources/unsubscribe')).toBe(true);
    expect(server.prompts.get('system')).toBeDefined();
    expect(server.options).toMatchObject({
      instructions: expect.stringContaining(
        'Existing Relay participants are not local or built-in subagents'
      ),
    });

    await expect(server.tools.get('register_agent')?.handler({ name: 'WorkerA' })).rejects.toThrow(
      'Workspace key not configured. Call "create_workspace" first, or "set_workspace_key" if someone shared a workspace key.'
    );

    const workspaceResult = await server.tools
      .get('create_workspace')
      ?.handler({ name: 'Coverage Workspace' });
    expect(mocks.RelayCast.createWorkspace).toHaveBeenCalledWith('Coverage Workspace', {
      baseUrl: 'https://relay.example.com/',
    });
    expect(workspaceResult.structuredContent).toEqual({
      workspaceKey: 'rk_live_created',
      workspaceName: 'Test Workspace',
    });
    expect(mocks.persistWorkspaceSession).toHaveBeenCalledWith({
      name: 'Test Workspace',
      workspaceKey: 'rk_live_created',
    });

    const registerResult = await server.tools.get('register_agent')?.handler({
      name: 'WorkerA',
      type: 'human',
      persona: 'Coverage tester',
      metadata: { model: 'gpt-5' },
    });
    const workspaceRelay = mocks.relayInstances.find(
      (instance) => instance.config.apiKey === 'rk_live_created'
    );
    expect(workspaceRelay?.registerOrRotate).toHaveBeenCalledWith({
      name: 'WorkerA',
      type: 'human',
      persona: 'Coverage tester',
      metadata: { model: 'gpt-5' },
    });
    expect(registerResult.structuredContent).toMatchObject({
      token: 'at_live_WorkerA',
      registered_name: 'WorkerA',
    });

    const postResult = await server.tools.get('post_message')?.handler({
      channel: 'general',
      text: 'MCP startup check',
    });
    expect(postResult.structuredContent).toMatchObject({ id: 'msg_1', channel: 'general' });
    const dmResult = await server.tools.get('send_dm')?.handler({
      to: 'Broker',
      text: 'MCP startup check',
    });
    // Don't assert `to` here: the mock's `dm` echoes back whatever recipient
    // it's given, but a correct handler resolves the recipient independently
    // (and reports `recipient_unresolved` when it can't). Asserting `to`
    // would encode that passthrough as expected behavior.
    //
    // Nor `text`: the receipt deliberately drops the body rather than echoing
    // it back to the agent that just wrote it. Asserting `text` here would
    // likewise re-freeze the echo as expected behavior.
    expect(dmResult.structuredContent).toMatchObject({
      id: 'dm_1',
      delivery: { status: 'recipient_unresolved', readConfirmed: false },
    });
    expect(dmResult.structuredContent).not.toHaveProperty('text');
    const inboxResult = await server.tools.get('check_inbox')?.handler({});
    expect(inboxResult.structuredContent).toEqual({
      unreadChannels: [],
      mentions: [],
      unreadDms: [],
      recentReactions: [],
    });

    const queryNodesResult = await server.tools.get('query_nodes')?.handler({ capability: 'spawn:codex' });
    expect(queryNodesResult.structuredContent.nodes).toEqual([
      {
        name: 'node-a',
        status: 'online',
        capabilities: [{ name: 'spawn:codex' }],
      },
    ]);

    const spawnResult = await server.tools.get('spawn')?.handler({
      name: 'FleetWorker',
      cli: 'codex',
      task: 'Implement a fix',
      worker_cwd: '/workspace/relay',
      channel: 'general',
      target_node: 'node-a',
      organization: 'Agent Workforce',
      project: 'Relay',
      workstream: 'fleet-metadata',
      role: 'implementer',
    });
    expect(spawnResult.structuredContent.invocation).toEqual({
      invocationId: 'inv_1',
      actionName: 'spawn',
      status: 'completed',
      output: { spawned: true, ready: true },
    });
    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledWith('spawn', {
      name: 'FleetWorker',
      cli: 'codex',
      verify_ready: true,
      task: 'Implement a fix',
      worker_cwd: '/workspace/relay',
      target_node: 'node-a',
      channels: ['general'],
      organization: 'Agent Workforce',
      project: 'Relay',
      workstream: 'fleet-metadata',
      role: 'implementer',
      objective: 'Implement a fix',
    });
    expect(mocks.agentRelayMessagingCommands.getInvocation).toHaveBeenCalledWith('spawn', 'inv_1');

    const personaSpawnResult = await server.tools.get('spawn')?.handler({
      name: 'IntegrationExpert',
      persona: 'nango-integrations',
      task: 'Fix the sync',
      persona_cwd: '/workspace/personas',
      worker_cwd: '/workspace/project',
      target_node: 'node-a',
      organization: 'Agent Workforce',
      project: 'Relay',
      workstream: 'fleet-metadata',
      role: 'integration specialist',
    });
    expect(personaSpawnResult.structuredContent.invocation).toEqual({
      invocationId: 'inv_1',
      actionName: 'spawn',
      status: 'completed',
      output: { spawned: true, ready: true },
    });
    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledWith('spawn', {
      name: 'IntegrationExpert',
      persona: 'nango-integrations',
      capability: 'spawn:persona',
      task: 'Fix the sync',
      cwd: '/workspace/personas',
      worker_cwd: '/workspace/project',
      target_node: 'node-a',
      organization: 'Agent Workforce',
      project: 'Relay',
      workstream: 'fleet-metadata',
      role: 'integration specialist',
      objective: 'Fix the sync',
    });
    await expect(
      server.tools.get('spawn')?.handler({
        name: 'MisplacedWorker',
        cli: 'codex',
        cwd: '/workspace/ambiguous',
      })
    ).rejects.toThrow('use `worker_cwd`');
    const toolsList = await server.listToolsHandler?.({}, {});
    // Assert protocol-level tool discovery: the wrapped tools/list response
    // must surface every registered tool (not just post_message) with
    // execution/outputSchema/_meta stripped.
    assertToolsListDiscoversAndStripsMetadata(toolsList);

    const promptResult = await server.prompts.get('system')?.handler();
    expect(promptResult.messages[0].content.text).toContain('create_workspace');
    expect(promptResult.messages[0].content.text).toContain('query_nodes');
    expect(promptResult.messages[0].content.text).toContain('spawn');
    expect(promptResult.messages[0].content.text).not.toContain('workspace.create');
  });

  it('executes the invalid-token recovery instruction end to end', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    const staleError = Object.assign(new Error('Invalid agent token'), {
      code: 'agent_token_invalid',
      status: 401,
    });
    mocks.behavior.sendImpl = vi.fn(async (token, channel, text) => {
      if (token === 'at_live_stale') throw staleError;
      return { id: 'msg_recovered', channel, text };
    });
    mocks.behavior.registerImpl = vi.fn(async ({ name }) => ({
      name,
      token: 'at_live_fresh',
    }));

    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      agentToken: 'at_live_stale',
      agentName: 'chief',
      strictAgentName: true,
    });
    const server = mocks.serverInstances[0];

    const failed = await server.tools.get('post_message')?.handler({
      channel: 'general',
      text: 'before rotation',
    });
    expect(failed.isError).toBe(true);
    expect(failed.content.map((entry: { text?: string }) => entry.text).join('\n')).toContain(
      'Call the "register_agent" tool'
    );

    const registration = await server.tools.get('register_agent')?.handler({
      name: 'chief',
      type: 'human',
    });
    expect(registration.structuredContent).toMatchObject({
      registered_name: 'chief',
      token: 'at_live_fresh',
    });

    const retried = await server.tools.get('post_message')?.handler({
      channel: 'general',
      text: 'after rotation',
    });
    expect(retried.structuredContent).toMatchObject({
      id: 'msg_recovered',
      channel: 'general',
      text: 'after rotation',
    });
    expect(mocks.behavior.sendImpl).toHaveBeenNthCalledWith(1, 'at_live_stale', 'general', 'before rotation');
    expect(mocks.behavior.sendImpl).toHaveBeenNthCalledWith(2, 'at_live_fresh', 'general', 'after rotation');
  });

  it('attributes removal and authenticates it as the active agent', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      agentToken: 'at_live_operator',
      agentName: 'operator',
    });
    const server = mocks.serverInstances[0];

    await server.tools.get('remove_agent')?.handler({
      name: 'chief-dmcheck-1536',
      reason: 'test cleanup',
      delete_agent: true,
    });

    const agentAuthenticated = mocks.relayInstances.find(
      (instance) => instance.config.apiKey === 'at_live_operator'
    );
    expect(agentAuthenticated?.release).toHaveBeenCalledWith({
      name: 'chief-dmcheck-1536',
      reason: 'test cleanup (actor: operator)',
      deleteAgent: true,
    });
  });

  it('retries removal with workspace auth when the active agent token is itself the stale one', async () => {
    // remove_agent exists to recover a broken identity. If that identity's
    // own token is the invalid one, authenticating the release as that same
    // identity dead-ends on the exact error being recovered from. It must
    // fall back to the workspace key rather than fail closed.
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.behavior.releaseImpl = vi
      .fn()
      .mockRejectedValueOnce(Object.assign(new Error('Invalid agent token'), { statusCode: 401 }))
      .mockResolvedValueOnce({ name: 'chief', released: true, deleted: true, reason: 'recovered' });
    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      agentToken: 'at_live_stale',
      agentName: 'chief',
    });
    const server = mocks.serverInstances[0];

    const result = await server.tools.get('remove_agent')?.handler({
      name: 'chief',
      reason: 'recover stale identity',
      delete_agent: true,
    });

    expect(mocks.behavior.releaseImpl).toHaveBeenCalledTimes(2);
    expect(result.structuredContent.invocation).toMatchObject({ released: true, deleted: true });
    const workspaceAuthenticated = mocks.relayInstances.find(
      (instance) => instance.config.apiKey === 'rk_live_existing'
    );
    expect(workspaceAuthenticated?.release).toHaveBeenCalledWith({
      name: 'chief',
      reason: expect.stringContaining('recover stale identity'),
      deleteAgent: true,
    });
  });

  it('redacts SQL diagnostics from MCP removal failures', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.behavior.releaseImpl = vi.fn(async () => {
      throw new Error(
        'Failed query: delete from "agents" where "agents"."id" = ?\nparams: 214015171589668864'
      );
    });
    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      agentToken: 'at_live_operator',
      agentName: 'operator',
    });
    const server = mocks.serverInstances[0];

    await expect(
      server.tools.get('remove_agent')?.handler({
        name: 'chief-dmcheck-1536',
        delete_agent: true,
      })
    ).rejects.toThrow('Relay service could not complete the request');
    await expect(
      server.tools.get('remove_agent')?.handler({
        name: 'chief-dmcheck-1536',
        delete_agent: true,
      })
    ).rejects.not.toThrow(/delete from|params:|214015171589668864/);
  });

  it('sends an unresolved DM from an agent-token-only session', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();

    mod.createAgentRelayMcpServer({
      agentToken: 'at_live_token_only',
      agentName: 'TokenWorker',
    });
    const server = mocks.serverInstances[0];
    const result = await server.tools.get('send_dm')?.handler({
      to: 'chief',
      text: 'token-scoped send',
    });

    expect(result.structuredContent).toMatchObject({
      id: 'dm_1',
      delivery: {
        status: 'recipient_unresolved',
        requestedRecipient: 'chief',
        resolvedRecipient: null,
        recipientMatched: null,
      },
    });
    expect(result.isError).toBe(true);
    expect(result.structuredContent).not.toHaveProperty('target');
    const agentRelay = mocks.relayInstances.find(
      (instance) => instance.config.apiKey === 'at_live_token_only'
    );
    expect(agentRelay?.as).toHaveBeenCalledWith('at_live_token_only', { autoHeartbeatMs: false });
  });

  it('returns a created workspace key when local session persistence fails', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.persistWorkspaceSession.mockImplementationOnce(() => {
      throw new Error('project directory is read-only');
    });

    mod.createAgentRelayMcpServer({ baseUrl: 'https://relay.example.com/' });
    const server = mocks.serverInstances[0];
    const result = await server.tools.get('create_workspace')?.handler({ name: 'Durable Workspace' });

    expect(result.structuredContent).toEqual({
      workspaceKey: 'rk_live_created',
      workspaceName: 'Test Workspace',
      baseUrl: 'https://relay.example.com/',
      warning:
        'Workspace created, but its session could not be persisted locally: project directory is read-only. ' +
        'Keep the returned workspace key and retry persistence before starting another session.',
    });
    expect(mocks.RelayCast.createWorkspace).toHaveBeenCalledTimes(1);

    const retry = await server.tools.get('set_workspace_key')?.handler({ workspace_key: 'rk_live_created' });
    expect(retry.structuredContent.message).toContain('persisted');
    expect(mocks.persistWorkspaceSession).toHaveBeenLastCalledWith({ workspaceKey: 'rk_live_created' });

    await server.tools.get('register_agent')?.handler({ name: 'WorkerAfterWarning' });
    expect(mocks.relayInstances.some((instance) => instance.config.apiKey === 'rk_live_created')).toBe(true);
  });

  it('does not replace another process’s named workspace on a persistence retry', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    const named = new Map<string, string>();
    mocks.persistWorkspaceSession.mockImplementation((options: { name?: string; workspaceKey: string }) => {
      if (options.name && named.size === 0) throw new Error('first save failed');
      if (options.name) named.set(options.name, options.workspaceKey);
      return {};
    });

    mod.createAgentRelayMcpServer({ baseUrl: 'https://relay.example.com/' });
    const server = mocks.serverInstances[0];
    await server.tools.get('create_workspace')?.handler({ name: 'Test Workspace' });
    named.set('Test Workspace', 'rk_live_other_process');

    const retry = await server.tools.get('set_workspace_key')?.handler({ workspace_key: 'rk_live_created' });
    expect(retry.structuredContent.message).toContain('persisted');
    expect(named.get('Test Workspace')).toBe('rk_live_other_process');
    expect(mocks.persistWorkspaceSession).toHaveBeenLastCalledWith({ workspaceKey: 'rk_live_created' });
  });

  it('binds a newly created key even when an embedded origin preflight does nothing', async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-mcp-origin-home-'));
    vi.stubEnv('AGENT_RELAY_HOME', home);
    try {
      const { mod, mocks } = await loadAgentRelayMcpModule();
      const { boundOrigin } = await import('./lib/relaycast-origin-binding.js');
      const preflight = vi.fn();
      mod.createAgentRelayMcpServer({
        baseUrl: 'https://relay.example.com/',
        recordWorkspaceOrigin: preflight,
      });

      const result = await mocks.serverInstances[0].tools
        .get('create_workspace')
        ?.handler({ name: 'Created Workspace' });

      expect(result.structuredContent.warning).toBeUndefined();
      expect(preflight).toHaveBeenCalledWith('rk_live_created', 'https://relay.example.com/');
      expect(boundOrigin('rk_live_created')).toBe('https://relay.example.com');
      expect(mocks.persistWorkspaceSession).toHaveBeenCalledWith({
        name: 'Test Workspace',
        workspaceKey: 'rk_live_created',
      });
    } finally {
      fs.rmSync(home, { recursive: true, force: true });
    }
  });

  it('records a created workspace on its server when a project pairs that address with another key', async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-mcp-created-home-'));
    const project = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-mcp-created-project-'));
    vi.stubEnv('AGENT_RELAY_HOME', home);
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://relay.example.com/\nRELAY_AGENT_TOKEN=at_live_project_only\n'
    );
    try {
      const { mod, mocks } = await loadAgentRelayMcpModule();
      const { loadLocalEnv, localEnvPair } = await import('./lib/local-env.js');
      const { boundOrigin } = await import('./lib/relaycast-origin-binding.js');
      loadLocalEnv(project);
      expect(localEnvPair('RELAY_BASE_URL')).toBeDefined();
      const options = mod.optionsFromEnv();
      expect(options.baseUrlSource).toBe('project');
      let failed = false;
      options.recordWorkspaceOrigin = () => {
        if (!failed) {
          failed = true;
          throw new Error('origin store unavailable');
        }
      };
      mod.createAgentRelayMcpServer(options);
      const created = await mocks.serverInstances[0].tools
        .get('create_workspace')
        ?.handler({ name: 'Created Workspace' });
      expect(created.structuredContent.warning).toContain('could not be recorded');
      expect(boundOrigin('rk_live_created')).toBeUndefined();
      await expect(
        mocks.serverInstances[0].tools.get('set_workspace_key')?.handler({ workspace_key: 'rk_live_created' })
      ).resolves.toBeDefined();
      expect(boundOrigin('rk_live_created')).toBe('https://relay.example.com');
      expect(mocks.persistWorkspaceSession).toHaveBeenLastCalledWith({ workspaceKey: 'rk_live_created' });
      await expect(
        mocks.serverInstances[0].tools.get('set_workspace_key')?.handler({ workspace_key: 'rk_live_created' })
      ).resolves.toBeDefined();
      expect(mocks.persistWorkspaceSession).toHaveBeenLastCalledWith({ workspaceKey: 'rk_live_created' });

      const createdAndSaved = await mocks.serverInstances[0].tools
        .get('create_workspace')
        ?.handler({ name: 'Another Workspace' });
      expect(createdAndSaved.structuredContent.warning).toBeUndefined();
      await expect(
        mocks.serverInstances[0].tools.get('set_workspace_key')?.handler({ workspace_key: 'rk_live_created' })
      ).resolves.toBeDefined();
      expect(mocks.persistWorkspaceSession).toHaveBeenLastCalledWith({ workspaceKey: 'rk_live_created' });
      await expect(
        mocks.serverInstances[0].tools.get('set_workspace_key')?.handler({ workspace_key: 'rk_live_other' })
      ).rejects.toThrow('matching workspace key');
    } finally {
      fs.rmSync(path.join(project, '.env'));
      const { loadLocalEnv } = await import('./lib/local-env.js');
      loadLocalEnv(project);
      fs.rmSync(home, { recursive: true, force: true });
      fs.rmSync(project, { recursive: true, force: true });
    }
  });

  it('follows a persona provider result to the nested verified spawn invocation', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.agentRelayMessagingCommands.invoke.mockResolvedValueOnce({
      invocationId: 'inv_outer',
      actionName: 'spawn',
      status: 'dispatched',
      handlerNodeId: 'outer-node',
    });
    mocks.agentRelayMessagingCommands.getInvocation.mockImplementation(
      async (_name: string, invocationId: string) => {
        if (invocationId === 'inv_outer') {
          return {
            invocationId,
            actionName: 'spawn',
            status: 'completed',
            output: {
              invocationId: 'inv_nested',
              actionName: 'spawn',
              status: 'dispatched',
            },
          };
        }
        if (invocationId === 'inv_nested') {
          return {
            invocationId,
            actionName: 'spawn',
            status: 'completed',
            output: { spawned: true, ready: true, name: 'PersonaWorker' },
          };
        }
        throw new Error(`unexpected invocation ${invocationId}`);
      }
    );

    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      agentToken: 'at_live_fleet',
      agentName: 'orchestrator',
    });
    const server = mocks.serverInstances[0];
    const result = await server.tools.get('spawn')?.handler({
      name: 'PersonaWorker',
      persona: 'reviewer',
      target_node: 'node-a',
    });

    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledWith('spawn', {
      name: 'PersonaWorker',
      persona: 'reviewer',
      capability: 'spawn:persona',
      target_node: 'node-a',
    });
    expect(result.structuredContent.invocation).toEqual({
      invocationId: 'inv_nested',
      actionName: 'spawn',
      status: 'completed',
      output: { spawned: true, ready: true, name: 'PersonaWorker' },
    });
    expect(mocks.agentRelayMessagingCommands.getInvocation).toHaveBeenNthCalledWith(1, 'spawn', 'inv_outer');
    expect(mocks.agentRelayMessagingCommands.getInvocation).toHaveBeenNthCalledWith(2, 'spawn', 'inv_nested');
  });

  it('correlates nested persona confirmation timeouts to the nested route', async () => {
    vi.useFakeTimers();
    try {
      const { mod, mocks } = await loadAgentRelayMcpModule();
      mocks.agentRelayMessagingCommands.invoke.mockResolvedValueOnce({
        invocationId: 'inv_outer',
        actionName: 'spawn',
        status: 'dispatched',
        handlerNodeId: 'outer-node',
      });
      mocks.agentRelayMessagingCommands.getInvocation.mockImplementation(
        async (_name: string, invocationId: string) => {
          if (invocationId === 'inv_outer') {
            return {
              invocationId,
              actionName: 'spawn',
              status: 'completed',
              handlerNodeId: 'outer-node',
              output: {
                invocationId: 'inv_nested',
                actionName: 'spawn',
                status: 'dispatched',
                handlerNodeId: 'nested-node',
              },
            };
          }
          return new Promise<never>(() => undefined);
        }
      );

      mod.createAgentRelayMcpServer({
        agentToken: 'at_live_fleet',
        agentName: 'orchestrator',
      });
      const spawn = mocks.serverInstances[0]?.tools.get('spawn')?.handler({
        name: 'NestedTimeoutWorker',
        persona: 'reviewer',
        target_node: 'outer-node',
      });
      const outcome = Promise.race([
        spawn?.then(
          (result) => result,
          (error: unknown) => error
        ),
        new Promise<string>((resolve) =>
          setTimeout(() => resolve('nested timeout test did not finish'), 132_001)
        ),
      ]);

      await vi.advanceTimersByTimeAsync(132_001);

      await expect(outcome).resolves.toMatchObject({
        isError: true,
        structuredContent: {
          error: {
            code: 'spawn_unconfirmed',
            invocationId: 'inv_nested',
            dispatchState: 'dispatched',
            node: 'nested-node',
          },
        },
      });
    } finally {
      vi.useRealTimers();
    }
  });

  it('times out when a persona spawn invocation lookup never settles', async () => {
    vi.useFakeTimers();
    try {
      const { mod, mocks } = await loadAgentRelayMcpModule();
      mocks.agentRelayMessagingCommands.getInvocation.mockImplementation(
        async () => new Promise<never>(() => undefined)
      );

      mod.createAgentRelayMcpServer({
        agentToken: 'at_live_fleet',
        agentName: 'orchestrator',
      });
      const server = mocks.serverInstances[0];
      const spawn = server.tools.get('spawn')?.handler({
        name: 'PersonaWorker',
        persona: 'reviewer',
      });
      const outcome = Promise.race([
        spawn?.then(
          (result) => result,
          (error: unknown) => error
        ),
        new Promise<string>((resolve) =>
          setTimeout(() => resolve('still pending after the persona spawn deadline'), 132_001)
        ),
      ]);

      await vi.advanceTimersByTimeAsync(132_001);

      await expect(outcome).resolves.toMatchObject({
        isError: true,
        structuredContent: {
          error: {
            code: 'spawn_unconfirmed',
            state: 'pending',
            dispatchState: 'unknown',
            message: expect.stringContaining('outcome is pending'),
          },
        },
      });
    } finally {
      vi.useRealTimers();
    }
  });

  it('preserves an unconfirmed receipt when authorization is revoked after acceptance', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.agentRelayMessagingCommands.getInvocation.mockRejectedValue(new Error('401 unauthorized'));
    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      agentToken: 'at_live_fleet',
      agentName: 'orchestrator',
    });
    const result = await mocks.serverInstances[0]?.tools.get('spawn')?.handler({
      name: 'RevokedWorker',
      cli: 'codex',
      target_node: 'node-a',
    });
    expect(result).toMatchObject({
      isError: true,
      structuredContent: {
        error: {
          code: 'spawn_unconfirmed',
          state: 'pending',
          dispatchState: 'unknown',
          invocationId: 'inv_1',
          message: expect.stringContaining('outcome is pending'),
        },
      },
    });
  });

  it('recovers a terminal spawn result on the final invocation read', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.agentRelayMessagingCommands.getInvocation.mockRejectedValueOnce(new Error('401 unauthorized'));
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const result = await mocks.serverInstances[0].tools
      .get('spawn')!
      .handler({ name: 'worker', cli: 'codex' });
    expect(result.isError).not.toBe(true);
    expect(result.structuredContent.placement).toMatchObject({ state: 'ready', confirmed: true });
    expect(mocks.agentRelayMessagingCommands.getInvocation).toHaveBeenCalledTimes(2);
  });

  it('keeps a late persona child acknowledgement pending with its own correlation', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.agentRelayMessagingCommands.getInvocation
      .mockRejectedValueOnce(new Error('401 unauthorized'))
      .mockResolvedValueOnce({
        status: 'completed',
        output: {
          invocationId: 'inv_child',
          actionName: 'spawn',
          status: 'dispatched',
          handlerNodeId: 'child-node',
        },
      } as never);
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const result = await mocks.serverInstances[0].tools
      .get('spawn')!
      .handler({ name: 'worker', persona: 'reviewer' });
    expect(result).toMatchObject({
      isError: true,
      structuredContent: {
        error: { code: 'spawn_unconfirmed', invocationId: 'inv_child', node: 'child-node' },
      },
    });
    // The terminal parent stays locatable in the activity log.
    expect(JSON.stringify(result)).toContain('inv_1');
  });

  it.each(['live', 'live_elsewhere', 'stale', 'unknown'] as const)(
    'keeps the spawn pending on %s evidence without manufacturing success',
    async (evidence) => {
      const { mod, mocks } = await loadAgentRelayMcpModule();
      mocks.agentRelayMessagingCommands.invoke.mockResolvedValueOnce({} as never);
      const record = {
        name: evidence === 'live_elsewhere' ? 'other' : 'node-a',
        status: 'online',
        lastHeartbeatAt: new Date(Date.now() - (evidence === 'stale' ? 40_000 : 0)).toISOString(),
        capabilities: [{ name: 'relay:live-agents:v1', metadata: { names: ['worker'] } }],
      };
      mocks.agentRelayNodesList.mockResolvedValue([record]);
      mod.createAgentRelayMcpServer({
        agentToken: 'at_live_fleet',
        agentName: 'orchestrator',
        ...(evidence !== 'unknown' ? { workspaceKey: 'rk_test' } : {}),
      });
      const result = await mocks.serverInstances[0].tools
        .get('spawn')!
        .handler({ name: 'worker', cli: 'codex', target_node: 'node-a' });
      // A heartbeat names a worker but not the invocation that created it,
      // so even fresh target-node presence leaves the spawn pending.
      expect(result).toMatchObject({
        isError: true,
        structuredContent: { error: { code: 'spawn_unconfirmed', state: 'pending', liveness: { evidence } } },
      });
    }
  );

  // relay#1930 review: the tool description must name the pending shape the
  // handler actually returns (asserted above), not a `confirmed` field.
  it('describes pending spawns by the shape the spawn tool returns', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const { description } = mocks.serverInstances[0].tools.get('spawn')!.config as { description: string };
    expect(description).toContain('spawn_unconfirmed');
    expect(description).toContain('state: "pending"');
    expect(description).not.toContain('confirmed:false');
  });

  // The broker formats the collision readably; its Rust test asserts no
  // `Fatal(...)` debug text, so this MCP test covers classification only.
  it('classifies MCP registration collisions as spawn_name_taken', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.agentRelayMessagingCommands.getInvocation.mockResolvedValueOnce({
      status: 'failed',
      error:
        "failed to pre-register worker 'worker': agent 'worker' already exists and registration is create-only; use a unique name",
    } as never);
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const result = await mocks.serverInstances[0].tools
      .get('spawn')!
      .handler({ name: 'worker', cli: 'codex' });
    expect(result).toMatchObject({
      isError: true,
      structuredContent: { error: { code: 'spawn_name_taken', message: expect.stringContaining('--wait') } },
    });
  });

  it.each(['cleared', 'present', 'unavailable'] as const)(
    'remove_agent wait reports registration %s after acknowledgement',
    async (evidence) => {
      const { mod, mocks } = await loadAgentRelayMcpModule();
      if (evidence === 'present') {
        mocks.agentRelayAgentsGet.mockResolvedValue({ name: 'worker', status: 'released' });
        mocks.agentRelayAgentsList.mockResolvedValue([{ name: 'worker' }]);
      } else if (evidence === 'unavailable') {
        mocks.agentRelayAgentsGet.mockRejectedValue(new Error('403 forbidden'));
        mocks.agentRelayAgentsList.mockRejectedValue(new Error('403 forbidden'));
      }
      mod.createAgentRelayMcpServer({
        workspaceKey: 'rk_test',
        agentToken: 'at_live_fleet',
        agentName: 'orchestrator',
      });
      const result = await mocks.serverInstances[0].tools
        .get('remove_agent')!
        .handler({ name: 'worker', delete_agent: true, wait: true, wait_timeout_ms: 1 });
      expect(result.structuredContent.removal).toMatchObject({ cleared: evidence === 'cleared' });
      expect(result.isError === true).toBe(evidence === 'present');
    }
  );

  // relay#1930 review (cubic): an agent-token-only session cannot read the
  // roster, so it keeps the accepted removal and says why instead of polling.
  it('remove_agent wait without a workspace key keeps the acknowledgement and does not poll', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentToken: 'at_live_fleet', agentName: 'orchestrator' });
    const started = Date.now();
    const result = await mocks.serverInstances[0].tools
      .get('remove_agent')!
      .handler({ name: 'worker', delete_agent: true, wait: true });
    expect(Date.now() - started).toBeLessThan(5_000);
    expect(result.isError).toBeUndefined();
    expect(result.structuredContent.invocation).toBeDefined();
    expect(result.structuredContent.removal).toMatchObject({
      cleared: false,
      observedPresent: false,
      readError: expect.stringContaining('Workspace key not configured'),
    });
    expect(mocks.agentRelayAgentsGet).not.toHaveBeenCalled();
  }, 10_000);

  it('correlates nested authorization failures to the nested route', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.agentRelayMessagingCommands.invoke.mockResolvedValueOnce({
      invocationId: 'inv_outer',
      actionName: 'spawn',
      status: 'dispatched',
      handlerNodeId: 'outer-node',
    });
    mocks.agentRelayMessagingCommands.getInvocation.mockImplementation(
      async (_name: string, invocationId: string) => {
        if (invocationId === 'inv_outer') {
          return {
            invocationId,
            actionName: 'spawn',
            status: 'completed',
            output: {
              invocationId: 'inv_nested',
              actionName: 'spawn',
              status: 'dispatched',
              handlerNodeId: 'nested-node',
            },
          };
        }
        throw new Error('401 unauthorized');
      }
    );

    mod.createAgentRelayMcpServer({
      agentToken: 'at_live_fleet',
      agentName: 'orchestrator',
    });
    const result = await mocks.serverInstances[0]?.tools.get('spawn')?.handler({
      name: 'NestedRevokedWorker',
      persona: 'reviewer',
      target_node: 'outer-node',
    });

    expect(result).toMatchObject({
      isError: true,
      structuredContent: {
        error: {
          code: 'spawn_unconfirmed',
          invocationId: 'inv_nested',
          dispatchState: 'dispatched',
          node: 'nested-node',
        },
      },
    });
  });

  it('surfaces a nested verified spawn failure from the workforce persona result', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.agentRelayMessagingCommands.invoke.mockResolvedValueOnce({
      invocationId: 'inv_outer',
      actionName: 'spawn',
      status: 'dispatched',
      handlerNodeId: 'outer-node',
    });
    mocks.agentRelayMessagingCommands.getInvocation.mockImplementation(
      async (_name: string, invocationId: string) => {
        if (invocationId === 'inv_outer') {
          return {
            invocationId,
            actionName: 'spawn',
            status: 'completed',
            output: {
              spawned: true,
              name: 'PersonaWorker',
              persona: 'reviewer',
              harness: 'codex',
              model: 'gpt-5',
              source: '/personas/reviewer.json',
              result: {
                invocationId: 'inv_nested',
                actionName: 'spawn',
                status: 'dispatched',
                handlerNodeId: 'nested-node',
              },
            },
          };
        }
        if (invocationId === 'inv_nested') {
          return {
            invocationId,
            actionName: 'spawn',
            status: 'failed',
            error: 'spawn_readiness_timeout',
          };
        }
        throw new Error(`unexpected invocation ${invocationId}`);
      }
    );

    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      agentToken: 'at_live_fleet',
      agentName: 'orchestrator',
    });
    const server = mocks.serverInstances[0];

    const failure = await server.tools.get('spawn')?.handler({
      name: 'PersonaWorker',
      persona: 'reviewer',
      target_node: 'node-a',
    });
    expect(failure).toMatchObject({
      isError: true,
      structuredContent: {
        error: {
          code: 'spawn_failed',
          state: 'failed',
          dispatchState: 'dispatched',
          invocationId: 'inv_nested',
          node: 'nested-node',
          message: 'spawn_readiness_timeout',
        },
      },
    });
    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledWith('spawn', {
      name: 'PersonaWorker',
      persona: 'reviewer',
      capability: 'spawn:persona',
      target_node: 'node-a',
    });
    expect(mocks.agentRelayMessagingCommands.getInvocation).toHaveBeenNthCalledWith(2, 'spawn', 'inv_nested');
  });

  it.each([
    { contract: 'readiness', output: { spawned: true } },
    { contract: 'spawn confirmation', output: { ready: true } },
    { contract: 'positive spawn confirmation', output: { spawned: false, ready: true } },
  ])('does not report a raw CLI spawn without $contract proof', async ({ output }) => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      agentToken: 'at_live_fleet',
      agentName: 'orchestrator',
    });
    const server = mocks.serverInstances[0];
    mocks.agentRelayMessagingCommands.getInvocation.mockResolvedValueOnce({
      invocationId: 'inv_1',
      actionName: 'spawn',
      status: 'completed',
      handler_node_id: 'registered-handler-node',
      output,
    });

    const failure = await server.tools.get('spawn')?.handler({
      name: 'RawWorker',
      cli: 'codex',
      target_node: 'node-a',
    });
    expect(failure).toMatchObject({
      isError: true,
      structuredContent: {
        error: {
          code: 'spawn_failed',
          state: 'failed',
          dispatchState: 'dispatched',
          invocationId: 'inv_1',
          node: 'registered-handler-node',
        },
      },
    });
    expect(failure.structuredContent.error.message).toContain(
      'Resolved handler node: registered-handler-node; invocation: inv_1.'
    );
    expect(mocks.agentRelayMessagingCommands.invoke).toHaveBeenCalledWith('spawn', {
      name: 'RawWorker',
      cli: 'codex',
      verify_ready: true,
      target_node: 'node-a',
    });
  });

  it('surfaces a raw CLI early-exit failure instead of the invocation acknowledgement', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      agentToken: 'at_live_fleet',
      agentName: 'orchestrator',
    });
    const server = mocks.serverInstances[0];
    mocks.agentRelayMessagingCommands.getInvocation.mockResolvedValueOnce({
      invocationId: 'inv_1',
      actionName: 'spawn',
      status: 'failed',
      error: 'spawn_harness_not_ready',
    });

    const failure = await server.tools.get('spawn')?.handler({
      name: 'RawWorker',
      cli: 'codex',
    });
    expect(failure).toMatchObject({
      isError: true,
      structuredContent: {
        error: {
          code: 'spawn_failed',
          state: 'failed',
          dispatchState: 'unknown',
          invocationId: 'inv_1',
          message: 'spawn_harness_not_ready',
        },
      },
    });
  });

  // relay#1751 CodeRabbit thread / relay#1563: the verified `spawn` tool's
  // terminal-failure result must not leak the raw upstream invocation
  // record — only the allowlisted lifecycle-evidence receipt.
  it('sanitizes secret-bearing raw invocation fields on a verified spawn terminal failure', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      agentToken: 'at_live_fleet',
      agentName: 'orchestrator',
    });
    const server = mocks.serverInstances[0];
    mocks.agentRelayMessagingCommands.getInvocation.mockResolvedValueOnce({
      invocationId: 'inv_1',
      actionName: 'spawn',
      status: 'failed',
      error: 'spawn_harness_not_ready',
      api_key: 'sk_live_should_not_leak_1234567890',
      env: { RELAY_API_KEY: 'sk_live_should_not_leak_1234567890' },
    });

    const failure = await server.tools.get('spawn')?.handler({
      name: 'RawWorker',
      cli: 'codex',
    });
    expect(failure).toMatchObject({
      isError: true,
      structuredContent: {
        error: {
          code: 'spawn_failed',
          state: 'failed',
          invocationId: 'inv_1',
          message: 'spawn_harness_not_ready',
        },
      },
    });
    const serialized = JSON.stringify(failure);
    expect(serialized).not.toContain('sk_live_should_not_leak_1234567890');
    expect(serialized).not.toContain('RELAY_API_KEY');
    if (failure.structuredContent.error.receipt) {
      expect(failure.structuredContent.error.receipt).not.toHaveProperty('api_key');
      expect(failure.structuredContent.error.receipt).not.toHaveProperty('env');
    }
  });

  it('surfaces a denied raw CLI spawn without waiting for the readiness deadline', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      agentToken: 'at_live_fleet',
      agentName: 'orchestrator',
    });
    const server = mocks.serverInstances[0];
    mocks.agentRelayMessagingCommands.getInvocation.mockResolvedValueOnce({
      invocationId: 'inv_1',
      actionName: 'spawn',
      status: 'denied',
      error: 'spawn_policy_denied',
    });

    const failure = await server.tools.get('spawn')?.handler({
      name: 'RawWorker',
      cli: 'codex',
    });
    expect(failure).toMatchObject({
      isError: true,
      structuredContent: {
        error: {
          code: 'spawn_failed',
          state: 'failed',
          dispatchState: 'unknown',
          invocationId: 'inv_1',
          message: 'spawn_policy_denied',
        },
      },
    });
    expect(mocks.agentRelayMessagingCommands.getInvocation).toHaveBeenCalledTimes(1);
  });

  it('rejects a blank workspace name before provisioning a remote workspace', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ baseUrl: 'https://relay.example.com/' });
    const server = mocks.serverInstances[0];

    await expect(server.tools.get('create_workspace')?.handler({ name: '   ' })).rejects.toThrow(
      'Workspace name is required.'
    );
    expect(mocks.RelayCast.createWorkspace).not.toHaveBeenCalled();
    expect(mocks.persistWorkspaceSession).not.toHaveBeenCalled();
  });

  it('keeps a selected workspace usable when local session persistence fails', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.persistWorkspaceSession.mockImplementationOnce(() => {
      throw new Error('project directory is read-only');
    });

    mod.createAgentRelayMcpServer({ baseUrl: 'https://relay.example.com/' });
    const server = mocks.serverInstances[0];
    const result = await server.tools
      .get('set_workspace_key')
      ?.handler({ workspace_key: 'rk_live_selected' });

    expect(result.structuredContent).toEqual({
      message:
        'Workspace key set. Call "register_agent" to join this workspace. ' +
        'The workspace is active for this process, but its session could not be persisted locally: ' +
        'project directory is read-only. Retry persistence before restarting this MCP server.',
    });

    await server.tools.get('register_agent')?.handler({ name: 'WorkerAfterSetWarning' });
    expect(mocks.relayInstances.some((instance) => instance.config.apiKey === 'rk_live_selected')).toBe(true);
  });

  it('reports an enrolled fleet node dropped by joining another workspace', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.persistWorkspaceSession.mockReturnValueOnce({ clearedEnrolledNodeId: 'node_abc' });

    mod.createAgentRelayMcpServer({ baseUrl: 'https://relay.example.com/' });
    const server = mocks.serverInstances[0];
    const result = await server.tools
      .get('set_workspace_key')
      ?.handler({ workspace_key: 'rk_live_selected' });

    // Silence here is what left the fleet node shadowed until some later
    // `node up` mentioned it.
    expect(result.structuredContent.message).toContain('node_abc');
    expect(result.structuredContent.message).toContain('relay cloud enroll');
    // A cleared enrollment means the write SUCCEEDED. Reporting it through the
    // persistence-failure wording would tell the caller the key never landed.
    expect(result.structuredContent.message).toContain('persisted for this project');
    expect(result.structuredContent.message).not.toContain('could not be persisted');
  });

  it('registers submit_result when a spawned-agent result callback is configured', async () => {
    vi.stubEnv('AGENT_RELAY_RESULT_URL', 'http://127.0.0.1:3889/api/agent-result');
    vi.stubEnv('AGENT_RELAY_RESULT_TOKEN', 'arr_test');
    vi.stubEnv('AGENT_RELAY_RESULT_SCHEMA', '{"type":"object","properties":{"ok":{"type":"boolean"}}}');
    const fetchMock = vi.fn(async (_url: string, init?: RequestInit) => {
      expect(init?.headers).toMatchObject({
        Authorization: 'Bearer arr_test',
        'Content-Type': 'application/json',
      });
      expect(JSON.parse(String(init?.body))).toMatchObject({
        agent: 'ResultWorker',
        data: { ok: true },
        final: true,
        metadata: { source: 'test' },
      });
      return new Response(JSON.stringify({ success: true, result_id: 'ar_test' }), { status: 200 });
    });
    vi.stubGlobal('fetch', fetchMock);

    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ agentName: 'ResultWorker' });

    const server = mocks.serverInstances[0];
    const submitResult = server.tools.get('submit_result');
    expect(submitResult).toBeDefined();
    const response = await submitResult?.handler({
      data: { ok: true },
      metadata: { source: 'test' },
    });

    expect(fetchMock).toHaveBeenCalledWith('http://127.0.0.1:3889/api/agent-result', expect.any(Object));
    expect(response.structuredContent).toEqual({ success: true, result_id: 'ar_test' });
  });

  it('passes telemetry context through Agent Relay MCP clients', async () => {
    vi.stubEnv('AGENT_RELAY_ORIGIN_ACTOR', 'agent-relay-cli/agent/claude-code');
    vi.stubEnv('AGENT_RELAY_DISTINCT_ID', 'distinct_test');

    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      apiKey: 'rk_live_existing',
      agentToken: 'at_live_existing',
      agentName: 'PinnedWorker',
      baseUrl: 'https://relay.example.com/',
      telemetryTransport: 'stdio',
    });

    const server = mocks.serverInstances[0];

    await server.tools.get('check_inbox')?.handler({});
    const agentRelay = mocks.relayInstances.find((instance) => instance.config.apiKey === 'at_live_existing');
    expect(agentRelay?.config).toMatchObject({
      apiKey: 'at_live_existing',
      baseUrl: 'https://relay.example.com/',
      originActor: 'agent-relay-cli/agent/claude-code',
      agentRelayDistinctId: 'distinct_test',
    });

    const addAgentResult = await server.tools.get('add_agent')?.handler({
      name: 'WorkerB',
      cli: 'claude',
      task: 'help',
    });
    expect(addAgentResult.structuredContent).toMatchObject({
      spawned: true,
      placement: { state: 'unconfirmed_may_be_running' },
    });
    const workspaceRelay = mocks.relayInstances.find(
      (instance) => instance.config.apiKey === 'rk_live_existing'
    );
    expect(workspaceRelay?.config).toMatchObject({
      apiKey: 'rk_live_existing',
      baseUrl: 'https://relay.example.com/',
      originActor: 'agent-relay-cli/agent/claude-code',
      agentRelayDistinctId: 'distinct_test',
    });

    await server.tools.get('create_workspace')?.handler({ name: 'Telemetry Workspace' });
    expect(mocks.RelayCast.createWorkspace).toHaveBeenCalledWith('Telemetry Workspace', {
      baseUrl: 'https://relay.example.com/',
      agentRelayDistinctId: 'distinct_test',
    });

    await mod.resolveStdioBootstrapOptions({
      apiKey: 'rk_live_bootstrap',
      agentName: 'BootstrapWorker',
      agentToken: 'jwt_or_external_token',
      baseUrl: 'https://relay.example.com/',
    });
    const bootstrapRelay = mocks.relayInstances.find(
      (instance) => instance.config.apiKey === 'rk_live_bootstrap'
    );
    expect(bootstrapRelay?.config).toMatchObject({
      apiKey: 'rk_live_bootstrap',
      baseUrl: 'https://relay.example.com/',
      originActor: 'agent-relay-cli/agent/claude-code',
      agentRelayDistinctId: 'distinct_test',
    });
  });

  it('tracks Agent Relay tool calls with action names and coarse categories', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      telemetryTransport: 'stdio',
    });

    const server = mocks.serverInstances[0];
    await server.tools.get('add_agent')?.handler({
      name: 'WorkerB',
      cli: 'claude',
      task: 'help',
    });
    expect(mocks.telemetryTrack).toHaveBeenCalledWith(
      'agent_relay_tool_call',
      expect.objectContaining({
        tool_name: 'add_agent',
        tool_type: 'agent.create',
        tool_category: 'spawn',
        transport: 'stdio',
        success: true,
        duration_ms: expect.any(Number),
      })
    );

    await server.tools.get('remove_agent')?.handler({ name: 'WorkerB', reason: 'done' });
    expect(mocks.telemetryTrack).toHaveBeenCalledWith(
      'agent_relay_tool_call',
      expect.objectContaining({
        tool_name: 'remove_agent',
        tool_type: 'agent.release',
        tool_category: 'release',
        transport: 'stdio',
        success: true,
        duration_ms: expect.any(Number),
      })
    );
  });

  it('returns an explicit accepted receipt without marking it as an MCP error', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule({
      workspaceSpawnResult: {
        invocation_id: 'inv_accepted',
        status: 'accepted',
        spawned: true,
      },
    });
    mod.createAgentRelayMcpServer({ workspaceKey: 'rk_live_existing', agentName: 'orchestrator' });
    const result = await mocks.serverInstances[0]?.tools.get('add_agent')?.handler({
      name: 'AcceptedWorker',
      cli: 'claude',
      task: 'help',
    });
    expect(result).not.toHaveProperty('isError');
    expect(result.structuredContent).toMatchObject({
      placement: { state: 'accepted', invocationId: 'inv_accepted' },
    });
  });

  it('returns terminal legacy add_agent failures as an MCP error with the receipt', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule({
      workspaceSpawnResult: {
        invocation_id: 'inv_failed',
        status: 'failed',
        error: 'spawn_harness_not_ready',
      },
    });
    mod.createAgentRelayMcpServer({ workspaceKey: 'rk_live_existing', agentName: 'orchestrator' });
    const result = await mocks.serverInstances[0]?.tools.get('add_agent')?.handler({
      name: 'FailedWorker',
      cli: 'claude',
      task: 'help',
    });
    expect(result).toMatchObject({
      isError: true,
      structuredContent: {
        ok: false,
        error: {
          code: 'spawn_failed',
          state: 'failed',
          invocationId: 'inv_failed',
          dispatchState: 'unknown',
          receipt: { status: 'failed', invocation_id: 'inv_failed' },
          message: 'spawn_harness_not_ready',
        },
      },
    });
  });

  it('returns completed legacy add_agent results without readiness proof as an MCP error', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule({
      workspaceSpawnResult: {
        invocation_id: 'inv_unproven',
        status: 'completed',
        output: { spawned: true, ready: false },
      },
    });
    mod.createAgentRelayMcpServer({ workspaceKey: 'rk_live_existing', agentName: 'orchestrator' });
    const result = await mocks.serverInstances[0]?.tools.get('add_agent')?.handler({
      name: 'UnprovenWorker',
      cli: 'claude',
      task: 'help',
    });
    expect(result).toMatchObject({
      isError: true,
      structuredContent: {
        ok: false,
        error: {
          code: 'spawn_failed',
          state: 'failed',
          invocationId: 'inv_unproven',
          dispatchState: 'dispatched',
          receipt: { status: 'completed', invocation_id: 'inv_unproven' },
        },
      },
    });
  });

  // relay#1751 CodeRabbit thread / relay#1563: a terminal failure receipt must
  // not echo raw upstream error text or arbitrary invocation fields (secrets,
  // internal broker diagnostics) back across the MCP boundary. Only the
  // allowlisted lifecycle-evidence fields survive.
  it('sanitizes secret-bearing upstream error text and receipt fields on legacy add_agent failures', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule({
      workspaceSpawnResult: {
        invocation_id: 'inv_secret',
        status: 'failed',
        error: 'spawn_harness_not_ready',
        // Not part of the lifecycle-evidence allowlist. A raw upstream
        // invocation record can carry broker/handler internals like this;
        // they must never cross the MCP boundary.
        api_key: 'sk_live_should_not_leak_1234567890',
        env: { RELAY_API_KEY: 'sk_live_should_not_leak_1234567890' },
      },
    });
    mod.createAgentRelayMcpServer({ workspaceKey: 'rk_live_existing', agentName: 'orchestrator' });
    const result = await mocks.serverInstances[0]?.tools.get('add_agent')?.handler({
      name: 'SecretWorker',
      cli: 'claude',
      task: 'help',
    });
    expect(result).toMatchObject({
      isError: true,
      structuredContent: {
        ok: false,
        error: {
          code: 'spawn_failed',
          state: 'failed',
          invocationId: 'inv_secret',
          receipt: { status: 'failed', invocation_id: 'inv_secret' },
        },
      },
    });
    const serialized = JSON.stringify(result);
    expect(serialized).not.toContain('sk_live_should_not_leak_1234567890');
    expect(serialized).not.toContain('RELAY_API_KEY');
    // The receipt itself must not carry the raw `api_key`/`env` fields.
    expect(result.structuredContent.error.receipt).not.toHaveProperty('api_key');
    expect(result.structuredContent.error.receipt).not.toHaveProperty('env');
  });

  it('adds post-task exit instructions for task-exit add_agent spawns', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      workspaceKey: 'rk_live_existing',
      telemetryTransport: 'stdio',
    });

    const server = mocks.serverInstances[0];
    await server.tools.get('add_agent')?.handler({
      name: 'WorkerB',
      cli: 'codex',
      task: 'Ship it',
      spawn_mode: 'task_exit',
    });

    const workspaceRelay = mocks.relayInstances.find(
      (instance) => instance.config.apiKey === 'rk_live_existing'
    );
    expect(workspaceRelay?.spawn).toHaveBeenCalledWith(
      expect.objectContaining({
        name: 'WorkerB',
        cli: 'codex',
        task: expect.stringContaining('output `/exit` on its own line'),
      })
    );
  });

  it('uses registered action tool names for dynamic action tools', async () => {
    const actions = {
      list: vi.fn(async () => [
        {
          name: 'agent.create',
          description: 'Create an agent',
          visibility: 'agent' as const,
        },
      ]),
      invoke: vi.fn(async () => ({ ok: true, action: 'agent.create', output: {} })),
    };
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      actions: actions as any,
      telemetryTransport: 'stdio',
    });

    const server = mocks.serverInstances[0];
    await vi.waitFor(() => {
      expect(server.tools.get('agent.create')).toBeDefined();
    });

    await server.tools.get('agent.create')?.handler({ name: 'WorkerB', cli: 'claude' });

    expect(actions.invoke).toHaveBeenCalledWith({
      name: 'agent.create',
      input: { name: 'WorkerB', cli: 'claude' },
      context: {
        caller: { type: 'agent', name: 'mcp' },
        emit: undefined,
      },
    });
  });

  it('invokes registered actions without routing through per-tool telemetry', async () => {
    const actions = {
      list: vi.fn(async () => []),
      invoke: vi.fn(async () => ({ ok: true, action: 'github.open_pr', output: {} })),
    };
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      actions: actions as any,
      telemetryTransport: 'stdio',
    });

    const server = mocks.serverInstances[0];
    await server.tools.get('invoke_action')?.handler({
      name: 'github.open_pr',
      input: { title: 'private PR title' },
    });

    expect(actions.invoke).toHaveBeenCalledWith({
      name: 'github.open_pr',
      input: { title: 'private PR title' },
      context: {
        caller: { type: 'agent', name: 'mcp' },
        emit: undefined,
      },
    });
    expect(mocks.telemetryTrack).not.toHaveBeenCalledWith('agent_relay_tool_call', expect.anything());
  });

  it('does not emit per-tool telemetry for the action-routed spawn tool', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      agentToken: 'at_live_fleet',
      telemetryTransport: 'stdio',
    });

    const server = mocks.serverInstances[0];
    const spawnResult = await server.tools.get('spawn')?.handler({
      name: 'FleetWorker',
      cli: 'codex',
      task: 'Implement a fix',
    });

    // The tool still runs (delegates to the actions surface)...
    expect(spawnResult.structuredContent.invocation).toMatchObject({ actionName: 'spawn' });
    // ...but, like invoke_action, it must not double-count as a per-tool call.
    expect(mocks.telemetryTrack).not.toHaveBeenCalledWith('agent_relay_tool_call', expect.anything());
  });

  it('still emits inbox piggyback and resource updates for legacy consumers', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({ telemetryTransport: 'http' });

    const server = mocks.serverInstances[0];
    expect(server.server._requestHandlers.has('resources/subscribe')).toBe(true);
    expect(server.server._requestHandlers.has('resources/unsubscribe')).toBe(true);
    expect(server.server.sendResourceUpdated).not.toHaveBeenCalled();

    await expect(
      server.tools.get('add_agent')?.handler({
        name: 'WorkerB',
        cli: 'claude',
        task: 'private task text',
      })
    ).rejects.toThrow('Workspace key not configured');
  });

  it('registers websocket resource subscriptions for legacy consumers', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      apiKey: 'rk_live_existing',
      agentToken: 'at_live_existing',
      agentName: 'PinnedWorker',
      baseUrl: 'https://relay.example.com',
    });

    const server = mocks.serverInstances[0];
    expect(server.server._requestHandlers.has('resources/subscribe')).toBe(true);
    expect(server.server._requestHandlers.has('resources/unsubscribe')).toBe(true);
    expect(server.server.sendResourceUpdated).not.toHaveBeenCalled();
  });

  it('preserves the current agent session when the workspace key does not change', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mod.createAgentRelayMcpServer({
      apiKey: 'rk_live_existing',
      agentToken: 'at_live_existing',
      agentName: 'PinnedWorker',
      baseUrl: 'https://relay.example.com',
    });

    const server = mocks.serverInstances[0];
    const setWorkspaceKeyTool = server.tools.get('set_workspace_key');

    const result = await setWorkspaceKeyTool?.handler({ workspace_key: 'rk_live_existing' });

    expect(result.structuredContent).toEqual({
      message: 'Workspace key set and persisted for this project.',
    });
    expect(mocks.persistWorkspaceSession).toHaveBeenCalledWith({
      workspaceKey: 'rk_live_existing',
    });

    await server.tools.get('check_inbox')?.handler({});
    const agentRelay = mocks.relayInstances.find((instance) => instance.config.apiKey === 'at_live_existing');
    expect(agentRelay?.as).toHaveBeenCalledWith('at_live_existing', { autoHeartbeatMs: false });
  });
});

describe('resolveStdioBootstrapOptions', () => {
  it('returns options unchanged when workspace bootstrap inputs are incomplete', async () => {
    const { mod } = await loadAgentRelayMcpModule();
    await expect(mod.resolveStdioBootstrapOptions({ agentName: 'WorkerA' })).resolves.toEqual({
      agentName: 'WorkerA',
    });
  });

  it('trusts an at_live_* agent token without probing or rotating', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    const options = {
      apiKey: 'rk_live_workspace',
      baseUrl: 'https://relay.example.com',
      agentName: 'WorkerA',
      agentToken: 'at_live_existing',
      agentType: 'agent' as const,
    };

    const result = await mod.resolveStdioBootstrapOptions(options);

    expect(result).toEqual(options);
    expect(mocks.behavior.inboxImpl).not.toHaveBeenCalled();
    expect(mocks.behavior.registerImpl).not.toHaveBeenCalled();
  });

  it('respects explicit bootstrap skipping', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    const options = {
      apiKey: 'rk_live_workspace',
      agentName: 'WorkerA',
      agentToken: 'jwt_or_external_token',
      skipBootstrap: true,
    };

    await expect(mod.resolveStdioBootstrapOptions(options)).resolves.toEqual(options);
    expect(mocks.behavior.registerImpl).not.toHaveBeenCalled();
  });

  it('mints a relaycast token when the caller provides a non-relaycast token (e.g. JWT)', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.behavior.registerImpl = vi.fn(async () => ({
      name: 'WorkerA',
      token: 'at_live_minted',
    }));

    const result = await mod.resolveStdioBootstrapOptions({
      apiKey: 'rk_live_workspace',
      agentName: 'WorkerA',
      agentToken: 'eyJhbGciOiJSUzI1NiJ9.payload.sig',
      agentType: 'human',
    });

    expect(mocks.behavior.registerImpl).toHaveBeenCalledWith({
      name: 'WorkerA',
      type: 'human',
    });
    expect(result).toEqual({
      apiKey: 'rk_live_workspace',
      agentName: 'WorkerA',
      agentToken: 'at_live_minted',
      agentType: 'human',
    });
  });

  it('mints a relaycast token when no agentToken is provided', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.behavior.registerImpl = vi.fn(async () => ({
      name: 'WorkerA',
      token: 'at_live_minted',
    }));

    const result = await mod.resolveStdioBootstrapOptions({
      apiKey: 'rk_live_workspace',
      agentName: 'WorkerA',
      agentType: 'agent',
    });

    expect(mocks.behavior.registerImpl).toHaveBeenCalledWith({
      name: 'WorkerA',
      type: 'agent',
    });
    expect(result.agentToken).toBe('at_live_minted');
  });
});

describe('resolveStdioBootstrapOptions registration failures', () => {
  const workspaceKey = 'rk_live_0123456789abcdefwxyz';
  const options = { apiKey: workspaceKey, agentName: 'WorkerA', agentType: 'agent' as const };

  // Load first: RelayError must come from the same module graph as the code under test.
  async function bootstrapFailure(
    rejection: (relay: typeof import('@relaycast/sdk')) => unknown,
    overrides: Record<string, unknown> = {}
  ): Promise<Error> {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    const relay = await import('@relaycast/sdk');
    const reason = rejection(relay);
    mocks.behavior.registerImpl = vi.fn(async () => {
      throw reason;
    });
    const error = await mod.resolveStdioBootstrapOptions({ ...options, ...overrides }).then(
      () => undefined,
      (caught: Error) => caught
    );
    expect(error).toBeInstanceOf(Error);
    expect(mocks.serverInstances).toHaveLength(0);
    return error!;
  }

  it('names the agent, phase, code and status of a typed Relaycast failure', async () => {
    // relayErrorFromApi is how the SDK client turns an error response into a RelayError.
    const error = await bootstrapFailure(({ relayErrorFromApi }) =>
      relayErrorFromApi('internal_error', 'Internal server error', 500)
    );

    // The SDK normalizes this code to `transport_error`; Relaycast's own code is reported.
    expect(error.message).toBe(
      'Relaycast MCP bootstrap registration for "WorkerA" failed: internal_error (HTTP 500): Internal server error'
    );
    expect(error.cause).toBeUndefined();
  });

  it.each([
    ['agent_already_exists', 409],
    ['agent_name_reserved', 409],
    ['workspace_mismatch', 403],
    ['Rate_Limit_Exceeded', 429],
  ])('reports the Relaycast code %s (HTTP %i) as sent', async (rawCode, statusCode) => {
    const error = await bootstrapFailure(({ relayErrorFromApi }) =>
      relayErrorFromApi(rawCode, 'Registration refused', statusCode)
    );

    expect(error.message).toBe(
      `Relaycast MCP bootstrap registration for "WorkerA" failed: ${rawCode} (HTTP ${statusCode}): Registration refused`
    );
  });

  it.each([
    ['no Relaycast code', undefined, 502],
    ["the SDK's stand-in for an unreadable error body", 'unknown_error', 502],
    ['an empty code', '', 502],
    ['a code with spaces', 'internal error', 502],
    ['a code with a line break', 'internal_error\nnext', 502],
    ['a code with a terminal escape', 'internal_error\u001b[2J', 502],
    ['a code with markup', '<b>internal_error</b>', 502],
    ['a code with shell syntax', '$(id)', 502],
    ['a code longer than 64 characters', `e${'x'.repeat(64)}`, 502],
    ['a malformed 409 code', 'name conflict!', 409],
  ])('falls back to the SDK code for %s', async (_case, rawCode, statusCode) => {
    const error = await bootstrapFailure(
      ({ RelayError, normalizeRelayErrorCode }) =>
        new RelayError(normalizeRelayErrorCode(rawCode, statusCode), 'Upstream failure', {
          statusCode,
          rawCode,
        })
    );
    const code = statusCode === 409 ? 'name_conflict' : 'transport_error';

    expect(error.message).toBe(
      `Relaycast MCP bootstrap registration for "WorkerA" failed: ${code} (HTTP ${statusCode}): Upstream failure`
    );
  });

  it('collapses database diagnostics in a typed failure', async () => {
    const error = await bootstrapFailure(({ relayErrorFromApi }) =>
      relayErrorFromApi(
        'internal_error',
        'Failed query: select id from agents where name = $1 params: WorkerA',
        500
      )
    );

    expect(error.message).toBe(
      'Relaycast MCP bootstrap registration for "WorkerA" failed: internal_error (HTTP 500): ' +
        'Relay service could not complete the request. Retry, or contact the workspace operator if the problem persists.'
    );
  });

  it.each([
    ['the workspace key', workspaceKey, 'rk_live_…wxyz'],
    ['a GitHub token', `ghp_${'a1B2'.repeat(9)}`, '…a1B2'],
  ])('masks %s returned as the Relaycast code', async (_case, rawCode, masked) => {
    const error = await bootstrapFailure(({ relayErrorFromApi }) =>
      relayErrorFromApi(rawCode, 'Registration refused', 400)
    );

    expect(error.message).toBe(
      `Relaycast MCP bootstrap registration for "WorkerA" failed: ${masked} (HTTP 400): Registration refused`
    );
    expect(`${error.stack}`).not.toContain(rawCode);
  });

  it('masks a credential that an upstream message echoes back', async () => {
    const error = await bootstrapFailure(
      ({ RelayError }) =>
        new RelayError('unauthorized', `Workspace key ${workspaceKey} was rejected`, { statusCode: 401 })
    );

    expect(error.message).toBe(
      'Relaycast MCP bootstrap registration for "WorkerA" failed: unauthorized (HTTP 401): ' +
        'Workspace key rk_live_…wxyz was rejected'
    );
  });

  it('masks a password in a base URL that fetch rejected', async () => {
    // fetch refuses a URL with userinfo and puts the whole URL in its message.
    const error = await bootstrapFailure(
      ({ RelayError }) =>
        new RelayError(
          'transport_error',
          'Network request failed: Request cannot be constructed from a URL that includes credentials: ' +
            'https://ops:hunter22@relay.example/v1/agents'
        )
    );

    expect(error.message).toBe(
      'Relaycast MCP bootstrap registration for "WorkerA" failed: transport_error: Network request failed: ' +
        'Request cannot be constructed from a URL that includes credentials: https://…@relay.example/v1/agents'
    );
  });

  it('withholds the message, stack and cause of an untyped exception', async () => {
    const error = await bootstrapFailure(() => {
      const transport = new TypeError(`fetch failed; authorization: Bearer ${workspaceKey}`);
      transport.cause = { headers: { authorization: `Bearer ${workspaceKey}` } };
      return transport;
    });

    expect(error.message).toBe(
      'Relaycast MCP bootstrap registration for "WorkerA" failed: TypeError (details withheld; they may include request credentials)'
    );
    expect(error.cause).toBeUndefined();
    expect(`${error.stack}`).not.toContain('Bearer');
    expect(`${error.stack}`).not.toContain('0123456789abcdef');
  });

  it('does not echo a non-Error rejection', async () => {
    const error = await bootstrapFailure(() => `authorization: Bearer ${workspaceKey}`);

    expect(error.message).toBe(
      'Relaycast MCP bootstrap registration for "WorkerA" failed: unknown error (details withheld; they may include request credentials)'
    );
  });

  const externalToken = 'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ3b3JrZXIifQ.c2lnbmF0dXJl';
  it.each([
    ['the workspace key', workspaceKey, {}, '"rk_live_…wxyz"'],
    ['the external agent token', externalToken, { agentToken: externalToken }, '"…dXJl"'],
    ['an unrelated live credential', 'at_live_fedcba9876543210', {}, '"at_live_…3210"'],
    ['a GitHub token', `ghp_${'a1B2'.repeat(9)}`, {}, '"…a1B2"'],
  ])('masks %s pasted into the agent name', async (_case, agentName, overrides, rendered) => {
    // The upstream message echoes the name too, the way a validation error would.
    const error = await bootstrapFailure(
      ({ RelayError }) =>
        new RelayError('transport_error', `Invalid agent name ${agentName}`, { statusCode: 400 }),
      { agentName, ...overrides }
    );

    expect(error.message).toContain(`Relaycast MCP bootstrap registration for ${rendered} failed`);
    expect(error.message).not.toContain(agentName);
    expect(`${error.stack}`).not.toContain(agentName);
  });

  it.each([
    'WorkerA',
    'task-runner',
    'desk-bot',
    'sk-reviewer',
    'sk-proj-planner',
    'ghp_reviewer',
    'cobr_worker',
    'chat_live_bot',
    'solar_ws_bot',
    'Bearer-of-news',
    'reviewer.at_live',
  ])('keeps the ordinary agent name %s verbatim', async (agentName) => {
    const error = await bootstrapFailure(
      ({ RelayError }) => new RelayError('name_conflict', 'Agent already exists', { statusCode: 409 }),
      { agentName }
    );

    expect(error.message).toBe(
      `Relaycast MCP bootstrap registration for ${JSON.stringify(agentName)} failed: name_conflict (HTTP 409): Agent already exists`
    );
  });

  it('keeps the deadline recovery guidance when registration times out', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    mocks.behavior.registerImpl = vi.fn(() => new Promise<never>(() => undefined));
    vi.useFakeTimers();
    try {
      const pending = mod.resolveStdioBootstrapOptions(options);
      const assertion = expect(pending).rejects.toThrow(
        new RegExp(
          '^Relaycast MCP bootstrap registration for "WorkerA" failed: ' +
            `Agent registration or token rotation for "WorkerA" did not complete within ${DEFAULT_AGENT_REGISTRATION_TIMEOUT_MS}ms\\. ` +
            "The request outcome is unknown\\. Retry with `agent-relay agent rotate 'WorkerA'`.*" +
            '`agent-relay agent remove \'WorkerA\' --reason "recover stale token"`'
        )
      );
      await vi.advanceTimersByTimeAsync(DEFAULT_AGENT_REGISTRATION_TIMEOUT_MS);
      await assertion;
    } finally {
      vi.useRealTimers();
    }
  });
});

describe('startAgentRelayMcpStdio', () => {
  it('boots the MCP server on stdio transport after bootstrap', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();

    await mod.startAgentRelayMcpStdio({
      apiKey: 'rk_live_workspace',
      agentName: 'WorkerA',
      agentToken: 'at_live_existing',
    });

    const server = mocks.serverInstances[0];
    expect(server.connect).toHaveBeenCalledTimes(1);
    expect(server.connect.mock.calls[0][0]).toBeInstanceOf(mocks.FakeTransport);
    expect(mocks.telemetryInit).toHaveBeenCalledWith(
      expect.objectContaining({
        showNotice: false,
        app: 'cli',
        surface: 'mcp',
      })
    );
  });

  it('starts sessions-only MCP without Relaycast registration or messaging tools', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();

    await mod.startAgentRelayMcpStdio({
      sessionsOnly: true,
      apiKey: 'rk_live_workspace',
      agentName: 'WorkerA',
    });

    const server = mocks.serverInstances[0];
    expect(server.connect).toHaveBeenCalledTimes(1);
    expect([...server.tools.keys()]).toEqual([
      'search_shared_sessions',
      'get_shared_session',
      'get_shared_session_context',
    ]);
    expect(mocks.behavior.registerImpl).not.toHaveBeenCalled();
    expect(mocks.relayInstances).toHaveLength(0);
    expect(server.options).toMatchObject({ capabilities: { tools: {} } });
    expect((server.options as { capabilities: unknown }).capabilities).not.toHaveProperty('resources');
    expect((server.options as { capabilities: unknown }).capabilities).not.toHaveProperty('prompts');
  });

  it('bounds optional Cloud discovery and cleanup without blocking local messaging', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    vi.useFakeTimers();
    try {
      const close = vi.fn(() => new Promise<void>(() => undefined));
      let finishDiscovery!: (tools: []) => void;
      const listTools = vi.fn(
        () =>
          new Promise<[]>((resolve) => {
            finishDiscovery = resolve;
          })
      );
      const startup = mod.startAgentRelayMcpStdio({
        skipBootstrap: true,
        sharedSessionsClient: { listTools, close, callTool: vi.fn() },
      });
      await vi.advanceTimersByTimeAsync(1_999);
      expect(mocks.serverInstances).toHaveLength(0);
      await vi.advanceTimersByTimeAsync(1);
      await startup;
      expect(close).toHaveBeenCalledTimes(1);
      const server = mocks.serverInstances[0];
      expect(server.connect).toHaveBeenCalledTimes(1);
      expect(server.tools.has('post_message')).toBe(true);
      expect(server.tools.has('search_shared_sessions')).toBe(false);
      finishDiscovery([]);
      await Promise.resolve();
      expect(mocks.serverInstances).toHaveLength(1);
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it('keeps sessions-only discovery pending beyond the optional startup budget', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    vi.useFakeTimers();
    try {
      let finishDiscovery!: (tools: Array<{ name: string; inputSchema: { type: 'object' } }>) => void;
      const close = vi.fn(async () => undefined);
      const startup = mod.startAgentRelayMcpStdio({
        sessionsOnly: true,
        sharedSessionsClient: {
          listTools: () =>
            new Promise((resolve) => {
              finishDiscovery = resolve;
            }),
          callTool: vi.fn(),
          close,
        },
      });
      await vi.advanceTimersByTimeAsync(2_001);
      expect(mocks.serverInstances).toHaveLength(0);
      expect(close).not.toHaveBeenCalled();
      finishDiscovery(
        ['search_shared_sessions', 'get_shared_session', 'get_shared_session_context'].map((name) => ({
          name,
          inputSchema: { type: 'object' },
        }))
      );
      await startup;
      expect(mocks.serverInstances[0].connect).toHaveBeenCalledTimes(1);
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it('clears the optional discovery timer when Cloud rejects before the deadline', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    vi.useFakeTimers();
    try {
      const close = vi.fn(async () => undefined);
      await mod.startAgentRelayMcpStdio({
        skipBootstrap: true,
        sharedSessionsClient: {
          listTools: vi.fn(async () => {
            throw new Error('Cloud unavailable');
          }),
          callTool: vi.fn(),
          close,
        },
      });
      expect(close).toHaveBeenCalledTimes(1);
      expect(mocks.serverInstances[0].tools.has('post_message')).toBe(true);
      expect(mocks.serverInstances[0].connect).toHaveBeenCalledTimes(1);
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it.each([
    ['empty', []],
    ['partial', ['search_shared_sessions', 'get_shared_session']],
  ])('refuses an %s hosted toolset before connecting sessions-only MCP', async (_case, toolNames) => {
    const { mod, mocks } = await loadAgentRelayMcpModule({ sharedSessionToolNames: toolNames });

    await expect(mod.startAgentRelayMcpStdio({ sessionsOnly: true })).rejects.toThrow(
      'does not support shared sessions yet'
    );

    expect(mocks.serverInstances).toHaveLength(0);
    expect(mocks.relayInstances).toHaveLength(0);
  });

  it('reports entrypoint startup failures to stderr and exits', async () => {
    const stderrWrite = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);
    const exit = vi.spyOn(process, 'exit').mockImplementation((() => undefined) as never);

    await loadAgentRelayMcpModule({ forceEntrypoint: true, connectThrows: true });

    await vi.waitFor(() => {
      expect(stderrWrite).toHaveBeenCalledWith(expect.stringContaining('stdio connect failed'));
      expect(exit).toHaveBeenCalledWith(1);
    });
  });

  it('registers a configured agent and connects without reporting an error', async () => {
    const stderrWrite = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);
    const { mod, mocks } = await loadAgentRelayMcpModule();

    await mod.startAgentRelayMcpStdio({ apiKey: 'rk_live_workspace', agentName: 'WorkerA' });

    expect(mocks.behavior.registerImpl).toHaveBeenCalledWith({ name: 'WorkerA', type: undefined });
    expect(mocks.serverInstances[0].connect).toHaveBeenCalledTimes(1);
    expect(stderrWrite).not.toHaveBeenCalled();
  });

  it('fails closed without connecting when bootstrap registration fails', async () => {
    const { mod, mocks } = await loadAgentRelayMcpModule();
    const { RelayError } = await import('@relaycast/sdk');
    mocks.behavior.registerImpl = vi.fn(async () => {
      throw new RelayError('transport_error', 'Internal server error', { statusCode: 500 });
    });

    await expect(
      mod.startAgentRelayMcpStdio({ apiKey: 'rk_live_workspace', agentName: 'WorkerA' })
    ).rejects.toThrow(
      'Relaycast MCP bootstrap registration for "WorkerA" failed: transport_error (HTTP 500)'
    );

    expect(mocks.serverInstances).toHaveLength(0);
  });

  it('reports an entrypoint bootstrap failure to stderr without the workspace key', async () => {
    const workspaceKey = 'rk_live_0123456789abcdefwxyz';
    vi.stubEnv('AGENT_RELAY_HOME', path.join(os.tmpdir(), 'agent-relay-mcp-bootstrap-test-missing'));
    vi.stubEnv('RELAY_WORKSPACE_KEY', workspaceKey);
    vi.stubEnv('AGENT_RELAY_WORKSPACE_KEY', '');
    vi.stubEnv('RELAY_API_KEY', '');
    vi.stubEnv('RELAY_AGENT_NAME', 'WorkerA');
    vi.stubEnv('RELAY_AGENT_TOKEN', '');
    vi.stubEnv('RELAY_BASE_URL', '');
    vi.stubEnv('RELAY_SKIP_BOOTSTRAP', '');
    const stderrWrite = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);
    const exit = vi.spyOn(process, 'exit').mockImplementation((() => undefined) as never);

    const { mocks } = await loadAgentRelayMcpModule({
      forceEntrypoint: true,
      registerImpl: vi.fn(async () => {
        throw new Error(`request failed with authorization: Bearer ${workspaceKey}`);
      }),
    });

    await vi.waitFor(() => expect(exit).toHaveBeenCalledWith(1));
    const stderr = stderrWrite.mock.calls.map(([chunk]) => String(chunk)).join('');
    expect(stderr).toContain(
      'Relaycast MCP bootstrap registration for "WorkerA" failed: Error (details withheld; they may include request credentials)'
    );
    expect(stderr).not.toContain('0123456789abcdef');
    expect(stderr).not.toContain('Bearer');
    expect(mocks.serverInstances).toHaveLength(0);
  });
});
