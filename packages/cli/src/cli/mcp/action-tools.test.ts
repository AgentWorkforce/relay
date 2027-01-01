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

    const { tools } = await client.listTools();
    expect(tools.find((tool) => tool.name === 'save')?.inputSchema.additionalProperties).toEqual({});
  });

  it.each<[string, ActionSchema]>([
    [
      'additionalProperties: false',
      { type: 'object', properties: { team: { type: 'string' } }, additionalProperties: false },
    ],
    ['a plain zod object', z.object({ team: z.string() })],
    ['a strict zod object', z.strictObject({ team: z.string() })],
  ])('drop undeclared properties for an action with %s', async (_name, inputSchema) => {
    const { client, handler } = await connectAction(inputSchema);

    const result = await client.callTool({ name: 'save', arguments: { team: 'core', owner: 'ada' } });

    expect(result.isError).toBeFalsy();
    expect(handler).toHaveBeenCalledExactlyOnceWith({ team: 'core' }, expect.anything());
  });

  it('lists tools when a zod catchall has no JSON Schema form', async () => {
    const isString = z.custom<string>((value) => typeof value === 'string');
    const { client, handler } = await connectAction(z.object({ team: z.string() }).catchall(isString));

    expect((await client.listTools()).tools.map((tool) => tool.name)).toContain('save');

    const args = { team: 'core', owner: 'ada' };
    expect((await client.callTool({ name: 'save', arguments: args })).isError).toBeFalsy();
    expect(handler).toHaveBeenCalledExactlyOnceWith(args, expect.anything());

    const refused = await client.callTool({ name: 'save', arguments: { team: 'core', owner: 1 } });
    expect(refused.isError).toBe(true);
    expect(handler).toHaveBeenCalledOnce();
  });

  it('applies zod transforms once', async () => {
    const { client, handler } = await connectAction(
      z
        .looseObject({ count: z.number() })
        .catchall(z.string().transform(Number))
        .overwrite((value) => ({ ...value, count: value.count + 1 }))
    );

    const result = await client.callTool({ name: 'save', arguments: { count: 1, limit: '5' } });

    expect(result.isError).toBeFalsy();
    expect(handler).toHaveBeenCalledExactlyOnceWith({ count: 2, limit: 5 }, expect.anything());
  });
});
