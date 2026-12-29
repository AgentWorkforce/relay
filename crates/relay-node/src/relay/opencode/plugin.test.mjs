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

async function plugin(t, statuses = {}) {
  const root = fs.mkdtempSync(join(tmpdir(), 'relay-oc-test-'));
  fs.chmodSync(root, 0o700);
  const runtime = join(root, 'opencode');
  const source = fs.readFileSync(new URL('./agent-relay.js', import.meta.url), 'utf8')
    .replaceAll('__RUNTIME__', JSON.stringify(runtime))
    .replaceAll('__VERSION__', '9');
  const file = join(root, 'agent-relay.mjs');
  fs.writeFileSync(file, source);
  // OpenCode 1.x's client, as the V1 hook API hands it over: only what the
  // plugin reads of a session it is told about.
  const client = { _client: { getConfig: () => ({ baseUrl: 'http://opencode.test', fetch: async request => {
    const id = new URL(request.url).pathname.split('/')[2];
    if (id === 'status') return Response.json(statuses);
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

// OpenCode 2.5.1's plugin context, as `setup` receives it: only what the
// plugin reads. Its question tool takes the same input as OpenCode 1's, and
// a tool hook ("execute.before") that throws refuses the tool.
async function pluginV2(t, feed) {
  const root = fs.mkdtempSync(join(tmpdir(), 'relay-oc2-test-'));
  fs.chmodSync(root, 0o700);
  const runtime = join(root, 'opencode');
  const source = fs.readFileSync(new URL('./agent-relay.js', import.meta.url), 'utf8')
    .replaceAll('__RUNTIME__', JSON.stringify(runtime))
    .replaceAll('__VERSION__', '9');
  const file = join(root, 'agent-relay-v2.mjs');
  fs.writeFileSync(file, source);
  const hooks = new Map();
  const disposed = [];
  let created;
  const ready = new Promise(resolve => { created = resolve; });
  const context = {
    location: { directory: root },
    shell: { hook: async () => ({ dispose: async () => {} }) },
    tool: { hook: async (name, fn) => { hooks.set(name, fn); return { dispose: async () => { disposed.push(name); } }; } },
    session: {
      get: async ({ sessionID }) => ({ id: sessionID, title: 'T', location: { directory: root }, time: { created: 1, updated: 1 } }),
      context: async () => [], prompt: async () => ({}),
    },
    event: { subscribe: ({ signal }) => (async function* () {
      yield { type: 'session.created', created: 1, data: { sessionID: SESSION, title: 'T', location: { directory: root } } };
      created();
      if (feed) { yield* feed(signal); return; }
      await new Promise(resolve => signal.addEventListener('abort', resolve));
    })() },
  };
  const dispose = await (await import(file)).default.setup(context);
  t.after(async () => { await dispose?.(); fs.rmSync(root, { recursive: true, force: true }); });
  await ready;
  return { root, hooks, disposed, dispose };
}

const askV2 = (hooks, sessionID = SESSION, tool = 'question') => hooks.get('execute.before')({
  tool, sessionID, id: captured.input.callID, messageID: 'msg_1', agent: 'build',
  input: structuredClone(captured.output.args) });

test('OpenCode 2: a question goes to the core through its tool hook, and is refused with its reason', async t => {
  const { root, hooks } = await pluginV2(t);
  assert.equal(typeof hooks.get('execute.before'), 'function', 'the tool hook is registered');
  const seen = await core(t, root, 'relay-socket', escalated);
  await assert.rejects(askV2(hooks), { message: 'Sent to @triage as q1.' });
  assert.equal(seen.length, 1);
  assert.equal(seen[0].session_id, SESSION);
  assert.equal(seen[0].tool_name, 'question');
  assert.deepEqual(seen[0].tool_input, captured.output.args);
  assert.equal(seen[0].cwd, root);
});

test('OpenCode 2: anything else opens its own form, and the hook is disposed with the plugin', async t => {
  const { root, hooks, disposed, dispose } = await pluginV2(t);
  await askV2(hooks);
  const seen = await core(t, root, 'relay-socket', reply(200, { escalated: false }));
  await askV2(hooks);
  await askV2(hooks, SESSION, 'bash');
  await askV2(hooks, 'ses_notheld00000000');
  assert.equal(seen.length, 1);
  await dispose();
  assert.deepEqual(disposed, ['execute.before']);
});

test('observed status is held-session scoped and does not synthesize idle', async t => {
  const statuses = { ses_other: { type: 'busy' } };
  const { root } = await plugin(t, statuses);
  const get = async path => {
    const response = await fetch('http://localhost/session/' + path,
      { unix: join(root, 'opencode', process.pid + '.sock') });
    assert.equal(response.status, 200);
    return response.json();
  };
  assert.deepEqual(await get('observed-status'), {});
  assert.deepEqual(await get('status'), { [SESSION]: { type: 'idle' } });
  statuses[SESSION] = { type: 'retry', message: 'private' };
  const before = Date.now();
  const rows = await get('observed-status');
  assert.deepEqual(Object.keys(rows), [SESSION]);
  assert.equal(rows[SESSION].type, 'retry');
  assert.ok(rows[SESSION].observedAtMs >= before);
  assert.equal(rows[SESSION].message, undefined);
});

test('V2 event status retains its source time and clears on deletion', async t => {
  const created = Date.now() - 42000;
  const data = { sessionID: SESSION };
  let next;
  const { root } = await pluginV2(t, async function* (signal) {
    yield { type: 'session.execution.started', data, created };
    while (!signal.aborted) {
      const event = await new Promise(resolve => {
        next = resolve;
        signal.addEventListener('abort', () => resolve(), { once: true });
      });
      if (!event) return;
      yield event;
    }
  });
  const runtime = join(root, 'opencode');
  const read = async () => {
    for (let i = 0; i < 100 && !next; i++) await new Promise(r => setTimeout(r, 5));
    assert.ok(next);
    return (await fetch('http://localhost/session/observed-status',
      { unix: join(runtime, process.pid + '.sock') })).json();
  };
  const emit = event => { const send = next; next = undefined; send(event); };
  assert.deepEqual(await read(), { [SESSION]: { type: 'busy', observedAtMs: created } });
  assert.deepEqual(await read(), { [SESSION]: { type: 'busy', observedAtMs: created } });
  emit({ type: 'session.execution.succeeded', data, created: created + 1 });
  assert.deepEqual(await read(), { [SESSION]: { type: 'idle', observedAtMs: created + 1 } });
  emit({ type: 'session.deleted', data, created: created + 2 });
  assert.deepEqual(await read(), {});
});
