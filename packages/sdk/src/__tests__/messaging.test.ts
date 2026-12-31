import { describe, expect, it, vi } from 'vitest';

import {
  RelaycastMessagingClient,
  normalizeInbox,
  normalizeMessagingEvent,
  normalizeThread,
  replayMessageMetadata,
  resolveReplaySessionRef,
  type RelayMessagingEvent,
} from '../messaging/index.js';
import { toRelayNode } from '../messaging/relaycast-translate.js';
import { ActionRegistry, AgentRelay, toPublicMessagingEvent } from '../index.js';

function createWorkspace() {
  return {
    agents: {
      list: vi.fn(async () => [
        {
          id: 'agent-1',
          name: 'WorkerA',
          type: 'agent',
          status: 'online',
          persona: 'builder',
          metadata: { role: 'worker' },
          last_seen: '2026-05-27T10:00:00.000Z',
          channels: [{ id: 'ch-1', name: '#general', role: 'member', joined_at: '2026-05-27T09:00:00.000Z' }],
        },
      ]),
      get: vi.fn(async () => ({ id: 'agent-1', name: 'WorkerA', type: 'agent', status: 'online' })),
      register: vi.fn(async () => ({
        id: 'agent-2',
        name: 'WorkerB',
        token: 'at_live_worker_b',
        status: 'offline',
        created_at: '2026-05-27T10:10:00.000Z',
      })),
      update: vi.fn(async (_name: string, input: unknown) => ({
        id: 'agent-1',
        name: 'WorkerA',
        type: 'agent',
        ...input,
      })),
      delete: vi.fn(async () => undefined),
      release: vi.fn(async (input: unknown) => ({
        invocation_id: 'inv_release_1',
        action_name: 'release',
        status: 'completed',
        input,
      })),
      presence: vi.fn(async () => [{ agent_id: 'agent-1', agent_name: 'WorkerA', status: 'online' }]),
      events: {
        emit: vi.fn(async (_name: string, data: unknown) => data),
        list: vi.fn(async () => []),
      },
    },
    channels: {
      list: vi.fn(async () => [
        {
          id: 'ch-1',
          name: '#general',
          topic: 'Build room',
          created_by: 'System',
          created_at: '2026-05-27T08:00:00.000Z',
          is_archived: false,
          member_count: 2,
          members: [
            {
              agent_id: 'agent-1',
              agent_name: 'WorkerA',
              role: 'member',
              joined_at: '2026-05-27T09:00:00.000Z',
            },
          ],
        },
      ]),
      get: vi.fn(async () => ({ id: 'ch-1', name: 'general', topic: null, members: [] })),
    },
    messages: {
      list: vi.fn(async () => [
        {
          id: 'm-1',
          channel_id: 'ch-1',
          agent_id: 'agent-1',
          agent_name: 'WorkerA',
          text: 'hello',
          thread_id: null,
          attachments: [],
          reactions: [{ emoji: '+1', count: 1, agents: ['Lead'] }],
          created_at: '2026-05-27T11:00:00.000Z',
          reply_count: 0,
          read_by_count: 1,
        },
      ]),
      get: vi.fn(async () => ({ id: 'm-1', agent_name: 'WorkerA', text: 'hello', attachments: [] })),
      thread: vi.fn(async () => ({
        parent: { id: 'm-1', channel_id: 'ch-1', agent_name: 'Lead', text: 'parent', attachments: [] },
        replies: [
          {
            id: 'm-2',
            agent_name: 'WorkerA',
            text: 'reply',
            attachments: [],
            created_at: '2026-05-27T11:05:00.000Z',
          },
        ],
      })),
      reactions: vi.fn(async () => [{ emoji: 'eyes', count: 2, agents: ['Lead', 'WorkerA'] }]),
    },
    dmMessages: vi.fn(async () => [
      { id: 'dm-1', agent_name: 'Lead', text: 'direct', created_at: '2026-05-27T11:10:00.000Z' },
    ]),
    nodes: {
      list: vi.fn(async (_options?: { capability?: string; name?: string }) => [
        {
          node_id: 'node_1',
          name: 'builder-1',
          status: 'online',
          live: true,
          capabilities: [{ name: 'spawn:codex', kind: 'spawn', metadata: { cli: 'codex' } }],
          max_agents: 4,
          active_agents: 1,
          handlers_live: true,
          load: 0.25,
          last_heartbeat_at: '2026-06-16T12:00:00.000Z',
          created_at: '2026-06-16T11:00:00.000Z',
          tags: ['local'],
          version: 'relay-broker/test',
        },
        {
          id: 'node-2',
          name: 'builder-2',
          status: 'offline',
          live: false,
          capabilities: [{ name: 'spawn:claude' }],
          maxAgents: 4,
          activeAgents: 0,
          handlersLive: false,
          load: 0,
          lastHeartbeatAt: '2026-06-16T09:55:00.000Z',
          createdAt: '2026-06-16T08:00:00.000Z',
        },
        {
          id: 'node-3',
          name: 'builder-3',
          status: 'draining',
          capabilities: [],
        },
      ]),
      get: vi.fn(async (name: string) => ({
        name,
        status: 'offline',
        live: false,
        capabilities: [],
        active_agents: 0,
        load: 0,
      })),
    },
    workspace: {
      info: vi.fn(async () => ({ id: 'ws_1', name: 'Ops' })),
    },
  };
}

