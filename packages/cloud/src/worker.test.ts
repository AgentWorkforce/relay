import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  cloudWorkerStorePath,
  downloadCloudWorkerAssignmentStorage,
  readCloudWorkerStore,
  registerCloudWorker,
  reportCloudWorkerAssignmentStatus,
  resolveWorkerWorkflowPayload,
  runCloudWorkerLoop,
  sendCloudWorkerHeartbeat,
  streamCloudWorkerQueue,
  type CloudWorkerRecord,
  type WorkAssignmentRecord,
  type WorkerWorkflowPayload,
  type WorkerStatusDetail,
} from './worker.js';

let tmpHome: string;
let env: NodeJS.ProcessEnv;

beforeEach(() => {
  tmpHome = fs.mkdtempSync(path.join(os.tmpdir(), 'cloud-worker-test-'));
  env = { ...process.env, AGENT_RELAY_HOME: tmpHome };
});

afterEach(() => {
  fs.rmSync(tmpHome, { recursive: true, force: true });
});

async function onSupportedHost(run: () => Promise<void>): Promise<void> {
  const descriptor = Object.getOwnPropertyDescriptor(process, 'platform')!;
  try {
    Object.defineProperty(process, 'platform', { ...descriptor, value: 'linux' });
    await run();
  } finally {
    Object.defineProperty(process, 'platform', descriptor);
  }
}

function jsonResponse(body: unknown, init: ResponseInit = {}): Response {
  return new Response(JSON.stringify(body), {
    ...init,
    headers: {
      'content-type': 'application/json',
      ...(init.headers ?? {}),
    },
  });
}

function sseResponse(frames: string[]): Response {
  const encoder = new TextEncoder();
  return new Response(
    new ReadableStream<Uint8Array>({
      start(controller) {
        for (const frame of frames) {
          controller.enqueue(encoder.encode(frame));
        }
        controller.close();
      },
    }),
    {
      headers: {
        'content-type': 'text/event-stream',
      },
    }
  );
}

function assignment(
  payload: WorkerWorkflowPayload,
  overrides: Partial<WorkAssignmentRecord> = {}
): WorkAssignmentRecord {
  return {
    id: 'asn_1',
    workspaceId: payload.workspaceId,
    workerId: 'wrk_1',
    runId: payload.runId,
    workflowRef: {
      type: 'inline',
      value: JSON.stringify(payload),
    },
    status: 'assigned',
    queuedAt: '2026-06-13T00:00:00.000Z',
    assignedAt: '2026-06-13T00:00:01.000Z',
    startedAt: null,
    completedAt: null,
    queueDeadline: '2026-06-13T00:10:00.000Z',
    ...overrides,
  };
}

const payload: WorkerWorkflowPayload = {
  runId: 'run_1',
  workspaceId: 'rw_1',
  relayWorkspaceId: 'rw_relay',
  relaycastApiKey: 'rk_live_test',
  relayfileUrl: 'https://relayfile.test',
  relayfileToken: 'relay_token_secret',
  workflow: 'version: "1.0"\nworkflows: []\n',
  fileType: 'yaml',
  sourceFileType: 'yaml',
  workflowFileName: 'workflow.yaml',
};

