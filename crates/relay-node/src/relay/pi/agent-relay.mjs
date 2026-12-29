// AGENT_RELAY_PI_EXTENSION=5
// No Pi package imports: works with both package names, older extension APIs,
// and omp (oh-my-pi), which shares this API.
import * as fs from 'node:fs';
import { request as httpRequest } from 'node:http';
import { join } from 'node:path';
import { createHash, randomBytes } from 'node:crypto';

const runtime = __RUNTIME__;
const harness = __HARNESS__;
const limit = 1024 * 1024;
const digest = text => createHash('sha256').update(text).digest('hex');
const contentText = content => typeof content === 'string' ? content :
  (Array.isArray(content) ? content.filter(p => p.type === 'text').map(p => p.text).join('\n') : '');

function privateDir(path) {
  fs.mkdirSync(path, { recursive: true, mode: 0o700 });
  const stat = fs.lstatSync(path);
  if (!stat.isDirectory() || stat.uid !== process.getuid() || (stat.mode & 0o077))
    throw new Error('Pi relay directory must be private');
}

function read(path) {
  const fd = fs.openSync(path, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW);
  try {
    const stat = fs.fstatSync(fd);
    if (!stat.isFile() || stat.uid !== process.getuid() || (stat.mode & 0o077) || stat.size > limit)
      throw new Error('Invalid Pi relay record');
    return JSON.parse(fs.readFileSync(fd, 'utf8'));
  } finally { fs.closeSync(fd); }
}

function write(path, value, durable = true) {
  const tmp = `${path}.${randomBytes(8).toString('hex')}.tmp`;
  const fd = fs.openSync(tmp, 'wx', 0o600);
  try { fs.writeFileSync(fd, JSON.stringify(value)); if (durable) fs.fsyncSync(fd); }
  finally { fs.closeSync(fd); }
  fs.renameSync(tmp, path);
  if (!durable) return;
  const dir = fs.openSync(join(path, '..'), 'r');
  try { fs.fsyncSync(dir); } finally { fs.closeSync(dir); }
}

// Older Pi releases defer creating the JSONL until the first assistant reply.
// A branch entry alone is therefore not evidence of a durable user message.
function persisted(ctx, entry, prompt) {
  let fd;
  try {
    if (typeof entry.id !== 'string') return false;
    fd = fs.openSync(ctx.sessionManager.getSessionFile(), fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW);
    const stat = fs.fstatSync(fd);
    if (!stat.isFile() || stat.uid !== process.getuid()) return false;
    const start = Math.max(0, stat.size - 8 * 1024 * 1024);
    const bytes = Buffer.alloc(stat.size - start);
    const count = fs.readSync(fd, bytes, 0, bytes.length, start);
    const lines = bytes.subarray(0, count).toString('utf8').split('\n');
    if (start) lines.shift();
    const found = lines.some(line => {
      try {
        const saved = JSON.parse(line);
        return saved.id === entry.id && saved.type === 'message' &&
          saved.message.role === 'user' && contentText(saved.message.content) === prompt;
      } catch { return false; }
    });
    if (found) fs.fsyncSync(fd);
    return found;
  } catch { return false; }
  finally { if (fd !== undefined) fs.closeSync(fd); }
}

function inbox(state) {
  const records = [];
  for (const name of fs.readdirSync(state.dir)) {
    if (!/^[a-f0-9]{64}\.json$/.test(name)) continue;
    if (state.finished.has(name)) continue;
    const path = join(state.dir, name);
    let record;
    try { record = read(path); } catch { continue; }
    if (![1, 2].includes(record?.version) || record.sessionId !== state.id ||
        typeof record.messageId !== 'string' || typeof record.text !== 'string' ||
        !['pending', 'claimed', 'recorded'].includes(record.state) ||
        `${digest(record.messageId)}.json` !== name ||
        record.text.length > limit / 2 ||
        (record.sequence !== undefined && (!Number.isSafeInteger(record.sequence) || record.sequence < 1))) continue;
    records.push({ name, path, record, modified: fs.lstatSync(path).mtimeMs });
  }
  return records.sort((a, b) => {
    const aSequenced = a.record.sequence !== undefined;
    const bSequenced = b.record.sequence !== undefined;
    // Pre-upgrade records precede new ones; only their original file times
    // remain available. Every newly queued message has a durable sequence.
    if (aSequenced !== bSequenced) return aSequenced ? 1 : -1;
    return (aSequenced ? a.record.sequence - b.record.sequence : a.modified - b.modified) ||
      a.name.localeCompare(b.name);
  });
}