function createAgentClient() {
  const anyHandlers = new Set<(event: unknown) => void>();
  return {
    anyHandlers,
    client: {
      connect: vi.fn(),
      disconnect: vi.fn(async () => undefined),
      subscribe: vi.fn(),
      unsubscribe: vi.fn(),
      send: vi.fn(async () => ({
        id: 'm-send',
        channel_id: 'ch-1',
        agent_id: 'agent-1',
        agent_name: 'WorkerA',
        text: 'sent',
        attachments: [],
        reactions: [],
      })),
      messages: vi.fn(async () => []),
      message: vi.fn(async () => ({ id: 'm-1', text: 'message' })),
      reply: vi.fn(async () => ({ id: 'm-reply', agent_name: 'WorkerA', text: 'reply', attachments: [] })),
      thread: vi.fn(async () => ({ parent: { id: 'm-1', text: 'parent' }, replies: [] })),
      dm: vi.fn(async () => ({
        conversation_id: 'dm-1',
        message: { id: 'dm-send', agent_name: 'WorkerA', text: 'direct', attachments: [] },
        created_at: '2026-05-27T11:20:00.000Z',
      })),
      dms: {
        conversations: vi.fn(async () => []),
        messages: vi.fn(async () => []),
        createGroup: vi.fn(async () => ({
          id: 'gdm-1',
          channel_id: 'ch-gdm',
          dm_type: 'group',
          name: 'team',
          participants: [{ agent_id: 'agent-1' }, { agent_id: 'agent-2' }],
          created_at: '2026-05-27T11:25:00.000Z',
        })),
        sendMessage: vi.fn(async () => ({
          conversation_id: 'gdm-1',
          message: { id: 'gdm-send', agent_name: 'WorkerA', text: 'group direct', attachments: [] },
        })),
      },
      channels: {
        create: vi.fn(async () => ({ id: 'ch-new', name: 'new', members: [] })),
        get: vi.fn(async () => ({ id: 'ch-1', name: 'general', members: [] })),
        join: vi.fn(async () => ({ channel: 'general', agent_id: 'agent-1', already_member: false })),
        leave: vi.fn(async () => undefined),
        setTopic: vi.fn(async () => ({ id: 'ch-1', name: 'general', topic: 'topic', members: [] })),
        archive: vi.fn(async () => undefined),
        invite: vi.fn(async () => ({ channel: 'general', agent: 'WorkerB' })),
        members: vi.fn(async () => [
          { agent_id: 'agent-1', agent_name: 'WorkerA', role: 'member', is_muted: true },
        ]),
        update: vi.fn(async () => ({ id: 'ch-1', name: 'general', topic: 'updated', members: [] })),
        mute: vi.fn(async () => undefined),
        unmute: vi.fn(async () => undefined),
      },
      inbox: vi.fn(async () => ({
        unread_channels: [{ channel_name: '#general', unread_count: 3 }],
        mentions: [
          {
            id: 'm-mention',
            channel_name: '#general',
            agent_name: 'Lead',
            text: '@WorkerA',
            created_at: '2026-05-27T11:30:00.000Z',
          },
        ],
        unread_dms: [
          {
            conversation_id: 'dm-1',
            from: 'Lead',
            unread_count: 1,
            last_message: { id: 'dm-last', text: 'ping', created_at: '2026-05-27T11:31:00.000Z' },
          },
        ],
        recent_reactions: [
          {
            message_id: 'm-1',
            channel_name: '#general',
            emoji: 'eyes',
            agent_name: 'Lead',
            created_at: '2026-05-27T11:32:00.000Z',
          },
        ],
      })),
      markRead: vi.fn(async () => ({
        message_id: 'm-1',
        agent_id: 'agent-1',
        read_at: '2026-05-27T11:33:00.000Z',
      })),
      readers: vi.fn(async () => [
        { agent_id: 'agent-1', agent_name: 'WorkerA', read_at: '2026-05-27T11:33:00.000Z' },
      ]),
      readStatus: vi.fn(async () => [
        { agent_name: 'WorkerA', last_read_id: 'm-1', last_read_at: '2026-05-27T11:33:00.000Z' },
      ]),
      reactions: vi.fn(async () => [{ emoji: 'eyes', count: 2, agents: ['Lead', 'WorkerA'] }]),
      react: vi.fn(async () => ({ emoji: 'eyes', count: 1, agents: ['WorkerA'] })),
      unreact: vi.fn(async () => undefined),
      search: vi.fn(async () => [
        { id: 'm-1', channel_name: '#general', agent_name: 'Lead', text: 'hello', relevance_score: 0.9 },
      ]),
      on: {
        any: vi.fn((handler: (event: unknown) => void) => {
          anyHandlers.add(handler);
          return () => anyHandlers.delete(handler);
        }),
      },
    },
  };
}