describe('cloud worker store and API client', () => {
  it('registers a worker and stores only the returned worker token', async () => {
    const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
      expect(String(url)).toBe('https://cloud.test/api/v1/workers/register');
      expect(JSON.parse(String(init?.body))).toMatchObject({
        enrollmentToken: 'ocl_wrk_enr_secret',
        name: 'demo-worker',
      });
      return jsonResponse({
        workerId: 'wrk_1',
        workerToken: 'ocl_wrk_secret',
        heartbeatIntervalMs: 30_000,
      });
    }) as unknown as typeof fetch;

    const record = await registerCloudWorker({
      enrollmentToken: 'ocl_wrk_enr_secret',
      name: 'demo-worker',
      baseUrl: 'https://cloud.test',
      env,
      fetchImpl,
    });

    expect(record).toMatchObject({
      baseUrl: 'https://cloud.test',
      workerId: 'wrk_1',
      workerToken: 'ocl_wrk_secret',
      name: 'demo-worker',
    });

    const storeRaw = fs.readFileSync(cloudWorkerStorePath(env), 'utf-8');
    expect(storeRaw).toContain('ocl_wrk_secret');
    expect(storeRaw).not.toContain('ocl_wrk_enr_secret');
    expect(readCloudWorkerStore(env).active?.['https://cloud.test']).toBe('https://cloud.test#wrk_1');
    expect((fs.statSync(cloudWorkerStorePath(env)).mode & 0o777).toString(8)).toBe('600');
  });

  it('parses worker queue SSE events', async () => {
    const worker: CloudWorkerRecord = {
      baseUrl: 'https://cloud.test',
      workerId: 'wrk_1',
      workerToken: 'ocl_wrk_secret',
      name: 'demo-worker',
      heartbeatIntervalMs: 30_000,
      registeredAt: '2026-06-13T00:00:00.000Z',
      updatedAt: '2026-06-13T00:00:00.000Z',
    };
    const asn = assignment(payload);
    const fetchImpl = vi.fn(async () =>
      sseResponse([
        'event: ping\ndata: {}\n\n',
        `event: assignment\ndata: ${JSON.stringify(asn)}\n\n`,
        'event: revoke\ndata: {}\n\n',
      ])
    ) as unknown as typeof fetch;

    const events = [];
    for await (const event of streamCloudWorkerQueue({ worker, fetchImpl })) {
      events.push(event);
    }

    expect(events.map((event) => event.type)).toEqual(['ping', 'assignment', 'revoke']);
    expect(events[1]).toMatchObject({ type: 'assignment', assignment: { runId: 'run_1' } });
  });

  it('does not send worker tokens to cross-origin workflow URLs', async () => {
    const worker: CloudWorkerRecord = {
      baseUrl: 'https://cloud.test',
      workerId: 'wrk_1',
      workerToken: 'ocl_wrk_secret',
      name: 'demo-worker',
      heartbeatIntervalMs: 30_000,
      registeredAt: '2026-06-13T00:00:00.000Z',
      updatedAt: '2026-06-13T00:00:00.000Z',
    };
    const seenHeaders: Array<string | null> = [];
    const fetchImpl = vi.fn(async (_url: URL | RequestInfo, init?: RequestInit) => {
      seenHeaders.push(new Headers(init?.headers).get('authorization'));
      return jsonResponse(payload);
    }) as unknown as typeof fetch;

    await resolveWorkerWorkflowPayload({
      workflowRef: { type: 'url', value: 'https://workflow-cdn.test/run.json' },
      worker,
      fetchImpl,
    });

    expect(seenHeaders).toEqual([null]);
  });

  it('sends worker tokens only to same-origin workflow URLs', async () => {
    const worker: CloudWorkerRecord = {
      baseUrl: 'https://cloud.test',
      workerId: 'wrk_1',
      workerToken: 'ocl_wrk_secret',
      name: 'demo-worker',
      heartbeatIntervalMs: 30_000,
      registeredAt: '2026-06-13T00:00:00.000Z',
      updatedAt: '2026-06-13T00:00:00.000Z',
    };
    const seenHeaders: Array<string | null> = [];
    const fetchImpl = vi.fn(async (_url: URL | RequestInfo, init?: RequestInit) => {
      seenHeaders.push(new Headers(init?.headers).get('authorization'));
      return jsonResponse(payload);
    }) as unknown as typeof fetch;

    await resolveWorkerWorkflowPayload({
      workflowRef: { type: 'url', value: 'https://cloud.test/api/v1/workflows/run_1' },
      worker,
      fetchImpl,
    });

    expect(seenHeaders).toEqual(['Bearer ocl_wrk_secret']);
  });

  it('downloads assignment storage through the worker-scoped route', async () => {
    const worker: CloudWorkerRecord = {
      baseUrl: 'https://cloud.test',
      workerId: 'wrk_1',
      workerToken: 'ocl_wrk_secret',
      name: 'demo-worker',
      heartbeatIntervalMs: 30_000,
      registeredAt: '2026-06-13T00:00:00.000Z',
      updatedAt: '2026-06-13T00:00:00.000Z',
    };
    const seenHeaders: Array<string | null> = [];
    const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
      expect(String(url)).toBe(
        'https://cloud.test/api/v1/workers/wrk_1/assignments/run_1/storage/code/nested%20archive.tgz'
      );
      expect(init?.method).toBe('GET');
      seenHeaders.push(new Headers(init?.headers).get('authorization'));
      return new Response(Buffer.from('archive-bytes'));
    }) as unknown as typeof fetch;

    await expect(
      downloadCloudWorkerAssignmentStorage({
        worker,
        runId: 'run_1',
        objectKey: 'code/nested archive.tgz',
        fetchImpl,
      })
    ).resolves.toEqual(Buffer.from('archive-bytes'));
    expect(seenHeaders).toEqual(['Bearer ocl_wrk_secret']);
  });

  it('rejects invalid assignment storage keys before fetch', async () => {
    const worker: CloudWorkerRecord = {
      baseUrl: 'https://cloud.test',
      workerId: 'wrk_1',
      workerToken: 'ocl_wrk_secret',
      name: 'demo-worker',
      heartbeatIntervalMs: 30_000,
      registeredAt: '2026-06-13T00:00:00.000Z',
      updatedAt: '2026-06-13T00:00:00.000Z',
    };
    const fetchImpl = vi.fn() as unknown as typeof fetch;

    await expect(
      downloadCloudWorkerAssignmentStorage({
        worker,
        runId: 'run_1',
        objectKey: '../code.tgz',
        fetchImpl,
      })
    ).rejects.toThrow('Worker assignment storage object key is invalid.');
    expect(fetchImpl).not.toHaveBeenCalled();
  });

  it('accepts a payload without relayfileToken (self-hosted Control without Relayfile)', async () => {
    const { relayfileToken: _omitted, ...withoutToken } = payload;
    const resolved = await resolveWorkerWorkflowPayload({
      workflowRef: { type: 'inline', value: JSON.stringify({ ...withoutToken, relayfileUrl: '' }) },
    });
    expect(resolved.relayfileToken).toBeUndefined();
  });

  it('still rejects a non-string relayfileToken', async () => {
    await expect(
      resolveWorkerWorkflowPayload({
        workflowRef: { type: 'inline', value: JSON.stringify({ ...payload, relayfileToken: 42 }) },
      })
    ).rejects.toThrow('Resolved worker workflow payload is invalid.');
  });

  it('rejects workflow payloads without a valid sourceFileType', async () => {
    const invalidPayload = { ...payload, sourceFileType: undefined };

    await expect(
      resolveWorkerWorkflowPayload({
        workflowRef: { type: 'inline', value: JSON.stringify(invalidPayload) },
      })
    ).rejects.toThrow('Resolved worker workflow payload is invalid.');
  });

  it('falls back when Cloud returns an invalid heartbeat interval', async () => {
    const worker: CloudWorkerRecord = {
      baseUrl: 'https://cloud.test',
      workerId: 'wrk_1',
      workerToken: 'ocl_wrk_secret',
      name: 'demo-worker',
      heartbeatIntervalMs: 45_000,
      registeredAt: '2026-06-13T00:00:00.000Z',
      updatedAt: '2026-06-13T00:00:00.000Z',
    };
    const fetchImpl = vi.fn(async () =>
      jsonResponse({ ok: true, nextHeartbeatMs: -1000 })
    ) as unknown as typeof fetch;

    await expect(sendCloudWorkerHeartbeat({ worker, fetchImpl })).resolves.toEqual({
      nextHeartbeatMs: 45_000,
    });
  });

  it('advertises the hosted runtime on heartbeat without losing worker authentication or its API base path', async () =>
    onSupportedHost(async () => {
      const worker: CloudWorkerRecord = {
        baseUrl: 'https://cloud.test/cloud',
        workerId: 'wrk_1',
        workerToken: 'fixture-worker',
        name: 'fixture',
        heartbeatIntervalMs: 30000,
        registeredAt: '',
        updatedAt: '',
      };
      const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
        expect(String(url)).toBe('https://cloud.test/cloud/api/v1/workers/wrk_1/heartbeat');
        const headers = new Headers(init?.headers);
        expect(headers.get('authorization')).toBe('Bearer fixture-worker');
        expect(headers.get('x-agent-relay-flow-runtime')).toBe('v2');
        return jsonResponse({ nextHeartbeatMs: 30000 });
      }) as unknown as typeof fetch;
      await sendCloudWorkerHeartbeat({ worker, fetchImpl, flowRuntimeV2: true });
    }));

  it('runs the worker control loop with ack, running, completed, duplicate suppression, and revoke', async () =>
    onSupportedHost(async () => {
      const worker: CloudWorkerRecord = {
        baseUrl: 'https://cloud.test',
        workerId: 'wrk_1',
        workerToken: 'ocl_wrk_secret',
        name: 'demo-worker',
        heartbeatIntervalMs: 60_000,
        registeredAt: '2026-06-13T00:00:00.000Z',
        updatedAt: '2026-06-13T00:00:00.000Z',
      };
      const asn = assignment(payload);
      const requests: Array<{ url: string; method: string; body?: unknown }> = [];
      const heartbeatHeaders: Headers[] = [];
      const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
        const requestUrl = String(url);
        const method = init?.method ?? 'GET';
        requests.push({
          url: requestUrl,
          method,
          ...(init?.body ? { body: JSON.parse(String(init.body)) as unknown } : {}),
        });

        if (requestUrl.endsWith('/heartbeat')) {
          heartbeatHeaders.push(new Headers(init?.headers));
          return jsonResponse({ ok: true, nextHeartbeatMs: 60_000 });
        }
        if (requestUrl.endsWith('/queue')) {
          return sseResponse([
            `event: assignment\ndata: ${JSON.stringify(asn)}\n\n`,
            `event: assignment\ndata: ${JSON.stringify(asn)}\n\n`,
            'event: revoke\ndata: {}\n\n',
          ]);
        }
        if (requestUrl.endsWith('/ack')) {
          return jsonResponse({ ok: true, status: 'assigned' });
        }
        if (requestUrl.endsWith('/status')) {
          return jsonResponse({ ok: true, status: 'running' });
        }
        return jsonResponse({ error: 'unexpected' }, { status: 500 });
      }) as unknown as typeof fetch;
      const executeAssignment = vi.fn(async () => ({
        exitCode: 0,
        durationMs: 15,
        summary: 'done',
      }));

      await runCloudWorkerLoop({
        worker,
        flowRuntimeV2: true,
        fetchImpl,
        executeAssignment,
        log: () => undefined,
      });

      expect(executeAssignment).toHaveBeenCalledTimes(1);
      expect(heartbeatHeaders.length).toBeGreaterThan(0);
      for (const headers of heartbeatHeaders) {
        expect(headers.get('x-agent-relay-flow-runtime')).toBe('v2');
        expect(headers.get('authorization')).toBe('Bearer ocl_wrk_secret');
      }
      expect(executeAssignment).toHaveBeenCalledWith(
        expect.objectContaining({
          worker,
        })
      );
      expect(requests.filter((request) => request.url.endsWith('/ack'))).toHaveLength(1);
      expect(
        requests.filter((request) => request.url.endsWith('/status')).map((request) => request.body)
      ).toEqual([{ phase: 'running' }, { phase: 'completed', exitCode: 0, durationMs: 15, summary: 'done' }]);
    }));

  it('does not suppress redelivered assignments when ack fails first', async () => {
    const worker: CloudWorkerRecord = {
      baseUrl: 'https://cloud.test',
      workerId: 'wrk_1',
      workerToken: 'ocl_wrk_secret',
      name: 'demo-worker',
      heartbeatIntervalMs: 60_000,
      registeredAt: '2026-06-13T00:00:00.000Z',
      updatedAt: '2026-06-13T00:00:00.000Z',
    };
    const asn = assignment(payload);
    let ackAttempts = 0;
    const fetchImpl = vi.fn(async (url: URL | RequestInfo) => {
      const requestUrl = String(url);
      if (requestUrl.endsWith('/heartbeat')) {
        return jsonResponse({ ok: true, nextHeartbeatMs: 60_000 });
      }
      if (requestUrl.endsWith('/queue')) {
        return sseResponse([
          `event: assignment\ndata: ${JSON.stringify(asn)}\n\n`,
          `event: assignment\ndata: ${JSON.stringify(asn)}\n\n`,
          'event: revoke\ndata: {}\n\n',
        ]);
      }
      if (requestUrl.endsWith('/ack')) {
        ackAttempts += 1;
        if (ackAttempts === 1) {
          return jsonResponse({ error: 'temporary ack failure' }, { status: 503 });
        }
      }
      return jsonResponse({ ok: true });
    }) as unknown as typeof fetch;
    const executeAssignment = vi.fn(async () => ({ exitCode: 0, durationMs: 15 }));

    await runCloudWorkerLoop({
      worker,
      fetchImpl,
      executeAssignment,
      log: () => undefined,
      sleep: async () => undefined,
    });

    expect(ackAttempts).toBe(2);
    expect(executeAssignment).toHaveBeenCalledTimes(1);
  });

  it('reports unsupported assignments as failed instead of hanging or skipping', async () => {
    const worker: CloudWorkerRecord = {
      baseUrl: 'https://cloud.test',
      workerId: 'wrk_1',
      workerToken: 'ocl_wrk_secret',
      name: 'demo-worker',
      heartbeatIntervalMs: 60_000,
      registeredAt: '2026-06-13T00:00:00.000Z',
      updatedAt: '2026-06-13T00:00:00.000Z',
    };
    const unsupportedPayload = {
      ...payload,
      runId: 'run_unsupported',
      s3CodeKey: 'code/archive.tgz',
    };
    const asn = assignment(unsupportedPayload, { runId: 'run_unsupported' });
    const requests: Array<{ url: string; body?: unknown }> = [];
    const logs: string[] = [];
    const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
      const requestUrl = String(url);
      requests.push({
        url: requestUrl,
        ...(init?.body ? { body: JSON.parse(String(init.body)) as unknown } : {}),
      });

      if (requestUrl.endsWith('/heartbeat')) {
        return jsonResponse({ ok: true, nextHeartbeatMs: 60_000 });
      }
      if (requestUrl.endsWith('/queue')) {
        return sseResponse([
          `event: assignment\ndata: ${JSON.stringify(asn)}\n\n`,
          'event: revoke\ndata: {}\n\n',
        ]);
      }
      return jsonResponse({ ok: true });
    }) as unknown as typeof fetch;

    await runCloudWorkerLoop({
      worker,
      fetchImpl,
      executeAssignment: vi.fn(async () => {
        throw new Error('Unsupported worker assignment payload: s3CodeKey code mount');
      }),
      log: (message) => logs.push(message),
    });

    expect(requests.filter((request) => request.url.endsWith('/ack'))).toHaveLength(1);
    expect(
      requests.filter((request) => request.url.endsWith('/status')).map((request) => request.body)
    ).toEqual([
      { phase: 'running' },
      {
        phase: 'failed',
        exitCode: 1,
        durationMs: expect.any(Number),
        error: 'Unsupported worker assignment payload: s3CodeKey code mount',
        summary: 'Worker assignment failed.',
      },
    ]);
    expect(logs).toContain(
      'Assignment run_unsupported failed: Unsupported worker assignment payload: s3CodeKey code mount'
    );
  });

  it('logs timeout events and reconnects a dropped queue stream', async () => {
    const worker: CloudWorkerRecord = {
      baseUrl: 'https://cloud.test',
      workerId: 'wrk_1',
      workerToken: 'ocl_wrk_secret',
      name: 'demo-worker',
      heartbeatIntervalMs: 60_000,
      registeredAt: '2026-06-13T00:00:00.000Z',
      updatedAt: '2026-06-13T00:00:00.000Z',
    };
    const timedOut = assignment({ ...payload, runId: 'run_timeout' }, { runId: 'run_timeout' });
    const logs: string[] = [];
    let queueAttempts = 0;
    const fetchImpl = vi.fn(async (url: URL | RequestInfo) => {
      const requestUrl = String(url);
      if (requestUrl.endsWith('/heartbeat')) {
        return jsonResponse({ ok: true, nextHeartbeatMs: 60_000 });
      }
      if (requestUrl.endsWith('/queue')) {
        queueAttempts += 1;
        if (queueAttempts === 1) {
          return jsonResponse({ error: 'temporary' }, { status: 503 });
        }
        return sseResponse([
          `event: timeout\ndata: ${JSON.stringify(timedOut)}\n\n`,
          'event: revoke\ndata: {}\n\n',
        ]);
      }
      return jsonResponse({ ok: true });
    }) as unknown as typeof fetch;

    await runCloudWorkerLoop({
      worker,
      fetchImpl,
      executeAssignment: vi.fn(),
      log: (message) => logs.push(message),
      sleep: async () => undefined,
    });

    expect(queueAttempts).toBe(2);
    expect(logs).toContain('Worker queue disconnected: temporary');
    expect(logs).toContain('Assignment run_timeout timed out before execution.');
    expect(logs).toContain('Worker was revoked by Cloud; stopping.');
  });
});

