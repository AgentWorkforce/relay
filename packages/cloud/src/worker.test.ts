import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  cloudWorkerStorePath,
  downloadCloudWorkerAssignmentStorage,
  readCloudWorkerStore,
  registerCloudWorker,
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

  it('advertises the hosted runtime on heartbeat without losing worker authentication or its API base path', async () => {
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
  });

  it('runs the worker control loop with ack, running, completed, duplicate suppression, and revoke', async () => {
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
    const fetchImpl = vi.fn(async (url: URL | RequestInfo, init?: RequestInit) => {
      const requestUrl = String(url);
      const method = init?.method ?? 'GET';
      requests.push({
        url: requestUrl,
        method,
        ...(init?.body ? { body: JSON.parse(String(init.body)) as unknown } : {}),
      });

      if (requestUrl.endsWith('/heartbeat')) {
        expect(new Headers(init?.headers).get('x-agent-relay-flow-runtime')).toBe('v2');
        expect(new Headers(init?.headers).get('authorization')).toBe('Bearer ocl_wrk_secret');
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
    expect(executeAssignment).toHaveBeenCalledWith(
      expect.objectContaining({
        worker,
      })
    );
    expect(requests.filter((request) => request.url.endsWith('/ack'))).toHaveLength(1);
    expect(
      requests.filter((request) => request.url.endsWith('/status')).map((request) => request.body)
    ).toEqual([{ phase: 'running' }, { phase: 'completed', exitCode: 0, durationMs: 15, summary: 'done' }]);
  });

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

it.each([false, true])(
  'retries a lost human-wait callback without replacing its outcome (late original response: %s)',
  async (lateOriginal) => {
    const worker: CloudWorkerRecord = {
      baseUrl: 'https://cloud.test',
      workerId: 'wrk_1',
      workerToken: 'ocl_wrk_secret',
      name: 'fixture',
      heartbeatIntervalMs: 1,
      registeredAt: '2026-12-10',
      updatedAt: '2026-12-10',
    };
    const asn = assignment(payload);
    const terminal: WorkerStatusDetail[] = [];
    let rejectOriginal: ((error: Error) => void) | undefined;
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
      if (target.endsWith('/heartbeat')) return jsonResponse({ nextHeartbeatMs: 1 });
      if (target.endsWith('/status')) {
        const value = JSON.parse(String(init?.body)) as WorkerStatusDetail;
        if (value.phase === 'completed') {
          terminal.push(value);
          if (terminal.length === 1) {
            if (!lateOriginal) throw new Error('fixture lost callback');
            return await new Promise<Response>((_resolve, reject) => {
              rejectOriginal = reject;
            });
          }
          const finish = () => {
            rejectOriginal?.(new Error('fixture late lost response'));
            controller.enqueue(new TextEncoder().encode('event: revoke\ndata: {}\n\n'));
            controller.close();
          };
          // Allow the heartbeat to remove its pending map entry before the
          // original request rejects: the failure guard must use execution state.
          if (lateOriginal) setTimeout(finish, 0);
          else finish();
        }
        expect(value.phase).not.toBe('failed');
      }
      return jsonResponse({ ok: true });
    }) as typeof fetch;
    const executeAssignment = vi.fn(async () => ({
      exitCode: 3,
      result: {
        engineRunId: 'engine-fixture',
        completionReason: 'needs_human',
        humanWait: { waitId: 'human-1', question: 'Approve?', to: 'slack:U0APPROVER' },
      },
    }));
    await runCloudWorkerLoop({ worker, fetchImpl, executeAssignment });
    expect(executeAssignment).toHaveBeenCalledTimes(1);
    expect(terminal).toHaveLength(2);
    expect(terminal[1]).toEqual(terminal[0]);
  }
);