describe('RelaycastMessagingClient', () => {
  it('surfaces sender notifications without treating recipient delivery as a sender receipt', () => {
    const data = {
      delivery_id: 'delivery_1',
      message_id: 'message_1',
      agent_id: 'recipient_1',
      agent_name: 'Worker',
      status: 'delivered',
      at: '2026-11-30T05:00:00.000Z',
      accepted: false,
    };
    const event = normalizeMessagingEvent({ type: 'delivery.delivered', data });
    expect(toPublicMessagingEvent(event)).toEqual({
      type: 'delivery.delivered',
      status: 'delivered',
      deliveryId: data.delivery_id,
      messageId: data.message_id,
      recipientId: data.agent_id,
      recipientName: data.agent_name,
      at: data.at,
      accepted: false,
    });
    expect(
      normalizeMessagingEvent({
        type: 'delivery.delivered',
        delivery_id: data.delivery_id,
        message_id: data.message_id,
      }).type
    ).toBe('unknown');
  });

  it('reconciles sent delivery evidence using the sender agent client', async () => {
    const evidence = {
      messageId: 'msg_1',
      deliveryId: 'delivery_1',
      recipientAgentId: 'recipient_1',
      evidenceId: 'event_1',
      adapter: 'codex',
      sessionId: 'session_1',
      turnId: 'turn_1',
      kind: 'native_accepted',
      sourceAt: null,
      sourceAuthority: null,
      observedAt: '2026-11-30T05:00:00Z',
      recordedAt: '2026-11-30T05:00:01Z',
    };
    const get = vi.fn().mockResolvedValue({
      messageId: 'msg_1',
      deliveries: [
        {
          id: 'delivery_1',
          agentId: 'recipient_1',
          state: 'replied',
          replyMessageId: 'reply_1',
          settlement: evidence,
          explicitConsume: null,
        },
      ],
    });
    const messaging = new RelaycastMessagingClient({
      relaycast: createWorkspace(),
      agentClient: { client: { get } } as never,
    });

    const snapshot = await messaging.messages.sentDeliveries('msg_1');
    expect(snapshot).toMatchObject({
      message_id: 'msg_1',
      deliveries: [
        {
          id: 'delivery_1',
          agent_id: 'recipient_1',
          state: 'replied',
          reply_message_id: 'reply_1',
          settlement: {
            kind: 'native_accepted',
            evidence_id: 'event_1',
            session_id: 'session_1',
            turn_id: 'turn_1',
            recorded_at: evidence.recordedAt,
          },
          explicit_consume: null,
        },
      ],
    });
    expect(get).toHaveBeenCalledWith('/v1/messages/msg_1/deliveries');
    await expect(messaging.messages.sentDeliveries('..')).rejects.toThrow('sent message ID');
    expect(get).toHaveBeenCalledTimes(1);
    const consume = {
      ...evidence,
      kind: 'explicit_consume',
      evidenceId: 'event_2',
      consumeTurnId: 'turn_2',
      sourceAt: '2026-11-30T05:01:00Z',
      sourceAuthority: 'runtime',
      observedAt: '2026-11-30T05:01:01Z',
      recordedAt: '2026-11-30T05:01:02Z',
    };
    get.mockResolvedValueOnce({
      messageId: 'msg_1',
      deliveries: [{ id: 'delivery_1', agentId: 'recipient_1', explicitConsume: consume }],
    });
    const consumed = await messaging.messages.sentDeliveries('msg_1');
    expect(consumed.deliveries[0]?.explicit_consume).toEqual({
      message_id: 'msg_1',
      delivery_id: 'delivery_1',
      recipient_agent_id: 'recipient_1',
      evidence_id: 'event_2',
      adapter: 'codex',
      session_id: 'session_1',
      turn_id: 'turn_1',
      consume_turn_id: 'turn_2',
      kind: 'explicit_consume',
      source_at: '2026-11-30T05:01:00Z',
      source_authority: 'runtime',
      observed_at: '2026-11-30T05:01:01Z',
      recorded_at: '2026-11-30T05:01:02Z',
    });
  });

  it('normalizes inherited replay ids and preserves an explicit message session reference', () => {
    expect(resolveReplaySessionRef('  session-current  ')).toBe('session-current');
    expect(resolveReplaySessionRef('x'.repeat(256))).toBeUndefined();
    expect(replayMessageMetadata({ work_unit_id: 'relay#1522' }, 'session-current')).toEqual({
      work_unit_id: 'relay#1522',
      session_ref: 'session-current',
    });
    expect(replayMessageMetadata({ session_ref: 'session-explicit' }, 'session-current')).toEqual({
      session_ref: 'session-explicit',
    });
    // Passing an explicit sessionRef that resolves to undefined must opt
    // out of the RELAY_ATTEST_SESSION_ID fallback — otherwise a client
    // that supplied a broken ref would be silently re-attributed to the
    // inherited environment session.
    const previous = process.env.RELAY_ATTEST_SESSION_ID;
    process.env.RELAY_ATTEST_SESSION_ID = 'ambient-session';
    try {
      expect(replayMessageMetadata({ work_unit_id: 'relay#1522' }, undefined)).toEqual({
        work_unit_id: 'relay#1522',
      });
      // No sessionRef argument at all: the ambient env session is stamped.
      expect(replayMessageMetadata({ work_unit_id: 'relay#1522' })).toEqual({
        work_unit_id: 'relay#1522',
        session_ref: 'ambient-session',
      });
    } finally {
      if (previous === undefined) delete process.env.RELAY_ATTEST_SESSION_ID;
      else process.env.RELAY_ATTEST_SESSION_ID = previous;
    }
  });

  it('publishes canonical session events to local listeners and Relaycast storage', async () => {
    const workspace = createWorkspace();
    const messaging = new RelaycastMessagingClient({ relaycast: workspace });
    const relay = new AgentRelay({ messaging, actions: new ActionRegistry() });
    const listener = vi.fn();
    relay.addListener('agent.activity.changed', listener);
    const event = {
      type: 'activity.changed' as const,
      activity: 'thinking' as const,
      previousActivity: 'starting' as const,
      reason: 'turn_started',
      observability: {
        source: 'ai-sdk' as const,
        fidelity: 'exact' as const,
        sequence: 2,
        timestamp: '2026-07-16T00:00:00.000Z',
      },
    };

    await relay.publishSessionEvent('Worker', event);

    expect(listener).toHaveBeenCalledTimes(1);
    expect(workspace.agents.events.emit).toHaveBeenCalledWith('Worker', {
      type: 'activity.changed',
      payload: expect.objectContaining({ activity: 'thinking', reason: 'turn_started' }),
    });
  });

  it('exposes a public AgentRelay facade over messaging and actions', async () => {
    const workspace = createWorkspace();
    const { client: agentClient } = createAgentClient();
    const messaging = new RelaycastMessagingClient({ relaycast: workspace, agentClient });
    const actions = new ActionRegistry();
    const relay = new AgentRelay({ messaging, actions });

    expect(relay.messaging).toBe(messaging);
    // relay.messages is the enriched facade layered over the underlying client.
    expect(Object.getPrototypeOf(relay.messages)).toBe(messaging.messages);
    await expect(relay.agents.list()).resolves.toHaveLength(1);
  });

  it('agents.registerOrRotate delegates to the relaycast agents.registerOrRotate API', async () => {
    const workspace = createWorkspace();
    const registerOrRotate = vi.fn(async (input: unknown) => ({
      id: 'agent-2',
      name: (input as { name: string }).name,
      token: 'at_live_rotated',
      status: 'online',
    }));
    (
      workspace.agents as typeof workspace.agents & { registerOrRotate: typeof registerOrRotate }
    ).registerOrRotate = registerOrRotate;
    const client = new RelaycastMessagingClient({
      relaycast: workspace,
    });

    const registration = await client.agents.registerOrRotate?.({ name: 'WorkerB' });

    expect(registerOrRotate).toHaveBeenCalledWith({ name: 'WorkerB' });
    expect(workspace.agents.register).not.toHaveBeenCalled();
    expect(registration).toMatchObject({ id: 'agent-2', name: 'WorkerB', token: 'at_live_rotated' });
  });

  it('agents.registerOrRotate falls back to plain register when unsupported', async () => {
    const workspace = createWorkspace();
    const client = new RelaycastMessagingClient({ relaycast: workspace });

    const registration = await client.agents.registerOrRotate?.({ name: 'WorkerB' });

    expect(workspace.agents.register).toHaveBeenCalledWith({ name: 'WorkerB' });
    expect(registration).toMatchObject({ name: 'WorkerB', token: 'at_live_worker_b' });
  });

  it('agents.release delegates to the lifecycle endpoint instead of direct deletion', async () => {
    const workspace = createWorkspace();
    const client = new RelaycastMessagingClient({ relaycast: workspace });

    const result = await client.agents.release({
      name: 'WorkerB',
      reason: 'cleanup (actor: test)',
      deleteAgent: true,
    });

    expect(workspace.agents.release).toHaveBeenCalledWith({
      name: 'WorkerB',
      reason: 'cleanup (actor: test)',
      deleteAgent: true,
    });
    expect(workspace.agents.delete).not.toHaveBeenCalled();
    expect(result).toMatchObject({
      invocationId: 'inv_release_1',
      actionName: 'release',
      status: 'completed',
    });
  });

  it('normalizes agents, channels, and channel messages from Relaycast', async () => {
    const workspace = createWorkspace();
    const client = new RelaycastMessagingClient({ relaycast: workspace });

    const [agent] = await client.agents.list({ status: 'all' });
    expect(workspace.agents.list).toHaveBeenCalledWith({ status: 'all' });
    expect(agent).toMatchObject({
      id: 'agent-1',
      name: 'WorkerA',
      status: 'online',
      metadata: { role: 'worker' },
      channels: [{ id: 'ch-1', name: 'general', role: 'member' }],
    });

    const [channel] = await client.channels.list({ includeArchived: true });
    expect(workspace.channels.list).toHaveBeenCalledWith({ includeArchived: true });
    expect(channel).toMatchObject({
      id: 'ch-1',
      name: 'general',
      topic: 'Build room',
      memberCount: 2,
      members: [{ agentId: 'agent-1', agentName: 'WorkerA', muted: false }],
    });

    const [message] = await client.messages.list('#general', { limit: 5 });
    expect(workspace.messages.list).toHaveBeenCalledWith('general', { limit: 5 });
    expect(message).toMatchObject({
      id: 'm-1',
      kind: 'channel',
      text: 'hello',
      from: { id: 'agent-1', name: 'WorkerA' },
      channel: { id: 'ch-1', name: 'general' },
      reactions: [{ emoji: '+1', count: 1, agents: ['Lead'] }],
    });

    const [node] = await client.nodes.list({ capability: 'spawn:codex' });
    expect(workspace.nodes.list).toHaveBeenCalledWith({ capability: 'spawn:codex' });
    expect(node).toMatchObject({
      id: 'node_1',
      nodeId: 'node_1',
      name: 'builder-1',
      status: 'online',
      capabilities: [{ name: 'spawn:codex', kind: 'spawn', metadata: { cli: 'codex' } }],
      maxAgents: 4,
      activeAgents: 1,
      handlersLive: true,
      load: 0.25,
      lastHeartbeatAt: '2026-06-16T12:00:00.000Z',
      tags: ['local'],
      version: 'relay-broker/test',
    });
  });

  it('normalizes fleet node roster fields and passes node query options through', async () => {
    const workspace = createWorkspace();
    const client = new RelaycastMessagingClient({ relaycast: workspace });

    const nodes = await client.nodes.list({ capability: 'spawn:codex', name: 'builder' });

    expect(workspace.nodes.list).toHaveBeenCalledWith({ capability: 'spawn:codex', name: 'builder' });
    expect(nodes[0]).toMatchObject({
      id: 'node_1',
      nodeId: 'node_1',
      name: 'builder-1',
      status: 'online',
      live: true,
      capabilities: [{ name: 'spawn:codex', kind: 'spawn', metadata: { cli: 'codex' } }],
      maxAgents: 4,
      activeAgents: 1,
      handlersLive: true,
      load: 0.25,
      lastHeartbeatAt: '2026-06-16T12:00:00.000Z',
      createdAt: '2026-06-16T11:00:00.000Z',
      tags: ['local'],
      version: 'relay-broker/test',
    });
    expect(nodes[1]).toMatchObject({
      id: 'node-2',
      name: 'builder-2',
      status: 'offline',
      live: false,
      handlersLive: false,
      maxAgents: 4,
      load: 0,
      lastHeartbeatAt: '2026-06-16T09:55:00.000Z',
      createdAt: '2026-06-16T08:00:00.000Z',
    });
    expect(nodes[1].activeAgents).toBeUndefined();
    expect(nodes[2]).toMatchObject({
      name: 'builder-3',
      status: 'unknown',
      capabilities: [],
    });
    expect(nodes[2].live).toBeUndefined();

    // Nodes advertise serviceable repos as `repo:<key>` tags; placement's repo
    // filter reads them through repoKeys when no dedicated field is present.
    expect(
      toRelayNode({
        name: 'builder-4',
        status: 'online',
        tags: ['factory', 'repo:AgentWorkforce/factory', 'repo:relay'],
      }).repoKeys
    ).toEqual(['AgentWorkforce/factory', 'relay']);
    expect(
      toRelayNode({
        name: 'builder-5',
        status: 'online',
        repo_keys: ['explicit'],
        tags: ['repo:ignored-when-explicit'],
      }).repoKeys
    ).toEqual(['explicit']);
    expect(toRelayNode({ name: 'builder-6', tags: ['factory'] }).repoKeys).toBeUndefined();
    expect(toRelayNode({ name: 'builder-unbounded', max_agents: 0, load: null }).load).toBeUndefined();

    const offlineNode = await client.nodes.get('builder-2');
    expect(offlineNode).toMatchObject({
      name: 'builder-2',
      status: 'offline',
      live: false,
      load: 0,
    });
    expect(offlineNode.activeAgents).toBeUndefined();
  });

  it('keeps DM classification on generic recipient readback from a backing channel', async () => {
    const workspace = createWorkspace();
    const client = new RelaycastMessagingClient({ relaycast: workspace });

    const dm = {
      id: 'dm-sent-1',
      agent_id: 'agent-1',
      agent_name: 'WorkerA',
      text: 'private follow-up',
      channel_id: 'dmch_private_123',
      attachments: [],
    };
    vi.mocked(workspace.messages.get).mockResolvedValueOnce(dm);
    const readback = await client.messages.get(dm.id);

    expect(workspace.messages.get).toHaveBeenCalledWith(dm.id);
    expect(readback).toMatchObject({
      id: dm.id,
      kind: 'dm',
      text: dm.text,
      from: { id: dm.agent_id, name: dm.agent_name },
      channel: { id: dm.channel_id },
    });
    expect(readback.conversationId).toBeUndefined();

    // A real channel ID must never be inferred to be a DM.
    vi.mocked(workspace.messages.get).mockResolvedValueOnce({
      ...dm,
      id: 'message-channel-1',
      channel_id: 'ch_general_123',
    });
    const channel = await client.messages.get('message-channel-1');
    expect(channel).toMatchObject({
      id: 'message-channel-1',
      kind: 'channel',
      channel: { id: 'ch_general_123' },
    });
  });

  it('keeps explicit channel context and thread-reply precedence for DM backing IDs', async () => {
    const { normalizeMessage } = await import('../messaging/index.js');
    const wire = { id: 'm-2', channel_id: 'dmch_private_123', text: 'response' };

    expect(normalizeMessage(wire, { kind: 'channel' }).kind).toBe('channel');
    expect(normalizeMessage({ ...wire, parent_id: 'm-1' }).kind).toBe('thread_reply');
    expect(normalizeMessage({ ...wire, conversation_id: 'dm-1' }).kind).toBe('dm');
    expect(normalizeMessage({ id: 'no-context', text: 'unknown' }).kind).toBe('unknown');
  });

  it('delegates write operations through an agent client and normalizes responses', async () => {
    const workspace = createWorkspace();
    const { client: agentClient } = createAgentClient();
    const client = new RelaycastMessagingClient({
      relaycast: workspace,
      agentClient,
      sessionRef: 'session-replay-1',
    });

    const sent = await client.messages.send({
      channel: '#general',
      text: 'sent',
      attachments: [{ type: 'link', url: 'https://example.com/repro', label: 'repro' }],
      mode: 'steer',
      idempotencyKey: 'idem-1',
      metadata: { work_unit_id: 'relay#1522' },
    });
    expect(agentClient.send).toHaveBeenCalledWith('#general', 'sent', {
      attachments: ['{"type":"link","url":"https://example.com/repro","label":"repro"}'],
      data: { work_unit_id: 'relay#1522', session_ref: 'session-replay-1' },
      mode: 'steer',
      idempotencyKey: 'idem-1',
    });
    expect(sent).toMatchObject({ id: 'm-send', kind: 'channel', channel: { name: 'general' } });

    const direct = await client.messages.direct({ to: 'Lead', text: 'direct' });
    expect(agentClient.dm).toHaveBeenCalledWith('Lead', 'direct', {
      data: { session_ref: 'session-replay-1' },
    });
    expect(direct).toMatchObject({
      id: 'dm-send',
      kind: 'dm',
      conversationId: 'dm-1',
      createdAt: '2026-05-27T11:20:00.000Z',
    });

    const groupDirect = await client.messages.groupDirect({
      participants: ['Lead', 'WorkerB'],
      name: 'team',
      text: 'group direct',
    });
    expect(agentClient.dms.createGroup).toHaveBeenCalledWith(
      { participants: ['Lead', 'WorkerB'], name: 'team' },
      {}
    );
    expect(agentClient.dms.sendMessage).toHaveBeenCalledWith('gdm-1', 'group direct', {
      data: { session_ref: 'session-replay-1' },
    });
    expect(groupDirect).toMatchObject({ id: 'gdm-send', kind: 'group_dm', conversationId: 'gdm-1' });

    await client.messages.reply({ messageId: 'm-1', text: 'thread reply' });
    expect(agentClient.reply).toHaveBeenCalledWith('m-1', 'thread reply', {
      data: { session_ref: 'session-replay-1' },
    });
  });

  it('normalizes threads and inbox payloads', async () => {
    const workspace = createWorkspace();
    const { client: agentClient } = createAgentClient();
    const client = new RelaycastMessagingClient({ relaycast: workspace, agentClient });

    const thread = await client.threads.get('m-1');
    expect(thread).toEqual(normalizeThread(await workspace.messages.thread()));
    expect(thread.replies[0]).toMatchObject({
      id: 'm-2',
      kind: 'thread_reply',
      threadId: 'm-1',
      parentId: 'm-1',
    });

    const inbox = await client.inbox.get({ limit: 10 });
    expect(agentClient.inbox).toHaveBeenCalledWith({ limit: 10 });
    expect(inbox).toEqual(normalizeInbox(await agentClient.inbox()));
    expect(inbox).toMatchObject({
      unreadChannels: [{ channelName: 'general', unreadCount: 3 }],
      mentions: [{ id: 'm-mention', channel: { name: 'general' } }],
      unreadDms: [{ conversationId: 'dm-1', from: 'Lead', lastMessage: { id: 'dm-last' } }],
      recentReactions: [{ messageId: 'm-1', channelName: 'general', emoji: 'eyes' }],
    });
  });

  it('normalizes Relaycast WebSocket events behind typed messaging events', async () => {
    const workspace = createWorkspace();
    const { client: agentClient, anyHandlers } = createAgentClient();
    const client = new RelaycastMessagingClient({ relaycast: workspace, agentClient });
    const messageEvents: RelayMessagingEvent[] = [];
    const allEvents: RelayMessagingEvent[] = [];

    client.events.on('messageCreated', (event) => messageEvents.push(event));
    client.events.on('any', (event) => allEvents.push(event));

    client.events.connect();
    expect(agentClient.connect).toHaveBeenCalled();
    expect(agentClient.on.any).toHaveBeenCalled();

    for (const handler of anyHandlers) {
      handler({
        type: 'message.created',
        channel: '#general',
        message: {
          id: 'm-event',
          agent_id: 'agent-1',
          agent_name: 'WorkerA',
          text: 'event',
          attachments: [],
        },
      });
      handler({ type: 'member.channel_muted', channel: '#general', agent_name: 'WorkerA' });
    }

    expect(messageEvents).toEqual([
      normalizeMessagingEvent({
        type: 'message.created',
        channel: '#general',
        message: {
          id: 'm-event',
          agent_id: 'agent-1',
          agent_name: 'WorkerA',
          text: 'event',
          attachments: [],
        },
      }),
    ]);
    expect(allEvents.map((event) => event.type)).toEqual(['messageCreated', 'channelMuted']);

    client.events.subscribe(['#general']);
    client.events.unsubscribe(['#general']);
    expect(agentClient.subscribe).toHaveBeenCalledWith(['general']);
    expect(agentClient.unsubscribe).toHaveBeenCalledWith(['general']);

    await client.events.disconnect();
    expect(agentClient.disconnect).toHaveBeenCalled();
  });

  it('does not let an own __proto__ payload key leak inherited event fields', () => {
    // JSON.parse produces an own (not prototype) `__proto__` key; without a
    // null-prototype wire object it would hijack the output prototype and let
    // an inherited `type: "open"` classify the event as `connected`.
    const payload = JSON.parse('{"__proto__": {"type": "open"}}') as unknown;

    const event = normalizeMessagingEvent(payload);

    // The inherited `type` must not be observed: the event stays `unknown`
    // with no `sourceType` rather than classifying as `connected`.
    expect(event).toEqual({ type: 'unknown', raw: payload });
  });

  it('surfaces unsupported durable delivery capabilities as explicit stubs', async () => {
    const client = new RelaycastMessagingClient({ relaycast: createWorkspace() });

    expect(client.capabilities).toEqual({
      serverDeliveryState: false,
      durableDelivery: false,
      durableAck: false,
      durableFail: false,
      durableDefer: false,
    });
    await expect(client.deliveries.ack('m-1')).resolves.toMatchObject({
      supported: false,
      action: 'ack',
      messageId: 'm-1',
    });
    await expect(client.inbox.list()).resolves.toEqual({ items: [] });
  });
});