function reportingWorker(): CloudWorkerRecord {
  return {
    baseUrl: 'https://cloud.test',
    workerId: 'wrk_1',
    workerToken: 'ocl_wrk_secret',
    name: 'fixture',
    heartbeatIntervalMs: 1,
    registeredAt: '2026-12-10',
    updatedAt: '2026-12-10',
  };
}
const parkedResult = {
  exitCode: 3,
  result: {
    engineRunId: 'engine-fixture',
    completionReason: 'needs_human',
    humanWait: { waitId: 'human-1', question: 'Approve?', to: 'slack:U0APPROVER' },
  },
};

it.each([false, true])(
  'retries exact outcomes only after a first send fails (delayed first response: %s)',
  async (delayed) => {
    const worker = reportingWorker();
    const asn = assignment(payload);
    const statuses: WorkerStatusDetail[] = [];
    const sendsWhileFirstPending: number[] = [];
    let rejectFirst: (() => void) | undefined;
    let controller: ReadableStreamDefaultController<Uint8Array>;
    const queue = new ReadableStream<Uint8Array>({
      start(c) {
        controller = c;
        c.enqueue(new TextEncoder().encode(`event: assignment\ndata: ${JSON.stringify(asn)}\n\n`));
      },
    });
    const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
      const target = String(url);
      if (target.endsWith('/queue'))
        return new Response(queue, { headers: { 'content-type': 'text/event-stream' } });
      if (target.endsWith('/heartbeat')) {
        if (rejectFirst) {
          sendsWhileFirstPending.push(statuses.filter((s) => s.phase === 'completed').length);
          const reject = rejectFirst;
          rejectFirst = undefined;
          setTimeout(reject, 0);
        }
        return jsonResponse({ nextHeartbeatMs: 1 });
      }
      if (target.endsWith('/status')) {
        const status = JSON.parse(String(init?.body)) as WorkerStatusDetail;
        statuses.push(status);
        if (status.phase === 'completed') {
          const count = statuses.filter((s) => s.phase === 'completed').length;
          if (count === 1) {
            if (!delayed) throw new Error('fixture lost first response');
            return await new Promise<Response>((_resolve, reject) => {
              rejectFirst = () => reject(new Error('fixture delayed first rejection'));
            });
          }
          controller.enqueue(new TextEncoder().encode('event: revoke\ndata: {}\n\n'));
          controller.close();
        }
      }
      return jsonResponse({ ok: true });
    }) as typeof fetch;
    const executeAssignment = vi.fn(async () => parkedResult);
    await runCloudWorkerLoop({ worker, fetchImpl, executeAssignment });
    expect(executeAssignment).toHaveBeenCalledTimes(1);
    expect(statuses.map((s) => s.phase)).toEqual(['running', 'completed', 'completed']);
    expect(statuses[2]).toEqual(statuses[1]);
    if (delayed) expect(sendsWhileFirstPending).toEqual([1]);
  }
);

