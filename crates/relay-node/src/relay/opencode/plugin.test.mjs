// The OpenCode plugin's question handover, under Bun as OpenCode runs it:
//   bun test src/relay/opencode/plugin.test.mjs
// Fake cores listen on Unix sockets named by the build pointers beside the
// plugin's runtime, as Agent Relay's cores do.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const captured = JSON.parse(fs.readFileSync(new URL(
  '../fixtures/questions/opencode-1.18.31-tool-execute-before-question.json', import.meta.url), 'utf8'));
const SESSION = captured.input.sessionID;

async function plugin(t) {
  const root = fs.mkdtempSync(join(tmpdir(), 'relay-oc-test-'));
  fs.chmodSync(root, 0o700);
  const runtime = join(root, 'opencode');
  const source = fs.readFileSync(new URL('./agent-relay.js', import.meta.url), 'utf8')
    .replaceAll('__RUNTIME__', JSON.stringify(runtime))
    .replaceAll('__VERSION__', '8');
  const file = join(root, 'agent-relay.mjs');
  fs.writeFileSync(file, source);
  // OpenCode 1.x's client, as the V1 hook API hands it over: only what the
  // plugin reads of a session it is told about.
  const client = { _client: { getConfig: () => ({ baseUrl: 'http://opencode.test', fetch: async request => {
    const id = new URL(request.url).pathname.split('/')[2];
    return new Response(JSON.stringify({ id, title: 'T', directory: root, time: { updated: 1 } }),
      { headers: { 'content-type': 'application/json' } });
  } }) } };
  const hooks = await (await import(file)).default.server({ client, directory: root });
  t.after(async () => { await hooks.dispose?.(); fs.rmSync(root, { recursive: true, force: true }); });
  await hooks.event({ event: { type: 'session.created',
    properties: { info: { id: SESSION, title: 'T', directory: root, time: { updated: 1 } } } } });
  return { root, hooks };
}

async function core(t, root, name, answer) {
  const socket = join(root, `${name}.sock`);
  const seen = [];
  const server = createServer((req, res) => {
    const chunks = [];
    req.on('data', chunk => chunks.push(chunk));
    req.on('end', () => { seen.push(JSON.parse(Buffer.concat(chunks).toString('utf8'))); answer(res); });
  });
  await new Promise(resolve => server.listen(socket, resolve));
  t.after(() => server.close());
  fs.writeFileSync(join(root, name), `${socket}\n`);
  return seen;
}

const reply = (status, data) => res => {
  res.writeHead(status, { 'content-type': 'application/json' });
  res.end(JSON.stringify(status === 200 ? { ok: true, data } : { ok: false, error: { code: 'question_session_unknown' } }));
};
const escalated = reply(200, { escalated: true, ref: 'q1', inbox: 'triage', reason: 'Sent to @triage as q1.' });

const ask = (hooks, sessionID = SESSION, tool = 'question') =>
  hooks['tool.execute.before']({ tool, sessionID, callID: captured.input.callID },
    structuredClone(captured.output));

test('a question in a session the plugin holds goes to the core that has it, and is refused with its reason', async t => {
  const { root, hooks } = await plugin(t);
  const first = await core(t, root, 'relay-socket', reply(404));
  const second = await core(t, root, 'relay-socket.dev', escalated);
  await assert.rejects(ask(hooks), { message: 'Sent to @triage as q1.' });
  assert.equal(first.length, 1, 'a core without the session passes it on');
  assert.equal(second.length, 1, 'one question sent');
  assert.equal(second[0].session_id, SESSION);
  assert.equal(second[0].tool_name, 'question');
  assert.deepEqual(second[0].tool_input, captured.output.args);
  assert.ok(second[0].budget_ms > 0 && second[0].budget_ms <= 23000);
});

test('anything else lets OpenCode ask in its own dialog', async t => {
  const { root, hooks } = await plugin(t);
  // No core at all.
  await ask(hooks);
  const seen = await core(t, root, 'relay-socket', reply(200, { escalated: false }));
  // Not escalated, another tool, a session this process does not hold.
  await ask(hooks);
  await ask(hooks, SESSION, 'bash');
  await ask(hooks, 'ses_notheld00000000');
  assert.equal(seen.length, 1);
});

test('a core that took the request ends it, whatever it answered', async t => {
  const { root, hooks } = await plugin(t);
  const first = await core(t, root, 'relay-socket', reply(500));
  const second = await core(t, root, 'relay-socket.dev', escalated);
  await ask(hooks);
  assert.equal(first.length, 1);
  assert.equal(second.length, 0, 'the next core is never asked');
});
