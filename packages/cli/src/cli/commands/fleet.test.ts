import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { Command } from 'commander';
import { CloudFleetSandboxProvisionError } from '@agent-relay/cloud';
import { RelayPlacementError } from '@agent-relay/sdk';
import { afterEach, describe, expect, it, onTestFinished, vi } from 'vitest';

afterEach(() => vi.unstubAllEnvs());

import { registerFleetCommands, type FleetCommandDependencies } from './fleet.js';
import { resolveWorkspaceTransport, type SdkClientOptions } from '../lib/sdk-client.js';
import { writeProjectWorkspaceKey } from '../lib/project-workspace-key.js';
import { spawnPlacementReceipt } from '../lib/spawn-lifecycle.js';
import { MAX_TASK_BYTES } from '../lib/task-input.js';

const REPLAY_SANDBOX_ID = 'sbx_123e4567-e89b-42d3-a456-426614174000';
const REPLAY_SANDBOX_NAME = 'fleet-sandbox-123e4567-e89b-42d3-a456-426614174000';
const AGENT37_RELAYCAST_TARGET = {
  route: 'agent37-isolated' as const,
  baseUrl: 'https://agent37-cast.agentrelay.com',
  workspaceId: 'rw_abc',
  relaycastApiKey: 'rk_live_agent37_target',
};
const CANONICAL_RELAYCAST_TARGET = {
  route: 'canonical' as const,
  baseUrl: 'https://cast.agentrelay.com',
  workspaceId: 'rw_abc',
  relaycastApiKey: 'rk_live_canonical_target',
};
const DEV_RELAYCAST_TARGET = {
  route: 'canonical' as const,
  baseUrl: 'https://dev-cast.agentrelay.com',
  workspaceId: 'rw_abc',
  relaycastApiKey: 'rk_live_dev_target',
};
const DEV_CLOUD_API_URL = 'https://dev.agentrelay.com/cloud';

const LIVE_AGENT_CAPABILITY_NAME = 'relay:live-agents:v1';
const liveAgentCapabilities = (...names: string[]) => [
  {
    name: LIVE_AGENT_CAPABILITY_NAME,
    kind: 'capacity',
    metadata: { names },
  },
];

describe('spawn lifecycle receipts', () => {
  it('preserves no-dispatch pending evidence separately from a dispatched timeout', () => {
    expect(
      spawnPlacementReceipt({ invocation_id: 'inv_pending', status: 'pending', dispatched_node_id: null })
    ).toEqual({
      state: 'accepted',
      dispatchState: 'not_dispatched',
      invocationId: 'inv_pending',
    });
    expect(
      spawnPlacementReceipt({
        invocation_id: 'inv_dispatched',
        status: 'invoked',
        dispatched_node_id: 'node-a',
      })
    ).toEqual({
      state: 'unconfirmed_may_be_running',
      dispatchState: 'dispatched',
      invocationId: 'inv_dispatched',
      dispatchedNodeId: 'node-a',
    });
    expect(
      spawnPlacementReceipt({
        invocation_id: 'inv_ready',
        status: 'completed',
        output: { spawned: true, ready: true },
      })
    ).toMatchObject({ state: 'ready', dispatchState: 'dispatched' });
    expect(
      spawnPlacementReceipt({ invocation_id: 'inv_completed_without_proof', status: 'completed' })
    ).toMatchObject({ state: 'failed', dispatchState: 'dispatched' });
  });
});