it.each([false, true])(
  'one-shot workers retry a saved terminal outcome and surface exhausted delivery (permanent: %s)',
  async (permanent) => {
    const worker = { ...reportingWorker(), heartbeatIntervalMs: 60_000 };
    const statuses: WorkerStatusDetail[] = [];
    const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
      const target = String(url);
      if (target.endsWith('/queue'))
        return sseResponse([`event: assignment\ndata: ${JSON.stringify(assignment(payload))}\n\n`]);
      if (target.endsWith('/heartbeat')) return jsonResponse({ nextHeartbeatMs: 60_000 });
      if (target.endsWith('/status')) {
        const status = JSON.parse(String(init?.body)) as WorkerStatusDetail;
        statuses.push(status);
        if (
          status.phase === 'completed' &&
          (permanent || statuses.filter((s) => s.phase === 'completed').length === 1)
        )
          return jsonResponse({ error: 'fixture unavailable' }, { status: 503 });
      }
      return jsonResponse({ ok: true });
    }) as typeof fetch;
    const executeAssignment = vi.fn(async () => parkedResult);
    const result = runCloudWorkerLoop({
      worker,
      fetchImpl,
      executeAssignment,
      once: true,
      sleep: async () => undefined,
    });
    if (permanent) await expect(result).rejects.toThrow('worker_terminal_report_unconfirmed');
    else await result;
    expect(executeAssignment).toHaveBeenCalledTimes(1);
    expect(statuses.map((s) => s.phase)).toEqual(
      permanent ? ['running', 'completed', 'completed', 'completed'] : ['running', 'completed', 'completed']
    );
    for (const status of statuses.filter((s) => s.phase === 'completed')) expect(status).toEqual(statuses[1]);
  }
);