function makeDeliveryRow(overrides: Record<string, unknown> = {}) {
  return {
    id: 'del_1',
    messageId: 'm-100',
    channelId: 'ch-1',
    agentId: 'agent-1',
    status: 'accepted',
    mode: 'wait',
    reason: 'dm',
    priority: 'normal',
    retryable: null,
    error: null,
    availableAt: null,
    deadline: null,
    createdAt: '2026-06-09T10:00:00.000Z',
    updatedAt: null,
    message: {
      id: 'm-100',
      channelId: 'ch-1',
      agentId: 'agent-9',
      agentName: 'Lead',
      text: 'hello worker',
      threadId: null,
      createdAt: '2026-06-09T10:00:00.000Z',
    },
    ...overrides,
  };
}

function createDeliveryAgentClient() {
  const { client, anyHandlers } = createAgentClient();
  const agent = {
    ...client,
    deliveries: vi.fn(async () => [makeDeliveryRow()]),
    ackDelivery: vi.fn(async (id: string) => makeDeliveryRow({ id, status: 'delivered' })),
    failDelivery: vi.fn(async (id: string, options?: { error?: string; retryable?: boolean }) =>
      makeDeliveryRow({
        id,
        status: 'failed',
        error: options?.error ?? null,
        retryable: options?.retryable ?? null,
      })
    ),
    deferDelivery: vi.fn(async (id: string, options: { availableAt: string; reason?: string }) =>
      makeDeliveryRow({
        id,
        status: 'deferred',
        availableAt: options.availableAt,
        reason: options.reason ?? null,
      })
    ),
  };
  return { agent, anyHandlers };
}

