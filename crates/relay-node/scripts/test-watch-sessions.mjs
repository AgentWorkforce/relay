// `watchSessions()` of @agent-relay/core-bridge against the real
// `agent-relay-node observe`: what one prints is what the other reads.
// Needs `cargo build` and `npm run build -w packages/core-bridge` first.
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';

const crate = path.resolve(import.meta.dirname, '..');
const binary = path.join(
  process.env.CARGO_TARGET_DIR ?? path.join(crate, 'target'),
  'debug/agent-relay-node'
);
const { watchSessions } = await import('../../../packages/core-bridge/dist/observe.js');

/** Runs what it is given when the test ends, last first (`t.after` runs first first). */
function cleanup(t) {
  const steps = [];
  t.after(async () => {
    for (const step of steps.reverse()) await step();
  });
  return (step) => steps.push(step);
}

/** A home of its own, in which one Hermes answers. */
async function homeWithHermes(after) {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'ws-'));
  after(() => fs.rmSync(home, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }));
  const hermes = http.createServer((_, response) => {
    response.setHeader('Content-Type', 'application/json');
    response.end(JSON.stringify({ features: { runs_idempotency: { supported: true, durable: true } } }));
  });
  await new Promise((listening) => hermes.listen(0, '127.0.0.1', listening));
  after(() => {
    hermes.close();
    hermes.closeAllConnections();
  });
  const profile = path.join(home, '.hermes/profiles/relay');
  fs.mkdirSync(profile, { recursive: true });
  fs.writeFileSync(
    path.join(profile, '.env'),
    `API_SERVER_ENABLED=true\nAPI_SERVER_KEY=test-key-0123456789\nAPI_SERVER_PORT=${hermes.address().port}\n`
  );
  const socket = path.join(home, 'core.sock');
  const env = {
    HOME: home,
    PATH: '/usr/bin:/bin',
    TMPDIR: home,
    XDG_CONFIG_HOME: path.join(home, 'config'),
    AGENT_RELAY_CORE_SOCKET: socket,
  };
  return { home, socket, env };
}

/** What the core says of each surface of a session, without its sentences. */
async function surfacesOf(watcher, session) {
  const { surfaces, running } = await watcher.surfaces(session.target);
  return { running, surfaces: surfaces.map(({ kind, available, reason }) => ({ kind, available, reason })) };
}

// A Hermes runs, has no window to bring to the front and keeps nothing to resume.
const HERMES = {
  running: true,
  surfaces: [
    { kind: 'focus', available: false, reason: 'unknown' },
    { kind: 'terminal', available: false, reason: 'no_resume' },
  ],
};

// Nothing records more about a Hermes, and its profile folder is no git checkout.
const ALL_DETAILS = ['edits', 'uncommitted', 'tasks', 'usage', 'permissions'];

/** The first Hermes the watcher lists. */
const hermesRow = (watcher) =>
  new Promise((found) => {
    watcher.onSessions((sessions) => {
      const row = sessions.find(({ target }) => target.kind === 'hermes');
      if (row) found(row);
    });
  });

/** The watcher's connection to a core of this source. */
const connected = (watcher, source) =>
  new Promise((found) => {
    const look = (core) => core.state === 'connected' && core.source === source && found(core);
    watcher.onCore(look);
    look(watcher.core);
  });

// The older request: the core's own answer, with the fields `SessionNavigation` declares. A
// Hermes has no window to bring to the front.
const NO_WINDOW = {
  action: 'unavailable',
  runtime: null,
  pid: null,
  process_start: null,
  tty: null,
  url: null,
};

test('watchSessions reads the sessions the real observe prints', { timeout: 60_000 }, async (t) => {
  const after = cleanup(t);
  const { socket, env } = await homeWithHermes(after);
  const watcher = watchSessions({ core: 'private', binary, socket, env });
  after(() => watcher.close());
  const session = await hermesRow(watcher);
  assert.equal(watcher.core.state, 'connected');
  assert.equal(watcher.core.source, 'private');
  assert.equal(typeof session.title, 'string');
  assert.deepEqual(await surfacesOf(watcher, session), HERMES);
  assert.deepEqual(await watcher.details(session.target, ALL_DETAILS), {});
  assert.deepEqual(await watcher.navigation(session.target), NO_WINDOW);
});

test(
  'by default clients share an observer, then the core that owns messaging',
  { timeout: 60_000 },
  async (t) => {
    const after = cleanup(t);
    const { home, socket, env } = await homeWithHermes(after);
    // A shared observer outlives the clients that started it.
    after(() => {
      for (const name of fs.readdirSync(home).filter((name) => /^core\.observer\..*\.sock$/.test(name)))
        spawnSync(binary, ['call', 'daemon.shutdown', '--json', '--socket', path.join(home, name)], { env });
    });
    const watch = () => {
      const watcher = watchSessions({ binary, socket, env });
      after(() => watcher.close());
      return watcher;
    };

    const first = watch();
    const session = await hermesRow(first);
    const observer = await connected(first, 'observer');
    assert.deepEqual(await surfacesOf(first, session), HERMES);
    const second = watch();
    assert.equal((await connected(second, 'observer')).pid, observer.pid);

    // As `relay init` starts it.
    const core = spawn(binary, ['serve', '--headless', '--cli-managed', '--exit-on-stdin-eof'], {
      env,
      stdio: ['pipe', 'ignore', 'ignore'],
    });
    after(() => core.kill());
    for (const watcher of [first, second]) {
      assert.equal((await connected(watcher, 'shared')).pid, core.pid);
      assert.deepEqual(await surfacesOf(watcher, session), HERMES);
    }
  }
);