// Question escalation (`relay::question`): an ask-the-user tool (omp's `ask`;
// for Pi, which has none, the tools of the question extensions people
// install, `ask_user_question` and `ask_user`, Pi's example `question`, or
// this extension's own `ask_user_question` where none is loaded) is handed
// to the Agent Relay core that has this session on the relay, over that
// core's session socket, read from the build pointers beside this
// extension's runtime (production, then dev, then any profile build). The
// file names no build: every build writes it the same. Every failure lets
// the tool run and ask in the session; at most one question is ever sent.
const QUESTION_TOOLS = new Set(['ask', 'ask_user_question', 'ask_user', 'question']);
const POINTER = /^relay-socket(?:\.([a-z0-9_-]{1,64}))?$/;
function questionPointers() {
  let names;
  try { names = fs.readdirSync(join(runtime, '..')).filter(name => POINTER.test(name)); } catch { return []; }
  const rank = name => (name === 'relay-socket' ? 0 : name === 'relay-socket.dev' ? 1 : 2);
  return names.sort((a, b) => rank(a) - rank(b) || a.localeCompare(b));
}
// omp blocks a tool_call handler past 30 s: the whole handover fits well
// inside it, past the core's own 20 s send limit.
const QUESTION_LIMIT_MS = 23000;
const QUESTION_CONNECT_MS = 1500;

function pointedSocket(name) {
  try {
    const text = fs.readFileSync(join(runtime, '..', name), 'utf8').trim();
    return text.startsWith('/') && !text.includes('\0') ? text : undefined;
  } catch { return undefined; }
}

// The errors of a connection that never opened, so no request reached a
// core: Node's codes, and Bun 1.3's own for a socket it could not open.
const NEVER_CONNECTED = new Set(['ENOENT', 'ECONNREFUSED', 'ENOTSOCK', 'EACCES', 'FailedToOpenSocket']);

// One POST /claude/question to `socket`. Resolves { answer } with the core's
// answer, { refused: true } when no request reached it (no socket, refused
// connection), or { unknown: true } once a request was written and no full
// answer came back in time: then the outcome is unknown and nothing else is
// tried.
function askCore(socket, body, deadline) {
  return new Promise(resolve => {
    let done = false;
    let written = false;
    const finish = value => { if (!done) { done = true; clearTimeout(connectTimer); clearTimeout(totalTimer); resolve(value); } };
    // One connection per ask: a kept-alive one would never report its connect.
    const req = httpRequest({ socketPath: socket, path: '/claude/question', method: 'POST', agent: false,
      headers: { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) } }, res => {
      const chunks = [];
      let size = 0;
      res.on('data', chunk => { size += chunk.length; if (size > 65536) { req.destroy(); finish({ unknown: true }); } else chunks.push(chunk); });
      res.on('end', () => {
        try { finish({ answer: { status: res.statusCode, body: JSON.parse(Buffer.concat(chunks).toString('utf8')) } }); }
        catch { finish({ answer: { status: res.statusCode, body: null } }); }
      });
      res.on('error', () => finish({ unknown: true }));
    });
    const connectTimer = setTimeout(() => { if (!written) { req.destroy(); finish({ refused: true }); } }, QUESTION_CONNECT_MS);
    const totalTimer = setTimeout(() => { req.destroy(); finish(written ? { unknown: true } : { refused: true }); },
      Math.max(0, deadline - Date.now()));
    // Written once it is on its way: Node reports the connect; Bun 1.3 does
    // not, and reports the request finished as soon as it is queued, even
    // for a socket that is gone. The error then says which it was.
    req.on('socket', sock => sock.on('connect', () => { written = true; }));
    req.on('finish', () => { written = true; });
    req.on('error', error => finish(!NEVER_CONNECTED.has(error?.code) && written ? { unknown: true } : { refused: true }));
    req.end(body);
  });
}