it('aborts the active terminal retry and starts no more reports during shutdown', async () => {
  const worker = reportingWorker();
  const abort = new AbortController();
  const statuses: WorkerStatusDetail[] = [];
  const attempts = new Map<string, number>();
  let retryStarted = false;
  let retryAborted = false;
  let controller: ReadableStreamDefaultController<Uint8Array>;
  const queue = new ReadableStream<Uint8Array>({
    start(c) {
      controller = c;
      for (let n = 0; n < 3; n++)
        c.enqueue(
          new TextEncoder().encode(
            `event: assignment\ndata: ${JSON.stringify(assignment({ ...payload, runId: 'run_' + n }))}\n\n`
          )
        );
    },
  });
  const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
    const target = String(url);
    if (target.endsWith('/queue')) {
      init?.signal?.addEventListener('abort', () => controller.close(), { once: true });
      return new Response(queue, { headers: { 'content-type': 'text/event-stream' } });
    }
    if (target.endsWith('/heartbeat')) return jsonResponse({ nextHeartbeatMs: 5 });
    if (target.endsWith('/status')) {
      const status = JSON.parse(String(init?.body)) as WorkerStatusDetail;
      statuses.push(status);
      if (status.phase === 'completed') {
        const count = (attempts.get(target) ?? 0) + 1;
        attempts.set(target, count);
        if (count === 1) return jsonResponse({ error: 'fixture unavailable' }, { status: 503 });
        retryStarted = true;
        return await new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener(
            'abort',
            () => {
              retryAborted = true;
              reject(new Error('fixture aborted'));
            },
            { once: true }
          );
        });
      }
    }
    return jsonResponse({ ok: true });
  }) as typeof fetch;
  const looping = runCloudWorkerLoop({
    worker,
    fetchImpl,
    executeAssignment: async () => parkedResult,
    signal: abort.signal,
  });
  await vi.waitFor(() => expect(retryStarted).toBe(true));
  const count = statuses.length;
  abort.abort();
  await looping;
  expect(retryAborted).toBe(true);
  expect(statuses).toHaveLength(count);
});

