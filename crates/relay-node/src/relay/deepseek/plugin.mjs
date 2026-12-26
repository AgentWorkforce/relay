// Agent Relay for DeepSeek Harness.
//
// Agent Relay's core installs this file and mounts it from DeepSeek
// Harness's `cordis.patch.yml` (setting `deepseek_direct_delivery`). It puts
// each top-level session this process runs on the relay:
//
// - When a session's agent is created, it runs the core's hook (`command`
//   and `args` from the plugin's config, `agent-relay-node deepseek-hook`)
//   with `SessionStart`, which records the session against this process (by
//   pid and start time) so the core can list it and name it as a caller.
// - It watches the session's relay inbox. When a message for the session
//   lands there, `deepseek-hook` claims it (`Deliver`) and the plugin hands
//   the text to the agent with `steer`: an idle session starts a turn with
//   it, a working one reads it at its next step.
// - When the agent goes away, `SessionEnd` takes the record out.
//
// The hook settles each message only once its answer is written, and the
// plugin passes every answer it reads to the agent, so a message is shown at
// most once. A hook that fails or answers nothing leaves the message queued.
//
// The file imports only Node's own modules: it loads from outside DeepSeek
// Harness's profile, where the harness's packages do not resolve.
import { spawn } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { mkdirSync, readdirSync, watch } from 'node:fs'

export const name = 'agent-relay'

/** The agent registry, so `agent/created` reaches this plugin. */
export const inject = ['agents']

/** How long one hook run may take before it is stopped. */
const HOOK_TIMEOUT_MS = 10_000

/** The largest answer read from the hook. */
const MAX_ANSWER = 4 << 20

/** How often the inbox is listed, in case a watch event was missed. */
const POLL_MS = 10_000

/** Sessions of these origins belong to another session: they are not put on the relay. */
const SKIPPED_ORIGINS = new Set(['subagent', 'side'])

/** The message source the session records relayed messages under. */
const SOURCE_KIND = 'agent-relay'

/**
 * Whether `id` is a session id the relay inbox accepts: lowercase letters,
 * digits and hyphens, 2 to 128 long, not starting or ending with a hyphen.
 * @param {unknown} id
 * @returns {id is string}
 */
export function isRelaySessionId(id) {
  return typeof id === 'string' && /^[a-z0-9](?:[a-z0-9-]{0,126}[a-z0-9])$/.test(id)
}

/**
 * Whether the inbox file `file` holds a message for `sessionId`.
 * @param {string} file
 * @param {string} sessionId
 */
export function isMessageFor(file, sessionId) {
  return file.startsWith(`${sessionId}.`) && file.endsWith('.msg')
}

/**
 * One relayed message as a user-role message the session records.
 * @param {string} text - the hook's answer text.
 */
export function relayMessage(text) {
  return Object.freeze({
    id: randomUUID(),
    role: 'user',
    content: Object.freeze([Object.freeze({ type: 'text', text })]),
    source: Object.freeze({ kind: SOURCE_KIND, form: 'notice', summary: 'Message via Agent Relay' }),
  })
}

/**
 * Runs the hook once with `payload` on its stdin.
 * @param {{ command: string, args: string[] }} hook
 * @param {Record<string, unknown>} payload
 * @param {(command: string, args: string[], options: object) => import('node:child_process').ChildProcess} [run]
 * @returns {Promise<{ text?: string } | undefined>} the hook's answer, or undefined when it gave none.
 */
export function runHook(hook, payload, run = spawn) {
  return new Promise(resolve => {
    let child
    try {
      child = run(hook.command, hook.args, {
        stdio: ['pipe', 'pipe', 'ignore'],
        windowsHide: true,
      })
    } catch {
      resolve(undefined)
      return
    }
    const chunks = []
    let size = 0
    const timer = setTimeout(() => child.kill(), HOOK_TIMEOUT_MS)
    child.on('error', () => {
      clearTimeout(timer)
      resolve(undefined)
    })
    child.stdout.on('data', chunk => {
      size += chunk.length
      if (size > MAX_ANSWER) child.kill()
      else chunks.push(chunk)
    })
    child.on('close', code => {
      clearTimeout(timer)
      if (code !== 0 || size > MAX_ANSWER) return resolve(undefined)
      const text = Buffer.concat(chunks).toString('utf8').trim()
      if (text === '') return resolve(undefined)
      try {
        const answer = JSON.parse(text)
        resolve(answer !== null && typeof answer === 'object' ? answer : undefined)
      } catch {
        resolve(undefined)
      }
    })
    child.stdin.on('error', () => {})
    child.stdin.end(JSON.stringify(payload))
  })
}

