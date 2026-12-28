import { test } from 'node:test';
import assert from 'node:assert/strict';
import * as fs from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createHash } from 'node:crypto';

const id = '12345678-1234-4234-8234-123456789abc';
const hash = text => createHash('sha256').update(text).digest('hex');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

async function fixture(t, { autoJoin = false, harness = 'pi', questionLimitMs, loaded = [] } = {}) {
  const root = fs.mkdtempSync(join(tmpdir(), 'relay-pi-test-'));
  const runtime = join(root, 'runtime');
  const source = fs.readFileSync(new URL('./agent-relay.mjs', import.meta.url), 'utf8')
    .replace('__RUNTIME__', JSON.stringify(runtime))
    .replace('__HARNESS__', JSON.stringify(harness))
    .replace('const QUESTION_LIMIT_MS = 23000;',
      `const QUESTION_LIMIT_MS = ${questionLimitMs ?? 23000};`);
  const path = join(root, 'extension.mjs');
  fs.writeFileSync(path, source);
  if (autoJoin) fs.writeFileSync(join(root, 'pi-auto-join'), 'on\n');
  const notices = [];
  const handlers = new Map();
  const branch = [];
  const sent = [];
  let idle = true;
  let sessionId = id;
  const ctx = { hasUI: true, cwd: root, ui: { notify: text => notices.push(text) }, isIdle: () => idle,
    sessionManager: { getSessionFile: () => join(root, 'session.jsonl'),
      getSessionId: () => sessionId, getBranch: () => branch } };
  let title = 'Old title';
  const registered = [];
  const pi = { getSessionName: () => title, setSessionName: value => { title = value; }, on: (name, fn) => handlers.set(name, fn), sendUserMessage: (text, options) => {
    sent.push({ text, options }); idle = false;
  }, getAllTools: () => [...loaded, ...registered.map(tool => tool.name)].map(name => ({ name })),
  registerTool: tool => registered.push(tool) };
  (await import(path)).default(pi);
  t.after(() => { handlers.get('session_shutdown')(); fs.rmSync(root, { recursive: true, force: true }); });
  handlers.get('session_start')({}, ctx);
  const dir = join(runtime, fs.readdirSync(runtime)[0]);
  const file = join(dir, `${hash('m-1')}.json`);
  function enqueue(messageId = 'm-1', sequence, version = 1, text = '[via Agent Relay · ref test]\nHello') {
    const path = join(dir, `${hash(messageId)}.json`);
    fs.writeFileSync(path, JSON.stringify({ version, sessionId: id, messageId, sequence,
      text, state: 'pending' }), { mode: 0o600 });
  }
  return { root, dir, file, ctx, branch, sent, handlers, enqueue, pi, runtime, notices, registered,
    switchTo: value => { sessionId = value; },
    setIdle: value => { idle = value; }, record: () => JSON.parse(fs.readFileSync(file)) };
}

test('the banner asks to enable the session unless the core says it joins by itself', async t => {
  const manual = await fixture(t);
  assert.deepEqual(manual.notices,
    ['Agent Relay extension loaded. Enable Receives messages for this session in Agent Relay.']);
  const automatic = await fixture(t, { autoJoin: true });
  assert.deepEqual(automatic.notices,
    ['Agent Relay extension loaded. While the Agent Relay core runs, this session joins Agent Relay on its own and receives messages; if it does not appear there, enable Receives messages for it in Agent Relay.']);
});

test('busy sessions wait; history confirms delivery; final answers exclude tool progress', async t => {
  const f = await fixture(t);
  f.setIdle(false); f.enqueue();
  await sleep(300);
  assert.equal(f.sent.length, 0);
  assert.equal(f.record().state, 'pending');
  f.setIdle(true);
  await sleep(300);
  assert.equal(f.sent.length, 1);
  assert.equal(f.sent[0].options.deliverAs, 'followUp');
  assert.equal(f.record().state, 'claimed');
  f.branch.push({ id: 'user-1', type: 'message', message: { role: 'user', content: f.sent[0].text } });
  f.handlers.get('message_end')();
  assert.equal(f.record().state, 'claimed', 'in-memory history must not acknowledge an unsaved message');
  fs.writeFileSync(join(f.root, 'session.jsonl'), f.branch.map(e => JSON.stringify(e)).join('\n') + '\n');
  f.handlers.get('message_end')();
  assert.equal(f.record().state, 'recorded');
  f.branch.push({ type: 'message', message: { role: 'assistant', stopReason: 'toolUse',
    content: [{ type: 'text', text: 'Checking...' }] } });
  f.setIdle(true); f.handlers.get('agent_end')();
  assert.equal(f.record().answer, undefined);
  f.branch.push({ type: 'message', message: { role: 'assistant', stopReason: 'stop',
    content: [{ type: 'text', text: 'Done.' }] } });
  f.handlers.get('agent_end')();
  assert.equal(f.record().answer, 'Done.');
  await sleep(300);
  assert.equal(f.sent.length, 1);
});