// The reason to block the tool with when a core took the question; otherwise
// undefined, and the tool runs.
async function escalateQuestion(sessionId, cwd, toolName, input) {
  const deadline = Date.now() + QUESTION_LIMIT_MS;
  for (const name of questionPointers()) {
    const socket = pointedSocket(name);
    if (!socket || Date.now() >= deadline) continue;
    // The core sends only while a full send fits in the time left here.
    const body = JSON.stringify({ hook_event_name: 'PreToolUse', session_id: sessionId,
      tool_name: toolName, tool_input: input, cwd, budget_ms: Math.max(0, deadline - Date.now() - 500) });
    const result = await askCore(socket, body, deadline);
    if (result.unknown) return undefined;
    if (result.refused) continue;
    // Only a core that does not have this session (403, 404) passes the ask
    // on. Any other answer ends it: the core took the request, and its send
    // may have gone out even when it answers escalated:false.
    if (result.answer.status === 403 || result.answer.status === 404) continue;
    const data = result.answer.body?.data;
    if (result.answer.status === 200 && data?.escalated === true &&
        typeof data.reason === 'string' && data.reason.trim()) return data.reason;
    return undefined;
  }
  return undefined;
}

const askOption = { type: 'object', required: ['label'], properties: {
  label: { type: 'string', description: 'The choice, as the user sees it (1-5 words)' },
  description: { type: 'string', description: 'What choosing it means' } } };
const ASK_TOOL = {
  name: 'ask_user_question',
  label: 'Ask User Question',
  exposure: 'model-only',
  description: 'Ask the user one to four questions when a decision needs their input. ' +
    'In an Agent Relay session the question may go to the person\'s inbox instead: ' +
    'then keep working on what does not depend on it, and act on the answer when it arrives as a message.',
  parameters: { type: 'object', required: ['questions'], properties: { questions: {
    type: 'array', minItems: 1, maxItems: 4, items: { type: 'object', required: ['question'], properties: {
      question: { type: 'string', description: 'The full question' },
      header: { type: 'string', description: 'A short label for it' },
      options: { type: 'array', maxItems: 8, items: askOption },
      multiSelect: { type: 'boolean', description: 'Several options may be chosen' } } } } } },
  // Reached only when no Agent Relay core took the question.
  async execute(_id, params, _signal, _update, ctx) {
    const questions = Array.isArray(params?.questions) ? params.questions : [];
    const text = value => ({ content: [{ type: 'text', text: value }], details: {} });
    if (!ctx?.hasUI || typeof ctx.ui?.input !== 'function') {
      return text('No one can be asked here. Go on with your best judgment and say what you assumed.');
    }
    const answers = [];
    for (const question of questions) {
      const labels = Array.isArray(question?.options) ? question.options.map(o => o?.label).filter(l => typeof l === 'string' && l) : [];
      let answer;
      if (labels.length && question?.multiSelect === true) {
        // A pick list takes one choice: several are typed instead.
        answer = await ctx.ui.input(`${question.question} (any of: ${labels.join(', ')}; separate them with commas)`);
      } else if (labels.length && typeof ctx.ui.select === 'function') {
        answer = await ctx.ui.select(String(question.question), [...labels, 'Type something']);
        if (answer === 'Type something') answer = await ctx.ui.input(String(question.question));
      } else {
        answer = await ctx.ui.input(String(question.question));
      }
      if (answer === undefined || answer === null || answer === '') return text('The user did not answer.');
      answers.push(`${question.question} ${answer}`);
    }
    return text(answers.join('\n'));
  },
};

