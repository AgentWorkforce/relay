import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { InMemoryTransport } from '@modelcontextprotocol/sdk/inMemory.js';
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { ActionRegistry, type ActionSchema } from '@agent-relay/sdk/actions';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { z } from 'zod';

import { registerAgentRelayActionTools } from './action-tools.js';
import type { SessionState } from './types.js';

const clients: Client[] = [];

afterEach(async () => {
  await Promise.all(clients.splice(0).map((client) => client.close()));
});

/** Register one action and return a client that can call its MCP tool, plus the action's handler. */
async function connectAction(inputSchema: ActionSchema) {
  const handler = vi.fn(async () => ({ saved: true }));
  const actions = new ActionRegistry();
  actions.register({ name: 'save', description: 'Save labels', inputSchema, handler });

  const server = new McpServer({ name: 'test', version: '1.0.0' });
  registerAgentRelayActionTools(server, actions, () => ({ agentName: 'lead' }) as SessionState);
  await vi.waitFor(async () => expect(await actions.list({ visibility: 'agent' })).toHaveLength(1));

  const client = new Client({ name: 'test', version: '1.0.0' });
  clients.push(client);
  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  await Promise.all([server.connect(serverTransport), client.connect(clientTransport)]);
  return { client, handler };
}

describe('action tools', () => {
  it.each<[string, ActionSchema]>([
    ['no declared properties', { type: 'object' }],
    ['some declared properties', { type: 'object', properties: { team: { type: 'string' } } }],
    [
      'a schema for other properties',
      {
        type: 'object',
        properties: { team: { type: 'string' } },
        additionalProperties: { type: 'string' },
      },
    ],
    ['a required property it does not describe', { type: 'object', required: ['owner'] }],
    ['a loose zod object', z.looseObject({ team: z.string() })],
  ])('pass undeclared properties to an action with %s', async (_name, inputSchema) => {
    const { client, handler } = await connectAction(inputSchema);
    const args = { team: 'core', owner: 'ada' };

    const result = await client.callTool({ name: 'save', arguments: args });

    expect(result.isError).toBeFalsy();
    expect(handler).toHaveBeenCalledExactlyOnceWith(args, expect.anything());
  });
});