test('an uncertain claim is never sent again, even while idle', async t => {
  const f = await fixture(t); f.enqueue();
  await sleep(300);
  assert.equal(f.sent.length, 1);
  f.setIdle(true);
  await sleep(550);
  assert.equal(f.record().state, 'claimed');
  assert.equal(f.sent.length, 1);
});

test('wrong-session records and symlinks never become prompts', async t => {
  const f = await fixture(t); f.enqueue();
  const record = f.record(); record.sessionId = 'another-session';
  fs.writeFileSync(f.file, JSON.stringify(record));
  await sleep(300);
  assert.equal(f.sent.length, 0);
  fs.renameSync(f.file, join(f.root, 'outside.json'));
  fs.symlinkSync(join(f.root, 'outside.json'), f.file);
  await sleep(300);
  assert.equal(f.sent.length, 0);
});

test('one corrupt record does not prevent a valid delivery', async t => {
  const f = await fixture(t);
  fs.writeFileSync(join(f.dir, `${'0'.repeat(64)}.json`), 'broken', { mode: 0o600 });
  f.enqueue();
  await sleep(300);
  assert.equal(f.sent.length, 1);
  assert.equal(f.record().state, 'claimed');
});

test('reload closes the old runtime and publishes a new binding in the same session', async t => {
  const f = await fixture(t);
  f.enqueue();
  f.handlers.get('session_shutdown')();
  f.handlers.get('session_start')({ reason: 'reload' }, f.ctx);
  await sleep(300);
  assert.equal(f.sent.length, 0);
  assert.equal(fs.readdirSync(join(f.root, 'runtime')).length, 2);
});


test('several messages queued while busy run by persisted arrival sequence, not digest', async t => {
  const f = await fixture(t);
  f.setIdle(false);
  const arrivals = ['m-1', 'm-2', 'm-3'].sort((a, b) => hash(b).localeCompare(hash(a)));
  arrivals.forEach((messageId, index) => f.enqueue(messageId, index + 1));
  await sleep(300);
  assert.equal(f.sent.length, 0);
  for (const messageId of arrivals) {
    f.setIdle(true);
    f.handlers.get('agent_end')();
    assert.ok(f.sent.at(-1).text.includes(hash(messageId)), `expected ${messageId} next`);
  }
  assert.equal(f.sent.length, arrivals.length);
});


test('legacy queue records precede sequenced records and keep file-time order', async t => {
  const f = await fixture(t);
  f.setIdle(false);
  for (const [index, messageId] of ['m-1', 'm-2'].entries()) {
    f.enqueue(messageId);
    fs.utimesSync(join(f.dir, `${hash(messageId)}.json`), 1000 + index, 1000 + index);
  }
  f.enqueue('m-3', 1);
  for (const messageId of ['m-1', 'm-2', 'm-3']) {
    f.setIdle(true); f.handlers.get('agent_end')();
    assert.ok(f.sent.at(-1).text.includes(hash(messageId)), `expected ${messageId} next`);
  }
});

test('invalid sequence values cannot become prompts', async t => {
  const f = await fixture(t);
  for (const sequence of [0, -1, 1.5, Number.MAX_SAFE_INTEGER + 1, '1', null]) {
    f.enqueue('m-1', sequence);
    f.setIdle(true); f.handlers.get('agent_end')();
  }
  assert.equal(f.sent.length, 0);
});


test('title commands use native metadata without sending a prompt, even while busy', async t => {
  const f = await fixture(t);
  f.setIdle(false);
  const requestId = 'a'.repeat(32);
  const path = join(f.dir, `title-${requestId}.json`);
  fs.writeFileSync(path, JSON.stringify({ version: 1, sessionId: id, requestId,
    title: 'A better title', state: 'pending', expiresAt: Date.now() + 4000 }), { mode: 0o600 });
  f.handlers.get('message_end')();
  assert.equal(f.pi.getSessionName(), 'A better title');
  assert.equal(JSON.parse(fs.readFileSync(path)).state, 'done');
  assert.equal(f.sent.length, 0);
  assert.equal(JSON.parse(fs.readFileSync(join(f.dir, 'title-state.json'))).title, 'A better title');
});