export default function (pi) {
  let active;
  // omp saves titles asynchronously; requests in flight are not repeated.
  const naming = new Set();

  function stop() {
    if (!active) return;
    clearInterval(active.timer);
    fs.closeSync(active.fd);
    // Keep receipts for reconciliation; closing this descriptor removes liveness.
    active = undefined;
  }

  // Metadata commands are separate from delivery: a rename never starts a turn.
  function titles(state) {
    if (typeof pi.setSessionName !== 'function' || typeof pi.getSessionName !== 'function') return;
    for (const name of fs.readdirSync(state.dir)) {
      if (!/^title-[a-f0-9]{32}\.json$/.test(name)) continue;
      const path = join(state.dir, name);
      let record;
      try { record = read(path); } catch { continue; }
      if (record?.version !== 1 || record.sessionId !== state.id || record.state !== 'pending' ||
          record.requestId !== name.slice(6, -5) || !Number.isSafeInteger(record.expiresAt) ||
          record.expiresAt < Date.now() || typeof record.title !== 'string' ||
          !record.title.trim() || [...record.title].length > 200 || /[\x00-\x1f\x7f]/.test(record.title)) continue;
      if (naming.has(name)) continue;
      const settle = ok => {
        try {
          record.title = ok ? pi.getSessionName() : record.title;
          record.state = ok && typeof record.title === 'string' && record.title.trim() ? 'done' : 'failed';
        } catch { record.state = 'failed'; }
        try { write(path, record); } catch {}
      };
      try {
        const saving = pi.setSessionName(record.title);
        if (typeof saving?.then === 'function') {
          naming.add(name);
          saving.then(() => settle(true), () => settle(false)).finally(() => naming.delete(name));
        } else settle(true);
      } catch { settle(false); }
    }
    const title = pi.getSessionName();
    if (typeof title === 'string' && title !== state.title) {
      write(join(state.dir, 'title-state.json'), { sessionId: state.id, title });
      state.title = title;
    }
  }

  // A disposable heartbeat. Never rename the registry whose open descriptor
  // proves ownership, and never let an observation interfere with delivery.
  function publishWork(state) {
    try {
      const now = Date.now();
      const idle = state.ctx.isIdle();
      if (typeof idle !== 'boolean') return;
      if (idle === state.idle && now >= state.at && now - state.at < 5000) return;
      write(join(state.dir, 'work.json'), { version: 1, harness, sessionId: state.id,
        instance: state.instance, idle, observedAtMs: now }, false);
      state.at = now;
      state.idle = idle;
    } catch {}
  }

  function pump() {
    const state = active;
    if (!state || state.pumping) return;
    state.pumping = true;
    try {
      const ctx = state.ctx;
      if (ctx.sessionManager.getSessionId() !== state.id) return;
      publishWork(state);
      titles(state);
      const branch = ctx.sessionManager.getBranch();
      let submitted = false;
      for (const { name, path, record } of inbox(state)) {
        if (record.state === 'recorded' && record.answer) {
          state.finished.add(name);
          continue;
        }
        // Version 2 contains the verified owner's unframed text. Both modes
        // retain this neutral marker because Pi cannot accept a client message
        // ID. It is receipt metadata, not a claim of peer or owner authority.
        const prompt = `${record.text}\n\n[Agent Relay delivery ${digest(record.messageId)}]`;
        const index = branch.findIndex(entry => entry.type === 'message' &&
          entry.message.role === 'user' && contentText(entry.message.content) === prompt);
        if (index >= 0) {
          if (record.state !== 'recorded') {
            if (!persisted(ctx, branch[index], prompt)) continue;
            record.state = 'recorded';
            write(path, record);
          }
          // Only an assistant's completed final message, before the next user turn.
          const following = branch.slice(index + 1);
          const nextUser = following.findIndex(e => e.type === 'message' && e.message.role === 'user');
          const turn = nextUser < 0 ? following : following.slice(0, nextUser);
          const last = turn.filter(e => e.type === 'message').at(-1)?.message;
          if (!record.answer && (nextUser >= 0 || ctx.isIdle()) &&
              last?.role === 'assistant' && last.stopReason === 'stop') {
            const answer = contentText(last.content);
            if (answer) { record.answer = answer; write(path, record); }
          }
        } else if (record.state === 'pending' && !submitted && ctx.isIdle()) {
          // Sync the claim before calling Pi. A crash here is uncertain, never resent.
          record.state = 'claimed';
          write(path, record);
          submitted = true;
          // Pi starts an idle follow-up as a turn; omp only queues one with an
          // explicit deliverAs, while a plain send to an idle omp starts a turn.
          if (harness === 'omp') pi.sendUserMessage(prompt);
          else pi.sendUserMessage(prompt, { deliverAs: 'followUp' });
        }
      }
    } catch {
      // An unreadable record fails closed; never disrupt the person's Pi session.
    } finally { state.pumping = false; }
  }

  // Pi has no ask-the-user tool of its own. Where no question extension
  // gave it one, this one does, in Claude's AskUserQuestion shape: the
  // tool_call handler below hands it to the core like any other, and when
  // no core takes it, it asks here in Pi's own dialogs. omp has its `ask`.
  let offered = false;
  function offerAsk() {
    if (offered || harness !== 'pi' || typeof pi.registerTool !== 'function') return;
    try {
      const loaded = typeof pi.getAllTools === 'function' ? pi.getAllTools() : [];
      if (!Array.isArray(loaded) || loaded.some(tool => QUESTION_TOOLS.has(tool?.name))) return;
      offered = true;
      pi.registerTool(ASK_TOOL);
    } catch {}
  }

  function start(ctx) {
    stop();
    // Persistent sessions only. A print/subagent invocation is not an open terminal.
    if (!ctx.hasUI || !ctx.sessionManager.getSessionFile() ||
        typeof pi.sendUserMessage !== 'function' || typeof ctx.isIdle !== 'function') return;
    const id = ctx.sessionManager.getSessionId();
    if (!/^[a-f0-9-]{36}$/i.test(id)) return;
    try {
      privateDir(runtime);
      const instance = randomBytes(16).toString('hex');
      const dir = join(runtime, instance);
      privateDir(dir);
      const path = join(dir, 'session.json');
      write(path, { version: 1, pid: process.pid, sessionId: id,
        instance, cwd: ctx.cwd, title: pi.getSessionName?.() || (harness === 'omp' ? 'Oh My Pi session' : 'Pi session'),
        titleEditing: typeof pi.setSessionName === 'function' && typeof pi.getSessionName === 'function',
        // Owner-native input is offered for Pi only; the core never sends it to omp.
        nativeContinuation: harness === 'omp' ? 0 : 1 });
      const fd = fs.openSync(path, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW);
      // Relay proves this exact process still holds this file open, on both OSes.
      active = { id, dir, fd, ctx, instance, finished: new Set(), pumping: false, timer: undefined };
      publishWork(active);
      active.timer = setInterval(pump, 250);
      active.timer.unref?.();
      ctx.ui?.notify?.(fs.existsSync(join(runtime, '..', 'pi-auto-join'))
        ? 'Agent Relay extension loaded. While the Agent Relay core runs, this session joins Agent Relay on its own and receives messages; if it does not appear there, enable Receives messages for it in Agent Relay.'
        : 'Agent Relay extension loaded. Enable Receives messages for this session in Agent Relay.', 'info');
    } catch { stop(); }
  }

  pi.on('session_start', (_event, ctx) => { start(ctx); offerAsk(); });
  // omp keeps its first session_start and reports /new, /resume and forks as
  // switches; a changed session id must never keep the old one's inbox live.
  const switched = (_event, ctx) => {
    if (ctx?.sessionManager?.getSessionId?.() !== active?.id) start(ctx);
  };
  pi.on('session_switch', switched);
  pi.on('session_branch', switched);
  pi.on('message_end', () => pump());
  pi.on('agent_end', () => pump());
  pi.on('session_shutdown', stop);
  // A handler that throws blocks the tool in Pi, so this one never throws.
  pi.on('tool_call', async event => {
    try {
      if (!active || !QUESTION_TOOLS.has(event?.toolName) ||
          !event.input || typeof event.input !== 'object') return undefined;
      const reason = await escalateQuestion(active.id, active.ctx?.cwd, event.toolName, event.input);
      return reason ? { block: true, reason } : undefined;
    } catch { return undefined; }
  });
}
