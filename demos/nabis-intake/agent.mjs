import { AgentRelay } from '@agent-relay/sdk';
import { once } from 'node:events';
import { setTimeout as delay } from 'node:timers/promises';
import { caseId, channel, draftCrm, fixture, research, reviewCrm } from './intake.mjs';

export const names = {
  router: 'uc2-slack-router',
  researcher: 'uc2-researcher',
  crm: 'uc2-crm-drafter',
  reviewer: 'uc2-independent-reviewer',
  presenter: 'uc2-presenter',
  teammate: 'uc2-teammate',
};

async function eventually(description, read) {
  const expires = Date.now() + 12_000;
  while (Date.now() < expires) {
    const value = await read();
    if (value) return value;
    await delay(80);
  }
  throw new Error(`Timed out waiting for ${description}`);
}

async function send(agent, to, stage, payload) {
  const message = await agent.sendMessage({
    to: `@${names[to]}`,
    text: JSON.stringify({ caseId, stage, payload }),
    idempotencyKey: `${caseId}-${stage}`,
  });
  return message.messageId;
}

async function receive(agent, from, stage) {
  const item = await eventually(`${names[from]} → ${agent.name} (${stage})`, async () => {
    const inbox = await agent.inbox.list();
    return inbox.items.find((entry) => entry.message.from.name === names[from]);
  });
  const { caseId: receivedCase, stage: receivedStage, payload } = JSON.parse(item.message.text);
  if (receivedCase !== caseId || receivedStage !== stage) {
    throw new Error(`Unexpected message from ${names[from]} for ${agent.name}`);
  }
  const receipt = await agent.inbox.ack({ inboxItemId: item.id });
  if (!receipt.supported || receipt.state !== 'read') {
    throw new Error(`Relay did not acknowledge receipt of ${stage}`);
  }
  return {
    payload,
    receipt: { messageId: item.message.messageId, deliveryId: item.id, state: receipt.state },
  };
}

async function route(agent, event) {
  const sent = await send(agent, 'researcher', 'research_requested', event);
  const { payload: review, receipt } = await receive(agent, 'reviewer', 'review_completed');
  const note = await agent.sendMessage({
    to: `#${channel}`,
    text: JSON.stringify({ caseId, stage: 'review_published', event, review }),
  });
  return { sent, receipt, published: note.messageId, review };
}

async function makeResearchPacket(agent) {
  const { payload, receipt } = await receive(agent, 'router', 'research_requested');
  const sourceFixture = await fixture('sources');
  if (payload.caseId !== sourceFixture.caseId) throw new Error('Research fixture does not match the case');
  const sent = await send(agent, 'crm', 'research_completed', research(sourceFixture.sources));
  return { sent, receipt };
}

async function makeDraft(agent) {
  const { payload, receipt } = await receive(agent, 'researcher', 'research_completed');
  const { contacts } = await fixture('crm');
  const sent = await send(agent, 'reviewer', 'crm_draft_completed', draftCrm(payload, contacts));
  return { sent, receipt };
}

async function reviewDraft(agent) {
  const { payload, receipt } = await receive(agent, 'crm', 'crm_draft_completed');
  const [{ sources }, { contacts }] = await Promise.all([fixture('sources'), fixture('crm')]);
  const sent = await send(agent, 'router', 'review_completed', reviewCrm(payload, sources, contacts));
  return { sent, receipt };
}

async function observe(agent, role) {
  const post = await eventually('the shared review post', async () => {
    const messages = await agent.messages.list(channel);
    return messages.find(
      (message) => message.from.name === names.router && JSON.parse(message.text).stage === 'review_published'
    );
  });
  const { review } = JSON.parse(post.text);
  const text =
    role === 'presenter'
      ? `I see ${review.dedupe.action} for ${review.dedupe.existingRecordId}.`
      : `I see the same draft. Phone review: ${review.findings.phone.status}.`;
  const reply = await agent.reply({ messageId: post.messageId, text });
  return { observed: post.messageId, reply: reply.messageId };
}

const tasks = { router: route, researcher: makeResearchPacket, crm: makeDraft, reviewer: reviewDraft };

async function run({ role, baseUrl, workspaceKey, event }) {
  const relay = new AgentRelay({ baseUrl, workspaceKey });
  const agent = await relay.workspace.register({ name: names[role], type: 'agent' });
  if (role === 'router') {
    await agent.channels.create({ name: channel, topic: 'Local multiplayer stand-in • synthetic only' });
  }
  if (['router', 'presenter', 'teammate'].includes(role)) await agent.channels.join(channel);
  const start = role === 'router' && once(process, 'message');
  process.send({ ready: true });
  if (start) await start;
  return tasks[role] ? await tasks[role](agent, event) : await observe(agent, role);
}

if (process.send) {
  process.once('message', async (input) => {
    try {
      const result = await run(input);
      process.send({ result });
    } catch (error) {
      process.send({ error: error.message });
    } finally {
      process.disconnect();
    }
  });
}