test('expired, wrong-session and malformed title commands do not rename', async t => {
  const f = await fixture(t);
  for (const [i, patch] of [{ expiresAt: 1 }, { sessionId: 'other' }, { title: '\n' }].entries()) {
    const requestId = String(i).repeat(32);
    fs.writeFileSync(join(f.dir, `title-${requestId}.json`), JSON.stringify({ version: 1,
      sessionId: id, requestId, title: 'Changed', state: 'pending', expiresAt: Date.now() + 4000, ...patch }), { mode: 0o600 });
  }
  f.handlers.get('message_end')();
  assert.equal(f.pi.getSessionName(), 'Old title');
  assert.equal(f.sent.length, 0);
});


test('a null title command cannot block message delivery', async t => {
  const f = await fixture(t);
  fs.writeFileSync(join(f.dir, `title-${'f'.repeat(32)}.json`), 'null', { mode: 0o600 });
  f.enqueue();
  f.handlers.get('message_end')();
  assert.equal(f.sent.length, 1);
  assert.equal(f.pi.getSessionName(), 'Old title');
});

test('omp starts an idle delivery as a turn instead of queueing a follow-up', async t => {
  const f = await fixture(t, { harness: 'omp' });
  f.enqueue();
  await sleep(300);
  assert.equal(f.sent.length, 1);
  assert.equal(f.sent[0].options, undefined, 'omp only queues an explicit deliverAs, even when idle');
  assert.equal(f.record().state, 'claimed');
});

test('omp titles settle after its asynchronous save, once', async t => {
  const f = await fixture(t, { harness: 'omp' });
  let saves = 0;
  let finish;
  const set = f.pi.setSessionName;
  f.pi.setSessionName = value => { saves++; return new Promise(resolve => { finish = () => { set(value); resolve(); }; }); };
  const requestId = 'b'.repeat(32);
  const path = join(f.dir, `title-${requestId}.json`);
  fs.writeFileSync(path, JSON.stringify({ version: 1, sessionId: id, requestId,
    title: 'Saved later', state: 'pending', expiresAt: Date.now() + 4000 }), { mode: 0o600 });
  f.handlers.get('message_end')();
  f.handlers.get('message_end')();
  assert.equal(saves, 1);
  assert.equal(JSON.parse(fs.readFileSync(path)).state, 'pending');
  finish();
  await sleep(10);
  assert.equal(JSON.parse(fs.readFileSync(path)).state, 'done');
  assert.equal(JSON.parse(fs.readFileSync(path)).title, 'Saved later');
});

test('a switch to another session moves the live registry; a same-session switch keeps it', async t => {
  const f = await fixture(t, { harness: 'omp' });
  const registry = dir => JSON.parse(fs.readFileSync(join(dir, 'session.json')));
  f.handlers.get('session_switch')({}, f.ctx);
  assert.equal(fs.readdirSync(f.runtime).length, 1, 'same session: no new runtime');
  const other = '01a1765c-3483-7639-ac01-aeef6d55e556';
  f.switchTo(other);
  f.handlers.get('session_switch')({}, f.ctx);
  const dirs = fs.readdirSync(f.runtime).map(name => join(f.runtime, name));
  assert.equal(dirs.length, 2);
  assert.deepEqual(dirs.map(registry).map(r => r.sessionId).sort(), [id, other].sort());
  // The old session's inbox is no longer pumped.
  f.enqueue();
  await sleep(300);
  assert.equal(f.sent.length, 0);
});

test('native capability submits a user turn without peer attribution and retains exact answer correlation', async t => {
  const f = await fixture(t);
  assert.equal(JSON.parse(fs.readFileSync(join(f.dir, 'session.json'))).nativeContinuation, 1);
  const ownerText = 'Continue the work I started on desktop.';
  f.enqueue('m-1', 1, 2, ownerText);
  f.handlers.get('agent_end')();
  assert.deepEqual(f.sent, [{ text: `${ownerText}\n\n[Agent Relay delivery ${hash('m-1')}]`,
    options: { deliverAs: 'followUp' } }]);
  assert.ok(!f.sent[0].text.includes('[via Agent Relay'));
  const user = { id: 'native-user-1', type: 'message', message: { role: 'user', content: f.sent[0].text } };
  f.branch.push(user);
  fs.writeFileSync(join(f.root, 'session.jsonl'), JSON.stringify(user) + '\n');
  f.handlers.get('message_end')();
  assert.equal(f.record().state, 'recorded');
  f.branch.push({ type: 'message', message: { role: 'assistant', stopReason: 'stop', content: 'Owner answer' } });
  f.setIdle(true); f.handlers.get('agent_end')();
  assert.equal(f.record().answer, 'Owner answer');
  f.handlers.get('agent_end')();
  assert.equal(f.sent.length, 1, 'an observed native receipt is never submitted twice');
});