it('reports a parked outcome then halts the worker when runtime shutdown is unconfirmed', async () => {
  const worker = reportingWorker();
  const statuses: WorkerStatusDetail[] = [];
  const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
    const target = String(url);
    if (target.endsWith('/queue'))
      return sseResponse([
        `event: assignment\ndata: ${JSON.stringify(assignment(payload))}\n\n`,
        `event: assignment\ndata: ${JSON.stringify(assignment({ ...payload, runId: 'must-not-run' }))}\n\n`,
      ]);
    if (target.endsWith('/heartbeat')) return jsonResponse({ nextHeartbeatMs: 60_000 });
    if (target.endsWith('/status')) statuses.push(JSON.parse(String(init?.body)) as WorkerStatusDetail);
    return jsonResponse({ ok: true });
  }) as typeof fetch;
  const executeAssignment = vi.fn(async () => ({
    ...parkedResult,
    result: { ...parkedResult.result, workerCleanupWarnings: ['worker_runtime_stop_unconfirmed'] },
  }));
  await expect(runCloudWorkerLoop({ worker, fetchImpl, executeAssignment })).rejects.toThrow(
    'worker_runtime_stop_unconfirmed'
  );
  expect(executeAssignment).toHaveBeenCalledTimes(1);
  expect(statuses.map((value) => value.phase)).toEqual(['running', 'completed']);
  expect(statuses[1]?.result).toMatchObject({
    completionReason: 'needs_human',
    workerCleanupWarnings: ['worker_runtime_stop_unconfirmed'],
  });
});

