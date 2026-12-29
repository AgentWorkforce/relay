// `watchSessions()` of @agent-relay/core-bridge against the real
// `agent-relay-node observe`: what one prints is what the other reads.
// Needs `cargo build` and `npm run build -w packages/core-bridge` first.
import test from 'node:test';
import assert from 'node:assert/strict';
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

test('watchSessions reads the sessions the real observe prints', { timeout: 60_000 }, async (t) => {
  // A home of its own, in which one Hermes answers.
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'ws-'));
  t.after(() => fs.rmSync(home, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }));
  const hermes = http.createServer((_, response) => {
    response.setHeader('Content-Type', 'application/json');
    response.end(JSON.stringify({ features: { runs_idempotency: { supported: true, durable: true } } }));
  });
  await new Promise((listening) => hermes.listen(0, '127.0.0.1', listening));
  t.after(() => {
    hermes.close();
    hermes.closeAllConnections();
  });
  const profile = path.join(home, '.hermes/profiles/relay');
  fs.mkdirSync(profile, { recursive: true });
  fs.writeFileSync(
    path.join(profile, '.env'),
    `API_SERVER_ENABLED=true\nAPI_SERVER_KEY=test-key-0123456789\nAPI_SERVER_PORT=${hermes.address().port}\n`
  );

  const watcher = watchSessions({
    core: 'private',
    binary,
    socket: path.join(home, 'core.sock'),
    env: { HOME: home, PATH: '/usr/bin:/bin', TMPDIR: home, XDG_CONFIG_HOME: path.join(home, 'config') },
  });
  t.after(() => watcher.close());
  const session = await new Promise((found) => {
    watcher.onSessions((sessions) => {
      const row = sessions.find(({ target }) => target.kind === 'hermes');
      if (row) found(row);
    });
  });
  assert.equal(watcher.core.state, 'connected');
  assert.equal(watcher.core.source, 'private');
  assert.equal(typeof session.title, 'string');

  // The core's own answer, with the fields `SessionNavigation` declares. A
  // Hermes has no window to bring to the front.
  assert.deepEqual(await watcher.navigation(session.target), {
    action: 'unavailable',
    runtime: null,
    pid: null,
    process_start: null,
    tty: null,
    url: null,
  });
});