test('peer records keep their attribution; unknown native protocol versions stay unsubmitted', async t => {
  const f = await fixture(t);
  f.enqueue('unknown', 1, 3, 'Unsupported native record');
  f.handlers.get('agent_end')();
  assert.equal(f.sent.length, 0);
  f.enqueue('m-1', 2);
  f.handlers.get('agent_end')();
  assert.ok(f.sent[0].text.startsWith('[via Agent Relay · ref test]\nHello'));
});

test('native uncertain submission is not replayed or matched to another delivery, including reload', async t => {
  const f = await fixture(t);
  f.enqueue('m-1', 1, 2, 'Same text');
  f.handlers.get('agent_end')();
  assert.equal(f.record().state, 'claimed');
  f.setIdle(true);
  f.branch.push({ id: 'other', type: 'message', message: { role: 'user',
    content: `Same text\n\n[Agent Relay delivery ${hash('other')}]` } });
  fs.writeFileSync(join(f.root, 'session.jsonl'), f.branch.map(e => JSON.stringify(e)).join('\n') + '\n');
  f.handlers.get('agent_end')();
  assert.equal(f.record().state, 'claimed');
  assert.equal(f.sent.length, 1);
  f.handlers.get('session_start')({ reason: 'reload' }, f.ctx);
  f.handlers.get('agent_end')();
  assert.equal(f.sent.length, 1, 'new runtime never migrates an old uncertain claim');
  assert.equal(f.record().state, 'claimed');
});

// Question escalation: fake cores on unix sockets named by the pointers.
import { createServer } from 'node:http';

const questionEvent = name => JSON.parse(fs.readFileSync(new URL(
  `../fixtures/questions/${name}`, import.meta.url), 'utf8')).event;

async function core(t, root, name, answer) {
  const socket = join(root, `${name}.sock`);
  const seen = [];
  const server = createServer((req, res) => {
    const chunks = [];
    req.on('data', chunk => chunks.push(chunk));
    req.on('end', () => {
      seen.push(JSON.parse(Buffer.concat(chunks).toString('utf8')));
      answer(res);
    });
  });
  await new Promise(resolve => server.listen(socket, resolve));
  t.after(() => server.close());
  fs.writeFileSync(join(root, name), `${socket}\n`);
  return seen;
}

const escalated = res => { res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ ok: true, data: { escalated: true, ref: 'q1', inbox: 'triage', reason: 'Sent to @triage as q1.' } })); };
const unknownSession = res => { res.writeHead(404, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ ok: false, error: { code: 'question_session_unknown' } })); };

test("omp's ask goes to the core that has the session; the first that does not is passed", async t => {
  const f = await fixture(t, { harness: 'omp' });
  const first = await core(t, f.root, 'relay-socket', unknownSession);
  const second = await core(t, f.root, 'relay-socket.dev', escalated);
  const event = questionEvent('omp-18.12.6-tool-call-ask.json');
  const result = await f.handlers.get('tool_call')(event, f.ctx);
  assert.deepEqual(result, { block: true, reason: 'Sent to @triage as q1.' });
  assert.equal(first.length, 1);
  assert.equal(second.length, 1, 'one question sent');
  assert.equal(second[0].tool_name, 'ask');
  // Each core is told the time left of the extension's own bound.
  assert.ok(second[0].budget_ms > 0 && second[0].budget_ms <= 23000, String(second[0].budget_ms));
  assert.ok(second[0].budget_ms <= first[0].budget_ms, 'the second core gets what is left');
  assert.equal(second[0].session_id, id);
  assert.deepEqual(second[0].tool_input, event.input);
});

test("Pi's question tool passes a dead socket and reaches the next core", async t => {
  const f = await fixture(t);
  fs.writeFileSync(join(f.root, 'relay-socket'), `${join(f.root, 'gone.sock')}\n`);
  const second = await core(t, f.root, 'relay-socket.dev', escalated);
  const event = questionEvent('pi-1.2.0-tool-call-question.json');
  assert.deepEqual(await f.handlers.get('tool_call')(event, f.ctx),
    { block: true, reason: 'Sent to @triage as q1.' });
  assert.equal(second.length, 1);
});