describe('RelaycastMessagingClient durable deliveries', () => {
  it('reports durable delivery capabilities when the agent client exposes the ledger', () => {
    const { agent } = createDeliveryAgentClient();
    const client = new RelaycastMessagingClient({ relaycast: createWorkspace(), agentClient: agent });

    expect(client.capabilities).toEqual({
      serverDeliveryState: true,
      durableDelivery: true,
      durableAck: true,
      durableFail: true,
      durableDefer: true,
    });
  });

  it('inbox.list maps delivery ledger rows onto inbox items', async () => {
    const { agent } = createDeliveryAgentClient();
    agent.deliveries.mockResolvedValueOnce([
      makeDeliveryRow(),
      makeDeliveryRow({
        id: 'del_2',
        messageId: 'm-200',
        status: 'deferred',
        availableAt: '2026-06-09T11:00:00.000Z',
        reason: 'busy',
        message: null,
      }),
    ]);
    const client = new RelaycastMessagingClient({ relaycast: createWorkspace(), agentClient: agent });

    const result = await client.inbox.list({ agentName: 'WorkerA', limit: 25 });

    expect(agent.deliveries).toHaveBeenCalledWith({ limit: 25 });
    expect(result.nextCursor).toBeUndefined();
    expect(result.items).toHaveLength(2);
    expect(result.items[0]).toMatchObject({
      id: 'del_1',
      state: 'queued',
      attempts: 0,
      recipient: { name: 'WorkerA', id: 'agent-1' },
      message: {
        id: 'm-100',
        text: 'hello worker',
        from: { id: 'agent-9', name: 'Lead' },
      },
      metadata: { mode: 'wait', reason: 'dm', priority: 'normal' },
    });
    expect(result.items[0].availableAt).toBeUndefined();
    // A deferred row without an embedded message still yields a usable item.
    expect(result.items[1]).toMatchObject({
      id: 'del_2',
      state: 'deferred',
      availableAt: '2026-06-09T11:00:00.000Z',
      message: { id: 'm-200' },
      metadata: { reason: 'busy' },
    });
  });

  it('passes ack/fail/defer transitions through to the delivery ledger', async () => {
    const { agent } = createDeliveryAgentClient();
    const client = new RelaycastMessagingClient({ relaycast: createWorkspace(), agentClient: agent });

    await expect(client.inbox.ack({ inboxItemId: 'del_1' })).resolves.toEqual({
      supported: true,
      action: 'ack',
      deliveryId: 'del_1',
      messageId: 'm-100',
      state: 'delivered',
    });
    expect(agent.ackDelivery).toHaveBeenCalledWith('del_1');

    await expect(
      client.inbox.fail({ inboxItemId: 'del_1', error: 'boom', retry: true })
    ).resolves.toMatchObject({ supported: true, action: 'fail', state: 'failed' });
    expect(agent.failDelivery).toHaveBeenCalledWith('del_1', { error: 'boom', retryable: true });

    await expect(
      client.inbox.defer({ inboxItemId: 'del_1', availableAt: '2026-06-09T12:00:00.000Z', reason: 'busy' })
    ).resolves.toMatchObject({
      supported: true,
      action: 'defer',
      state: 'deferred',
      deferUntil: '2026-06-09T12:00:00.000Z',
    });
    expect(agent.deferDelivery).toHaveBeenCalledWith('del_1', {
      availableAt: '2026-06-09T12:00:00.000Z',
      reason: 'busy',
    });

    await expect(client.deliveries.ack('del_1')).resolves.toMatchObject({
      supported: true,
      action: 'ack',
      deliveryId: 'del_1',
    });
    await expect(client.deliveries.fail('del_1', 'broke')).resolves.toMatchObject({
      supported: true,
      action: 'fail',
    });
    expect(agent.failDelivery).toHaveBeenLastCalledWith('del_1', { error: 'broke' });
    await expect(client.deliveries.defer('del_1', '2026-06-09T13:00:00.000Z')).resolves.toMatchObject({
      supported: true,
      action: 'defer',
      deferUntil: '2026-06-09T13:00:00.000Z',
    });
    expect(agent.deferDelivery).toHaveBeenLastCalledWith('del_1', {
      availableAt: '2026-06-09T13:00:00.000Z',
    });

    // The ledger has no read state; markRead stays an explicit stub.
    await expect(client.inbox.markRead({ inboxItemId: 'del_1' })).resolves.toMatchObject({
      supported: false,
    });
  });

  it('propagates delivery transition errors from the underlying client', async () => {
    const { agent } = createDeliveryAgentClient();
    agent.ackDelivery.mockRejectedValueOnce(new Error('delivery not found'));
    const client = new RelaycastMessagingClient({ relaycast: createWorkspace(), agentClient: agent });

    await expect(client.inbox.ack({ inboxItemId: 'del_missing' })).rejects.toThrow('delivery not found');
  });

  it('inbox.subscribe seeds from the queue, pushes delivery.accepted events, and dedupes', async () => {
    const { agent, anyHandlers } = createDeliveryAgentClient();
    agent.deliveries
      .mockResolvedValueOnce([makeDeliveryRow()])
      .mockResolvedValue([
        makeDeliveryRow(),
        makeDeliveryRow({ id: 'del_2', messageId: 'm-200', message: null }),
      ]);
    const client = new RelaycastMessagingClient({ relaycast: createWorkspace(), agentClient: agent });

    const iterator = client.inbox.subscribe({ agentName: 'WorkerA' })[Symbol.asyncIterator]();

    const first = await iterator.next();
    expect(first.done).toBe(false);
    expect(first.value).toMatchObject({ id: 'del_1', recipient: { name: 'WorkerA' } });
    expect(agent.connect).toHaveBeenCalled();

    for (const handler of anyHandlers) {
      // Duplicate of the seeded item: skipped before any re-listing.
      handler({ type: 'delivery.accepted', deliveryId: 'del_1', messageId: 'm-100' });
      handler({ type: 'delivery.accepted', deliveryId: 'del_2', messageId: 'm-200' });
      // Repeat announcement of the same delivery: deduped.
      handler({ type: 'delivery.accepted', deliveryId: 'del_2', messageId: 'm-200' });
    }

    const second = await iterator.next();
    expect(second.done).toBe(false);
    expect(second.value).toMatchObject({ id: 'del_2', state: 'queued' });
    // One seed list plus exactly one re-list for the new delivery id.
    expect(agent.deliveries).toHaveBeenCalledTimes(2);

    await iterator.return?.(undefined);
  });

  it('inbox.subscribe ends when the abort signal fires', async () => {
    const { agent } = createDeliveryAgentClient();
    agent.deliveries.mockResolvedValue([]);
    const client = new RelaycastMessagingClient({ relaycast: createWorkspace(), agentClient: agent });
    const controller = new AbortController();

    const iterator = client.inbox.subscribe({ signal: controller.signal })[Symbol.asyncIterator]();
    const pending = iterator.next();
    controller.abort();

    await expect(pending).resolves.toEqual({ done: true, value: undefined });
  });
});