it.each([NaN, Infinity, -1, 0, 1.9, Number.MAX_SAFE_INTEGER])(
  'normalizes terminal request timeout %s',
  async (timeoutMs) => {
    const timeouts: number[] = [];
    const original = AbortSignal.timeout.bind(AbortSignal);
    const spy = vi.spyOn(AbortSignal, 'timeout').mockImplementation((ms) => {
      timeouts.push(ms);
      return original(ms);
    });
    try {
      await reportCloudWorkerAssignmentStatus({
        worker: reportingWorker(),
        runId: 'run-fixture',
        status: { phase: 'completed' },
        timeoutMs,
        fetchImpl: vi.fn(async () => jsonResponse({ ok: true })) as typeof fetch,
      });
    } finally {
      spy.mockRestore();
    }
    expect(timeouts).toEqual([
      Number.isFinite(timeoutMs) && timeoutMs > 0
        ? Math.min(30000, Math.max(1, Math.floor(timeoutMs)))
        : 30000,
    ]);
  }
);

it.each([false, true])(
  'gives the first committed report exactly3s shutdown grace (stalled request: %s)',
  async (stalled) => {
    const abort = new AbortController();
    const statuses: WorkerStatusDetail[] = [];
    const signals: AbortSignal[] = [];
    const timeoutValues: number[] = [];
    vi.useFakeTimers();
    const timeoutSpy = vi.spyOn(AbortSignal, 'timeout').mockImplementation((ms) => {
      timeoutValues.push(ms);
      const timeout = new AbortController();
      setTimeout(() => timeout.abort(new Error('fixture timeout')), ms);
      return timeout.signal;
    });
    const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
      const target = String(url);
      if (target.endsWith('/queue'))
        return sseResponse([`event: assignment\ndata: ${JSON.stringify(assignment(payload))}\n\n`]);
      if (target.endsWith('/heartbeat')) return jsonResponse({ nextHeartbeatMs: 60000 });
      if (target.endsWith('/status')) {
        const status = JSON.parse(String(init?.body)) as WorkerStatusDetail;
        statuses.push(status);
        if (status.phase === 'completed') {
          signals.push(init!.signal!);
          if (stalled)
            return await new Promise<Response>((_resolve, reject) => {
              init!.signal!.addEventListener('abort', () => reject(new Error('fixture terminal timeout')), {
                once: true,
              });
            });
        }
      }
      return jsonResponse({ ok: true });
    }) as typeof fetch;
    try {
      const running = runCloudWorkerLoop({
        worker: reportingWorker(),
        signal: abort.signal,
        fetchImpl,
        executeAssignment: async () => {
          abort.abort();
          return parkedResult;
        },
      });
      await vi.advanceTimersByTimeAsync(0);
      expect(statuses.map((s) => s.phase)).toEqual(['running', 'completed']);
      expect(statuses[1]?.result).toEqual(parkedResult.result);
      expect(timeoutValues).toEqual([30000, 3000, 30000]);
      expect(signals[0]?.aborted).toBe(false);
      if (stalled) {
        await vi.advanceTimersByTimeAsync(2999);
        expect(signals[0]?.aborted).toBe(false);
        await vi.advanceTimersByTimeAsync(1);
        expect(signals[0]?.aborted).toBe(true);
      }
      await running;
      expect(statuses.map((s) => s.phase)).toEqual(['running', 'completed']);
    } finally {
      timeoutSpy.mockRestore();
      vi.useRealTimers();
    }
  }
);