test('a core that does not answer in time leaves the question to the session, and no other is asked', async t => {
  const f = await fixture(t, { harness: 'omp', questionLimitMs: 300 });
  const slow = await core(t, f.root, 'relay-socket', () => {});
  const other = await core(t, f.root, 'relay-socket.dev', escalated);
  const started = Date.now();
  const result = await f.handlers.get('tool_call')(questionEvent('omp-18.12.6-tool-call-ask.json'), f.ctx);
  assert.equal(result, undefined, 'the tool runs');
  assert.ok(Date.now() - started < 2000, 'bounded');
  assert.equal(slow.length, 1);
  assert.equal(other.length, 0, 'never a second question after an unknown outcome');
});

test('other tools, no core, and any answer but escalated let the tool run, and nothing throws', async t => {
  const f = await fixture(t, { harness: 'omp' });
  const tool = f.handlers.get('tool_call');
  assert.equal(await tool({ toolName: 'bash', input: { command: 'ls' } }, f.ctx), undefined);
  assert.equal(await tool({ toolName: 'question', input: {} }, f.ctx), undefined, "Pi's tool name in omp");
  assert.equal(await tool(questionEvent('omp-18.12.6-tool-call-ask.json'), f.ctx), undefined, 'no pointer');
  await core(t, f.root, 'relay-socket', res => { res.writeHead(200); res.end('not json'); });
  assert.equal(await tool(questionEvent('omp-18.12.6-tool-call-ask.json'), f.ctx), undefined);
  fs.rmSync(join(f.root, 'relay-socket'));
  await core(t, f.root, 'relay-socket.dev', res => { res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true, data: { escalated: false } })); });
  assert.equal(await tool(questionEvent('omp-18.12.6-tool-call-ask.json'), f.ctx), undefined);
  assert.equal(await tool(null, f.ctx), undefined);
});

test('a core that took the request ends it, whatever it answered: the next core is never asked', async t => {
  for (const data of [{ escalated: false }, { escalated: false, error: 'the question may not have reached @triage' },
    { escalated: false, reason: 'the question was not sent within 20s' }, { escalated: true, reason: '  ' }]) {
    const f = await fixture(t, { harness: 'omp' });
    const first = await core(t, f.root, 'relay-socket', res => {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true, data }));
    });
    const second = await core(t, f.root, 'relay-socket.dev', escalated);
    const result = await f.handlers.get('tool_call')(questionEvent('omp-18.12.6-tool-call-ask.json'), f.ctx);
    assert.equal(result, undefined, JSON.stringify(data));
    assert.equal(first.length, 1);
    assert.equal(second.length, 0, `never sent again: ${JSON.stringify(data)}`);
  }
});

test('a second ask on the same core is written, not refused, even when its answer is slow', async t => {
  const f = await fixture(t, { harness: 'omp', questionLimitMs: 6000 });
  let calls = 0;
  const first = await core(t, f.root, 'relay-socket', res => {
    calls += 1;
    if (calls === 1) return unknownSession(res);
    setTimeout(() => escalated(res), 2000);
  });
  const second = await core(t, f.root, 'relay-socket.dev', escalated);
  const tool = f.handlers.get('tool_call');
  // The first ask passes on to the second core; the second ask is slow.
  assert.deepEqual(await tool(questionEvent('omp-18.12.6-tool-call-ask.json'), f.ctx),
    { block: true, reason: 'Sent to @triage as q1.' });
  const before = second.length;
  assert.deepEqual(await tool(questionEvent('omp-18.12.6-tool-call-ask.json'), f.ctx),
    { block: true, reason: 'Sent to @triage as q1.' });
  assert.equal(first.length, 2);
  assert.equal(second.length, before, 'the next core is not asked');
});

test('every captured Pi question tool and omp\'s ask is handed over from either harness', async t => {
  for (const harness of ['pi', 'omp']) {
    for (const name of ['pi-1.2.0-tool-call-question.json', 'pi-1.2.0-tool-call-ask-user-question-rpiv.json',
      'pi-1.2.0-tool-call-ask-user.json', 'omp-18.12.6-tool-call-ask.json']) {
      const f = await fixture(t, { harness });
      const seen = await core(t, f.root, 'relay-socket', escalated);
      const event = questionEvent(name);
      assert.deepEqual(await f.handlers.get('tool_call')(event, f.ctx),
        { block: true, reason: 'Sent to @triage as q1.' }, `${harness} ${name}`);
      assert.equal(seen.length, 1);
      assert.equal(seen[0].tool_name, event.toolName);
      assert.deepEqual(seen[0].tool_input, event.input);
    }
  }
});

