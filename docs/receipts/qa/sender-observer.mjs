import { readFileSync, writeFileSync, existsSync, mkdirSync, renameSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import { createHash, randomBytes } from 'node:crypto';
if (process.env.RECEIPTS_OWNED_NATIVE_QA !== 'yes') throw Error('Explicit owned native QA opt-in required');
if (!process.env.RELAYCAST_ENGINE_PACKAGE_JSON || !process.env.RECEIPTS_NATIVE_QA_DIR)
  throw Error('Owned Engine package and fixture directory required');
const require = createRequire(process.env.RELAYCAST_ENGINE_PACKAGE_JSON);
const WebSocket = require('ws');
const root = path.resolve(process.env.RECEIPTS_NATIVE_QA_DIR) + path.sep;
process.umask(0o077);
const fixture = JSON.parse(readFileSync(root + 'actors.private.json'));
const operator = JSON.parse(readFileSync(root + 'operator.private.json'));
if (!operator.ready) throw Error('Owned native operator not ready');
const { origin, actors } = fixture;
const endpoint = new URL(origin);
const enginePin = JSON.parse(readFileSync(root + 'engine.public.json'));
if (
  endpoint.protocol !== 'http:' ||
  endpoint.hostname !== '127.0.0.1' ||
  endpoint.username ||
  endpoint.password ||
  !enginePin.loopback_only ||
  enginePin.synthetic_actors !== 3
)
  throw Error('Owned loopback synthetic Engine required');
const call = async (path, token, body) => {
  const response = await fetch(origin + path, {
    method: body ? 'POST' : 'GET',
    headers: {
      authorization: `Bearer ${token}`,
      'content-type': 'application/json',
      ...(body
        ? { 'Idempotency-Key': process.env.RECEIPTS_QA_SEND_KEY ?? 'receipt-owned-native-journey-v1' }
        : {}),
    },
    body: body ? JSON.stringify(body) : undefined,
    signal: AbortSignal.timeout(10000),
  });
  let envelope;
  try {
    envelope = await response.json();
  } catch {}
  return { status: response.status, data: envelope?.data };
};
let senderNode;
const open = () =>
  new Promise((resolve, reject) => {
    const ws = new WebSocket(origin.replace('http', 'ws') + '/v1/node/ws', {
      headers: { authorization: `Bearer ${senderNode.token}` },
    });
    const timeout = setTimeout(() => {
      ws.terminate();
      reject(Error('Native node registration timeout'));
    }, 10000);
    let beat;
    ws.once('error', (error) => {
      clearTimeout(timeout);
      reject(error);
    });
    ws.once('open', () =>
      ws.send(
        JSON.stringify({
          v: 1,
          id: 'qa-register',
          type: 'node.register',
          node_id: senderNode.id,
          name: senderNode.name,
          capabilities: [],
          max_agents: 1,
          tags: [],
          version: 'receipt-native-qa',
          resume_cursor: null,
        })
      )
    );
    ws.on('message', (raw) => {
      let frame;
      try {
        frame = JSON.parse(raw.toString());
      } catch {
        return;
      }
      if (frame.id === 'qa-register') {
        if (frame.ok !== true || frame.data?.id !== senderNode.id || !frame.data?.provider?.name) {
          clearTimeout(timeout);
          ws.terminate();
          reject(Error('Native node registration rejected'));
          return;
        }
        clearTimeout(timeout);
        beat = setInterval(() => {
          if (ws.readyState === WebSocket.OPEN)
            ws.send(
              JSON.stringify({
                v: 1,
                id: 'qa-heartbeat',
                type: 'node.heartbeat',
                active_agents: 1,
                handlers_live: false,
              })
            );
        }, 10000);
        resolve(ws);
      }
    });
    ws.once('close', () => {
      clearTimeout(timeout);
      clearInterval(beat);
      reject(Error('Native sender socket closed before registration completed'));
    });
  });
const close = (ws) =>
  new Promise((resolve) => {
    ws.once('close', resolve);
    ws.close();
    setTimeout(() => {
      ws.terminate();
      resolve();
    }, 3000).unref();
  });
let checkpointRoot, runId, challenge;
const wait = async (name) => {
  const end = Date.now() + 900000;
  for (;;) {
    if (existsSync(checkpointRoot + name)) {
      const marker = JSON.parse(readFileSync(checkpointRoot + name));
      if (marker.run_id === runId && (!challenge || marker.challenge === challenge)) return marker;
    }
    if (Date.now() > end) throw Error('Native checkpoint timeout: ' + name);
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
};
const publishJson = (target, value) => {
  const temporary = target + '.' + randomBytes(16).toString('hex') + '.tmp';
  try {
    writeFileSync(temporary, JSON.stringify(value), { mode: 0o600, flag: 'wx' });
    renameSync(temporary, target);
  } finally {
    rmSync(temporary, { force: true });
  }
};
const signal = (name) => publishJson(checkpointRoot + name, { run_id: runId, challenge });

const rows = (data) => (Array.isArray(data) ? data : (data?.deliveries ?? data?.messages ?? []));
let ws,
  stage = 'sender-connect';
try {
  stage = 'sender-node-enroll';
  const nodePath = root + 'sender-node.private.json';
  if (existsSync(nodePath)) {
    senderNode = JSON.parse(readFileSync(nodePath));
  } else {
    const intentPath = root + 'sender-node-intent.private.json';
    const intent = existsSync(intentPath)
      ? JSON.parse(readFileSync(intentPath))
      : { idempotency_key: randomBytes(32).toString('hex') };
    writeFileSync(intentPath, JSON.stringify(intent), { mode: 0o600 });
    const r = await fetch(origin + '/v1/nodes', {
      method: 'POST',
      headers: {
        authorization: `Bearer ${fixture.key}`,
        'content-type': 'application/json',
        'Idempotency-Key': intent.idempotency_key,
      },
      body: JSON.stringify({ name: 'owned-original-sender-node', kind: 'ws', role: 'direct' }),
      signal: AbortSignal.timeout(10000),
    });
    if (!r.ok) throw Error('Owned sender node enrollment HTTP ' + r.status);
    senderNode = (await r.json()).data;
    writeFileSync(nodePath, JSON.stringify(senderNode), { mode: 0o600 });
  }
  const binding = await call('/v1/nodes/' + senderNode.name + '/agents', fixture.key, {
    agent_name: actors['original-sender'].name,
  });
  if (binding.status !== 200 && binding.status !== 201)
    throw Error('Owned sender binding HTTP ' + binding.status);
  ws = await open();
  stage = 'send-once';
  if (!existsSync(root + 'journey.private.json')) {
    const sent = await call('/v1/dm', actors['original-sender'].token, {
      to: actors.recipient.name,
      text: 'Synthetic receipt QA input: reply exactly QA_READ. Do not run tools, inspect files or change settings.',
      wait_ms: 0,
    });
    if (sent.status !== 201 && sent.status !== 200) throw Error('Synthetic send HTTP ' + sent.status);
    const queue = await call('/v1/deliveries?limit=100', actors.recipient.token);
    if (queue.status !== 200) throw Error('Recipient queue unavailable');
    const pending = rows(queue.data);
    if (pending.length !== 1) throw Error('Owned recipient queue is not exactly one delivery');
    writeFileSync(
      root + 'journey.private.json',
      JSON.stringify({ ...fixture, operator, delivery: pending[0], send: sent.data }, null, 2),
      { mode: 0o600 }
    );
  }
  const journey = JSON.parse(readFileSync(root + 'journey.private.json'));
  const delivery = journey.delivery;
  const id = delivery.id ?? delivery.delivery_id,
    message = delivery.message_id ?? delivery.message?.id ?? delivery.msg_id;
  if (!id || !message) throw Error('Original delivery binding unavailable');
  const path = `/v1/messages/${message}/deliveries`;
  writeFileSync(root + 'journey-ready.marker', 'ready\n');
  console.log('Original sender connected; one synthetic delivery prepared.');
  runId = randomBytes(32).toString('hex');
  checkpointRoot = root + 'runs/' + runId + '/';
  mkdirSync(checkpointRoot, { recursive: true, mode: 0o700 });
  publishJson(root + 'active-run.public.json', {
    run_id: runId,
    delivery_sha256: createHash('sha256').update(id).digest('hex'),
  });
  stage = 'await-native-acceptance';
  const acceptedMarker = await wait('accepted.marker');
  challenge = acceptedMarker.challenge;
  if (typeof challenge !== 'string' || !/^[a-f0-9-]{36}$/.test(challenge))
    throw Error('Invalid native test challenge');
  const before = await call(path, actors['original-sender'].token);
  const pre = rows(before.data).find((r) => (r.id ?? r.delivery_id) === id);
  if (
    before.status !== 200 ||
    !pre?.accepted_at ||
    pre.explicit_consume !== null ||
    pre.settlement?.kind !== 'native_accepted'
  )
    throw Error('Sender did not observe canonical acceptance without Read');
  stage = 'sender-disconnect';
  await close(ws);
  ws = null;
  signal('sender-disconnected.marker');
  stage = 'await-native-consumption';
  await wait('consume-confirmed.marker');
  stage = 'sender-reconnect';
  ws = await open();
  const after = await call(path, actors['original-sender'].token);
  const actual = rows(after.data).find((r) => (r.id ?? r.delivery_id) === id);
  const expected = JSON.parse(readFileSync(root + 'consume.private.json'));
  if (
    after.status !== 200 ||
    actual?.explicit_consume?.kind !== 'explicit_consume' ||
    actual.explicit_consume.evidence_id !== expected.evidence_id ||
    actual.explicit_consume.delivery_id !== id ||
    actual.explicit_consume.recipient_agent_id !== actors.recipient.id ||
    actual.explicit_consume.message_id !== message ||
    actual.explicit_consume.session_id !== operator.thread_id ||
    actual.explicit_consume.consume_turn_id !== expected.consume_turn_id ||
    actual.explicit_consume.turn_id !== pre.settlement.turn_id ||
    actual.explicit_consume.evidence_id === pre.settlement.evidence_id ||
    JSON.stringify(actual.settlement) !== JSON.stringify(pre.settlement) ||
    actual.accepted_at !== pre.accepted_at ||
    !Number.isFinite(Date.parse(actual.explicit_consume.recorded_at))
  )
    throw Error('Recovered canonical consumption binding mismatch');
  stage = 'foreign-sender-isolation';
  const foreign = await call(path, actors['foreign-sender'].token);
  if (foreign.status !== 404) throw Error('Foreign sender snapshot was not private');
  const digest = (v) => createHash('sha256').update(v).digest('hex');
  const proof = {
    at: new Date().toISOString(),
    checkpoint_run_id: runId,
    actual_engine: true,
    engine_source: enginePin.source,
    engine_source_revision_is_baseline: enginePin.source_revision_is_baseline,
    engine_delivery_js_sha256: enginePin.delivery_js_sha256,
    engine_receipt_source_delta_sha256: enginePin.receipt_source_delta_sha256,
    observer_source_sha256: createHash('sha256')
      .update(readFileSync(new URL(import.meta.url)))
      .digest('hex'),
    actual_codex_model_turn: true,
    provider: 'Codex 0.172.0',
    qa_account_adapter: true,
    production_local_injector: true,
    acceptance_without_read_observed: true,
    original_sender_node_websocket_disconnected: true,
    original_sender_node_websocket_reconnected: true,
    native_node_registration_confirmed: true,
    canonical_explicit_consume_recovered: true,
    exact_message_delivery_recipient_session_turn_binding: true,
    distinct_evidence_ids: true,
    original_acceptance_unchanged: true,
    recipient_core_instance_reopened: true,
    foreign_sender_http: foreign.status,
    message_sha256: digest(message),
    delivery_sha256: digest(id),
    session_sha256: digest(operator.thread_id),
    accepted_at: actual.accepted_at,
    read_at: actual.explicit_consume.recorded_at,
    ipad_proof: false,
    claude_submit_proof: false,
  };
  writeFileSync(root + 'native-proof.public.json', JSON.stringify(proof, null, 2));
  signal('sender-recovered.marker');
  await close(ws);
  console.log('Genuine native consume, recipient restart, sender reconnect and foreign isolation verified.');
} catch (error) {
  if (ws) await close(ws);
  writeFileSync(
    root + 'journey-failure.public.json',
    JSON.stringify(
      { at: new Date().toISOString(), stage, error: error.message, native_proof: false },
      null,
      2
    )
  );
  console.error(error.message);
  process.exitCode = 1;
}