it('suppresses hosted capability on unsupported hosts even when SDK callers request it', async () => {
  const descriptor = Object.getOwnPropertyDescriptor(process, 'platform')!;
  const requests: Array<{ url: string; init?: RequestInit }> = [];
  const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
    requests.push({ url: String(url), init });
    return jsonResponse(
      String(url).endsWith('/register')
        ? { workerId: 'wrk_1', workerToken: 'fixture-worker', heartbeatIntervalMs: 30000 }
        : { nextHeartbeatMs: 30000 }
    );
  }) as typeof fetch;
  try {
    Object.defineProperty(process, 'platform', { ...descriptor, value: 'win32' });
    await registerCloudWorker({
      enrollmentToken: 'fixture-enrollment',
      name: 'fixture',
      baseUrl: 'https://cloud.test',
      env,
      hostInfo: { flowRuntimeV2: true },
      fetchImpl,
    });
    await sendCloudWorkerHeartbeat({ worker: reportingWorker(), flowRuntimeV2: true, fetchImpl });
  } finally {
    Object.defineProperty(process, 'platform', descriptor);
  }
  expect(JSON.parse(String(requests[0]?.init?.body)).hostInfo.flowRuntimeV2).toBe(false);
  expect(new Headers(requests[1]?.init?.headers).has('x-agent-relay-flow-runtime')).toBe(false);
});

it.each([false, true])(
  'keeps normal first-report30s deadline and adds grace only after shutdown (shutdown: %s)',
  async (shutdown) => {
    vi.useFakeTimers();
    const timeoutValues: number[] = [];
    const timeoutSpy = vi.spyOn(AbortSignal, 'timeout').mockImplementation((ms) => {
      timeoutValues.push(ms);
      const c = new AbortController();
      setTimeout(() => c.abort(), ms);
      return c.signal;
    });
    const abort = new AbortController();
    let terminalSignal: AbortSignal | undefined;
    let complete: ((r: Response) => void) | undefined;
    const statuses: WorkerStatusDetail[] = [];
    const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
      const target = String(url);
      if (target.endsWith('/queue'))
        return sseResponse([
          `event: assignment\ndata: ${JSON.stringify(assignment(payload))}\n\n`,
          'event: revoke\ndata: {}\n\n',
        ]);
      if (target.endsWith('/heartbeat')) return jsonResponse({ nextHeartbeatMs: 60000 });
      if (target.endsWith('/status')) {
        const status = JSON.parse(String(init?.body)) as WorkerStatusDetail;
        statuses.push(status);
        if (status.phase === 'completed') {
          terminalSignal = init!.signal!;
          return await new Promise<Response>((resolve, reject) => {
            complete = resolve;
            terminalSignal!.addEventListener('abort', () => reject(new Error('fixture timeout')), {
              once: true,
            });
          });
        }
      }
      return jsonResponse({ ok: true });
    }) as typeof fetch;
    try {
      const running = runCloudWorkerLoop({
        worker: reportingWorker(),
        fetchImpl,
        signal: abort.signal,
        executeAssignment: async () => parkedResult,
      });
      await vi.advanceTimersByTimeAsync(0);
      expect(timeoutValues).toEqual([30000, 30000]);
      await vi.advanceTimersByTimeAsync(1000);
      if (shutdown) {
        abort.abort();
        expect(timeoutValues).toEqual([30000, 30000, 3000]);
        await vi.advanceTimersByTimeAsync(2999);
        expect(terminalSignal?.aborted).toBe(false);
        await vi.advanceTimersByTimeAsync(1);
        expect(terminalSignal?.aborted).toBe(true);
      } else {
        await vi.advanceTimersByTimeAsync(3000);
        expect(terminalSignal?.aborted).toBe(false);
        complete!(jsonResponse({ ok: true }));
      }
      await running;
      expect(statuses.map((v) => v.phase)).toEqual(['running', 'completed']);
    } finally {
      timeoutSpy.mockRestore();
      vi.useRealTimers();
    }
  }
);
