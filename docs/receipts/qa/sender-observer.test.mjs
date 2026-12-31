import test from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { spawn } from 'node:child_process';
import { createRequire } from 'node:module';
import { createHash } from 'node:crypto';
import { mkdtempSync, readFileSync, writeFileSync, existsSync, rmSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const packagePath = fileURLToPath(new URL('../../../package.json', import.meta.url));
const { WebSocketServer } = createRequire(packagePath)('ws');
const observer = fileURLToPath(new URL('./sender-observer.mjs', import.meta.url));

test('sender reports premature socket close before registration response without sending', async () => {
  const scratch = process.env.RECEIPTS_OFFLINE_QA_DIR;
  assert.ok(scratch, 'Set RECEIPTS_OFFLINE_QA_DIR to an owned external scratch directory');
  const root = mkdtempSync(path.join(scratch, 'early-close-'));
  const requests = [];
  let registration;
  const server = createServer((request, response) => {
    requests.push({ method: request.method, url: request.url });
    request.resume();
    response.writeHead(200, { 'content-type': 'application/json' });
    response.end(JSON.stringify({ ok: true, data: {} }));
  });
  const sockets = new WebSocketServer({ noServer: true });
  server.on('upgrade', (request, socket, head) => {
    if (request.url !== '/v1/node/ws' || request.headers.authorization !== 'Bearer synthetic-node-token') {
      socket.destroy();
      return;
    }
    sockets.handleUpgrade(request, socket, head, (ws) => {
      ws.once('message', (raw) => {
        registration = JSON.parse(raw.toString());
        // Actual WebSocket closure, deliberately before any qa-register reply.
        ws.close(1000, 'owned offline premature-close fixture');
      });
    });
  });
  try {
    await new Promise((resolve, reject) => {
      server.once('error', reject);
      server.listen(0, '127.0.0.1', resolve);
    });
    const origin = `http://127.0.0.1:${server.address().port}`;
    const write = (name, data) => writeFileSync(path.join(root, name), JSON.stringify(data), { mode: 0o600 });
    write('actors.private.json', {
      origin,
      key: 'synthetic-workspace-key',
      actors: { 'original-sender': { name: 'synthetic-sender' } },
    });
    write('operator.private.json', { ready: true });
    write('engine.public.json', { loopback_only: true, synthetic_actors: 3 });
    write('sender-node.private.json', {
      id: 'synthetic-node',
      name: 'synthetic-node',
      token: 'synthetic-node-token',
    });
    const started = Date.now();
    const child = spawn(process.execPath, [observer], {
      env: {
        ...process.env,
        RECEIPTS_OWNED_NATIVE_QA: 'yes',
        RECEIPTS_NATIVE_QA_DIR: root,
        RELAYCAST_ENGINE_PACKAGE_JSON: packagePath,
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stderr = '';
    child.stdout.resume();
    child.stderr.on('data', (bytes) => {
      stderr += bytes;
    });
    const exit = await new Promise((resolve, reject) => {
      const deadline = setTimeout(() => {
        child.kill('SIGTERM');
        reject(Error('observer did not reject premature registration close promptly'));
      }, 5000);
      child.once('error', (error) => {
        clearTimeout(deadline);
        reject(error);
      });
      child.once('close', (code, signal) => {
        clearTimeout(deadline);
        resolve({ code, signal });
      });
    });
    assert.deepEqual(exit, { code: 1, signal: null }, stderr);
    assert.equal(registration?.id, 'qa-register');
    assert.equal(registration?.type, 'node.register');
    assert.match(stderr, /Native sender socket closed before registration completed/);
    const failure = JSON.parse(readFileSync(path.join(root, 'journey-failure.public.json')));
    assert.equal(failure.native_proof, false);
    assert.match(failure.error, /closed before registration completed/);
    assert.deepEqual(requests, [{ method: 'POST', url: '/v1/nodes/synthetic-node/agents' }]);
    assert.equal(existsSync(path.join(root, 'journey.private.json')), false);
    writeFileSync(
      path.join(scratch, 'offline-close-proof.public.json'),
      JSON.stringify(
        {
          at: new Date().toISOString(),
          observer_source_sha256: createHash('sha256').update(readFileSync(observer)).digest('hex'),
          actual_loopback_websocket: true,
          mocked_engine_binding: true,
          registration_request_received: true,
          registration_response_sent: false,
          observer_exit_code: exit.code,
          failure_recorded: true,
          native_proof: false,
          message_sent: false,
          elapsed_ms: Date.now() - started,
        },
        null,
        2
      ) + '\n'
    );
  } finally {
    for (const ws of sockets.clients) ws.terminate();
    await new Promise((resolve) => sockets.close(resolve));
    await new Promise((resolve) => server.close(resolve));
    rmSync(root, { recursive: true, force: true });
  }
});
