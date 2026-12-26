// Tests for the DeepSeek Harness plugin: `node --test plugin.test.mjs`.
// A fake hook stands in for `agent-relay-node deepseek-hook`: it logs each
// payload and, for `Deliver`, answers with the session's waiting inbox files
// and removes them, as the core's hook claims and settles them.
import assert from 'node:assert/strict'
import { mkdtempSync, readFileSync, writeFileSync, existsSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'
import { apply, isMessageFor, isRelaySessionId, relayMessage } from './plugin.mjs'

const FAKE_HOOK = `
const fs = require('node:fs'), path = require('node:path')
const [log, inbox] = process.argv.slice(2)
let input = ''
process.stdin.on('data', chunk => { input += chunk })
process.stdin.on('end', () => {
  const payload = JSON.parse(input)
  fs.appendFileSync(log, JSON.stringify(payload) + '\\n')
  if (payload.hook_event_name !== 'Deliver') return
  const mine = fs.readdirSync(inbox).filter(f => f.startsWith(payload.session_id + '.') && f.endsWith('.msg')).sort()
  if (mine.length === 0) return
  const text = mine.map(f => fs.readFileSync(path.join(inbox, f), 'utf8')).join('\\n\\n')
  for (const f of mine) fs.rmSync(path.join(inbox, f))
  process.stdout.write(JSON.stringify({ text }) + '\\n')
})
`

function fixture() {
  const root = mkdtempSync(join(tmpdir(), 'relay-dsh-'))
  const inbox = join(root, 'inbox.d')
  const log = join(root, 'hook.log')
  const script = join(root, 'hook.cjs')
  writeFileSync(script, FAKE_HOOK)
  const listeners = {}
  const effects = []
  const ctx = {
    on: (event, listener) => { listeners[event] = listener },
    effect: setup => { effects.push(setup()) },
    logger: { warn: () => {} },
    agents: { list: () => [] },
  }
  const config = { command: process.execPath, args: [script, log, inbox], inbox }
  const unload = () => effects.forEach(dispose => dispose?.())
  const events = () => existsSync(log)
    ? readFileSync(log, 'utf8').trim().split('\n').map(line => JSON.parse(line))
    : []
  return { root, inbox, ctx, config, listeners, unload, events }
}

function agent(id, header = {}) {
  const steered = []
  return { id, session: { header: { cwd: '/work', ...header } }, steer: message => steered.push(message), steered }
}

async function until(check, ms = 5000) {
  const deadline = Date.now() + ms
  while (!check()) {
    if (Date.now() > deadline) throw new Error('timed out')
    await new Promise(resolve => setTimeout(resolve, 20))
  }
}

test('session ids the relay inbox accepts', () => {
  assert.ok(isRelaySessionId('3f1c2b9e-0d4a-4c1e-9b7a-2f6d8e0c1a5b'))
  assert.ok(isRelaySessionId('session-schedule-ab12'))
  assert.ok(!isRelaySessionId('Session'))
  assert.ok(!isRelaySessionId('a'))
  assert.ok(!isRelaySessionId('-ab'))
  assert.ok(!isRelaySessionId('ab-'))
  assert.ok(!isRelaySessionId('a_b'))
  assert.ok(!isRelaySessionId('a'.repeat(129)))
  assert.ok(!isRelaySessionId(undefined))
})

test('inbox files are matched to their session', () => {
  assert.ok(isMessageFor('abc.m1.msg', 'abc'))
  assert.ok(!isMessageFor('abcd.m1.msg', 'abc'))
  assert.ok(!isMessageFor('.abc.m1.msg.tmp', 'abc'))
  assert.ok(!isMessageFor('abc.m1.msg.tmp', 'abc'))
})

test('a relayed message is a frozen user message with our source', () => {
  const message = relayMessage('hi')
  assert.equal(message.role, 'user')
  assert.deepEqual(message.content, [{ type: 'text', text: 'hi' }])
  assert.equal(message.source.kind, 'agent-relay')
  assert.equal(message.source.form, 'notice')
  assert.ok(Object.isFrozen(message) && Object.isFrozen(message.content[0]))
})

test('registers a session, delivers what waited and what arrives, and ends it', async () => {
  const f = fixture()
  apply(f.ctx, f.config)
  writeFileSync(join(f.inbox, 'sess-1.a.msg'), 'waited')
  const session = agent('sess-1')
  f.listeners['agent/created']({ agent: session, source: 'startup' })
  await until(() => session.steered.length === 1)
  assert.equal(session.steered[0].content[0].text, 'waited')

  writeFileSync(join(f.inbox, 'sess-1.b.msg'), 'arrived')
  await until(() => session.steered.length === 2)
  assert.equal(session.steered[1].content[0].text, 'arrived')

  f.listeners['agent/disposed']({ agent: session })
  await until(() => f.events().some(e => e.hook_event_name === 'SessionEnd'))
  const start = f.events().find(e => e.hook_event_name === 'SessionStart')
  assert.deepEqual(start, { hook_event_name: 'SessionStart', session_id: 'sess-1', cwd: '/work', pid: process.pid })
  f.unload()
})

test('skips subagents, side conversations and ids the inbox cannot hold', async () => {
  const f = fixture()
  apply(f.ctx, f.config)
  for (const skipped of [agent('sub-1', { origin: 'subagent' }), agent('side-1', { origin: 'side' }), agent('Upper')]) {
    f.listeners['agent/created']({ agent: skipped, source: 'startup' })
  }
  const kept = agent('main-1')
  f.listeners['agent/created']({ agent: kept, source: 'startup' })
  await until(() => f.events().some(e => e.hook_event_name === 'Deliver'))
  assert.deepEqual([...new Set(f.events().map(e => e.session_id))], ['main-1'])
  f.unload()
})

test('another session\'s message is not taken', async () => {
  const f = fixture()
  apply(f.ctx, f.config)
  const session = agent('mine')
  f.listeners['agent/created']({ agent: session, source: 'startup' })
  await until(() => f.events().some(e => e.hook_event_name === 'Deliver'))
  writeFileSync(join(f.inbox, 'theirs.a.msg'), 'not for you')
  await new Promise(resolve => setTimeout(resolve, 300))
  assert.equal(session.steered.length, 0)
  assert.ok(existsSync(join(f.inbox, 'theirs.a.msg')))
  f.unload()
})

test('unloading ends every session', async () => {
  const f = fixture()
  apply(f.ctx, f.config)
  f.listeners['agent/created']({ agent: agent('one-1'), source: 'startup' })
  f.listeners['agent/created']({ agent: agent('two-2'), source: 'resume' })
  await until(() => f.events().filter(e => e.hook_event_name === 'SessionStart').length === 2)
  f.unload()
  await until(() => f.events().filter(e => e.hook_event_name === 'SessionEnd').length === 2)
})

test('a missing hook command leaves sessions off the relay', () => {
  const f = fixture()
  apply(f.ctx, { inbox: f.inbox })
  assert.equal(f.listeners['agent/created'], undefined)
})

test('a hook that fails gives no answer and the plugin keeps going', async () => {
  const f = fixture()
  apply(f.ctx, { ...f.config, command: join(f.root, 'missing') })
  const session = agent('sess-2')
  writeFileSync(join(f.inbox, 'sess-2.a.msg'), 'waits')
  f.listeners['agent/created']({ agent: session, source: 'startup' })
  await new Promise(resolve => setTimeout(resolve, 300))
  assert.equal(session.steered.length, 0)
  f.unload()
})