/**
 * @param {import('@deepseek-ai/cordis').Context} ctx
 * @param {{ command?: string, args?: string[], inbox?: string }} config
 */
export function apply(ctx, config) {
  const command = config?.command
  const inbox = config?.inbox
  if (typeof command !== 'string' || command === '' || typeof inbox !== 'string' || inbox === '') {
    ctx.logger?.warn?.('agent-relay: no hook command or inbox configured; sessions stay off the relay')
    return
  }
  const hook = { command, args: Array.isArray(config.args) ? config.args.map(String) : [] }

  /** @type {Map<string, { agent: any, running: boolean, again: boolean }>} */
  const sessions = new Map()
  let disposed = false

  const payload = (agent, event) => ({
    hook_event_name: event,
    session_id: agent.id,
    cwd: agent.session?.header?.cwd,
    pid: process.pid,
  })

  /** Claims the session's waiting messages and hands each answer to its agent. */
  async function deliver(id) {
    const entry = sessions.get(id)
    if (entry === undefined) return
    if (entry.running) {
      entry.again = true
      return
    }
    entry.running = true
    try {
      do {
        entry.again = false
        const answer = await runHook(hook, payload(entry.agent, 'Deliver'))
        if (disposed || sessions.get(id) !== entry) return
        if (typeof answer?.text === 'string' && answer.text.trim() !== '') {
          try {
            entry.agent.steer(relayMessage(answer.text))
          } catch (error) {
            ctx.logger?.warn?.(`agent-relay: session ${id} did not take a relayed message: ${String(error)}`)
          }
        }
      } while (entry.again)
    } finally {
      entry.running = false
    }
  }

  function waiting() {
    let files
    try {
      files = readdirSync(inbox)
    } catch {
      return
    }
    for (const id of sessions.keys()) {
      if (files.some(file => isMessageFor(file, id))) void deliver(id)
    }
  }

  async function start(agent) {
    const header = agent.session?.header
    if (SKIPPED_ORIGINS.has(header?.origin) || !isRelaySessionId(agent.id) || sessions.has(agent.id)) return
    const entry = { agent, running: false, again: false }
    sessions.set(agent.id, entry)
    await runHook(hook, payload(agent, 'SessionStart'))
    // Messages that waited while the session was not running.
    void deliver(agent.id)
  }

  function end(agent) {
    if (!sessions.delete(agent.id)) return
    void runHook(hook, payload(agent, 'SessionEnd'))
  }

  try {
    mkdirSync(inbox, { recursive: true, mode: 0o700 })
  } catch {}
  ctx.effect(() => {
    let watcher
    try {
      watcher = watch(inbox, { persistent: false }, (_event, file) => {
        if (typeof file !== 'string') return waiting()
        for (const id of sessions.keys()) {
          if (isMessageFor(file, id)) void deliver(id)
        }
      })
      watcher.on('error', () => {})
    } catch {}
    const poll = setInterval(waiting, POLL_MS)
    poll.unref?.()
    return () => {
      disposed = true
      watcher?.close()
      clearInterval(poll)
      // Nothing drains these sessions' inboxes once the plugin is gone.
      for (const entry of [...sessions.values()]) end(entry.agent)
    }
  })

  // Creation listeners are awaited before the agent runs: registration is
  // not, so a slow hook never holds a session back.
  ctx.on('agent/created', ({ agent }) => {
    void start(agent)
  })
  ctx.on('agent/disposed', ({ agent }) => {
    end(agent)
  })
  // Sessions already running when the plugin is (re)loaded.
  for (const agent of ctx.agents?.list?.() ?? []) void start(agent)
}
