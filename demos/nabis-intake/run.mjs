import assert from 'node:assert/strict';
import { fork } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { AgentRelay } from '@agent-relay/sdk';
import { serve } from '@hono/node-server';
import { createEngine } from '@relaycast/engine';
import { createNodeRuntime } from '@relaycast/engine/adapters/node';
import { names } from './agent.mjs';
import { channel, fixture, routeSlackEvent, routeSlackRecord, slackRecordTimestamp } from './intake.mjs';

async function slackInput(args) {
  if (args.length === 0) return routeSlackEvent(await fixture('slack-event'), 'CDEMOONLY', 'fixture_replay');
  if (args.length === 3 && args[0] === '--slack-record') {
    const [, allowedChannel, path] = args;
    slackRecordTimestamp(path, allowedChannel);
    let input = '';
    for await (const chunk of process.stdin.setEncoding('utf8')) {
      input += chunk;
      if (input.length > 64 * 1024) throw new Error('Slack record exceeds the demo input limit');
    }
    return routeSlackRecord(JSON.parse(input), allowedChannel, path);
  }
  throw new Error('Usage: node run.mjs [--slack-record APPROVED_CHANNEL_ID RELAYFILE_PATH < message.json]');
}

function startAgent(children, role, bootstrap) {
  const child = fork(fileURLToPath(new URL('./agent.mjs', import.meta.url)), [], { env: {} });
  children.push(child);
  let ready;
  let failStartup;
  const startup = new Promise((resolve, reject) => {
    ready = resolve;
    failStartup = reject;
  });
  const done = new Promise((resolve, reject) => {
    child.on('message', (message) => {
      if (message.ready) ready();
      if (message.result) resolve(message.result);
      if (message.error) reject(new Error(`${names[role]}: ${message.error}`));
    });
    child.once('error', reject);
    child.once('exit', (code, signal) => {
      reject(new Error(`${names[role]} exited before reporting a result (${code ?? signal})`));
    });
  });
  done.catch(failStartup);
  child.send({ ...bootstrap, role });
  return { child, startup, done };
}

async function demo(event) {
  const scratch = await mkdtemp(join(tmpdir(), 'relay-uc2-'));
  const children = [];
  let runtime;
  let server;
  const timeout = setTimeout(() => {
    for (const child of children) child.kill();
  }, 25_000);
  try {
    runtime = createNodeRuntime({
      dbPath: ':memory:',
      fileDir: scratch,
      baseUrl: 'http://127.0.0.1',
      telemetryDestination: 'none',
      config: { environment: 'uc2-demo' },
    });
    server = serve({ fetch: createEngine(runtime.deps).fetch, hostname: '127.0.0.1', port: 0 });
    await once(server, 'listening');
    const baseUrl = `http://127.0.0.1:${server.address().port}`;
    const relay = await AgentRelay.createWorkspace({ name: 'uc2-synthetic-intake', baseUrl });
    const bootstrap = { baseUrl, workspaceKey: relay.workspaceKey };
    const router = startAgent(children, 'router', { ...bootstrap, event });
    await router.startup;
    const roles = ['researcher', 'crm', 'reviewer', 'presenter', 'teammate'];
    const workers = roles.map((role) => startAgent(children, role, bootstrap));
    await Promise.all(workers.map((worker) => worker.startup));
    router.child.send({ go: true });
    const [routed, researched, drafted, reviewed, presenter, teammate] = await Promise.all([
      router.done,
      ...workers.map((worker) => worker.done),
    ]);

    const handoffs = [
      ['router', 'researcher', routed, researched],
      ['researcher', 'crm', researched, drafted],
      ['crm', 'reviewer', drafted, reviewed],
      ['reviewer', 'router', reviewed, routed],
    ].map(([from, to, sender, recipient]) => {
      assert.ok(sender.sent);
      assert.ok(recipient.receipt.deliveryId);
      assert.equal(sender.sent, recipient.receipt.messageId);
      return { from: names[from], to: names[to], ...recipient.receipt };
    });

    const thread = await relay.threads.get(routed.published);
    const viewers = Object.entries({ presenter, teammate }).map(([role, viewer]) => {
      assert.equal(viewer.observed, routed.published);
      assert.ok(
        thread.replies.some((reply) => reply.messageId === viewer.reply && reply.from.name === names[role])
      );
      return { name: names[role], ...viewer };
    });
    assert.equal(routed.review.status, 'draft_only');
    assert.equal(routed.review.dedupe.existingRecordId, 'mock-crm-042');
    assert.equal(routed.review.findings.phone.status, 'unverifiable');
    assert.ok(!Object.hasOwn(routed.review.fields, 'phone'));

    return {
      mode: 'Synthetic intake demo',
      transport: 'Agent Relay SDK over a local Relaycast engine',
      multiplayer: 'Local stand-in for a cloud workspace',
      event,
      handoffs,
      sharedReview: { channel, messageId: routed.published, viewers },
      review: routed.review,
    };
  } finally {
    clearTimeout(timeout);
    for (const child of children) child.kill();
    if (server?.listening) await new Promise((resolve) => server.close(resolve));
    runtime?.close();
    await rm(scratch, { recursive: true, force: true });
  }
}

try {
  console.log(JSON.stringify(await demo(await slackInput(process.argv.slice(2))), null, 2));
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
}