describe('fleet command support', () => {
  it.each(['config', 'enable', 'disable', 'inherit'])(
    'fleet %s is a hidden no-op without workspace access',
    async (command) => {
      const createWorkspaceRelay = vi.fn(() => {
        throw new Error('workspace access forbidden');
      });
      const createFleetWorkspaceClient = vi.fn(() => {
        throw new Error('fleet access forbidden');
      });
      const logs: string[] = [];
      const errors: string[] = [];
      const exit = vi.fn();
      const program = new Command();
      program.exitOverride();
      registerFleetCommands(program, {
        createFleetWorkspaceClient: createFleetWorkspaceClient as never,
        sdk: {
          createAgentRelay: vi.fn() as never,
          createWorkspaceRelay: createWorkspaceRelay as never,
          createWorkspace: vi.fn() as never,
          log: (message: unknown) => logs.push(String(message)),
          error: vi.fn(),
          exit: exit as never,
        },
        log: () => undefined,
        warn: () => undefined,
        error: (message: string) => errors.push(message),
        exit: exit as never,
      });
      // Both credential-free fresh workspaces and older scripts with SDK options work.
      for (const options of [[], ['--workspace-key', 'rk_live_test', '--base-url', 'http://127.0.0.1:1']]) {
        await program.parseAsync(['fleet', command, ...options], { from: 'user' });
      }
      expect(createWorkspaceRelay).not.toHaveBeenCalled();
      expect(createFleetWorkspaceClient).not.toHaveBeenCalled();
      expect(exit).not.toHaveBeenCalled();
      expect(errors.join('\n')).toContain(
        'Fleet nodes need no per-workspace enablement; this command is a no-op.'
      );
      expect(errors.join('\n')).not.toContain('requires @relaycast/sdk');
      const group = program.commands.find((entry) => entry.name() === 'fleet')!;
      expect(
        (group.commands.find((entry) => entry.name() === command) as Command & { _hidden: boolean })._hidden
      ).toBe(true);
      expect(group.helpInformation()).not.toMatch(new RegExp(`\\b${command}\\b`));
      if (command === 'config') {
        expect(logs).toHaveLength(2);
        for (const log of logs)
          expect(JSON.parse(log)).toEqual({
            command: 'fleet config',
            status: 'deprecated',
            effect: 'none',
            message: 'Fleet nodes need no per-workspace enablement; this command is a no-op.',
          });
      } else expect(logs).toEqual([]);
      if (command === 'disable') expect(errors.join('\n')).toContain('Fleet nodes have not been disabled.');
    }
  );

  it('fleet nodes accepts --wk as an alias for --workspace-key', async () => {
    const nodes = { list: vi.fn(async () => []) };
    const createWorkspaceRelay = vi.fn(() => ({ nodes }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: vi.fn(),
        exit: vi.fn((code) => {
          throw new Error(`CLI exit ${code}`);
        }) as never,
      },
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(['fleet', 'nodes', '--wk', 'rk_live_alias'], { from: 'user' });

    // The alias is folded into workspaceKey before the action resolves the client.
    expect(createWorkspaceRelay).toHaveBeenCalledWith({
      workspaceKey: 'rk_live_alias',
      token: undefined,
      baseUrl: undefined,
    });
    expect(nodes.list).toHaveBeenCalledTimes(1);
  });

  it('fleet nodes prefers an explicit --workspace-key over --wk', async () => {
    const nodes = { list: vi.fn(async () => []) };
    const createWorkspaceRelay = vi.fn(() => ({ nodes }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      ['fleet', 'nodes', '--workspace-key', 'rk_live_explicit', '--wk', 'rk_live_alias'],
      { from: 'user' }
    );

    expect(createWorkspaceRelay).toHaveBeenCalledWith({
      workspaceKey: 'rk_live_explicit',
      token: undefined,
      baseUrl: undefined,
    });
  });

  it('fleet nodes list --pretty renders a human-readable node table', async () => {
    const nodes = {
      list: vi.fn(async () => [
        {
          id: 'node_123',
          name: 'sf-mini',
          status: 'online',
          live: true,
          handlersLive: true,
          activeAgents: 2,
          maxAgents: 15,
          version: 'relay-broker/12.3.0',
          lastHeartbeatAt: new Date().toISOString(),
          capabilities: [],
          tags: [],
        },
        {
          id: 'node_unbounded',
          name: 'relay-1797-r2-broker',
          status: 'online',
          live: true,
          handlersLive: true,
          activeAgents: 0,
          maxAgents: 0,
          version: 'relay-broker/12.2.5',
          lastHeartbeatAt: new Date().toISOString(),
          capabilities: [],
          tags: [],
        },
      ]),
    };
    const logs: string[] = [];
    const program = new Command();
    program.enablePositionalOptions();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({ nodes })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      log: (...args: unknown[]) => logs.push(args.join(' ')),
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(['fleet', 'nodes', 'list', '--pretty', '--workspace-key', 'rk_live_test'], {
      from: 'user',
    });

    expect(logs).toHaveLength(1);
    expect(logs[0]).toContain('NODE');
    expect(logs[0]).toContain('NODE ID');
    expect(logs[0]).toContain('sf-mini');
    expect(logs[0]).toContain('node_123');
    expect(logs[0]).toContain('2/15');
    expect(logs[0]).toContain('relay-broker/12.3.0');
    expect(logs[0]).toContain('relay-1797-r2-broker');
    expect(logs[0]).toContain('0/unlimited');
  });

  it('fleet nodes preserves filters and workspace routing declared before list', async () => {
    const nodes = {
      list: vi.fn(async () => [
        {
          id: 'node_offline',
          name: 'sf-mini',
          status: 'offline',
          live: false,
          handlersLive: false,
          activeAgents: 0,
          maxAgents: 15,
          capabilities: [],
          tags: [],
        },
      ]),
    };
    const createWorkspaceRelay = vi.fn(() => ({ nodes }));
    const logs: string[] = [];
    const program = new Command();
    program.enablePositionalOptions();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      log: (...args: unknown[]) => logs.push(args.join(' ')),
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'nodes',
        '--workspace-key',
        'rk_live_parent',
        '--name',
        'sf-mini',
        '--capability',
        'spawn:codex',
        '--all',
        'list',
        '--pretty',
      ],
      { from: 'user' }
    );

    expect(createWorkspaceRelay).toHaveBeenCalledWith({
      workspaceKey: 'rk_live_parent',
      token: undefined,
      baseUrl: undefined,
    });
    expect(nodes.list).toHaveBeenCalledWith({ capability: 'spawn:codex', name: 'sf-mini' });
    expect(logs[0]).toContain('sf-mini');
  });

  it('fleet nodes --pretty keeps the short form available', async () => {
    const nodes = {
      list: vi.fn(async () => [
        {
          id: 'node_456',
          name: 'finn-mini',
          status: 'online',
          live: true,
          handlersLive: true,
          activeAgents: 0,
          maxAgents: 15,
          capabilities: [],
          tags: [],
        },
      ]),
    };
    const logs: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({ nodes })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      log: (...args: unknown[]) => logs.push(args.join(' ')),
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(['fleet', 'nodes', '--pretty', '--workspace-key', 'rk_live_test'], {
      from: 'user',
    });

    expect(logs[0]).toContain('finn-mini');
    expect(logs[0]).toContain('0/15');
  });

  it('must-fire: fleet agent list --node returns the named remote node agents', async () => {
    const nodes = {
      list: vi.fn(async () => [
        {
          name: 'finn-mini',
          status: 'online',
          live: true,
          handlersLive: true,
          activeAgents: 1,
          capabilities: liveAgentCapabilities('finn-worker'),
          tags: [],
        },
      ]),
    };
    const agents = { list: vi.fn(async () => []) };
    const logs: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      core: {
        getProjectPaths: () => ({ projectRoot: '/p', dataDir: '/p/.agentworkforce/relay', teamDir: '/p' }),
        exit: vi.fn(),
      } as never,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({ nodes, agents })) as never,
        createWorkspace: vi.fn() as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      ['fleet', 'agent', 'list', '--node', 'finn-mini', '--json', '--workspace-key', 'rk_live_test'],
      { from: 'user' }
    );

    expect(nodes.list).toHaveBeenCalledWith({ name: 'finn-mini' });
    const output = JSON.parse(logs[0]!);
    expect(output.perNode.map((row: { node: string }) => row.node)).toEqual(['finn-mini']);
    expect(output.perNode.map((row: { name: string }) => row.name)).toEqual(['finn-worker']);
    expect(output.perNode.some((row: { node: string }) => row.node === 'live-node')).toBe(false);
  });

  it('must-not-fire: fleet agent list --node excludes other nodes and roster-only rows', async () => {
    const nodes = {
      // Deliberately return an extra node even though the query names finn-mini:
      // the CLI must enforce the filter rather than trust a remote API to do it.
      list: vi.fn(async () => [
        {
          name: 'finn-mini',
          status: 'online',
          live: true,
          handlersLive: true,
          activeAgents: 1,
          capabilities: liveAgentCapabilities('finn-mini-worker'),
          tags: [],
        },
        {
          name: 'sf-mini',
          status: 'online',
          live: true,
          handlersLive: true,
          activeAgents: 1,
          capabilities: liveAgentCapabilities('sf-mini-worker'),
          tags: [],
        },
      ]),
    };
    const agents = {
      list: vi.fn(async () => [
        { name: 'sf-mini-worker', status: 'online' },
        { name: 'historical-roster-sediment', status: 'online' },
      ]),
    };
    const logs: string[] = [];
    const warnings: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      core: {
        getProjectPaths: () => ({ projectRoot: '/p', dataDir: '/p/.agentworkforce/relay', teamDir: '/p' }),
        exit: vi.fn(),
      } as never,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({ nodes, agents })) as never,
        createWorkspace: vi.fn() as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    await program.parseAsync(
      ['fleet', 'agent', 'list', '--node', 'finn-mini', '--workspace-key', 'rk_live_test'],
      { from: 'user' }
    );

    expect(nodes.list).toHaveBeenCalledWith({ name: 'finn-mini' });
    expect(agents.list).not.toHaveBeenCalled();
    const output = JSON.parse(logs[0]!);
    expect(output.perNode.map((row: { node: string }) => row.node)).toEqual(['finn-mini']);
    expect(output.perNode.map((row: { name: string }) => row.name)).toEqual(['finn-mini-worker']);
    expect(output.unplacedRoster).toEqual([]);
    // A targeted --node listing skips the roster fetch. Label that skip so
    // the reader does not read the missing roster check as a negative result.
    expect(warnings.join('\n')).toMatch(/roster not queried for a targeted --node listing/);
  });

  it('fleet nodes hides offline and direct pseudo-nodes by default', async () => {
    const listedNodes = [
      {
        name: 'sf-mini',
        status: 'online',
        live: true,
        handlersLive: true,
        capabilities: [{ name: 'spawn:codex' }],
        tags: [],
      },
      {
        name: 'legacy-live-runner',
        status: 'online',
        capabilities: [{ name: 'spawn:codex' }],
        tags: [],
      },
      {
        name: 'detached-runner',
        status: 'online',
        live: true,
        handlersLive: false,
        capabilities: [{ name: 'spawn:codex' }],
        tags: [],
      },
      {
        name: 'old-runner',
        status: 'offline',
        live: false,
        capabilities: [{ name: 'spawn:codex' }],
        tags: [],
      },
      {
        name: 'stale-online-runner',
        status: 'online',
        live: false,
        capabilities: [{ name: 'spawn:codex' }],
        tags: [],
      },
      {
        name: 'direct-123',
        status: 'online',
        live: true,
        capabilities: [],
        tags: ['implicit', 'direct'],
      },
    ];
    const nodes = { list: vi.fn(async () => listedNodes) };
    const logs: string[] = [];
    const warnings: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({ nodes })) as never,
        createWorkspace: vi.fn() as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    await program.parseAsync(['fleet', 'nodes', '--workspace-key', 'rk_live_test'], {
      from: 'user',
    });

    expect(JSON.parse(logs[0]!)).toEqual({ nodes: listedNodes.slice(0, 2) });
    expect(warnings.join('\n')).toMatch(/4 offline or non-fleet records hidden/);
    expect(warnings.join('\n')).toMatch(/--all/);
  });

  it('fleet nodes --all includes offline and direct history records', async () => {
    const listedNodes = [
      { name: 'old-runner', status: 'offline', live: false, capabilities: [], tags: [] },
      {
        name: 'detached-runner',
        status: 'online',
        live: true,
        handlersLive: false,
        capabilities: [],
        tags: [],
      },
      {
        name: 'sf-mini',
        status: 'online',
        live: true,
        handlersLive: true,
        capabilities: [],
        tags: [],
      },
      {
        name: 'direct-123',
        status: 'offline',
        live: false,
        capabilities: [],
        tags: ['implicit', 'direct'],
      },
    ];
    const nodes = { list: vi.fn(async () => listedNodes) };
    const logs: string[] = [];
    const warnings: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({ nodes })) as never,
        createWorkspace: vi.fn() as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    await program.parseAsync(['fleet', 'nodes', '--workspace-key', 'rk_live_test', '--all'], {
      from: 'user',
    });

    expect(JSON.parse(logs[0]!)).toEqual({
      nodes: [listedNodes[2], listedNodes[0], listedNodes[1], listedNodes[3]],
    });
    expect(warnings).toEqual([]);
  });

  it('fleet nodes warns when the workspace key is inferred from the project broker', async () => {
    const projectRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-fleet-proj-'));
    const saved = {
      project: process.env.AGENT_RELAY_PROJECT,
      ws: process.env.RELAY_WORKSPACE_KEY,
      agentWs: process.env.AGENT_RELAY_WORKSPACE_KEY,
      api: process.env.RELAY_API_KEY,
    };
    process.env.AGENT_RELAY_PROJECT = projectRoot;
    delete process.env.RELAY_WORKSPACE_KEY;
    delete process.env.AGENT_RELAY_WORKSPACE_KEY;
    delete process.env.RELAY_API_KEY;
    writeProjectWorkspaceKey(path.join(projectRoot, '.agentworkforce/relay'), 'rk_project_broker');

    const warnings: string[] = [];
    const nodes = { list: vi.fn(async () => []) };
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({ nodes })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    try {
      await program.parseAsync(['fleet', 'nodes'], { from: 'user' });
    } finally {
      if (saved.project === undefined) delete process.env.AGENT_RELAY_PROJECT;
      else process.env.AGENT_RELAY_PROJECT = saved.project;
      if (saved.ws !== undefined) process.env.RELAY_WORKSPACE_KEY = saved.ws;
      if (saved.agentWs === undefined) delete process.env.AGENT_RELAY_WORKSPACE_KEY;
      else process.env.AGENT_RELAY_WORKSPACE_KEY = saved.agentWs;
      if (saved.api !== undefined) process.env.RELAY_API_KEY = saved.api;
      fs.rmSync(projectRoot, { recursive: true, force: true });
    }

    // The warning is advisory only — the roster is still fetched and printed.
    expect(warnings.join('\n')).toMatch(/workspace session pinned to this project/);
    expect(nodes.list).toHaveBeenCalledTimes(1);
  });

  it('fleet nodes does not warn when an explicit key overrides a recorded project key', async () => {
    // A recorded project key IS present (the same context that makes the sibling
    // test warn); the explicit --wk must take precedence and suppress the advisory.
    const projectRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-fleet-proj-'));
    const saved = {
      project: process.env.AGENT_RELAY_PROJECT,
      ws: process.env.RELAY_WORKSPACE_KEY,
      agentWs: process.env.AGENT_RELAY_WORKSPACE_KEY,
      api: process.env.RELAY_API_KEY,
    };
    process.env.AGENT_RELAY_PROJECT = projectRoot;
    delete process.env.RELAY_WORKSPACE_KEY;
    delete process.env.AGENT_RELAY_WORKSPACE_KEY;
    delete process.env.RELAY_API_KEY;
    writeProjectWorkspaceKey(path.join(projectRoot, '.agentworkforce/relay'), 'rk_project_broker');

    const warnings: string[] = [];
    const nodes = { list: vi.fn(async () => []) };
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({ nodes })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    try {
      await program.parseAsync(['fleet', 'nodes', '--wk', 'rk_live_alias'], { from: 'user' });
    } finally {
      if (saved.project === undefined) delete process.env.AGENT_RELAY_PROJECT;
      else process.env.AGENT_RELAY_PROJECT = saved.project;
      if (saved.ws !== undefined) process.env.RELAY_WORKSPACE_KEY = saved.ws;
      if (saved.agentWs === undefined) delete process.env.AGENT_RELAY_WORKSPACE_KEY;
      else process.env.AGENT_RELAY_WORKSPACE_KEY = saved.agentWs;
      if (saved.api !== undefined) process.env.RELAY_API_KEY = saved.api;
      fs.rmSync(projectRoot, { recursive: true, force: true });
    }

    expect(warnings).toEqual([]);
    expect(nodes.list).toHaveBeenCalledTimes(1);
  });

  it('fleet nodes warns naming the active workspace when falling back to the global store, and explains 401s', async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-fleet-home-'));
    const projectRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-fleet-empty-'));
    const saved = {
      home: process.env.AGENT_RELAY_HOME,
      project: process.env.AGENT_RELAY_PROJECT,
      ws: process.env.RELAY_WORKSPACE_KEY,
      agentWs: process.env.AGENT_RELAY_WORKSPACE_KEY,
      api: process.env.RELAY_API_KEY,
    };

    const warnings: string[] = [];
    const errors: string[] = [];
    try {
      process.env.AGENT_RELAY_HOME = home;
      process.env.AGENT_RELAY_PROJECT = projectRoot;
      delete process.env.RELAY_WORKSPACE_KEY;
      delete process.env.AGENT_RELAY_WORKSPACE_KEY;
      delete process.env.RELAY_API_KEY;
      const { setWorkspaceKey, switchWorkspace } = await import('@agent-relay/cloud');
      setWorkspaceKey('default', 'rk_stale_global', { AGENT_RELAY_HOME: home });

      setWorkspaceKey('other', 'rk_live_other');
      let usedKey: string | undefined;
      const nodes = {
        list: vi.fn(async () => {
          throw Object.assign(new Error('Invalid API key'), { status: 401 });
        }),
      };
      const program = new Command();
      program.exitOverride();
      registerFleetCommands(program, {
        resolveSandboxRepository: () => undefined,
        sdk: {
          createAgentRelay: vi.fn() as never,
          createWorkspaceRelay: vi.fn((options: SdkClientOptions) => {
            usedKey = resolveWorkspaceTransport(options).workspaceKey;
            return { nodes };
          }) as never,
          createWorkspace: vi.fn() as never,
          log: vi.fn() as never,
          error: (...args: unknown[]) => errors.push(args.join(' ')),
          exit: vi.fn((code) => {
            throw new Error(`exit:${code}`);
          }) as never,
        },
        log: () => undefined,
        warn: (...args: unknown[]) => {
          warnings.push(args.join(' '));
          // Simulate a different session switching after the advisory.
          switchWorkspace('other');
        },
        error: () => undefined,
      });

      await expect(program.parseAsync(['fleet', 'nodes'], { from: 'user' })).rejects.toThrow('exit:1');
      expect(usedKey).toBe('rk_stale_global');
    } finally {
      if (saved.home === undefined) delete process.env.AGENT_RELAY_HOME;
      else process.env.AGENT_RELAY_HOME = saved.home;
      if (saved.project === undefined) delete process.env.AGENT_RELAY_PROJECT;
      else process.env.AGENT_RELAY_PROJECT = saved.project;
      if (saved.ws !== undefined) process.env.RELAY_WORKSPACE_KEY = saved.ws;
      if (saved.agentWs === undefined) delete process.env.AGENT_RELAY_WORKSPACE_KEY;
      else process.env.AGENT_RELAY_WORKSPACE_KEY = saved.agentWs;
      if (saved.api !== undefined) process.env.RELAY_API_KEY = saved.api;
      fs.rmSync(home, { recursive: true, force: true });
      fs.rmSync(projectRoot, { recursive: true, force: true });
    }

    expect(warnings.join('\n')).toContain('machine-global active workspace "default"');
    expect(errors.join('\n')).toContain('Key for active workspace "default" was rejected');
    expect(errors.join('\n')).toContain('workspace switch');
  });

  it('fleet nodes does not rewrite 401 errors when an explicit --workspace-key is supplied', async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-fleet-home-'));
    const projectRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-fleet-empty-'));
    const saved = {
      home: process.env.AGENT_RELAY_HOME,
      project: process.env.AGENT_RELAY_PROJECT,
      ws: process.env.RELAY_WORKSPACE_KEY,
      agentWs: process.env.AGENT_RELAY_WORKSPACE_KEY,
      api: process.env.RELAY_API_KEY,
    };
    process.env.AGENT_RELAY_HOME = home;
    process.env.AGENT_RELAY_PROJECT = projectRoot;
    delete process.env.RELAY_WORKSPACE_KEY;
    delete process.env.AGENT_RELAY_WORKSPACE_KEY;
    delete process.env.RELAY_API_KEY;
    const { setWorkspaceKey } = await import('@agent-relay/cloud');
    setWorkspaceKey('default', 'rk_stale_global', { AGENT_RELAY_HOME: home });

    const warnings: string[] = [];
    const errors: string[] = [];
    const nodes = {
      list: vi.fn(async () => {
        throw Object.assign(new Error('Invalid API key'), { status: 401 });
      }),
    };
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({ nodes })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: (...args: unknown[]) => errors.push(args.join(' ')),
        exit: vi.fn((code) => {
          throw new Error(`exit:${code}`);
        }) as never,
      },
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    try {
      await expect(
        program.parseAsync(['fleet', 'nodes', '--workspace-key', 'rk_explicit_bad'], { from: 'user' })
      ).rejects.toThrow('exit:1');
    } finally {
      if (saved.home === undefined) delete process.env.AGENT_RELAY_HOME;
      else process.env.AGENT_RELAY_HOME = saved.home;
      if (saved.project === undefined) delete process.env.AGENT_RELAY_PROJECT;
      else process.env.AGENT_RELAY_PROJECT = saved.project;
      if (saved.ws !== undefined) process.env.RELAY_WORKSPACE_KEY = saved.ws;
      if (saved.agentWs === undefined) delete process.env.AGENT_RELAY_WORKSPACE_KEY;
      else process.env.AGENT_RELAY_WORKSPACE_KEY = saved.agentWs;
      if (saved.api !== undefined) process.env.RELAY_API_KEY = saved.api;
      fs.rmSync(home, { recursive: true, force: true });
      fs.rmSync(projectRoot, { recursive: true, force: true });
    }

    expect(warnings).toEqual([]);
    expect(errors.join('\n')).toBe('Invalid API key');
  });

  it('fleet agent list and fleet release warn on global-store fallback and explain 401s', async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-fleet-home-'));
    const projectRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-fleet-empty-'));
    const saved = {
      home: process.env.AGENT_RELAY_HOME,
      project: process.env.AGENT_RELAY_PROJECT,
      ws: process.env.RELAY_WORKSPACE_KEY,
      agentWs: process.env.AGENT_RELAY_WORKSPACE_KEY,
      api: process.env.RELAY_API_KEY,
    };
    process.env.AGENT_RELAY_HOME = home;
    process.env.AGENT_RELAY_PROJECT = projectRoot;
    delete process.env.RELAY_WORKSPACE_KEY;
    delete process.env.AGENT_RELAY_WORKSPACE_KEY;
    delete process.env.RELAY_API_KEY;
    const { setWorkspaceKey } = await import('@agent-relay/cloud');
    setWorkspaceKey('ops-global', 'rk_stale_global', { AGENT_RELAY_HOME: home });

    const runWithFailure = async (args: string[]) => {
      const warnings: string[] = [];
      const errors: string[] = [];
      const program = new Command();
      program.exitOverride();
      registerFleetCommands(program, {
        resolveSandboxRepository: () => undefined,
        createFleetWorkspaceClient: () =>
          ({
            agents: {
              release: vi.fn(async () => {
                throw { statusCode: 401 };
              }),
            },
          }) as never,
        sdk: {
          createAgentRelay: vi.fn() as never,
          createWorkspaceRelay: vi.fn(() => ({
            nodes: {
              list: vi.fn(async () => {
                throw new Error('401 Unauthorized');
              }),
            },
          })) as never,
          createWorkspace: vi.fn() as never,
          log: vi.fn() as never,
          error: (...args: unknown[]) => errors.push(args.join(' ')),
          exit: vi.fn((code) => {
            throw new Error(`exit:${code}`);
          }) as never,
        },
        log: () => undefined,
        warn: (...args: unknown[]) => warnings.push(args.join(' ')),
        error: () => undefined,
      });

      await expect(program.parseAsync(args, { from: 'user' })).rejects.toThrow('exit:1');
      return { warnings: warnings.join('\n'), errors: errors.join('\n') };
    };

    try {
      const listResult = await runWithFailure(['fleet', 'agent', 'list']);
      expect(listResult.warnings).toContain('machine-global active workspace "ops-global"');
      expect(listResult.errors).toContain('Key for active workspace "ops-global" was rejected');

      const releaseResult = await runWithFailure(['fleet', 'release', 'worker-1']);
      expect(releaseResult.warnings).toContain('machine-global active workspace "ops-global"');
      expect(releaseResult.errors).toContain('Key for active workspace "ops-global" was rejected');

      // Deletion-only 401 after a successful stop (deleteAgent: false) must also explain store auth.
      const deleteWarnings: string[] = [];
      const deleteErrors: string[] = [];
      const retireOwnedBindings = vi.fn(async () => undefined);
      const releaseSpy = vi.fn(async (input: { deleteAgent?: boolean }) => {
        if (input.deleteAgent) {
          throw { statusCode: 401 };
        }
        return { name: 'worker-1', released: true };
      });
      const deleteProgram = new Command();
      deleteProgram.exitOverride();
      registerFleetCommands(deleteProgram, {
        resolveSandboxRepository: () => undefined,
        retireOwnedBindings,
        createFleetWorkspaceClient: () =>
          ({
            agents: {
              release: releaseSpy,
            },
          }) as never,
        sdk: {
          createAgentRelay: vi.fn() as never,
          createWorkspaceRelay: vi.fn() as never,
          createWorkspace: vi.fn() as never,
          log: vi.fn() as never,
          error: (...args: unknown[]) => deleteErrors.push(args.join(' ')),
          exit: vi.fn((code) => {
            throw new Error(`exit:${code}`);
          }) as never,
        },
        log: () => undefined,
        warn: (...args: unknown[]) => deleteWarnings.push(args.join(' ')),
        error: () => undefined,
      });

      await expect(
        deleteProgram.parseAsync(['fleet', 'release', 'worker-1', '--delete-agent'], {
          from: 'user',
        })
      ).rejects.toThrow('exit:1');
      expect(retireOwnedBindings).toHaveBeenCalledTimes(1);
      expect(releaseSpy).toHaveBeenCalledTimes(2);
      expect(releaseSpy).toHaveBeenNthCalledWith(1, expect.objectContaining({ deleteAgent: false }));
      expect(releaseSpy).toHaveBeenNthCalledWith(2, expect.objectContaining({ deleteAgent: true }));
      expect(deleteWarnings.join('\n')).toContain('machine-global active workspace "ops-global"');
      expect(deleteErrors.join('\n')).toContain('Key for active workspace "ops-global" was rejected');
    } finally {
      if (saved.home === undefined) delete process.env.AGENT_RELAY_HOME;
      else process.env.AGENT_RELAY_HOME = saved.home;
      if (saved.project === undefined) delete process.env.AGENT_RELAY_PROJECT;
      else process.env.AGENT_RELAY_PROJECT = saved.project;
      if (saved.ws !== undefined) process.env.RELAY_WORKSPACE_KEY = saved.ws;
      if (saved.agentWs === undefined) delete process.env.AGENT_RELAY_WORKSPACE_KEY;
      else process.env.AGENT_RELAY_WORKSPACE_KEY = saved.agentWs;
      if (saved.api !== undefined) process.env.RELAY_API_KEY = saved.api;
      fs.rmSync(home, { recursive: true, force: true });
      fs.rmSync(projectRoot, { recursive: true, force: true });
    }
  });

  describe('fleet spawn credential diagnostics', () => {
    class ExitSignal extends Error {
      constructor(readonly code: number) {
        super(`exit:${code}`);
      }
    }

    async function createHarness(overrides: Partial<FleetCommandDependencies> = {}) {
      const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-fleet-home-'));
      onTestFinished(() => fs.rmSync(home, { recursive: true, force: true }));
      vi.stubEnv('AGENT_RELAY_HOME', home);
      const unpinned = path.join(home, 'unpinned');
      fs.mkdirSync(unpinned);
      vi.stubEnv('AGENT_RELAY_PROJECT', unpinned);
      for (const name of [
        'RELAY_WORKSPACE_KEY',
        'AGENT_RELAY_WORKSPACE_KEY',
        'RELAY_API_KEY',
        'RELAY_AGENT_TOKEN',
      ]) {
        vi.stubEnv(name, undefined);
      }
      const { setWorkspaceKey } = await import('@agent-relay/cloud');
      setWorkspaceKey('ops', 'rk_live_global');
      const errors: string[] = [];
      const warnings: string[] = [];
      const spawn = vi
        .fn()
        .mockRejectedValue(Object.assign(new Error('Invalid agent token'), { status: 401 }));
      const register = vi.fn().mockResolvedValue({ token: 'at_temp_launcher' });
      const info = vi.fn().mockRejectedValue(Object.assign(new Error('Invalid API key'), { status: 401 }));
      const getNode = vi.fn().mockResolvedValue(null);
      const createWorkspaceRelay = vi.fn((_options?: SdkClientOptions) => ({
        nodes: { get: getNode, list: vi.fn().mockResolvedValue([]) },
        agents: { get: vi.fn().mockResolvedValue({ name: 'w1' }) },
        workspace: { register, info, release: vi.fn().mockResolvedValue({}) },
      }));
      const program = new Command();
      registerFleetCommands(program, {
        resolveSandboxRepository: () => undefined,
        sdk: {
          createAgentRelay: vi.fn(() => ({ messaging: { placement: { spawn } } })) as never,
          createWorkspaceRelay: createWorkspaceRelay as never,
          createWorkspace: vi.fn(),
          log: vi.fn(),
          error: (...args) => errors.push(args.join(' ')),
          exit: (code) => {
            throw new ExitSignal(code);
          },
        },
        warn: (...args) => warnings.push(args.join(' ')),
        ...overrides,
      });
      const runWithExit = async (code: number, ...args: string[]) => {
        await expect(
          program.parseAsync(['fleet', 'spawn', 'claude', '--name', 'w1', '--task', 'hi', ...args], {
            from: 'user',
          })
        ).rejects.toMatchObject({ code });
        return { errors: errors.join('\n'), warnings: warnings.join('\n') };
      };
      const run = (...args: string[]) => runWithExit(1, ...args);
      return { run, runWithExit, spawn, register, createWorkspaceRelay, getNode, home };
    }

    it('preserves placement errors for a node named build-401', async () => {
      const { run, spawn } = await createHarness();
      spawn.mockRejectedValueOnce(
        new RelayPlacementError('node_unavailable', 'Target node "build-401" is offline', {
          node: 'build-401',
          dispatchState: 'not_dispatched',
        })
      );
      const { errors } = await run('--node', 'build-401');
      expect(errors).toContain('"code":"node_unavailable"');
      expect(errors).not.toContain('Key for active workspace');
    });

    it('does not warn about a global workspace for explicit agent-token dispatch', async () => {
      const { run, createWorkspaceRelay } = await createHarness();
      const { errors, warnings } = await run('--node', 'build', '--token', 'at_expired');
      expect(createWorkspaceRelay).not.toHaveBeenCalled();
      expect(warnings).toBe('');
      expect(errors).toBe('Invalid agent token');
    });

    it('does not blame the workspace key when a minted launcher token is rejected', async () => {
      const { run, register } = await createHarness();
      const { errors, warnings } = await run('--node', 'build');
      expect(register).toHaveBeenCalledOnce();
      expect(warnings).toContain('machine-global active workspace "ops"');
      expect(errors).toBe('Invalid agent token');
    });

    it('names the active workspace when the launcher registration itself fails', async () => {
      const { run, register, createWorkspaceRelay } = await createHarness();
      register.mockRejectedValueOnce(Object.assign(new Error('Invalid API key'), { status: 401 }));
      const { errors } = await run('--node', 'build');
      expect(createWorkspaceRelay).toHaveBeenCalledWith(
        expect.objectContaining({ workspaceKey: 'rk_live_global' })
      );
      expect(errors).toContain('Key for active workspace "ops" was rejected');
    });

    it('checks liveness on the launcher workspace after a concurrent switch', async () => {
      const { setWorkspaceKey, switchWorkspace, readWorkspaceStore } = await import('@agent-relay/cloud');
      const { runWithExit, spawn, createWorkspaceRelay, getNode } = await createHarness({
        warn: () => {
          switchWorkspace('other');
        },
      });
      setWorkspaceKey('other', 'rk_live_other');
      spawn.mockRejectedValueOnce(
        new RelayPlacementError('spawn_unconfirmed', 'timeout', {
          node: 'build',
          state: 'unconfirmed_may_be_running',
          dispatchState: 'dispatched',
        })
      );

      const { errors } = await runWithExit(8, '--node', 'build');
      expect(readWorkspaceStore().active).toBe('other');
      expect(createWorkspaceRelay).toHaveBeenCalledOnce();
      expect(createWorkspaceRelay).toHaveBeenCalledWith(
        expect.objectContaining({ workspaceKey: 'rk_live_global' })
      );
      expect(getNode).toHaveBeenCalledWith('build');
      expect(errors).toContain('"evidence":"registered"');
    });

    it('names the workspace for automatic placement even with an ambient agent token', async () => {
      let usedKey: string | undefined;
      const { run } = await createHarness({
        createFleetWorkspaceClient: (options) => {
          usedKey = resolveWorkspaceTransport(options).workspaceKey;
          return { agents: { spawn: vi.fn().mockRejectedValue(new Error('Invalid API key')) } } as never;
        },
      });
      vi.stubEnv('RELAY_AGENT_TOKEN', 'at_ambient');
      const { errors } = await run('--auto-place');
      expect(usedKey).toBe('rk_live_global');
      expect(errors).toContain('Key for active workspace "ops" was rejected');
    });

    it('uses the sandbox checkout pin for diagnostics and preserves Cloud session errors', async () => {
      const resolveWorkspaceByKey = vi.fn().mockRejectedValue(new Error('Cloud HTTP 401 Unauthorized'));
      const { run, home } = await createHarness({
        resolveWorkspaceByKey,
        resolveSandboxRepository: (root) => ({
          repository: 'owner/team',
          repositoryName: 'team',
          revision: 'a'.repeat(40),
          projectRoot: root,
          repositoryRelativeCwd: '',
          workerCwd: '/workspace',
        }),
        findProjectRoot: (cwd = process.cwd()) => cwd,
      });
      // Let --cwd select this fixture instead of the harness's default project.
      vi.stubEnv('AGENT_RELAY_PROJECT', undefined);
      const project = path.join(home, 'team');
      writeProjectWorkspaceKey(path.join(project, '.agentworkforce/relay'), 'rk_live_team');
      const { errors, warnings } = await run('--sandbox', '--checkout', '--cwd', project);
      expect(resolveWorkspaceByKey).toHaveBeenCalledWith('rk_live_team');
      expect(warnings).toContain('pinned to this project');
      expect(warnings).not.toContain('machine-global');
      expect(errors).toBe('Cloud HTTP 401 Unauthorized');
    });

    it('does not blame a local key when verifying a Cloud-issued target fails', async () => {
      const { run, createWorkspaceRelay } = await createHarness({
        ensureCloudFleetSandbox: vi.fn().mockResolvedValue({
          outcome: 'reused',
          relayWorkspaceId: 'rw_abc',
          relaycastTarget: AGENT37_RELAYCAST_TARGET,
        }),
      });
      const { warnings, errors } = await run(
        '--sandbox',
        '--no-sandbox-relayfile',
        '--workspace-id',
        'rw_abc'
      );
      expect(createWorkspaceRelay).toHaveBeenCalledWith(
        expect.objectContaining({ workspaceKey: AGENT37_RELAYCAST_TARGET.relaycastApiKey })
      );
      expect(warnings).not.toContain('machine-global');
      expect(errors).toBe('Invalid API key');
    });
  });

  it('fleet spawn targets an exact node through the agent-scoped placement action', async () => {
    const placement = {
      spawn: vi.fn(async () => ({
        invocationId: 'inv_targeted',
        actionName: 'spawn',
        node: { name: 'sf-mini' },
        placement: {
          capability: 'spawn:codex',
          node: 'sf-mini',
          attempts: 1,
          queued: false,
          state: 'ready',
          confirmed: true,
        },
      })),
    };
    const createAgentRelay = vi.fn(() => ({ messaging: { placement } }));
    const createFleetWorkspaceClient = vi.fn();
    const logs: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: createAgentRelay as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      createFleetWorkspaceClient: createFleetWorkspaceClient as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--name',
        'api-worker',
        '--task',
        'ACK and wait',
        '--target-node',
        'sf-mini',
        '--channel',
        'general',
        '--model',
        'gpt-5',
        '--cwd',
        '/srv/relay',
        '--organization',
        'Agent Workforce',
        '--project',
        'Relay',
        '--workstream',
        'fleet-metadata',
        '--role',
        'implementation',
        '--session-ref',
        'session-1',
        '--workspace-key',
        'rk_live_test',
        '--token',
        'at_live_lead',
      ],
      { from: 'user' }
    );

    expect(createAgentRelay).toHaveBeenCalledWith({
      workspaceKey: 'rk_live_test',
      token: 'at_live_lead',
      baseUrl: undefined,
    });
    expect(placement.spawn).toHaveBeenCalledWith({
      capability: 'spawn:codex',
      node: 'sf-mini',
      failFast: true,
      // #1430: acceptance by the node is not evidence of a launch, so a
      // targeted spawn asks the node to confirm unless told not to.
      confirm: true,
      confirmTimeoutMs: 360_000,
      input: {
        name: 'api-worker',
        cli: 'codex',
        task: 'ACK and wait',
        channels: ['general'],
        model: 'gpt-5',
        worker_cwd: '/srv/relay',
        organization: 'Agent Workforce',
        project: 'Relay',
        workstream: 'fleet-metadata',
        role: 'implementation',
        objective: 'ACK and wait',
        session_ref: 'session-1',
      },
    });
    expect(createFleetWorkspaceClient).not.toHaveBeenCalled();
    expect(logs).toHaveLength(1);
    expect(JSON.parse(logs[0]!)).toMatchObject({
      invocation: { invocationId: 'inv_targeted', placement: { state: 'ready', confirmed: true } },
    });
  });

  // relay#1751 CodeRabbit thread: `spawnPlacementReceipt` derives a lifecycle
  // receipt from top-level invocation fields and must never replace the
  // SDK's own `invocation.placement` (state/confirmed) on the targeted spawn
  // path — it must only be merged in as extra `dispatchState`/`invocationId`
  // evidence. With `--no-confirm`, the top-level invocation has no terminal
  // `status`, so a naive replacement would downgrade a confirmed SDK
  // `accepted` placement to `unconfirmed_may_be_running`.
  it.each(['invoked', 'completed'])(
    'preserves the SDK placement for a targeted --no-confirm %s ack',
    async (status) => {
      const placement = {
        spawn: vi.fn(async () => ({
          invocationId: 'inv_no_confirm',
          status,
          output: { spawned: true, ready: false },
          actionName: 'spawn',
          node: { name: 'sf-mini' },
          placement: {
            capability: 'spawn:codex',
            node: 'sf-mini',
            attempts: 1,
            queued: false,
            state: 'accepted',
            confirmed: false,
          },
        })),
      };
      const createAgentRelay = vi.fn(() => ({ messaging: { placement } }));
      const logs: string[] = [];
      const program = new Command();
      program.exitOverride();
      registerFleetCommands(program, {
        resolveSandboxRepository: () => undefined,
        sdk: {
          createAgentRelay: createAgentRelay as never,
          createWorkspaceRelay: vi.fn() as never,
          createWorkspace: vi.fn() as never,
          log: (message: unknown) => logs.push(String(message)),
          error: vi.fn(),
          exit: vi.fn() as never,
        },
        createFleetWorkspaceClient: vi.fn() as never,
        log: () => undefined,
        warn: () => undefined,
        error: () => undefined,
      });

      await program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--name',
          'api-worker',
          '--task',
          'ACK and wait',
          '--target-node',
          'sf-mini',
          '--no-confirm',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      );

      const printed = JSON.parse(logs[0]!);
      // The SDK's own evidence (state: 'accepted', confirmed: false) must
      // survive untouched...
      expect(printed.invocation.placement).toMatchObject({
        capability: 'spawn:codex',
        node: 'sf-mini',
        state: 'accepted',
        confirmed: false,
      });
      // ...augmented with the normalized dispatch evidence and invocation id,
      // not replaced by them.
      expect(printed.invocation.placement.dispatchState).toBeDefined();
      expect(printed.invocation.placement.state).not.toBe('unconfirmed_may_be_running');
    }
  );

  it('terminates an accepted-but-unconfirmed live invocation without inviting a blind retry', async () => {
    const invocationId = 'inv_223936432626290688';
    const placement = {
      spawn: vi.fn(async () => {
        throw new RelayPlacementError(
          'spawn_unconfirmed',
          `node 'chief-broker' accepted spawn (invocation ${invocationId}) but never reported a result. ` +
            'The invocation may still be running, so do not retry blindly.',
          {
            capability: 'spawn:opencode',
            node: 'chief-broker',
            attempts: 1,
            invocationId,
            state: 'unconfirmed_may_be_running',
            dispatchState: 'dispatched',
          }
        );
      }),
    };
    const errors: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: (message: unknown) => errors.push(String(message)),
        exit: vi.fn(() => {
          throw new Error('__exit__');
        }) as never,
      },
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'opencode',
          '--name',
          'opencode-live-repro',
          '--task',
          'reproduce accepted dispatch',
          '--node',
          'chief-broker',
          '--confirm-timeout',
          '120000',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_fleet',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    const rendered = errors.join('\n');
    expect(rendered).toContain('do not retry blindly');
    expect(rendered).toContain('"code":"spawn_unconfirmed"');
    expect(rendered).toContain('"state":"pending"');
    expect(rendered).toContain('"dispatchState":"dispatched"');
    expect(rendered).toContain(`"invocationId":"${invocationId}"`);
  });

  it.each(['live', 'terminal', 'collision', 'missing_ready'] as const)(
    'resolves timed-out targeted spawn using %s evidence',
    async (evidence) => {
      const invocationId = 'inv_late';
      const pending = new RelayPlacementError('spawn_unconfirmed', 'timeout', {
        capability: 'spawn:codex',
        attempts: 1,
        node: 'target',
        invocationId,
        state: 'unconfirmed_may_be_running',
        dispatchState: 'dispatched',
      });
      const getInvocation = vi.fn(async () =>
        evidence === 'live'
          ? { status: 'running' }
          : evidence === 'terminal' || evidence === 'missing_ready'
            ? { status: 'completed', output: { spawned: true, ready: evidence === 'terminal' } }
            : {
                status: 'failed',
                error:
                  "failed to pre-register worker 'worker': agent 'worker' already exists and registration is create-only; use a unique name",
              }
      );
      const nodes = {
        get: vi.fn(async () => ({
          name: 'target',
          status: 'online',
          lastHeartbeatAt: new Date().toISOString(),
          capabilities: [{ name: 'relay:live-agents:v1', metadata: { names: ['worker'] } }],
        })),
        list: vi.fn(),
      };
      const logs: string[] = [];
      const errors: string[] = [];
      const exit = vi.fn();
      const warn = vi.fn();
      const program = new Command();
      registerFleetCommands(program, {
        resolveSandboxRepository: () => undefined,
        sdk: {
          createAgentRelay: vi.fn(() => ({
            messaging: {
              placement: {
                spawn: vi.fn(async () => {
                  throw pending;
                }),
              },
              commands: { getInvocation },
            },
          })) as never,
          createWorkspaceRelay: vi.fn(() => ({ nodes, agents: {} })) as never,
          createWorkspace: vi.fn() as never,
          log: (message) => logs.push(String(message)),
          error: (message) => errors.push(String(message)),
          exit: exit as never,
        },
        warn,
        log: vi.fn(),
        error: vi.fn(),
      });
      await program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--name',
          'worker',
          '--task',
          'work',
          '--node',
          'target',
          '--token',
          'at_test',
        ],
        { from: 'user' }
      );
      expect(getInvocation).toHaveBeenCalledWith('spawn', invocationId);
      if (evidence === 'collision' || evidence === 'missing_ready') {
        expect(exit).toHaveBeenCalledWith(1);
        expect(errors.join('')).toContain(
          evidence === 'collision' ? '"code":"spawn_name_taken"' : '"code":"spawn_failed"'
        );
      } else if (evidence === 'live') {
        // Heartbeats carry worker names only: an existing worker with this
        // name is indistinguishable from this invocation's worker, so the
        // observation must not convert the timed-out spawn into success.
        expect(exit).toHaveBeenCalledWith(8);
        expect(logs).toEqual([]);
        const rendered = errors.join('');
        expect(rendered).toContain('"code":"spawn_unconfirmed"');
        expect(rendered).toContain(`"invocationId":"${invocationId}"`);
        expect(rendered).toContain('"evidence":"live"');
        expect(rendered).toContain('may be an earlier worker');
      } else {
        expect(exit).not.toHaveBeenCalled();
        expect(JSON.parse(logs[0]!).invocation.placement).toMatchObject({
          state: 'ready',
          confirmed: true,
          dispatchState: 'dispatched',
        });
      }
    }
  );

  it('fleet spawn --sandbox-provider agent37 provisions the isolated canary and uses a temporary launcher', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const placement = {
      spawn: vi.fn(async () => ({
        invocationId: 'inv_sandbox',
        node: { name: 'e2b-codex' },
      })),
    };
    const register = vi.fn(async () => ({ token: 'at_live_launcher' }));
    const release = vi.fn(async () => ({ released: true, deleted: true }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: {
        info: vi.fn(async () => ({ id: 'rw_abc' })),
        register,
        release,
      },
    }));
    const createAgentRelay = vi.fn(() => ({ messaging: { placement } }));
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      providerId: 'agent37' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-1',
      nodeName: 'e2b-codex',
      sandboxId: 'sandbox-1',
      providerSandboxId: 'provider-sandbox-1',
      relayWorkspaceId: 'rw_abc',
      relaycastTarget: {
        route: 'agent37-isolated',
        baseUrl: 'https://agent37-cast.agentrelay.com',
        workspaceId: 'rw_abc',
        relaycastApiKey: 'rk_live_agent37_target',
      },
      relayfileMounted: true,
      relayfileMountPath: '/workspace',
    }));
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const resolveSandboxRepository = vi.fn(() => undefined);
    const logs: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository,
      sdk: {
        createAgentRelay: createAgentRelay as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/tmp/agent-relay-test/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--sandbox-provider',
        'agent37',
        '--sandbox-id',
        REPLAY_SANDBOX_ID,
        '--sandbox-name',
        REPLAY_SANDBOX_NAME,
        '--sandbox-relayfile-path',
        '/live-review/run-123/**',
        '--name',
        'sandbox-worker',
        '--task',
        'Wait for VERIFY',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );
    const ensureInput = ensureCloudFleetSandbox.mock.calls[0]?.[0];
    expect(ensureInput).toEqual({
      workspaceId: 'rw_abc',
      requiredCapability: 'spawn:codex',
      preparationMode: 'async-v1',
      maxAgents: 1,
      mountRelayfile: true,
      relayfilePaths: ['/live-review/run-123/**'],
      sandboxId: REPLAY_SANDBOX_ID,
      forceProvision: true,
      providerId: 'agent37',
      workloadProfile: 'long-running-agent',
      waitTimeoutMs: 90_000,
      name: REPLAY_SANDBOX_NAME,
    });
    expect(resolveSandboxRepository).toHaveBeenCalled();
    expect(ensureInput?.name).toBe(`fleet-sandbox-${ensureInput?.sandboxId?.slice('sbx_'.length)}`);
    expect(register).toHaveBeenCalledWith(
      expect.objectContaining({
        name: expect.stringMatching(/^fleet-spawn-launcher-[a-f0-9]{8}$/),
        metadata: { purpose: 'fleet-spawn-launcher' },
      }),
      { strict: true }
    );
    expect(createAgentRelay).toHaveBeenCalledWith({
      token: 'at_live_launcher',
      baseUrl: 'https://agent37-cast.agentrelay.com',
      baseUrlSource: 'minted',
    });
    expect(placement.spawn).toHaveBeenCalledWith(
      expect.objectContaining({
        capability: 'spawn:codex',
        node: 'e2b-codex',
        confirm: true,
        input: expect.objectContaining({
          name: 'sandbox-worker',
          task: 'Wait for VERIFY',
          worker_cwd: '/workspace',
        }),
      })
    );
    expect(release).toHaveBeenCalledWith(
      expect.objectContaining({
        name: expect.stringMatching(/^fleet-spawn-launcher-/),
        deleteAgent: true,
      })
    );
    expect(deleteCloudFleetSandbox).not.toHaveBeenCalled();
    expect(createWorkspaceRelay).toHaveBeenNthCalledWith(1, {
      projectRoot: process.cwd(),
      token: undefined,
      workspaceKey: 'rk_live_agent37_target',
      baseUrl: 'https://agent37-cast.agentrelay.com',
    });
    expect(JSON.parse(logs[0]!)).toMatchObject({
      sandbox: {
        sandboxId: 'sandbox-1',
        providerSandboxId: 'provider-sandbox-1',
        providerId: 'agent37',
        nodeName: 'e2b-codex',
        relayfileMountPath: '/workspace',
      },
      invocation: { invocationId: 'inv_sandbox' },
    });
  });

  // relay#1930 review (cubic): the sandbox context is appended after
  // readTaskInput accepted the task, so the composed task is what must fit.
  it('rejects a sandbox task whose appended context pushes it past the PTY body limit, and cleans up the sandbox', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const revision = '0123456789abcdef0123456789abcdef01234567';
    const repositorySelection = {
      repository: 'AgentWorkforce/cloud',
      repositoryName: 'cloud',
      revision,
      projectRoot: '/local/cloud',
      repositoryRelativeCwd: 'packages/web',
      workerCwd: '/srv/agent-workforce/cloud/packages/web',
    };
    const events: string[] = [];
    const warnings: string[] = [];
    const materializeCloudRelayfileRepository = vi.fn(async () => {
      events.push('materialize');
      return {
        cloudWorkspaceId: 'cloud-workspace',
        repository: 'AgentWorkforce/cloud',
        revision,
        filesWritten: 4312,
        sourceProfile: 'complete-v1' as const,
        contentRoot: '/github/repos/AgentWorkforce/cloud/contents',
        sentinelPath: '/github/repos/AgentWorkforce/cloud/.relayfile/clone.json',
      };
    });
    const ensureCloudFleetSandbox = vi.fn(async () => {
      events.push('ensure');
      return {
        outcome: 'provisioned' as const,
        providerId: 'agent37' as const,
        cloudWorkspaceId: 'cloud-workspace',
        nodeId: 'node-live',
        nodeName: 'live-node',
        sandboxId: 'sandbox-live',
        providerSandboxId: 'provider-live',
        relayWorkspaceId: 'rw_abc',
        relaycastTarget: AGENT37_RELAYCAST_TARGET,
        relayfileMounted: true,
        relayfileMountPath: '/workspace',
      };
    });
    const placement = {
      spawn: vi.fn(async () => {
        events.push('spawn');
        return { invocationId: 'inv_live', node: { name: 'live-node' } };
      }),
    };
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: {
        info: vi.fn(async () => ({ id: 'rw_abc' })),
        register: vi.fn(async () => ({ token: 'at_live_launcher' })),
        release: vi.fn(async () => ({ released: true, deleted: true })),
      },
    }));
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const sdkError = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: vi.fn(() => repositorySelection),
      materializeCloudRelayfileRepository,
      ensureCloudFleetSandbox,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: sdkError,
        exit: vi.fn() as never,
      },
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/local/cloud/.agentworkforce/relay/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: (message) => warnings.push(message),
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--sandbox-relayfile',
        '--sandbox-provider',
        'agent37',
        '--name',
        'cloud-live',
        '--task',
        'x'.repeat(MAX_TASK_BYTES),
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );
    expect(sdkError.mock.calls.flat().join(' ')).toContain('UTF-8 bytes');
    expect(placement.spawn).not.toHaveBeenCalled();
    expect(deleteCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({ sandboxId: 'sandbox-live' })
    );
  });

  it('plain --sandbox materializes the inferred repository through Relayfile and starts in its live relative cwd', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const revision = '0123456789abcdef0123456789abcdef01234567';
    const repositorySelection = {
      repository: 'AgentWorkforce/cloud',
      repositoryName: 'cloud',
      revision,
      projectRoot: '/local/cloud',
      repositoryRelativeCwd: 'packages/web',
      workerCwd: '/srv/agent-workforce/cloud/packages/web',
    };
    const events: string[] = [];
    const warnings: string[] = [];
    const materializeCloudRelayfileRepository = vi.fn(async () => {
      events.push('materialize');
      return {
        cloudWorkspaceId: 'cloud-workspace',
        repository: 'AgentWorkforce/cloud',
        revision,
        filesWritten: 4312,
        sourceProfile: 'complete-v1' as const,
        contentRoot: '/github/repos/AgentWorkforce/cloud/contents',
        sentinelPath: '/github/repos/AgentWorkforce/cloud/.relayfile/clone.json',
      };
    });
    const ensureCloudFleetSandbox = vi.fn(async () => {
      events.push('ensure');
      return {
        outcome: 'provisioned' as const,
        providerId: 'agent37' as const,
        cloudWorkspaceId: 'cloud-workspace',
        nodeId: 'node-live',
        nodeName: 'live-node',
        sandboxId: 'sandbox-live',
        providerSandboxId: 'provider-live',
        relayWorkspaceId: 'rw_abc',
        relaycastTarget: AGENT37_RELAYCAST_TARGET,
        relayfileMounted: true,
        relayfileMountPath: '/workspace',
      };
    });
    const placement = {
      spawn: vi.fn(async () => {
        events.push('spawn');
        return { invocationId: 'inv_live', node: { name: 'live-node' } };
      }),
    };
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: {
        info: vi.fn(async () => ({ id: 'rw_abc' })),
        register: vi.fn(async () => ({ token: 'at_live_launcher' })),
        release: vi.fn(async () => ({ released: true, deleted: true })),
      },
    }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: vi.fn(() => repositorySelection),
      materializeCloudRelayfileRepository,
      ensureCloudFleetSandbox,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/local/cloud/.agentworkforce/relay/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: (message) => warnings.push(message),
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--sandbox-relayfile',
        '--sandbox-provider',
        'agent37',
        '--name',
        'cloud-live',
        '--task',
        'Inspect this repository',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    expect(events).toEqual(['materialize', 'ensure', 'spawn']);
    expect(materializeCloudRelayfileRepository).toHaveBeenCalledWith({
      workspaceId: 'rw_abc',
      repository: 'AgentWorkforce/cloud',
      revision,
    });
    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({
        mountRelayfile: true,
        relayfilePaths: [
          '/github/repos/AgentWorkforce/cloud/contents/**',
          '/github/repos/AgentWorkforce/cloud/.relayfile/**',
          '/.skills/**',
        ],
      }),
      expect.objectContaining({ onPreparationProgress: expect.any(Function) })
    );
    const ensureInput = ensureCloudFleetSandbox.mock.calls[0]?.[0] as Record<string, unknown>;
    const ensureOptions = ensureCloudFleetSandbox.mock.calls[0]?.[1];
    ensureOptions?.onPreparationProgress?.({
      sandboxId: REPLAY_SANDBOX_ID,
      state: 'pending',
      phase: 'relayfile_mount_bootstrap',
      generation: 2,
    });
    // The generated identity is printed before Cloud work so an interrupted
    // run can be resumed with --sandbox-id instead of creating a second sandbox.
    expect(warnings).toEqual([
      `Cloud sandbox identity: ${String(ensureInput.sandboxId)}. If this command is interrupted, re-run it with --sandbox-id ${String(ensureInput.sandboxId)} to resume the same sandbox instead of creating another.`,
      'Cloud sandbox preparation: relayfile_mount_bootstrap (pending, generation 2).',
    ]);
    expect(ensureInput.sandboxId).toMatch(/^sbx_[0-9a-f-]{36}$/);
    expect(ensureInput.repos).toBeUndefined();
    expect(ensureInput.repoRevisions).toBeUndefined();
    expect(placement.spawn).toHaveBeenCalledWith(
      expect.objectContaining({
        input: expect.objectContaining({
          task: expect.stringContaining(
            'Inspect this repository\n\nAgent Relay sandbox context: AgentWorkforce/cloud is mounted as a live Relayfile working tree'
          ),
          worker_cwd: '/workspace/github/repos/AgentWorkforce/cloud/contents/packages/web',
        }),
      })
    );
    const spawnInput = placement.spawn.mock.calls[0]?.[0]?.input as { task?: string };
    expect(spawnInput.task).toContain(revision);
    expect(spawnInput.task).toContain('/workspace/github/repos/AgentWorkforce/cloud/.relayfile/clone.json');
    expect(spawnInput.task).not.toContain('/local/cloud');
  });

  it('explicit --sandbox-relayfile-path is the complete mount list and does not union the inferred repository', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const revision = '0123456789abcdef0123456789abcdef01234567';
    const repositorySelection = {
      repository: 'AgentWorkforce/cloud',
      repositoryName: 'cloud',
      revision,
      projectRoot: '/local/cloud',
      repositoryRelativeCwd: 'packages/web',
      workerCwd: '/srv/agent-workforce/cloud/packages/web',
    };
    const materializeCloudRelayfileRepository = vi.fn();
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      providerId: 'agent37' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-scoped',
      nodeName: 'scoped-node',
      sandboxId: 'sandbox-scoped',
      providerSandboxId: 'provider-scoped',
      relayWorkspaceId: 'rw_abc',
      relaycastTarget: AGENT37_RELAYCAST_TARGET,
      relayfileMounted: true,
      relayfileMountPath: '/workspace',
    }));
    const placement = {
      spawn: vi.fn(async () => ({ invocationId: 'inv_scoped', node: { name: 'scoped-node' } })),
    };
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: {
        info: vi.fn(async () => ({ id: 'rw_abc' })),
        register: vi.fn(async () => ({ token: 'at_live_launcher' })),
        release: vi.fn(async () => ({ released: true, deleted: true })),
      },
    }));
    const resolveSandboxRepository = vi.fn(() => repositorySelection);
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository,
      materializeCloudRelayfileRepository,
      ensureCloudFleetSandbox,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/local/cloud/.agentworkforce/relay/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--sandbox-provider',
        'agent37',
        '--sandbox-relayfile-path',
        '/github/repos/AgentWorkforce/agent-assistant/contents/**',
        '/memory/**',
        '--name',
        'cloud-scoped',
        '--task',
        'Inspect the mounted records',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    // The inferred checkout is not in the scoped list, so it is neither
    // materialized nor mounted — and only identity-level repository
    // resolution ran, so a dirty or unpushed checkout does not block the
    // spawn.
    expect(resolveSandboxRepository).toHaveBeenCalledTimes(1);
    expect(resolveSandboxRepository.mock.calls[0]?.[3]).toBe('identity');
    expect(materializeCloudRelayfileRepository).not.toHaveBeenCalled();
    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({
        mountRelayfile: true,
        relayfilePaths: ['/github/repos/AgentWorkforce/agent-assistant/contents/**', '/memory/**'],
      }),
      expect.objectContaining({ onPreparationProgress: expect.any(Function) })
    );
    const ensureInput = ensureCloudFleetSandbox.mock.calls[0]?.[0] as Record<string, unknown>;
    expect(ensureInput.repos).toBeUndefined();
    expect(ensureInput.repoRevisions).toBeUndefined();
    const spawnInput = placement.spawn.mock.calls[0]?.[0]?.input as {
      task?: string;
      worker_cwd?: string;
    };
    expect(spawnInput.worker_cwd).toBe('/workspace');
    expect(spawnInput.task).toBe('Inspect the mounted records');
  });

  it('explicit --sandbox-relayfile-path may pin the inferred repository working tree verbatim', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const revision = '0123456789abcdef0123456789abcdef01234567';
    const repositorySelection = {
      repository: 'AgentWorkforce/cloud',
      repositoryName: 'cloud',
      revision,
      projectRoot: '/local/cloud',
      repositoryRelativeCwd: 'packages/web',
      workerCwd: '/srv/agent-workforce/cloud/packages/web',
    };
    const materializeCloudRelayfileRepository = vi.fn(async () => ({
      cloudWorkspaceId: 'cloud-workspace',
      repository: 'AgentWorkforce/cloud',
      revision,
      filesWritten: 4312,
      sourceProfile: 'complete-v1' as const,
      contentRoot: '/github/repos/AgentWorkforce/cloud/contents',
      sentinelPath: '/github/repos/AgentWorkforce/cloud/.relayfile/clone.json',
    }));
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      providerId: 'agent37' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-scoped-repo',
      nodeName: 'scoped-repo-node',
      sandboxId: 'sandbox-scoped-repo',
      providerSandboxId: 'provider-scoped-repo',
      relayWorkspaceId: 'rw_abc',
      relaycastTarget: AGENT37_RELAYCAST_TARGET,
      relayfileMounted: true,
      relayfileMountPath: '/workspace',
    }));
    const placement = {
      spawn: vi.fn(async () => ({ invocationId: 'inv_scoped_repo', node: { name: 'scoped-repo-node' } })),
    };
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: {
        info: vi.fn(async () => ({ id: 'rw_abc' })),
        register: vi.fn(async () => ({ token: 'at_live_launcher' })),
        release: vi.fn(async () => ({ released: true, deleted: true })),
      },
    }));
    const resolveSandboxRepository = vi.fn(() => repositorySelection);
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository,
      materializeCloudRelayfileRepository,
      ensureCloudFleetSandbox,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/local/cloud/.agentworkforce/relay/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--sandbox-provider',
        'agent37',
        '--sandbox-relayfile-path',
        '/github/repos/AgentWorkforce/cloud/contents/**',
        '/memory/**',
        '--name',
        'cloud-scoped-repo',
        '--task',
        'Inspect this repository',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    // Identity-level inference ran first for mount scoping; because the
    // repository is in the mount set, the exact pushed HEAD was re-verified
    // strictly before materialization.
    expect(resolveSandboxRepository.mock.calls[0]?.[3]).toBe('identity');
    expect(resolveSandboxRepository).toHaveBeenNthCalledWith(2, expect.any(String), undefined);
    expect(materializeCloudRelayfileRepository).toHaveBeenCalledWith({
      workspaceId: 'rw_abc',
      repository: 'AgentWorkforce/cloud',
      revision,
    });
    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({
        mountRelayfile: true,
        relayfilePaths: ['/github/repos/AgentWorkforce/cloud/contents/**', '/memory/**'],
      }),
      expect.objectContaining({ onPreparationProgress: expect.any(Function) })
    );
    const spawnInput = placement.spawn.mock.calls[0]?.[0]?.input as { task?: string };
    expect(placement.spawn).toHaveBeenCalledWith(
      expect.objectContaining({
        input: expect.objectContaining({
          worker_cwd: '/workspace/github/repos/AgentWorkforce/cloud/contents/packages/web',
        }),
      })
    );
    expect(spawnInput.task).toContain('AgentWorkforce/cloud is mounted as a live Relayfile working tree');
    // The sentinel and skills subtrees were not in the scoped list, so the
    // context must not claim they are mounted.
    expect(spawnInput.task).not.toContain('.relayfile/clone.json');
    expect(spawnInput.task).not.toContain('/.skills');
  });

  it('rejects a scoped path that would swallow the inferred repository source root as raw storage', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const revision = '0123456789abcdef0123456789abcdef01234567';
    const materializeCloudRelayfileRepository = vi.fn();
    const ensureCloudFleetSandbox = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: vi.fn(() => ({
        repository: 'AgentWorkforce/cloud',
        repositoryName: 'cloud',
        revision,
        projectRoot: '/local/cloud',
        repositoryRelativeCwd: '',
        workerCwd: '/srv/agent-workforce/cloud',
      })),
      materializeCloudRelayfileRepository,
      ensureCloudFleetSandbox,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn((message) => {
          throw new Error(String(message));
        }),
        exit: vi.fn((code) => {
          throw new Error(`CLI exit ${code}`);
        }) as never,
      },
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/local/cloud/.agentworkforce/relay/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'agent37',
          '--sandbox-relayfile-path',
          '/github/repos/AgentWorkforce/cloud/**',
          '--name',
          'cloud-swallow',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('contains the repository source root');
    expect(materializeCloudRelayfileRepository).not.toHaveBeenCalled();
    expect(ensureCloudFleetSandbox).not.toHaveBeenCalled();
  });

  it('rejects a local --cwd that resolves inside a repository the scoped mount excludes', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const revision = '0123456789abcdef0123456789abcdef01234567';
    const ensureCloudFleetSandbox = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: vi.fn(() => ({
        repository: 'AgentWorkforce/cloud',
        repositoryName: 'cloud',
        revision,
        projectRoot: '/local/cloud',
        repositoryRelativeCwd: 'packages/web',
        workerCwd: '/srv/agent-workforce/cloud/packages/web',
      })),
      materializeCloudRelayfileRepository: vi.fn(),
      ensureCloudFleetSandbox,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn((message) => {
          throw new Error(String(message));
        }),
        exit: vi.fn((code) => {
          throw new Error(`CLI exit ${code}`);
        }) as never,
      },
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/local/cloud/.agentworkforce/relay/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'agent37',
          '--sandbox-relayfile-path',
          '/memory/**',
          '--cwd',
          'packages/web',
          '--name',
          'cloud-scoped-cwd',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('does not mount it');
    expect(ensureCloudFleetSandbox).not.toHaveBeenCalled();
  });

  it('rejects a local --cwd when repository identity resolution fails under scoped mounts', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const ensureCloudFleetSandbox = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: vi.fn(() => undefined),
      materializeCloudRelayfileRepository: vi.fn(),
      ensureCloudFleetSandbox,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn((message) => {
          throw new Error(String(message));
        }),
        exit: vi.fn((code) => {
          throw new Error(`CLI exit ${code}`);
        }) as never,
      },
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/local/cloud/.agentworkforce/relay/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'agent37',
          '--sandbox-relayfile-path',
          '/memory/**',
          '--cwd',
          'packages/web',
          '--name',
          'scoped-cwd-norepo',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('local path and no repository is mounted');
    expect(ensureCloudFleetSandbox).not.toHaveBeenCalled();
  });

  it('rejects when strict re-resolution returns a different repository than identity resolution', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const revision = '0123456789abcdef0123456789abcdef01234567';
    const ensureCloudFleetSandbox = vi.fn();
    const resolveSandboxRepository = vi
      .fn()
      .mockReturnValueOnce({
        repository: 'AgentWorkforce/cloud',
        repositoryName: 'cloud',
        revision,
        projectRoot: '/local/cloud',
        repositoryRelativeCwd: '',
        workerCwd: '/srv/agent-workforce/cloud',
      })
      .mockReturnValueOnce({
        repository: 'AgentWorkforce/agent-assistant',
        repositoryName: 'agent-assistant',
        revision,
        projectRoot: '/local/agent-assistant',
        repositoryRelativeCwd: '',
        workerCwd: '/srv/agent-workforce/agent-assistant',
      });
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository,
      materializeCloudRelayfileRepository: vi.fn(),
      ensureCloudFleetSandbox,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn((message) => {
          throw new Error(String(message));
        }),
        exit: vi.fn((code) => {
          throw new Error(`CLI exit ${code}`);
        }) as never,
      },
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/local/cloud/.agentworkforce/relay/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'agent37',
          '--sandbox-relayfile-path',
          '/github/repos/AgentWorkforce/cloud/contents/**',
          '--name',
          'scoped-identity-swap',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('repository identity changed');
    expect(ensureCloudFleetSandbox).not.toHaveBeenCalled();
  });

  it('allows up to 16 explicit relayfile paths and rejects more', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      providerId: 'agent37' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-many',
      nodeName: 'many-node',
      sandboxId: 'sandbox-many',
      providerSandboxId: 'provider-many',
      relayWorkspaceId: 'rw_abc',
      relaycastTarget: AGENT37_RELAYCAST_TARGET,
      relayfileMounted: true,
      relayfileMountPath: '/workspace',
    }));
    const placement = {
      spawn: vi.fn(async () => ({ invocationId: 'inv_many', node: { name: 'many-node' } })),
    };
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: {
        info: vi.fn(async () => ({ id: 'rw_abc' })),
        register: vi.fn(async () => ({ token: 'at_live_launcher' })),
        release: vi.fn(async () => ({ released: true, deleted: true })),
      },
    }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: vi.fn(() => undefined),
      materializeCloudRelayfileRepository: vi.fn(),
      ensureCloudFleetSandbox,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/tmp/agent-relay-test/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    const paths16 = Array.from({ length: 16 }, (_, i) => `/scope-${i}/**`);
    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--sandbox-provider',
        'agent37',
        '--sandbox-relayfile-path',
        ...paths16,
        '--name',
        'many-paths',
        '--task',
        'Work',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );
    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({ relayfilePaths: paths16 }),
      expect.objectContaining({ onPreparationProgress: expect.any(Function) })
    );

    const tooMany = new Command();
    tooMany.exitOverride();
    registerFleetCommands(tooMany, {
      resolveSandboxRepository: vi.fn(() => undefined),
      materializeCloudRelayfileRepository: vi.fn(),
      ensureCloudFleetSandbox: vi.fn(),
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn((message) => {
          throw new Error(String(message));
        }),
        exit: vi.fn((code) => {
          throw new Error(`CLI exit ${code}`);
        }) as never,
      },
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/tmp/agent-relay-test/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });
    const paths17 = [...paths16, '/scope-16/**'];
    await expect(
      tooMany.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'agent37',
          '--sandbox-relayfile-path',
          ...paths17,
          '--name',
          'too-many',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('at most 16 paths');
  });

  it('rejects an explicit workspace mismatch before live repository materialization', async () => {
    const revision = '0123456789abcdef0123456789abcdef01234567';
    const materializeCloudRelayfileRepository = vi.fn();
    const ensureCloudFleetSandbox = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: vi.fn(() => ({
        repository: 'AgentWorkforce/cloud',
        repositoryName: 'cloud',
        revision,
        projectRoot: '/local/cloud',
        repositoryRelativeCwd: '',
        workerCwd: '/srv/agent-workforce/cloud',
      })),
      materializeCloudRelayfileRepository,
      ensureCloudFleetSandbox,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn((message) => {
          throw new Error(String(message));
        }),
        exit: vi.fn((code) => {
          throw new Error(`CLI exit ${code}`);
        }) as never,
      },
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/local/cloud/.agentworkforce/relay/workspace-key.json',
        workspaceId: 'rw_captured',
      }),
      persistWorkspaceRelaycastTarget: vi.fn(() => true),
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'agent37',
          '--workspace-id',
          'rw_explicit',
          '--name',
          'cloud-live',
          '--task',
          'Inspect this repository',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('--workspace-id does not match the captured workspace identity');
    expect(materializeCloudRelayfileRepository).not.toHaveBeenCalled();
    expect(ensureCloudFleetSandbox).not.toHaveBeenCalled();
  });

  it('--checkout infers the Git root and forwards only the public revision attestation', async () => {
    const revision = '0123456789abcdef0123456789abcdef01234567';
    const repositorySelection = {
      repository: 'AgentWorkforce/cloud',
      repositoryName: 'cloud',
      revision,
      projectRoot: '/local/cloud',
      repositoryRelativeCwd: 'packages/web',
      workerCwd: '/srv/agent-workforce/cloud/packages/web',
    };
    const resolveSandboxRepository = vi.fn(() => repositorySelection);
    const findProjectRoot = vi.fn(() => "/local/cloud/packages/web team's");
    const selectionOptions: Record<string, unknown>[] = [];
    const persistWorkspaceRelaycastTarget = vi.fn(() => true);
    const placement = {
      spawn: vi.fn(async () => ({ invocationId: 'inv_inferred', node: { name: 'cloud-node' } })),
    };
    const register = vi.fn(async () => ({ token: 'at_live_launcher' }));
    const release = vi.fn(async () => ({ released: true, deleted: true }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: {
        info: vi.fn(async () => ({ id: 'rw_abc' })),
        register,
        release,
      },
    }));
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      providerId: 'agent37' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-1',
      nodeName: 'cloud-node',
      sandboxId: 'sandbox-inferred',
      providerSandboxId: 'provider-sandbox-1',
      relayWorkspaceId: 'rw_abc',
      relaycastTarget: AGENT37_RELAYCAST_TARGET,
      relayfileMounted: true,
      relayfileMountPath: '/workspace',
      repoRevisions: { 'AgentWorkforce/cloud': revision },
    }));
    const logs: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository,
      findProjectRoot,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: (options) => {
        selectionOptions.push(options as unknown as Record<string, unknown>);
        return {
          key: 'rk_live_test',
          source: 'project',
          origin: '/local/cloud/.agentworkforce/relay/workspace-key.json',
          workspaceId: 'rw_abc',
        };
      },
      persistWorkspaceRelaycastTarget,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--checkout',
        '--sandbox-provider',
        'agent37',
        '--workspace-id',
        'rw_abc',
        '--cwd',
        'packages/web',
        '--name',
        'cloud-worker',
        '--task',
        'Review the Cloud web package',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    expect(resolveSandboxRepository).toHaveBeenCalledWith(process.cwd(), 'packages/web', undefined, 'strict');
    expect(findProjectRoot).toHaveBeenCalledWith(path.resolve(process.cwd(), 'packages/web'));
    expect(selectionOptions[0]).toMatchObject({ projectRoot: "/local/cloud/packages/web team's" });
    const ensureInput = ensureCloudFleetSandbox.mock.calls[0]?.[0] as Record<string, unknown>;
    // The exact checkout revision is part of the durable async request, so a
    // resumed preparation clones the same commit it was accepted for.
    expect(ensureInput).toMatchObject({
      preparationMode: 'async-v1',
      forceProvision: true,
      providerId: 'agent37',
      repos: ['AgentWorkforce/cloud'],
      repoRevisions: { 'AgentWorkforce/cloud': revision },
    });
    expect(JSON.stringify(ensureInput)).not.toContain('/local/cloud');
    expect(JSON.stringify(ensureInput)).not.toContain('/srv/agent-workforce');
    expect(placement.spawn).toHaveBeenCalledWith(
      expect.objectContaining({
        input: expect.objectContaining({
          worker_cwd: '/srv/agent-workforce/cloud/packages/web',
          task: 'Review the Cloud web package',
        }),
      })
    );
    expect(persistWorkspaceRelaycastTarget).toHaveBeenCalled();
    // The removed `node agent attach` is no longer advertised.
    expect(JSON.parse(logs[0]!).attachCommand).toBeUndefined();
  });

  it('--checkout keeps cross-repo --cwd inference on the actual checkout while using the explicit project workspace', async () => {
    vi.stubEnv('AGENT_RELAY_PROJECT', '/workspace-project');
    const revision = '0123456789abcdef0123456789abcdef01234567';
    const resolveSandboxRepository = vi.fn(() => ({
      repository: 'AgentWorkforce/legacyprovider',
      repositoryName: 'legacyprovider',
      revision,
      projectRoot: '/actual/legacyprovider',
      repositoryRelativeCwd: 'packages/web',
      workerCwd: '/srv/agent-workforce/legacyprovider/packages/web',
    }));
    const placement = {
      spawn: vi.fn(async () => ({ invocationId: 'inv_cross_repo', node: { name: 'legacy-node' } })),
    };
    const register = vi.fn(async () => ({ token: 'at_live_legacy' }));
    const release = vi.fn(async () => ({ released: true, deleted: true }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: { register, release },
    }));
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      providerId: 'e2b' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-legacy',
      nodeName: 'legacy-node',
      sandboxId: 'sandbox-cross-repo',
      providerSandboxId: 'provider-cross-repo',
      relayWorkspaceId: 'rw_abc',
      relayfileMounted: false,
      repoRevisions: { 'AgentWorkforce/legacyprovider': revision },
    }));
    const resolveWorkspaceSelection = vi.fn(() => ({
      key: 'rk_live_test',
      source: 'project' as const,
      origin: '/workspace-project/.agentworkforce/relay/workspace-key.json',
      workspaceId: 'rw_abc',
    }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: resolveWorkspaceSelection as never,
      persistWorkspaceRelaycastTarget: vi.fn(() => true),
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--checkout',
        '--sandbox-provider',
        'e2b',
        '--no-sandbox-relayfile',
        '--workspace-id',
        'rw_abc',
        '--cwd',
        '../legacyprovider/packages/web',
        '--name',
        'legacy-worker',
        '--task',
        'Review the legacy provider',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    expect(resolveSandboxRepository).toHaveBeenCalledWith(
      process.cwd(),
      '../legacyprovider/packages/web',
      undefined,
      'strict'
    );
    expect(resolveWorkspaceSelection).toHaveBeenCalledWith(
      expect.objectContaining({ projectRoot: '/workspace-project' })
    );
    expect(createWorkspaceRelay).toHaveBeenCalledWith(
      expect.objectContaining({
        projectRoot: '/workspace-project',
        ignorePersistedRelaycastTarget: true,
      })
    );
    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({
        repos: ['AgentWorkforce/legacyprovider'],
        repoRevisions: { 'AgentWorkforce/legacyprovider': revision },
      })
    );
    expect(placement.spawn).toHaveBeenCalledWith(
      expect.objectContaining({
        input: expect.objectContaining({
          worker_cwd: '/srv/agent-workforce/legacyprovider/packages/web',
        }),
      })
    );
  });

  it('resolves a key-only project pin through Cloud before provisioning a default sandbox', async () => {
    const target = { ...AGENT37_RELAYCAST_TARGET, workspaceId: 'rw_pinned' };
    const resolveWorkspaceByKey = vi.fn(async (key: string) => ({
      name: 'Pinned workspace',
      key,
      cloudWorkspaceId: 'cloud-pinned',
      relaycastWorkspaceId: 'rw_pinned',
      relayfileWorkspaceId: 'rf_pinned',
      relayauthWorkspaceId: 'ra_pinned',
      apiUrl: 'https://cloud.example.test',
      urls: {},
    }));
    const placement = {
      spawn: vi.fn(async () => ({ invocationId: 'inv_key_only', node: { name: 'pinned-node' } })),
    };
    const register = vi.fn(async () => ({ token: 'at_live_pinned' }));
    const release = vi.fn(async () => ({ released: true, deleted: true }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: {
        info: vi.fn(async () => ({ id: 'rw_pinned' })),
        register,
        release,
      },
    }));
    const persistWorkspaceRelaycastTarget = vi.fn(() => true);
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      providerId: 'agent37' as const,
      cloudWorkspaceId: 'cloud-pinned',
      nodeId: 'node-pinned',
      nodeName: 'pinned-node',
      sandboxId: 'sandbox-key-only',
      providerSandboxId: 'provider-key-only',
      relayWorkspaceId: 'rw_pinned',
      relaycastTarget: target,
      relayfileMounted: true,
      relayfileMountPath: '/workspace',
    }));
    const createAgentRelay = vi.fn(() => ({ messaging: { placement } }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      resolveWorkspaceByKey: resolveWorkspaceByKey as never,
      sdk: {
        createAgentRelay: createAgentRelay as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_pinned',
        source: 'project',
        origin: '/project/.agentworkforce/relay/workspace-key.json',
      }),
      persistWorkspaceRelaycastTarget,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--name',
        'pinned-worker',
        '--task',
        'Use the selected workspace',
        '--workspace-key',
        'rk_live_pinned',
      ],
      { from: 'user' }
    );

    expect(resolveWorkspaceByKey).toHaveBeenCalledWith('rk_live_pinned');
    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({
        workspaceId: 'cloud-pinned',
        workloadProfile: 'long-running-agent',
        preparationMode: 'async-v1',
      }),
      expect.objectContaining({ onPreparationProgress: expect.any(Function) })
    );
    expect(createWorkspaceRelay).toHaveBeenCalledWith(
      expect.objectContaining({
        workspaceKey: AGENT37_RELAYCAST_TARGET.relaycastApiKey,
        baseUrl: target.baseUrl,
      })
    );
    expect(persistWorkspaceRelaycastTarget).toHaveBeenCalledWith(
      expect.objectContaining({ key: 'rk_live_pinned' }),
      target
    );
    expect(createAgentRelay).toHaveBeenCalledWith({
      token: 'at_live_pinned',
      baseUrl: target.baseUrl,
      baseUrlSource: 'minted',
    });
  });

  it.each([
    ['missing', undefined],
    ['mismatched', { 'AgentWorkforce/cloud': 'fedcba9876543210fedcba9876543210fedcba98' }],
  ] as const)(
    '--checkout rejects a %s Cloud repository attestation and cleans up a fresh sandbox',
    async (_label, actual) => {
      const revision = '0123456789abcdef0123456789abcdef01234567';
      const resolveSandboxRepository = vi.fn(() => ({
        repository: 'AgentWorkforce/cloud',
        repositoryName: 'cloud',
        revision,
        projectRoot: '/local/cloud',
        repositoryRelativeCwd: 'packages/web',
        workerCwd: '/srv/agent-workforce/cloud/packages/web',
      }));
      const deleteCloudFleetSandbox = vi.fn(async () => undefined);
      const createAgentRelay = vi.fn();
      const ensureCloudFleetSandbox = vi.fn(async () => ({
        outcome: 'provisioned' as const,
        providerId: 'agent37' as const,
        cloudWorkspaceId: 'cloud-workspace',
        nodeId: 'node-1',
        nodeName: 'cloud-node',
        sandboxId: 'sandbox-attestation-failure',
        providerSandboxId: 'provider-sandbox-1',
        relayWorkspaceId: 'rw_abc',
        relaycastTarget: AGENT37_RELAYCAST_TARGET,
        relayfileMounted: true,
        ...(actual === undefined ? {} : { repoRevisions: actual }),
      }));
      const program = new Command();
      program.exitOverride();
      registerFleetCommands(program, {
        resolveSandboxRepository,
        sdk: {
          createAgentRelay: createAgentRelay as never,
          createWorkspaceRelay: vi.fn() as never,
          createWorkspace: vi.fn() as never,
          log: vi.fn(),
          error: vi.fn(),
          exit: (() => {
            throw new Error('__exit__');
          }) as never,
        },
        ensureCloudFleetSandbox,
        resolveWorkspaceSelection: () => ({
          key: 'rk_live_test',
          source: 'project',
          origin: 'test',
          workspaceId: 'rw_abc',
        }),
        persistWorkspaceRelaycastTarget: () => true,
        deleteCloudFleetSandbox,
        createFleetWorkspaceClient: vi.fn() as never,
        log: () => undefined,
        warn: () => undefined,
        error: () => undefined,
      });

      await expect(
        program.parseAsync(
          [
            'fleet',
            'spawn',
            'codex',
            '--sandbox',
            '--checkout',
            '--sandbox-provider',
            'agent37',
            '--workspace-id',
            'rw_abc',
            '--name',
            'cloud-worker',
            '--task',
            'Work',
            '--workspace-key',
            'rk_live_test',
          ],
          { from: 'user' }
        )
      ).rejects.toThrow('__exit__');
      expect(deleteCloudFleetSandbox).toHaveBeenCalledWith({
        cloudWorkspaceId: 'cloud-workspace',
        sandboxId: 'sandbox-attestation-failure',
        providerId: 'agent37',
      });
      expect(createAgentRelay).not.toHaveBeenCalled();
    }
  );

  it('--checkout fails before Cloud when local repository inference is unavailable', async () => {
    const ensureCloudFleetSandbox = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => {
        throw new Error('Cannot inspect the local Git checkout.');
      },
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox: ensureCloudFleetSandbox as never,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--checkout',
          '--name',
          'cloud-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');
    expect(ensureCloudFleetSandbox).not.toHaveBeenCalled();
  });

  it('requires --sandbox when static checkout mode is requested', async () => {
    const ensureCloudFleetSandbox = vi.fn();
    const resolveSandboxRepository = vi.fn();
    const errors: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: (message: unknown) => errors.push(String(message)),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox: ensureCloudFleetSandbox as never,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        ['fleet', 'spawn', 'codex', '--checkout', '--name', 'cloud-worker', '--task', 'Work'],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');
    expect(errors.join('\n')).toContain('--checkout requires --sandbox');
    expect(resolveSandboxRepository).not.toHaveBeenCalled();
    expect(ensureCloudFleetSandbox).not.toHaveBeenCalled();
  });

  it('fleet spawn --sandbox reuses an Agent37 target without a Relayfile mount', async () => {
    const placement = {
      spawn: vi.fn(async () => ({ invocationId: 'inv_reused', node: { name: 'agent37-codex' } })),
    };
    const register = vi.fn(async () => ({ token: 'at_live_agent37' }));
    const release = vi.fn(async () => ({ released: true, deleted: true }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })), register, release },
    }));
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'reused' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-1',
      nodeName: 'agent37-codex',
      status: 'online',
      activeAgents: 0,
      maxAgents: 1,
      providerId: 'agent37' as const,
      relaycastTarget: AGENT37_RELAYCAST_TARGET,
    }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/tmp/agent-relay-test/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--sandbox-provider',
        'agent37',
        '--no-sandbox-relayfile',
        '--workspace-id',
        'rw_abc',
        '--name',
        'reused-worker',
        '--task',
        'Work',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({ preparationMode: 'async-v1', providerId: 'agent37', mountRelayfile: false }),
      expect.objectContaining({ onPreparationProgress: expect.any(Function) })
    );
    expect(createWorkspaceRelay).toHaveBeenCalledWith({
      projectRoot: process.cwd(),
      token: undefined,
      workspaceKey: AGENT37_RELAYCAST_TARGET.relaycastApiKey,
      baseUrl: AGENT37_RELAYCAST_TARGET.baseUrl,
    });
    expect(register).toHaveBeenCalledWith(
      expect.objectContaining({ name: expect.stringMatching(/^fleet-spawn-launcher-/) }),
      { strict: true }
    );
    expect(release).toHaveBeenCalled();
  });

  it('dispatches through a Cloud-validated canonical dev target for Agent37', async () => {
    const placement = {
      spawn: vi.fn(async () => ({ invocationId: 'inv_dev', node: { name: 'agent37-dev' } })),
    };
    const register = vi.fn(async () => ({ token: 'at_live_dev' }));
    const release = vi.fn(async () => ({ released: true, deleted: true }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })), register, release },
    }));
    const persistWorkspaceRelaycastTarget = vi.fn(() => true);
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox: vi.fn(async () => ({
        outcome: 'reused' as const,
        cloudWorkspaceId: 'cloud-workspace',
        nodeId: 'node-dev',
        nodeName: 'agent37-dev',
        status: 'online',
        activeAgents: 0,
        maxAgents: 1,
        providerId: 'agent37' as const,
        relaycastTarget: DEV_RELAYCAST_TARGET,
        relaycastCloudApiUrl: DEV_CLOUD_API_URL,
      })),
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/cache/agent-relay-test/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--sandbox-provider',
        'agent37',
        '--no-sandbox-relayfile',
        '--workspace-id',
        'rw_abc',
        '--name',
        'dev-worker',
        '--task',
        'Work',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    expect(createWorkspaceRelay).toHaveBeenCalledWith(
      expect.objectContaining({
        workspaceKey: DEV_RELAYCAST_TARGET.relaycastApiKey,
        baseUrl: DEV_RELAYCAST_TARGET.baseUrl,
      })
    );
    expect(persistWorkspaceRelaycastTarget).toHaveBeenCalledWith(
      expect.anything(),
      DEV_RELAYCAST_TARGET,
      DEV_CLOUD_API_URL
    );
    expect(placement.spawn).toHaveBeenCalled();
    expect(release).toHaveBeenCalled();
  });

  it('reports the DEV trust guard when Cloud omits the exact DEV API URL', async () => {
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const cliError = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })) },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: cliError,
        exit: vi.fn(() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox: vi.fn(async () => ({
        outcome: 'provisioned' as const,
        cloudWorkspaceId: 'cloud-workspace',
        nodeId: 'node-dev',
        nodeName: 'agent37-dev',
        sandboxId: 'sandbox-dev',
        relayWorkspaceId: 'rw_abc',
        providerId: 'agent37' as const,
        relaycastTarget: DEV_RELAYCAST_TARGET,
        relayfileMounted: true,
      })),
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/cache/agent-relay-test/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: vi.fn(() => false),
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'agent37',
          '--no-sandbox-relayfile',
          '--workspace-id',
          'rw_abc',
          '--name',
          'dev-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(cliError).toHaveBeenCalledWith(
      'Cloud returned the DEV canonical Relaycast target, but relaycastCloudApiUrl was not exactly https://dev.agentrelay.com/cloud; refusing to persist an untrusted route.'
    );
    expect(deleteCloudFleetSandbox).toHaveBeenCalledWith({
      cloudWorkspaceId: 'cloud-workspace',
      sandboxId: 'sandbox-dev',
      providerId: 'agent37',
    });
  });

  it('preserves a retained sandbox when targeted spawn fails after attestation', async () => {
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const placement = {
      spawn: vi.fn(async () => {
        throw new Error('worker dispatch failed');
      }),
    };
    const register = vi.fn(async () => ({ token: 'at_live_launcher' }));
    const release = vi.fn(async () => ({ released: true, deleted: true }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: {
        info: vi.fn(async () => ({ id: 'rw_abc' })),
        register,
        release,
      },
    }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox: vi.fn(async () => ({
        outcome: 'provisioned' as const,
        cloudWorkspaceId: 'cloud-workspace',
        nodeId: 'node-1',
        nodeName: 'agent37-codex',
        sandboxId: REPLAY_SANDBOX_ID,
        providerSandboxId: 'provider-sandbox-1',
        relayWorkspaceId: 'rw_abc',
        relaycastTarget: AGENT37_RELAYCAST_TARGET,
        relayfileMounted: true,
        relayfileMountPath: '/workspace',
        providerId: 'agent37' as const,
      })),
      deleteCloudFleetSandbox,
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'flag',
        origin: 'test',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'agent37',
          '--sandbox-id',
          REPLAY_SANDBOX_ID,
          '--sandbox-name',
          REPLAY_SANDBOX_NAME,
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(deleteCloudFleetSandbox).not.toHaveBeenCalled();
    expect(release).toHaveBeenCalledWith(expect.objectContaining({ deleteAgent: true }));
  });

  it('applies and persists a returned target for a reused non-Agent37 provider', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', 'at_live_canonical_ambient');
    const placement = {
      spawn: vi.fn(async () => ({ invocationId: 'inv_reused_e2b', node: { name: 'e2b-codex' } })),
    };
    const createAgentRelay = vi.fn(() => ({ messaging: { placement } }));
    const register = vi.fn(async () => ({ token: 'at_live_launcher' }));
    const release = vi.fn(async () => ({ released: true, deleted: true }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })), register, release },
    }));
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'reused' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-e2b',
      nodeName: 'e2b-codex',
      status: 'online',
      activeAgents: 0,
      maxAgents: 1,
      providerId: 'e2b' as const,
      relaycastTarget: CANONICAL_RELAYCAST_TARGET,
    }));
    const persistWorkspaceRelaycastTarget = vi.fn(() => true);
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: createAgentRelay as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/tmp/agent-relay-test/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--sandbox-provider',
        'e2b',
        '--no-sandbox-relayfile',
        '--workspace-id',
        'rw_abc',
        '--name',
        'reused-e2b-worker',
        '--task',
        'Work',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    expect(createWorkspaceRelay).toHaveBeenCalledWith({
      projectRoot: process.cwd(),
      token: undefined,
      workspaceKey: CANONICAL_RELAYCAST_TARGET.relaycastApiKey,
      baseUrl: CANONICAL_RELAYCAST_TARGET.baseUrl,
    });
    expect(register).toHaveBeenCalledWith(
      expect.objectContaining({ name: expect.stringMatching(/^fleet-spawn-launcher-/) }),
      { strict: true }
    );
    expect(createAgentRelay).toHaveBeenCalledWith({
      token: 'at_live_launcher',
      baseUrl: CANONICAL_RELAYCAST_TARGET.baseUrl,
      baseUrlSource: 'minted',
    });
    expect(persistWorkspaceRelaycastTarget).toHaveBeenCalledWith(
      expect.objectContaining({ key: 'rk_live_test' }),
      CANONICAL_RELAYCAST_TARGET
    );
    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({
        providerId: 'e2b',
        workloadProfile: 'standard-long-running-agent',
      })
    );
  });

  it('does not inherit a persisted Agent37 target for a legacy sandbox without a returned target', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', 'at_live_unproven_ambient');
    const placement = {
      spawn: vi.fn(async () => ({ invocationId: 'inv_legacy_reused', node: { name: 'e2b-codex' } })),
    };
    const createAgentRelay = vi.fn(() => ({ messaging: { placement } }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: {
        register: vi.fn(async () => ({ token: 'at_live_legacy_launcher' })),
        release: vi.fn(async () => ({ released: true, deleted: true })),
      },
    }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: createAgentRelay as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox: vi.fn(async () => ({
        outcome: 'reused' as const,
        cloudWorkspaceId: 'cloud-workspace',
        nodeId: 'node-e2b',
        nodeName: 'e2b-codex',
        status: 'online',
        activeAgents: 0,
        maxAgents: 1,
        providerId: 'e2b' as const,
      })),
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/tmp/agent-relay-test/workspace-key.json',
        workspaceId: 'rw_abc',
        relaycastRoute: 'agent37-isolated',
        relaycastBaseUrl: AGENT37_RELAYCAST_TARGET.baseUrl,
        relaycastApiKey: AGENT37_RELAYCAST_TARGET.relaycastApiKey,
      }),
      persistWorkspaceRelaycastTarget: vi.fn(() => true),
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--sandbox-provider',
        'e2b',
        '--no-sandbox-relayfile',
        '--workspace-id',
        'rw_abc',
        '--name',
        'legacy-reused-worker',
        '--task',
        'Work',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    expect(createWorkspaceRelay).toHaveBeenCalledWith({
      projectRoot: process.cwd(),
      workspaceKey: 'rk_live_test',
      token: undefined,
      baseUrl: undefined,
      ignorePersistedRelaycastTarget: true,
    });
    expect(createAgentRelay).toHaveBeenCalledWith({
      token: 'at_live_legacy_launcher',
      baseUrl: undefined,
      baseUrlSource: 'minted',
    });
  });

  it('fleet spawn --sandbox cleans up when the target cannot be persisted', async () => {
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-1',
      nodeName: 'agent37-codex',
      sandboxId: 'sandbox-1',
      relayWorkspaceId: 'rw_abc',
      relaycastTarget: AGENT37_RELAYCAST_TARGET,
      relayfileMounted: true,
    }));
    const createAgentRelay = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: createAgentRelay as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })) },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn(() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: '/tmp/agent-relay-test/workspace-key.json',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => false,
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'agent37',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');
    expect(deleteCloudFleetSandbox).toHaveBeenCalledWith({
      cloudWorkspaceId: 'cloud-workspace',
      sandboxId: 'sandbox-1',
    });
    expect(createAgentRelay).not.toHaveBeenCalled();
  });

  it('fleet spawn --sandbox preserves a freshly provisioned sandbox when placement is unconfirmed', async () => {
    const placement = {
      spawn: vi.fn(async () =>
        Promise.reject(
          new RelayPlacementError('spawn_unconfirmed', 'dispatch may still be running', {
            capability: 'spawn:codex',
            node: 'agent37-codex',
            attempts: 1,
            invocationId: 'inv_unconfirmed_sandbox',
            state: 'unconfirmed_may_be_running',
          })
        )
      ),
    };
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-1',
      nodeName: 'agent37-codex',
      sandboxId: 'sandbox-1',
      providerSandboxId: 'provider-sandbox-1',
      relayWorkspaceId: 'rw_abc',
      relaycastTarget: AGENT37_RELAYCAST_TARGET,
      relayfileMounted: true,
      relayfileMountPath: '/workspace',
      providerId: 'agent37' as const,
    }));
    const errors: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: {
            info: vi.fn(async () => ({ id: 'rw_abc' })),
            register: vi.fn(async () => ({ token: 'at_live_isolated_launcher' })),
            release: vi.fn(async () => ({ released: true, deleted: true })),
          },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: (...args: unknown[]) => errors.push(args.join(' ')),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'flag',
        origin: 'test',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'agent37',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(errors.join('\n')).toContain('dispatch may still be running');
    expect(errors.join('\n')).toContain('"code":"spawn_unconfirmed"');
    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({
        workloadProfile: 'long-running-agent',
        preparationMode: 'async-v1',
      }),
      expect.objectContaining({ onPreparationProgress: expect.any(Function) })
    );
    expect(deleteCloudFleetSandbox).not.toHaveBeenCalled();
  });

  it('preserves legacy custom sandbox names without sending a sandbox identity', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const placement = {
      spawn: vi.fn(async () => ({
        invocationId: 'inv_legacy_sandbox',
        node: { name: 'custom-node' },
      })),
    };
    const register = vi.fn(async () => ({ token: 'at_live_launcher' }));
    const release = vi.fn(async () => ({ released: true, deleted: true }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })), register, release },
    }));
    const persistWorkspaceRelaycastTarget = vi.fn(() => true);
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      providerId: 'e2b' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-legacy',
      nodeName: 'custom-node',
      sandboxId: 'legacy-public-sandbox',
      providerSandboxId: 'legacy-provider-sandbox',
      relayWorkspaceId: 'rw_abc',
      relayfileMounted: true,
      relayfileMountPath: '/workspace',
    }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'flag',
        origin: 'test',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--sandbox-name',
        'custom-node',
        '--name',
        'sandbox-worker',
        '--task',
        'Work',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    const ensureInput = ensureCloudFleetSandbox.mock.calls[0]?.[0];
    expect(persistWorkspaceRelaycastTarget).not.toHaveBeenCalled();
    expect(createWorkspaceRelay).toHaveBeenCalledWith({
      projectRoot: process.cwd(),
      workspaceKey: 'rk_live_test',
      token: undefined,
      baseUrl: undefined,
      ignorePersistedRelaycastTarget: true,
    });
    expect(ensureInput).toMatchObject({
      workspaceId: 'rw_abc',
      requiredCapability: 'spawn:codex',
      forceProvision: true,
      workloadProfile: 'long-running-agent',
      name: 'custom-node',
    });
    expect(ensureInput).not.toHaveProperty('sandboxId');
  });

  it('rejects an explicit workspace ID that conflicts with the captured selection', async () => {
    const ensureCloudFleetSandbox = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: 'test',
        workspaceId: 'rw_captured',
      }),
      persistWorkspaceRelaycastTarget: vi.fn(() => true),
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--workspace-id',
          'rw_other',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');
    expect(ensureCloudFleetSandbox).not.toHaveBeenCalled();
  });

  it('accepts an explicit workspace ID matching the captured selection', async () => {
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-generated',
      nodeName: 'generated-node',
      sandboxId: 'generated-public-sandbox',
      relayWorkspaceId: 'rw_captured',
      relayfileMounted: true,
    }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement: { spawn: vi.fn() } } })) as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: {
            register: vi.fn(async () => ({ token: 'at_live_launcher' })),
            release: vi.fn(async () => ({ released: true, deleted: true })),
          },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'project',
        origin: 'test',
        workspaceId: 'rw_captured',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--no-sandbox-relayfile',
        '--workspace-id',
        'rw_captured',
        '--name',
        'sandbox-worker',
        '--task',
        'Work',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );
    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({ workspaceId: 'rw_captured', preparationMode: 'async-v1' }),
      expect.objectContaining({ onPreparationProgress: expect.any(Function) })
    );
  });

  it('accepts a Cloud UUID request when Cloud returns its Relaycast workspace target', async () => {
    const cloudWorkspaceId = '50587328-0000-4000-8000-000000000003';
    const target = { ...CANONICAL_RELAYCAST_TARGET, workspaceId: 'rw_7ccfea89' };
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-generated',
      nodeName: 'generated-node',
      sandboxId: 'generated-public-sandbox',
      relayWorkspaceId: 'rw_7ccfea89',
      relaycastTarget: target,
      relayfileMounted: true,
    }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: {
        info: vi.fn(async () => ({ id: 'rw_7ccfea89' })),
        register: vi.fn(async () => ({ token: 'at_live_launcher' })),
        release: vi.fn(async () => ({ released: true, deleted: true })),
      },
    }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement: { spawn: vi.fn() } } })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => undefined,
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--no-sandbox-relayfile',
        '--workspace-id',
        cloudWorkspaceId,
        '--name',
        'sandbox-worker',
        '--task',
        'Work',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({ workspaceId: cloudWorkspaceId, preparationMode: 'async-v1' }),
      expect.objectContaining({ onPreparationProgress: expect.any(Function) })
    );
    expect(createWorkspaceRelay).toHaveBeenCalledWith({
      projectRoot: process.cwd(),
      token: undefined,
      workspaceKey: target.relaycastApiKey,
      baseUrl: target.baseUrl,
    });
  });

  it('rejects a Relaycast target whose workspace differs from Cloud identity', async () => {
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const ensureCloudFleetSandbox = vi.fn(async () => ({
      outcome: 'provisioned' as const,
      cloudWorkspaceId: 'cloud-workspace',
      nodeId: 'node-generated',
      nodeName: 'generated-node',
      sandboxId: 'generated-public-sandbox',
      relayWorkspaceId: 'rw_expected',
      relaycastTarget: { ...CANONICAL_RELAYCAST_TARGET, workspaceId: 'rw_other' },
      relayfileMounted: true,
    }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => undefined,
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--no-sandbox-relayfile',
          '--workspace-id',
          '50587328-0000-4000-8000-000000000003',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');
    expect(deleteCloudFleetSandbox).toHaveBeenCalledWith({
      cloudWorkspaceId: 'cloud-workspace',
      sandboxId: 'generated-public-sandbox',
    });
  });

  it('generates a stable identity and matching name when neither option is supplied', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    const events: string[] = [];
    const ensureCloudFleetSandbox = vi
      .fn(async () => ({
        outcome: 'provisioned' as const,
        cloudWorkspaceId: 'cloud-workspace',
        nodeId: 'node-generated',
        nodeName: 'generated-node',
        sandboxId: 'generated-public-sandbox',
        providerSandboxId: 'generated-provider-sandbox',
        relayWorkspaceId: 'rw_abc',
        relaycastTarget: AGENT37_RELAYCAST_TARGET,
        relayfileMounted: true,
        relayfileMountPath: '/workspace',
      }))
      .mockImplementationOnce(async () => {
        events.push('ensure');
        return {
          outcome: 'provisioned' as const,
          cloudWorkspaceId: 'cloud-workspace',
          nodeId: 'node-generated',
          nodeName: 'generated-node',
          sandboxId: 'generated-public-sandbox',
          providerSandboxId: 'generated-provider-sandbox',
          relayWorkspaceId: 'rw_abc',
          relaycastTarget: AGENT37_RELAYCAST_TARGET,
          relayfileMounted: true,
          relayfileMountPath: '/workspace',
        };
      });
    const createWorkspaceRelay = vi.fn(() => {
      events.push('workspace-relay');
      return {
        workspace: {
          info: vi.fn(async () => ({ id: 'rw_abc' })),
          register: vi.fn(async () => ({ token: 'at_live_launcher' })),
          release: vi.fn(async () => ({ released: true, deleted: true })),
        },
      };
    });
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn(() => ({
          messaging: { placement: { spawn: vi.fn(async () => ({ invocationId: 'inv_generated' })) } },
        })) as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      ensureCloudFleetSandbox,
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'flag',
        origin: 'test',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--sandbox',
        '--name',
        'sandbox-worker',
        '--task',
        'Work',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    const ensureInput = ensureCloudFleetSandbox.mock.calls[0]?.[0];
    expect(events.slice(0, 2)).toEqual(['ensure', 'workspace-relay']);
    expect(createWorkspaceRelay).not.toHaveBeenCalledWith(
      expect.objectContaining({ ignorePersistedRelaycastTarget: true })
    );
    expect(ensureInput?.sandboxId).toMatch(
      /^sbx_[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
    );
    expect(ensureInput?.name).toBe(`fleet-sandbox-${ensureInput?.sandboxId?.slice('sbx_'.length)}`);
    expect(ensureInput?.preparationMode).toBe('async-v1');
    expect(ensureCloudFleetSandbox.mock.calls[0]?.[1]).toEqual({
      onPreparationProgress: expect.any(Function),
    });
  });

  it('rejects a replay sandbox name that does not match its identity', async () => {
    const ensureCloudFleetSandbox = vi.fn();
    const errors: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })) },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: (...args: unknown[]) => errors.push(args.join(' ')),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-id',
          REPLAY_SANDBOX_ID,
          '--sandbox-name',
          'custom-node',
          '--workspace-id',
          'rw_abc',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(ensureCloudFleetSandbox).not.toHaveBeenCalled();
    expect(errors.join('\n')).toContain('--sandbox-name');
    expect(errors.join('\n')).toContain('when --sandbox-id is supplied');
  });

  it('rejects an invalid replay sandbox ID before provisioning', async () => {
    const ensureCloudFleetSandbox = vi.fn();
    const errors: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })) },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: (...args: unknown[]) => errors.push(args.join(' ')),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox,
      deleteCloudFleetSandbox: vi.fn(async () => undefined),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-id',
          'sandbox-1',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(ensureCloudFleetSandbox).not.toHaveBeenCalled();
    expect(errors.join('\n')).toContain('--sandbox-id must match lowercase sbx_<UUID>');
  });

  it('preserves the stable sandbox ID for replay when Cloud reports an unknown outcome', async () => {
    const warnings: string[] = [];
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })) },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox: vi.fn(async () => {
        throw new CloudFleetSandboxProvisionError('malformed response', {
          cloudWorkspaceId: '50587328-441d-4acb-b8f3-dbe1b3c5de99',
          sandboxId: REPLAY_SANDBOX_ID,
          nodeName: REPLAY_SANDBOX_NAME,
          outcomeUnknown: true,
        });
      }),
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-id',
          REPLAY_SANDBOX_ID,
          '--sandbox-name',
          REPLAY_SANDBOX_NAME,
          '--workspace-id',
          'rw_abc',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(deleteCloudFleetSandbox).not.toHaveBeenCalled();
    expect(warnings.join('\n')).toContain(`check Cloud Fleet for node '${REPLAY_SANDBOX_NAME}'`);
    expect(warnings.join('\n')).not.toContain('no sandbox was left running');
    expect(warnings.join('\n')).toContain(`--sandbox-id '${REPLAY_SANDBOX_ID}'`);
  });

  it('prints definitive capacity detail without cleanup or unknown-outcome guidance', async () => {
    const warnings: string[] = [];
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const capacityMessage =
      'Sandbox capacity is exhausted before allocation (agent37: 14 current / 10 limit). No sandbox was created; retry when capacity is available.';
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })) },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox: vi.fn(async () => {
        throw new CloudFleetSandboxProvisionError(capacityMessage, {
          cloudWorkspaceId: '50587328-441d-4acb-b8f3-dbe1b3c5de99',
          nodeName: REPLAY_SANDBOX_NAME,
          providerId: 'agent37',
          code: 'sandbox_capacity_exhausted',
          noSandboxCreated: true,
          retryable: true,
          capacity: [{ provider: 'agent37', current: 14, limit: 10 }],
        });
      }),
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-id',
          REPLAY_SANDBOX_ID,
          '--sandbox-name',
          REPLAY_SANDBOX_NAME,
          '--workspace-id',
          'rw_abc',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(deleteCloudFleetSandbox).not.toHaveBeenCalled();
    expect(warnings).toEqual([capacityMessage]);
    expect(warnings.join('\n')).not.toContain('outcome is unknown');
    expect(warnings.join('\n')).not.toContain('check Cloud Fleet');
  });

  it('names a terminal relayfile_mount_failed cause and reports no sandbox left running without cleanup', async () => {
    const warnings: string[] = [];
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const terminalMessage =
      'Cloud fleet sandbox preparation failed during relayfile_mount (relayfile_mount_failed, initial_sync_deadline): Relayfile mount failed during relayfile_mount. Retry provisioning the sandbox.';
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })) },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox: vi.fn(async () => {
        throw new CloudFleetSandboxProvisionError(terminalMessage, {
          cloudWorkspaceId: '50587328-441d-4acb-b8f3-dbe1b3c5de99',
          sandboxId: REPLAY_SANDBOX_ID,
          nodeName: REPLAY_SANDBOX_NAME,
          providerId: 'agent37',
          sandboxAbsent: true,
          preparationFailure: {
            code: 'relayfile_mount_failed',
            phase: 'relayfile_mount',
            causeStage: 'initial_sync_deadline',
          },
        });
      }),
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-id',
          REPLAY_SANDBOX_ID,
          '--sandbox-name',
          REPLAY_SANDBOX_NAME,
          '--workspace-id',
          'rw_abc',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(deleteCloudFleetSandbox).not.toHaveBeenCalled();
    expect(warnings).toEqual([
      `${terminalMessage} Cloud confirmed sandbox '${REPLAY_SANDBOX_ID}' is not running; no sandbox was left running.`,
    ]);
    expect(warnings.join('\n')).not.toContain('outcome is unknown');
  });

  it('preserves the caller Daytona ID after a matched malformed provisioned response', async () => {
    const warnings: string[] = [];
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const createWorkspaceRelay = vi.fn();
    const ensureCloudFleetSandbox = vi.fn(async () => {
      throw new CloudFleetSandboxProvisionError('missing valid Daytona providerSandboxId', {
        cloudWorkspaceId: '50587328-441d-4acb-b8f3-dbe1b3c5de99',
        sandboxId: REPLAY_SANDBOX_ID,
        nodeName: REPLAY_SANDBOX_NAME,
        providerId: 'daytona',
        confirmedProvisioned: true,
      });
    });
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox,
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'daytona',
          '--sandbox-id',
          REPLAY_SANDBOX_ID,
          '--sandbox-name',
          REPLAY_SANDBOX_NAME,
          '--workspace-id',
          'rw_abc',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(deleteCloudFleetSandbox).not.toHaveBeenCalled();
    expect(createWorkspaceRelay).not.toHaveBeenCalled();
    expect(ensureCloudFleetSandbox).toHaveBeenCalledWith(
      expect.objectContaining({
        providerId: 'daytona',
        workloadProfile: 'standard-long-running-agent',
      })
    );
    expect(warnings).toEqual([]);
  });

  it('preserves the caller Daytona ID after a matched malformed timeout response', async () => {
    const warnings: string[] = [];
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox: vi.fn(async () => {
        throw new CloudFleetSandboxProvisionError('missing valid Daytona providerSandboxId after timeout', {
          cloudWorkspaceId: '50587328-441d-4acb-b8f3-dbe1b3c5de99',
          sandboxId: REPLAY_SANDBOX_ID,
          nodeName: REPLAY_SANDBOX_NAME,
          providerId: 'daytona',
          confirmedProvisioned: true,
        });
      }),
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'daytona',
          '--sandbox-id',
          REPLAY_SANDBOX_ID,
          '--sandbox-name',
          REPLAY_SANDBOX_NAME,
          '--workspace-id',
          'rw_abc',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(deleteCloudFleetSandbox).not.toHaveBeenCalled();
    expect(warnings).toEqual([]);
  });

  it('pins cleanup to the requested E2B provider for a known post-provision failure', async () => {
    const deleteCloudFleetSandbox = vi.fn(async () => undefined);
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })) },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox: vi.fn(async () => {
        throw new CloudFleetSandboxProvisionError('Cloud did not prove requested provider e2b.', {
          cloudWorkspaceId: '50587328-441d-4acb-b8f3-dbe1b3c5de99',
          sandboxId: 'sandbox-e2b',
          nodeName: 'e2b-codex',
          providerId: 'e2b',
        });
      }),
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'e2b',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(deleteCloudFleetSandbox).toHaveBeenCalledWith({
      cloudWorkspaceId: '50587328-441d-4acb-b8f3-dbe1b3c5de99',
      sandboxId: 'sandbox-e2b',
      providerId: 'e2b',
    });
  });

  it('keeps the caller sandbox ID for replay guidance after an identifier-less server failure', async () => {
    const warnings: string[] = [];
    const deleteCloudFleetSandbox = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })) },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox: vi.fn(async () => {
        throw new CloudFleetSandboxProvisionError('request interrupted', {
          cloudWorkspaceId: '50587328-441d-4acb-b8f3-dbe1b3c5de99',
          nodeName: 'daytona-codex',
          providerId: 'e2b',
          outcomeUnknown: true,
        });
      }),
      deleteCloudFleetSandbox,
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'e2b',
          '--sandbox-id',
          REPLAY_SANDBOX_ID,
          '--sandbox-name',
          REPLAY_SANDBOX_NAME,
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(deleteCloudFleetSandbox).not.toHaveBeenCalled();
    expect(warnings.join('\n')).toContain("check Cloud Fleet for node 'daytona-codex'");
    expect(warnings.join('\n')).toContain(`--sandbox-id '${REPLAY_SANDBOX_ID}'`);
  });

  it('warns when an unmounted sandbox cannot be cleaned up automatically', async () => {
    const warnings: string[] = [];
    const errors: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn(() => ({
          workspace: { info: vi.fn(async () => ({ id: 'rw_abc' })) },
        })) as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: (...args: unknown[]) => errors.push(args.join(' ')),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      ensureCloudFleetSandbox: vi.fn(async () => ({
        outcome: 'provisioned' as const,
        cloudWorkspaceId: 'cloud-workspace',
        nodeId: 'node-1',
        nodeName: 'daytona-codex',
        sandboxId: 'sandbox-1',
        providerSandboxId: 'provider-sandbox-1',
        relayWorkspaceId: 'rw_abc',
        relaycastTarget: AGENT37_RELAYCAST_TARGET,
        relayfileMounted: false,
        providerId: 'agent37' as const,
      })),
      resolveWorkspaceSelection: () => ({
        key: 'rk_live_test',
        source: 'flag',
        origin: 'test',
        workspaceId: 'rw_abc',
      }),
      persistWorkspaceRelaycastTarget: () => true,
      deleteCloudFleetSandbox: vi.fn(async () => Promise.reject(new Error('delete failed'))),
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: (...args: unknown[]) => warnings.push(args.join(' ')),
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--sandbox',
          '--sandbox-provider',
          'agent37',
          '--name',
          'sandbox-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
          '--token',
          'at_live_lead',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(errors.join('\n')).toContain('without the required Relayfile mount');
    expect(warnings.join('\n')).toContain('may still be running');
    expect(warnings.join('\n')).toContain('delete failed');
  });

  it('fleet spawn --no-confirm accepts an unconfirmed targeted dispatch', async () => {
    const placement = {
      spawn: vi.fn(async () => ({
        invocationId: 'inv_unconfirmed',
        actionName: 'spawn',
        node: { name: 'sf-mini' },
        placement: {
          capability: 'spawn:codex',
          node: 'sf-mini',
          attempts: 1,
          queued: false,
          confirmed: false,
        },
      })),
    };
    const createAgentRelay = vi.fn(() => ({ messaging: { placement } }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: createAgentRelay as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: () => undefined,
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--name',
        'api-worker',
        '--task',
        'ACK and wait',
        '--node',
        'sf-mini',
        '--no-confirm',
        '--workspace-key',
        'rk_live_test',
        '--token',
        'at_live_lead',
      ],
      { from: 'user' }
    );

    // The escape hatch must actually disable confirmation, and must not smuggle
    // a timeout through that would imply the caller is still waiting.
    const call = placement.spawn.mock.calls[0]![0] as Record<string, unknown>;
    expect(call.confirm).toBe(false);
    expect(call).not.toHaveProperty('confirmTimeoutMs');
  });

  function confirmTimeoutHarness() {
    const placement = {
      spawn: vi.fn(async () => ({
        invocationId: 'inv_timeout_floor',
        actionName: 'spawn',
        node: { name: 'sf-mini' },
        placement: { capability: 'spawn:codex', node: 'sf-mini', attempts: 1, queued: false },
      })),
    };
    const errors: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn(() => ({ messaging: { placement } })) as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: () => undefined,
        error: (message: unknown) => errors.push(String(message)),
        exit: vi.fn() as never,
      },
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });
    return { program, placement, errors };
  }

  function confirmTimeoutArgv(timeout: string): string[] {
    return [
      'fleet',
      'spawn',
      'codex',
      '--name',
      'api-worker',
      '--task',
      'ACK and wait',
      '--node',
      'sf-mini',
      '--confirm-timeout',
      timeout,
      '--workspace-key',
      'rk_live_test',
      '--token',
      'at_live_lead',
    ];
  }

  // The floor and the non-numeric guard produce different errors, and each
  // arm asserts the one it should get: a value that is simply not a number
  // must not be reported as being below the floor.
  it.each([
    ['soon', 'must be a positive number of milliseconds'],
    ['-5', 'must be a positive number of milliseconds'],
    ['30000', 'must be at least 95000ms'],
    ['94999', 'must be at least 95000ms'],
  ])('fleet spawn rejects --confirm-timeout %s', async (timeout, expected) => {
    const { program, placement, errors } = confirmTimeoutHarness();

    await program.parseAsync(confirmTimeoutArgv(timeout), { from: 'user' });

    expect(placement.spawn).not.toHaveBeenCalled();
    expect(errors.join('\n')).toContain(expected);
  });

  // The first accepted value. The broker's own readiness window is 90000ms and
  // starts after the launch work completes, so a budget at the floor is the
  // smallest one that can still contain it.
  it('fleet spawn accepts --confirm-timeout at the floor', async () => {
    const { program, placement, errors } = confirmTimeoutHarness();

    await program.parseAsync(confirmTimeoutArgv('95000'), { from: 'user' });

    expect(errors).toEqual([]);
    expect(placement.spawn).toHaveBeenCalledTimes(1);
    expect(placement.spawn.mock.calls[0]![0]).toMatchObject({ confirm: true, confirmTimeoutMs: 95_000 });
  });

  describe('flag-free spawn', () => {
    function setup() {
      const remoteSpawn = vi.fn(async () => ({ invocation_id: 'inv_explicit_auto', status: 'accepted' }));
      const createFleetWorkspaceClient = vi.fn(() => ({ agents: { spawn: remoteSpawn } }));
      const ensureCloudFleetSandbox = vi.fn();
      const createWorkspaceRelay = vi.fn();
      const logs: string[] = [];
      const errors: string[] = [];
      const program = new Command();
      program.exitOverride();
      registerFleetCommands(program, {
        createFleetWorkspaceClient: createFleetWorkspaceClient as never,
        ensureCloudFleetSandbox,
        sdk: {
          createAgentRelay: vi.fn() as never,
          createWorkspaceRelay: createWorkspaceRelay as never,
          createWorkspace: vi.fn() as never,
          log: (message: unknown) => logs.push(String(message)),
          error: (message: unknown) => errors.push(String(message)),
          exit: vi.fn(() => {
            throw new Error('__exit__');
          }) as never,
        },
        warn: vi.fn(),
      });
      const parse = (extra: string[] = []) =>
        program.parseAsync(
          ['fleet', 'spawn', 'codex', '--name', 'local-worker', '--task', 'Inspect the checkout', ...extra],
          { from: 'user' }
        );
      return {
        program,
        createFleetWorkspaceClient,
        remoteSpawn,
        ensureCloudFleetSandbox,
        createWorkspaceRelay,
        logs,
        errors,
        parse,
      };
    }

    it('explains that local spawning moved to the core instead of spawning anything', async () => {
      vi.stubEnv('RELAY_WORKSPACE_KEY', 'rk_live_ambient_test');
      const fixture = setup();
      await expect(fixture.parse()).rejects.toThrow('__exit__');
      const errors = fixture.errors.join('\n');
      expect(errors).toContain('removed together with the local broker');
      expect(errors).toContain("'relay init'");
      expect(errors).toContain('--node <name>, --auto-place or --sandbox');
      expect(fixture.logs).toEqual([]);
      // Ambient hosted credentials still never turn a flag-free spawn remote.
      expect(fixture.createFleetWorkspaceClient).not.toHaveBeenCalled();
      expect(fixture.createWorkspaceRelay).not.toHaveBeenCalled();
      expect(fixture.ensureCloudFleetSandbox).not.toHaveBeenCalled();
    });

    it.each([[], ['--task', 'brief', '--task-file', 'brief.md']])(
      'rejects missing or conflicting task sources: %j',
      async (...args) => {
        const fixture = setup();
        await expect(
          fixture.program.parseAsync(['fleet', 'spawn', 'claude', '--name', 'file-worker', ...args], {
            from: 'user',
          })
        ).rejects.toThrow('__exit__');
        expect(fixture.errors.join('\n')).toContain('exactly one');
      }
    );

    it('requires explicit automatic placement and rejects conflicting placement options', async () => {
      const automatic = setup();
      await automatic.parse(['--auto-place']);
      expect(automatic.remoteSpawn).toHaveBeenCalledOnce();
      for (const selection of [['--sandbox'], ['--node', 'sf-mini']]) {
        const conflict = setup();
        await expect(conflict.parse(['--auto-place', ...selection])).rejects.toThrow('__exit__');
        expect(conflict.errors.join('\n')).toContain('--auto-place cannot be combined');
        expect(conflict.ensureCloudFleetSandbox).not.toHaveBeenCalled();
      }
    });
  });

  it('fleet spawn preserves explicitly selected workspace automatic placement when no node is named', async () => {
    const spawn = vi.fn(async () => ({ invocation_id: 'inv_auto', status: 'accepted' }));
    const createFleetWorkspaceClient = vi.fn(() => ({ agents: { spawn } }));
    const logs: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      createFleetWorkspaceClient: createFleetWorkspaceClient as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'spawn',
        'codex',
        '--name',
        'api-worker',
        '--task',
        'Review the diff',
        '--channel',
        'general',
        '--persona',
        'Reviewer',
        '--model',
        'gpt-5',
        '--cwd',
        '/srv/relay',
        '--organization',
        'Agent Workforce',
        '--project',
        'Relay',
        '--workstream',
        'fleet-metadata',
        '--role',
        'reviewer',
        '--objective',
        'Review the fleet change',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    expect(createFleetWorkspaceClient).toHaveBeenCalledWith({
      workspaceKey: 'rk_live_test',
      token: undefined,
      baseUrl: undefined,
    });
    expect(spawn).toHaveBeenCalledWith({
      name: 'api-worker',
      cli: 'codex',
      task: 'Review the diff',
      channel: 'general',
      persona: 'Reviewer',
      metadata: {
        model: 'gpt-5',
        worker_cwd: '/srv/relay',
        organization: 'Agent Workforce',
        project: 'Relay',
        workstream: 'fleet-metadata',
        role: 'reviewer',
        objective: 'Review the fleet change',
      },
    });
    expect(JSON.parse(logs[0]!)).toEqual({
      invocation: {
        invocation_id: 'inv_auto',
        status: 'accepted',
        placement: { state: 'accepted', dispatchState: 'unknown', invocationId: 'inv_auto' },
      },
    });
  });

  it.each(['targeted', 'automatic'])(
    'fleet spawn explains retained name cleanup for a %s registration collision',
    async (mode) => {
      const message =
        'node agent.register failed for agent \'dots-D\': agent_already_exists: Agent "dots-D" already exists; use agent.recover with proof of the immutable id';
      const failure = new RelayPlacementError('spawn_failed', message, {
        capability: 'spawn:claude',
        attempts: 1,
        invocationId: 'inv_collision',
        state: 'failed',
        dispatchState: 'dispatched',
      });
      const targetedSpawn = vi.fn(async () => {
        throw failure;
      });
      const automaticSpawn = vi.fn(async () => ({
        invocation_id: 'inv_collision',
        status: 'failed',
        error: message,
      }));
      const release = vi.fn();
      const errors: string[] = [];
      const log = vi.fn();
      const program = new Command();
      program.exitOverride();
      registerFleetCommands(program, {
        resolveSandboxRepository: () => undefined,
        sdk: {
          createAgentRelay: vi.fn(() => ({ messaging: { placement: { spawn: targetedSpawn } } })) as never,
          createWorkspaceRelay: vi.fn() as never,
          createWorkspace: vi.fn() as never,
          log,
          error: (message: unknown) => errors.push(String(message)),
          exit: (() => {
            throw new Error('__exit__');
          }) as never,
        },
        createFleetWorkspaceClient: vi.fn(() => ({ agents: { spawn: automaticSpawn, release } })) as never,
      });
      await expect(
        program.parseAsync(
          [
            'fleet',
            'spawn',
            'claude',
            '--name',
            'dots-D',
            '--task',
            'Work',
            '--workspace-key',
            'rk_live_test',
            ...(mode === 'targeted' ? ['--node', 'kjg-lap', '--token', 'at_live_lead'] : []),
          ],
          { from: 'user' }
        )
      ).rejects.toThrow('__exit__');
      const output = errors.join('\n');
      expect(output).toContain(message);
      expect(output).toContain('agent-relay fleet release <name> --delete-agent --wait');
      expect(output).toContain('permanently deletes the identity');
      const structured = JSON.parse(errors[0]!.split('\n').at(-1)!);
      expect(structured.error).toMatchObject({
        code: 'spawn_failed',
        state: 'failed',
        invocationId: 'inv_collision',
        message: expect.stringContaining('--delete-agent'),
      });
      expect(release).not.toHaveBeenCalled();
      expect(log).not.toHaveBeenCalled();
    }
  );

  it('fleet spawn propagates a terminal automatic failure with structured correlation', async () => {
    const spawn = vi.fn(async () => ({
      invocation_id: 'inv_auto_failed',
      status: 'failed',
      error: 'spawn_harness_not_ready',
    }));
    const errors: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: (message: unknown) => errors.push(String(message)),
        exit: vi.fn(() => {
          throw new Error('__exit__');
        }) as never,
      },
      createFleetWorkspaceClient: vi.fn(() => ({ agents: { spawn } })) as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--name',
          'failed-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(errors.join('\n')).toContain('spawn_harness_not_ready');
    expect(errors.join('\n')).not.toContain('--delete-agent');
    expect(errors.join('\n')).toContain('"code":"spawn_failed"');
    expect(errors.join('\n')).toContain('"state":"failed"');
    expect(errors.join('\n')).toContain('"invocationId":"inv_auto_failed"');
  });

  it('fleet spawn rejects a terminal completed result without launch/readiness proof', async () => {
    const spawn = vi.fn(async () => ({
      invocation_id: 'inv_auto_unproven',
      status: 'completed',
      output: { spawned: true, ready: false },
    }));
    const errors: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: (message: unknown) => errors.push(String(message)),
        exit: vi.fn(() => {
          throw new Error('__exit__');
        }) as never,
      },
      createFleetWorkspaceClient: vi.fn(() => ({ agents: { spawn } })) as never,
    });

    await expect(
      program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--name',
          'unproven-worker',
          '--task',
          'Work',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      )
    ).rejects.toThrow('__exit__');

    expect(errors.join('\n')).toContain('"code":"spawn_failed"');
    expect(errors.join('\n')).toContain('"state":"failed"');
    expect(errors.join('\n')).toContain('"invocationId":"inv_auto_unproven"');
  });

  it('fleet spawn mints and removes a temporary launcher for tokenless targeted placement', async () => {
    const previousToken = process.env.RELAY_AGENT_TOKEN;
    const previousBaseUrl = process.env.RELAY_BASE_URL;
    delete process.env.RELAY_AGENT_TOKEN;
    process.env.RELAY_BASE_URL = 'https://selected.example';
    const placement = {
      spawn: vi.fn(async () => ({
        invocationId: 'inv_targeted_tokenless',
        actionName: 'spawn',
        node: { name: 'sf-mini' },
      })),
    };
    const createAgentRelay = vi.fn(() => ({ messaging: { placement } }));
    const register = vi.fn(async () => {
      process.env.RELAY_BASE_URL = 'https://other.example';
      return { token: 'at_live_temporary_launcher' };
    });
    const release = vi.fn(async () => ({ released: true, deleted: true }));
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: { register, release },
    }));
    const createFleetWorkspaceClient = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: createAgentRelay as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      createFleetWorkspaceClient: createFleetWorkspaceClient as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    try {
      await program.parseAsync(
        [
          'fleet',
          'spawn',
          'codex',
          '--name',
          'api-worker',
          '--task',
          'ACK',
          '--node',
          'sf-mini',
          '--workspace-key',
          'rk_live_test',
        ],
        { from: 'user' }
      );
    } finally {
      if (previousToken === undefined) delete process.env.RELAY_AGENT_TOKEN;
      else process.env.RELAY_AGENT_TOKEN = previousToken;
      if (previousBaseUrl === undefined) delete process.env.RELAY_BASE_URL;
      else process.env.RELAY_BASE_URL = previousBaseUrl;
    }

    expect(createWorkspaceRelay).toHaveBeenCalledWith({
      workspaceKey: 'rk_live_test',
      token: undefined,
      baseUrl: undefined,
    });
    expect(register).toHaveBeenCalledWith(
      {
        name: expect.stringMatching(/^fleet-spawn-launcher-[a-f0-9]{8}$/),
        metadata: { purpose: 'fleet-spawn-launcher' },
      },
      { strict: true }
    );
    expect(createAgentRelay).toHaveBeenCalledWith(
      expect.objectContaining({
        token: 'at_live_temporary_launcher',
        baseUrl: 'https://selected.example',
        baseUrlSource: 'minted',
      })
    );
    expect(placement.spawn).toHaveBeenCalledWith(
      expect.objectContaining({
        capability: 'spawn:codex',
        node: 'sf-mini',
        confirm: true,
      })
    );
    expect(release).toHaveBeenCalledWith({
      name: expect.stringMatching(/^fleet-spawn-launcher-[a-f0-9]{8}$/),
      reason: 'Temporary fleet spawn launcher completed',
      deleteAgent: true,
    });
    expect(createFleetWorkspaceClient).not.toHaveBeenCalled();
  });

  it('fleet spawn does not release an existing agent when temporary launcher registration fails', async () => {
    const previousToken = process.env.RELAY_AGENT_TOKEN;
    delete process.env.RELAY_AGENT_TOKEN;
    const registrationError = new Error('Agent already exists');
    const register = vi.fn(async () => {
      throw registrationError;
    });
    const release = vi.fn();
    const createWorkspaceRelay = vi.fn(() => ({
      workspace: { register, release },
    }));
    const createAgentRelay = vi.fn();
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: createAgentRelay as never,
        createWorkspaceRelay: createWorkspaceRelay as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: (() => {
          throw new Error('__exit__');
        }) as never,
      },
      createFleetWorkspaceClient: vi.fn() as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    try {
      await expect(
        program.parseAsync(
          [
            'fleet',
            'spawn',
            'codex',
            '--name',
            'api-worker',
            '--task',
            'ACK',
            '--node',
            'sf-mini',
            '--workspace-key',
            'rk_live_test',
          ],
          { from: 'user' }
        )
      ).rejects.toThrow('__exit__');
    } finally {
      if (previousToken === undefined) delete process.env.RELAY_AGENT_TOKEN;
      else process.env.RELAY_AGENT_TOKEN = previousToken;
    }

    expect(register).toHaveBeenCalledWith(
      {
        name: expect.stringMatching(/^fleet-spawn-launcher-[a-f0-9]{8}$/),
        metadata: { purpose: 'fleet-spawn-launcher' },
      },
      { strict: true }
    );
    expect(release).not.toHaveBeenCalled();
    expect(createAgentRelay).not.toHaveBeenCalled();
  });

  it('fleet release delegates to the workspace lifecycle API with a default reason and actor', async () => {
    const release = vi.fn(async () => ({
      name: 'api-worker',
      released: true,
      deleted: false,
      reason: 'Work accepted',
    }));
    const createFleetWorkspaceClient = vi.fn(() => ({ agents: { release } }));
    const logs: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      createFleetWorkspaceClient: createFleetWorkspaceClient as never,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(['fleet', 'release', 'api-worker', '--workspace-key', 'rk_live_test'], {
      from: 'user',
    });

    expect(release).toHaveBeenCalledWith({
      name: 'api-worker',
      reason: expect.stringMatching(/^fleet agent released \(actor: .+\)$/),
      deleteAgent: false,
    });
    expect(JSON.parse(logs[0]!)).toMatchObject({ name: 'api-worker', released: true });
  });

  it('fleet release passes an explicit --reason through unchanged, with the actor still attributed', async () => {
    const release = vi.fn(async () => ({
      name: 'api-worker',
      released: true,
      deleted: false,
      reason: 'Work accepted',
    }));
    const createFleetWorkspaceClient = vi.fn(() => ({ agents: { release } }));
    const logs: string[] = [];
    const program = new Command();
    program.exitOverride();
    const retireOwnedBindings = vi.fn(async () => undefined);
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      createFleetWorkspaceClient: createFleetWorkspaceClient as never,
      retireOwnedBindings,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      [
        'fleet',
        'release',
        'api-worker',
        '--reason',
        'Work accepted',
        '--delete-agent',
        '--workspace-key',
        'rk_live_test',
      ],
      { from: 'user' }
    );

    expect(release).toHaveBeenNthCalledWith(1, {
      name: 'api-worker',
      reason: expect.stringMatching(/^Work accepted \(actor: .+\)$/),
      deleteAgent: false,
    });
    expect(retireOwnedBindings).toHaveBeenCalledWith(
      'api-worker',
      expect.objectContaining({ deleteAgent: true, workspaceKey: 'rk_live_test' }),
      expect.objectContaining({ log: expect.any(Function), error: expect.any(Function) })
    );
    expect(release).toHaveBeenNthCalledWith(2, {
      name: 'api-worker',
      reason: expect.stringMatching(/^Work accepted \(actor: .+\)$/),
      deleteAgent: true,
    });
    expect(release.mock.invocationCallOrder[0]!).toBeLessThan(
      retireOwnedBindings.mock.invocationCallOrder[0]!
    );
    expect(retireOwnedBindings.mock.invocationCallOrder[0]!).toBeLessThan(
      release.mock.invocationCallOrder[1]!
    );
  });

  it('fleet release cleanup uses the same resolved workspace as the release client', async () => {
    vi.stubEnv('RELAY_WORKSPACE_KEY', 'rk_live_from_env');
    const release = vi.fn(async () => ({
      name: 'api-worker',
      released: true,
      deleted: false,
    }));
    const createFleetWorkspaceClient = vi.fn(() => ({ agents: { release } }));
    const program = new Command();
    program.exitOverride();
    const retireOwnedBindings = vi.fn(async () => undefined);
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      createFleetWorkspaceClient: createFleetWorkspaceClient as never,
      retireOwnedBindings,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(['fleet', 'release', 'api-worker', '--delete-agent'], { from: 'user' });

    expect(retireOwnedBindings).toHaveBeenCalledWith(
      'api-worker',
      expect.objectContaining({ workspaceKey: 'rk_live_from_env' }),
      expect.objectContaining({ log: expect.any(Function), error: expect.any(Function) })
    );
  });

  it('fleet release --delete-agent --wait adds clearance evidence on the selected transport', async () => {
    const createWorkspaceRelay = vi.fn(() => ({
      agents: {
        get: vi.fn(async () => {
          throw { status: 404 };
        }),
        list: vi.fn(),
      },
    }));
    const log = vi.fn();
    const program = new Command();
    registerFleetCommands(program, {
      sdk: {
        createWorkspaceRelay: createWorkspaceRelay as never,
        createAgentRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log,
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      createFleetWorkspaceClient: vi.fn(() => ({
        agents: { release: vi.fn(async () => ({ status: 'dispatched' })) },
      })) as never,
      retireOwnedBindings: vi.fn(async () => undefined),
      warn: vi.fn(),
    });
    await program.parseAsync(
      [
        'fleet',
        'release',
        'worker',
        '--delete-agent',
        '--wait',
        '--workspace-key',
        'rk_test',
        '--base-url',
        'https://isolated.example',
      ],
      { from: 'user' }
    );
    expect(createWorkspaceRelay).toHaveBeenCalledWith(
      expect.objectContaining({ workspaceKey: 'rk_test', baseUrl: 'https://isolated.example' })
    );
    expect(JSON.parse(log.mock.calls[0]![0])).toMatchObject({
      status: 'dispatched',
      removal: { cleared: true },
    });
  });

  // relay#1930 review (cubic): Number('abc') is NaN, which the wait helper
  // silently normalized to its default instead of reporting invalid input.
  it.each(['abc', '0', '-5'])(
    'fleet release --wait-timeout %s is rejected before anything is released',
    async (timeout) => {
      const release = vi.fn(async () => ({ status: 'dispatched' }));
      const sdkError = vi.fn();
      const program = new Command();
      registerFleetCommands(program, {
        sdk: {
          createWorkspaceRelay: vi.fn() as never,
          createAgentRelay: vi.fn() as never,
          createWorkspace: vi.fn() as never,
          log: vi.fn(),
          error: sdkError,
          exit: vi.fn() as never,
        },
        createFleetWorkspaceClient: vi.fn(() => ({ agents: { release } })) as never,
        retireOwnedBindings: vi.fn(async () => undefined),
        warn: vi.fn(),
      });
      await program.parseAsync(
        [
          'fleet',
          'release',
          'worker',
          '--delete-agent',
          '--wait',
          '--wait-timeout',
          timeout,
          '--workspace-key',
          'rk_test',
        ],
        { from: 'user' }
      );
      expect(sdkError.mock.calls.flat().join(' ')).toContain('--wait-timeout');
      expect(release).not.toHaveBeenCalled();
    }
  );

  it('fleet release --delete-agent aborts without deleting when binding retirement fails', async () => {
    const release = vi.fn(async () => ({
      name: 'api-worker',
      released: true,
      deleted: true,
    }));
    const createFleetWorkspaceClient = vi.fn(() => ({ agents: { release } }));
    const sdkError = vi.fn();
    const exit = vi.fn((code: number) => {
      throw new Error(`CLI exit ${code}`);
    });
    const program = new Command();
    program.exitOverride();
    const retireOwnedBindings = vi.fn(async () => {
      throw new Error('relayfile unreachable');
    });
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: sdkError,
        exit: exit as never,
      },
      createFleetWorkspaceClient: createFleetWorkspaceClient as never,
      retireOwnedBindings,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        ['fleet', 'release', 'api-worker', '--delete-agent', '--workspace-key', 'rk_live_test'],
        { from: 'user' }
      )
    ).rejects.toThrow('CLI exit 1');

    expect(release).toHaveBeenCalledTimes(1);
    expect(release).toHaveBeenCalledWith(expect.objectContaining({ name: 'api-worker', deleteAgent: false }));
    expect(retireOwnedBindings).toHaveBeenCalledWith(
      'api-worker',
      expect.objectContaining({ deleteAgent: true, workspaceKey: 'rk_live_test' }),
      expect.objectContaining({ log: expect.any(Function), error: expect.any(Function) })
    );
    expect(exit).toHaveBeenCalledWith(1);
    expect(sdkError).toHaveBeenCalledWith(
      expect.stringMatching(
        /Refusing to delete @api-worker: could not retire provider bindings \(relayfile unreachable\)/
      )
    );
  });

  it('fleet release --unsubscribe-bindings still releases when retirement fails without --delete-agent', async () => {
    const release = vi.fn(async () => ({
      name: 'api-worker',
      released: true,
      deleted: false,
    }));
    const createFleetWorkspaceClient = vi.fn(() => ({ agents: { release } }));
    const sdkError = vi.fn();
    const program = new Command();
    program.exitOverride();
    const retireOwnedBindings = vi.fn(async () => {
      throw new Error('relayfile unreachable');
    });
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: sdkError,
        exit: vi.fn() as never,
      },
      createFleetWorkspaceClient: createFleetWorkspaceClient as never,
      retireOwnedBindings,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await program.parseAsync(
      ['fleet', 'release', 'api-worker', '--unsubscribe-bindings', '--workspace-key', 'rk_live_test'],
      { from: 'user' }
    );

    expect(retireOwnedBindings).toHaveBeenCalled();
    expect(sdkError).toHaveBeenCalledWith(
      expect.stringMatching(/Warning: could not retire provider bindings for @api-worker/)
    );
    expect(release).toHaveBeenCalledWith(expect.objectContaining({ name: 'api-worker', deleteAgent: false }));
    expect(release.mock.invocationCallOrder[0]!).toBeLessThan(
      retireOwnedBindings.mock.invocationCallOrder[0]!
    );
  });

  it('fleet release --unsubscribe-bindings keeps stdout as one JSON document', async () => {
    const release = vi.fn(async () => ({
      name: 'api-worker',
      released: true,
      deleted: false,
    }));
    const createFleetWorkspaceClient = vi.fn(() => ({ agents: { release } }));
    const stdout: string[] = [];
    const warn = vi.fn();
    const program = new Command();
    program.exitOverride();
    const retireOwnedBindings = vi.fn(
      async (
        _owner: string,
        _opts: Record<string, unknown>,
        overrides?: { log?: (...args: unknown[]) => void }
      ) => {
        overrides?.log?.('No github bindings target @api-worker.');
        overrides?.log?.('Retired 1 binding(s) owned by @api-worker.');
      }
    );
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: (message: unknown) => stdout.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
      createFleetWorkspaceClient: createFleetWorkspaceClient as never,
      retireOwnedBindings,
      log: () => undefined,
      warn,
      error: () => undefined,
    });

    await program.parseAsync(
      ['fleet', 'release', 'api-worker', '--unsubscribe-bindings', '--workspace-key', 'rk_live_test'],
      { from: 'user' }
    );

    expect(warn).toHaveBeenCalledWith('No github bindings target @api-worker.');
    expect(warn).toHaveBeenCalledWith('Retired 1 binding(s) owned by @api-worker.');
    expect(stdout).toHaveLength(1);
    expect(JSON.parse(stdout[0]!)).toMatchObject({ name: 'api-worker', released: true });
  });

  it('fleet release --unsubscribe-bindings does not retire bindings when release fails', async () => {
    const release = vi.fn(async () => {
      throw new Error('lifecycle unavailable');
    });
    const createFleetWorkspaceClient = vi.fn(() => ({ agents: { release } }));
    const exit = vi.fn((code: number) => {
      throw new Error(`CLI exit ${code}`);
    });
    const program = new Command();
    program.exitOverride();
    const retireOwnedBindings = vi.fn(async () => undefined);
    registerFleetCommands(program, {
      resolveSandboxRepository: () => undefined,
      sdk: {
        createAgentRelay: vi.fn() as never,
        createWorkspaceRelay: vi.fn() as never,
        createWorkspace: vi.fn() as never,
        log: vi.fn() as never,
        error: vi.fn(),
        exit: exit as never,
      },
      createFleetWorkspaceClient: createFleetWorkspaceClient as never,
      retireOwnedBindings,
      log: () => undefined,
      warn: () => undefined,
      error: () => undefined,
    });

    await expect(
      program.parseAsync(
        ['fleet', 'release', 'api-worker', '--unsubscribe-bindings', '--workspace-key', 'rk_live_test'],
        { from: 'user' }
      )
    ).rejects.toThrow('CLI exit 1');

    expect(release).toHaveBeenCalledWith(expect.objectContaining({ name: 'api-worker', deleteAgent: false }));
    expect(retireOwnedBindings).not.toHaveBeenCalled();
  });

  it.each(['serve', 'status'])(
    'registers `fleet %s` as a hidden stub that explains the removal and exits 1',
    async (name) => {
      const errors: string[] = [];
      const exit = vi.fn(() => {
        throw new Error('__exit__');
      });
      const program = new Command();
      program.exitOverride();
      registerFleetCommands(program, {
        resolveSandboxRepository: () => undefined,
        error: (...args: unknown[]) => errors.push(args.join(' ')),
        log: () => undefined,
        warn: () => undefined,
        exit: exit as never,
      });

      const fleet = program.commands.find((command) => command.name() === 'fleet');
      const stub = fleet?.commands.find((command) => command.name() === name);
      expect(stub).toBeDefined();
      expect((stub as unknown as { _hidden?: boolean })._hidden).toBe(true);

      await program
        .parseAsync(['fleet', name, 'some-file.ts', '--enrollment-token', 'x'], {
          from: 'user',
        })
        .catch(() => undefined);

      expect(exit).toHaveBeenCalledWith(1);
      expect(errors.join('\n')).toContain(`'relay fleet ${name}' was removed together with the local broker`);
      expect(errors.join('\n')).toMatch(/relay init/);
    }
  );
});