test('a profile build is asked after Agent Relay and Agent Relay Dev, in name order', async t => {
  const f = await fixture(t);
  const order = [];
  const passOn = name => res => { order.push(name); unknownSession(res); };
  await core(t, f.root, 'relay-socket.zeta', res => { order.push('zeta'); escalated(res); });
  await core(t, f.root, 'relay-socket.alpha', passOn('alpha'));
  await core(t, f.root, 'relay-socket.dev', passOn('dev'));
  await core(t, f.root, 'relay-socket', passOn('production'));
  // Not a pointer: never read.
  fs.writeFileSync(join(f.root, 'relay-socket.Bad Name'), '/nowhere.sock\n');
  assert.deepEqual(await f.handlers.get('tool_call')(questionEvent('pi-1.2.0-tool-call-question.json'), f.ctx),
    { block: true, reason: 'Sent to @triage as q1.' });
  assert.deepEqual(order, ['production', 'dev', 'alpha', 'zeta']);
});

test('Pi with no question extension gets an ask tool of its own; omp and a Pi with one do not', async t => {
  const bare = await fixture(t);
  assert.deepEqual(bare.registered.map(tool => tool.name), ['ask_user_question']);
  // Started again (a reload or a switch), it is not offered twice.
  bare.handlers.get('session_start')({}, bare.ctx);
  assert.equal(bare.registered.length, 1);
  for (const loaded of [['question'], ['ask_user'], ['ask_user_question']]) {
    assert.deepEqual((await fixture(t, { loaded })).registered, [], loaded[0]);
  }
  assert.deepEqual((await fixture(t, { harness: 'omp' })).registered, []);
  // Its calls are handed over like any other's...
  const seen = await core(t, bare.root, 'relay-socket', escalated);
  const input = { questions: [{ question: 'Which?', header: 'Pick', options: [{ label: 'A' }, { label: 'B' }] }] };
  assert.deepEqual(await bare.handlers.get('tool_call')({ type: 'tool_call', toolName: 'ask_user_question',
    toolCallId: 'c1', input }, bare.ctx), { block: true, reason: 'Sent to @triage as q1.' });
  assert.equal(seen[0].tool_name, 'ask_user_question');
  // ...and with no core to take one, it asks in Pi's own dialogs.
  const tool = bare.registered[0];
  const asked = [];
  const ui = { select: async (title, options) => { asked.push([title, options]); return 'B'; },
    input: async title => { asked.push([title]); return 'typed'; } };
  const answered = await tool.execute('c2', input, undefined, undefined, { hasUI: true, ui });
  assert.equal(answered.content[0].text, 'Which? B');
  assert.deepEqual(asked, [['Which?', ['A', 'B', 'Type something']]]);
  const headless = await tool.execute('c3', input, undefined, undefined, { hasUI: false });
  assert.match(headless.content[0].text, /No one can be asked here/);
});

for (const harness of ['pi', 'omp']) {
  test(harness + ' publishes private work for the active instance without sending input', async t => {
    const f = await fixture(t, { harness });
    const work = () => JSON.parse(fs.readFileSync(join(f.dir, 'work.json'), 'utf8'));
    const registry = JSON.parse(fs.readFileSync(join(f.dir, 'session.json'), 'utf8'));
    assert.equal(work().instance, registry.instance);
    assert.equal(work().sessionId, id);
    assert.equal(work().harness, harness);
    assert.equal(work().idle, true);
    assert.equal(fs.statSync(join(f.dir, 'work.json')).mode & 0o077, 0);
    f.setIdle(false);
    f.handlers.get('message_end')();
    assert.equal(work().idle, false);
    f.setIdle(true);
    f.handlers.get('agent_end')();
    assert.equal(work().idle, true);
    const prior = work();
    f.switchTo('11111111-1111-4111-8111-111111111111');
    f.handlers.get('session_switch')({}, f.ctx);
    f.setIdle(false);
    f.handlers.get('message_end')();
    assert.deepEqual(work(), prior);
    assert.deepEqual(f.sent, []);
  });
}