describe('RelaycastMessagingClient workspace stream', () => {
  it('events.connect falls back to the workspace stream when there is no agent client', () => {
    let anyHandler: ((event: unknown) => void) | undefined;
    const workspace = {
      ...createWorkspace(),
      connect: vi.fn(),
      disconnect: vi.fn(),
      on: {
        any: vi.fn((handler: (event: unknown) => void) => {
          anyHandler = handler;
          return () => {};
        }),
      },
    };
    const client = new RelaycastMessagingClient({ relaycast: workspace });

    const received: unknown[] = [];
    client.events.on('messageCreated', (event) => received.push(event));
    client.events.connect();

    expect(workspace.connect).toHaveBeenCalledTimes(1);
    expect(workspace.on.any).toHaveBeenCalledTimes(1);

    anyHandler?.({ type: 'message.created', channel: 'general', message: { id: 'm1', text: 'hi' } });
    expect(received).toHaveLength(1);
    expect((received[0] as { type: string }).type).toBe('messageCreated');
  });

  it('events.connect prefers the agent client when one is present', () => {
    const workspace = { ...createWorkspace(), connect: vi.fn(), on: { any: vi.fn(() => () => {}) } };
    const agentClient = {
      connect: vi.fn(),
      disconnect: vi.fn(async () => {}),
      on: { any: vi.fn(() => () => {}) },
    } as unknown as Parameters<typeof RelaycastMessagingClient>[0]['agentClient'];
    const client = new RelaycastMessagingClient({ relaycast: workspace, agentClient });

    client.events.connect();

    expect((agentClient as unknown as { connect: ReturnType<typeof vi.fn> }).connect).toHaveBeenCalled();
    expect(workspace.connect).not.toHaveBeenCalled();
  });
});