describe('fleet spawn-status', () => {
  it.each([
    ['invoked', undefined, 'unconfirmed_may_be_running'],
    ['completed', { spawned: true, ready: true }, 'ready'],
    ['failed', undefined, 'failed'],
    ['completed', { spawned: true, ready: false }, 'accepted'],
  ])('reports %s without redispatching or exposing raw output', async (status, output, state) => {
    const getInvocation = vi.fn(async () => ({
      invocationId: 'inv_late',
      status,
      output: { ...output, secret: 'raw-secret' },
      error: 'raw-secret',
      input: { task: 'private-task' },
    }));
    const spawn = vi.fn();
    const logs: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      sdk: {
        createAgentRelay: vi.fn(() => ({
          messaging: { commands: { getInvocation }, placement: { spawn } },
        })) as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
    });
    await program.parseAsync(['fleet', 'spawn-status', 'inv_late', '--token', 'at_test'], { from: 'user' });
    expect(getInvocation).toHaveBeenCalledWith('spawn', 'inv_late');
    expect(spawn).not.toHaveBeenCalled();
    expect(JSON.parse(logs[0]!).invocation.placement).toMatchObject({ invocationId: 'inv_late', state });
    expect(logs.join('')).not.toContain('raw-secret');
    expect(logs.join('')).not.toContain('private-task');
  });

  // #1430 follow-up: the reported failure was a caller unable to tell a worker
  // that launched late from one that never started. The state alone is not that
  // evidence — the launch proof and the node that answered have to survive the
  // read, and a silent dispatch must not acquire a launch claim it never made.
  it.each([
    [
      'a node that has not reported yet',
      { invocationId: 'inv_late', status: 'invoked', dispatched_node_id: 'node_sf_mini' },
      { state: 'unconfirmed_may_be_running', dispatchState: 'dispatched', dispatchedNodeId: 'node_sf_mini' },
      undefined,
    ],
    [
      'a launch confirmed after the spawn gave up',
      {
        invocationId: 'inv_late',
        status: 'completed',
        handler_node_id: 'node_sf_mini',
        output: { spawned: true, ready: true },
      },
      { state: 'ready', dispatchState: 'dispatched', handlerNodeId: 'node_sf_mini' },
      { spawned: true, ready: true },
    ],
  ])('keeps the launch evidence for %s', async (_label, invocation, placement, output) => {
    const logs: string[] = [];
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      sdk: {
        createAgentRelay: vi.fn(() => ({
          messaging: { commands: { getInvocation: vi.fn(async () => invocation) } },
        })) as never,
        log: (message: unknown) => logs.push(String(message)),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
    });
    await program.parseAsync(['fleet', 'spawn-status', 'inv_late', '--token', 'at_test'], { from: 'user' });

    const reported = JSON.parse(logs[0]!).invocation;
    expect(reported.placement).toMatchObject(placement);
    expect(reported.output).toEqual(output);
  });

  it('mints and releases a temporary reader for spawn-status with workspace credentials', async () => {
    vi.stubEnv('RELAY_AGENT_TOKEN', '');
    vi.stubEnv('RELAY_BASE_URL', 'https://relay.isolated.test');
    const register = vi.fn(async () => ({ token: 'at_reader' }));
    const release = vi.fn(async () => undefined);
    const getInvocation = vi.fn(async () => ({ invocationId: 'inv_late', status: 'failed' }));
    const createAgentRelay = vi.fn(() => ({ messaging: { commands: { getInvocation } } }));
    const program = new Command();
    program.exitOverride();
    registerFleetCommands(program, {
      sdk: {
        createWorkspaceRelay: vi.fn(() => ({ workspace: { register, release } })) as never,
        createAgentRelay: createAgentRelay as never,
        log: vi.fn(),
        error: vi.fn(),
        exit: vi.fn() as never,
      },
    });
    await program.parseAsync(['fleet', 'spawn-status', 'inv_late', '--workspace-key', 'rk_test'], {
      from: 'user',
    });
    expect(register).toHaveBeenCalledWith(
      expect.objectContaining({ metadata: { purpose: 'fleet-spawn-status' } }),
      { strict: true }
    );
    // The minted token reads alone, from the gateway that minted it: passing
    // the workspace key too is rejected by createAgentRelay.
    expect(createAgentRelay).toHaveBeenCalledWith({
      token: 'at_reader',
      baseUrl: 'https://relay.isolated.test',
      baseUrlSource: 'minted',
    });
    expect(release).toHaveBeenCalledWith(
      expect.objectContaining({ name: register.mock.calls[0]![0].name, deleteAgent: true })
    );
  });
});
