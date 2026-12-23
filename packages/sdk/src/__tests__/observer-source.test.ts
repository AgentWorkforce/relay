import { afterEach, describe, expect, it, vi } from 'vitest';

const relaycastMocks = vi.hoisted(() => {
  const relayCast = vi.fn();
  return { relayCast };
});

vi.mock('@relaycast/sdk', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@relaycast/sdk')>();
  return { ...actual, RelayCast: relaycastMocks.relayCast };
});

import { AgentRelay } from '../index.js';
import { createObserverEventSource, type ObserverLiveStream } from '../messaging/observer-source.js';
import type { RelayMessaging, RelayMessagingEvent } from '../messaging/index.js';

function createFakeLiveStream() {
  const handlers = new Set<(event: unknown) => void>();
  const stream: ObserverLiveStream = {
    connect: vi.fn(),
    disconnect: vi.fn(),
    on: {
      any: (handler: (event: unknown) => void) => {
        handlers.add(handler);
        return () => handlers.delete(handler);
      },
    },
  };
  return {
    stream,
    emit: (event: unknown) => {
      for (const handler of [...handlers]) handler(event);
    },
  };
}

/** Raw server frame as the live observer WS delivers it. */
function liveFrame(messageId: string, seq?: number): Record<string, unknown> {
  return {
    type: 'message.created',
    channel: 'general',
    message: { id: messageId, text: `text-${messageId}` },
    ...(seq !== undefined ? { seq } : {}),
  };
}

/** Durable event-log row as GET /v1/workspace/events returns it. */
function logRow(seq: number, messageId: string): Record<string, unknown> {
  return {
    seq,
    type: 'message.created',
    channel_id: 'c1',
    payload: liveFrame(messageId),
    created_at: '2026-07-02T00:00:00Z',
  };
}

function jsonResponse(events: Record<string, unknown>[], latestSeq: number, nextSince?: number) {
  return {
    ok: true,
    status: 200,
    json: async () => ({
      ok: true,
      data: {
        events,
        latest_seq: latestSeq,
        ...(nextSince !== undefined ? { next_since: nextSince } : {}),
      },
    }),
  } as Response;
}

/** Deliver headers immediately but keep the body open until the fetch is aborted. */
const STALLED_BODY_FETCH: typeof fetch = async (_input, init) => {
  const signal = init?.signal;
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      signal?.addEventListener('abort', () => controller.error(signal.reason), { once: true });
    },
  });
  return new Response(body);
};

/** Serve pages of the given log rows keyed off the `since` query parameter. */
function createBackfillFetch(rows: Record<string, unknown>[], latestSeq?: number) {
  const latest = latestSeq ?? (rows.length > 0 ? (rows[rows.length - 1].seq as number) : 0);
  return vi.fn(async (input: RequestInfo | URL) => {
    const url = new URL(String(input));
    const since = Number(url.searchParams.get('since') ?? '0');
    const limit = Number(url.searchParams.get('limit') ?? '500');
    const page = rows.filter((row) => (row.seq as number) > since).slice(0, limit);
    return jsonResponse(page, latest);
  }) as unknown as typeof fetch;
}

async function settle(): Promise<void> {
  // Let the async backfill loop (fetch + json awaits) run to completion.
  for (let i = 0; i < 10; i += 1) await Promise.resolve();
  await new Promise((resolve) => setTimeout(resolve, 0));
}

function collect(source: ReturnType<typeof createObserverEventSource>) {
  const received: RelayMessagingEvent[] = [];
  source.on('any', (event) => {
    received.push(event);
  });
  return received;
}

function messageIds(events: RelayMessagingEvent[]): string[] {
  return events
    .filter((event) => event.type === 'messageCreated')
    .map((event) => (event as Extract<RelayMessagingEvent, { type: 'messageCreated' }>).message.messageId);
}

afterEach(() => {
  relaycastMocks.relayCast.mockReset();
  vi.unstubAllGlobals();
});

describe('createObserverEventSource', () => {
  it('advances the cursor via next_since when a scoped page is fully filtered', async () => {
    // Server consumed rows 1-3 (hidden for this token) and reports
    // next_since=3 with an empty page; the visible row 4 arrives on the next
    // page. Without next_since the loop would stall on zero progress.
    const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
      const url = new URL(String(input));
      const since = Number(url.searchParams.get('since') ?? '0');
      if (since < 3) return jsonResponse([], 4, 3);
      if (since < 4) return jsonResponse([logRow(4, 'visible')], 4, 4);
      return jsonResponse([], 4, since);
    }) as unknown as typeof fetch;

    const cursors: number[] = [];
    const source = createObserverEventSource({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
      fetch: fetchImpl,
      createLiveStream: () => createFakeLiveStream().stream,
      onCursor: (seq) => cursors.push(seq),
    });
    const received = collect(source);
    source.connect();
    await settle();

    expect(messageIds(received)).toEqual(['visible']);
    // The cursor advanced through the hidden window (3) and the visible row (4).
    expect(cursors).toEqual([3, 4]);
  });

  it('backfills from the log, then merges buffered live frames deduped and ordered by seq', async () => {
    const live = createFakeLiveStream();
    let releaseBackfill!: () => void;
    const gate = new Promise<void>((resolve) => {
      releaseBackfill = resolve;
    });
    const rows = [logRow(1, 'm1'), logRow(2, 'm2'), logRow(3, 'm3')];
    const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
      await gate;
      const url = new URL(String(input));
      const since = Number(url.searchParams.get('since') ?? '0');
      return jsonResponse(
        rows.filter((row) => (row.seq as number) > since),
        3
      );
    }) as unknown as typeof fetch;

    const cursors: number[] = [];
    const source = createObserverEventSource({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
      createLiveStream: () => live.stream,
      fetch: fetchImpl,
      onCursor: (seq) => cursors.push(seq),
    });
    const received = collect(source);

    source.connect();
    expect(live.stream.connect).toHaveBeenCalledTimes(1);

    // Live frames arrive while the backfill is in flight: seq 4/3 buffered
    // out of order, seq 3 is also covered by the backfill.
    live.emit(liveFrame('m4', 4));
    live.emit(liveFrame('m3', 3));
    expect(received).toHaveLength(0);

    releaseBackfill();
    await settle();

    expect(messageIds(received)).toEqual(['m1', 'm2', 'm3', 'm4']);
    expect(cursors).toEqual([1, 2, 3, 4]);
  });

  it('paginates the backfill until latest_seq', async () => {
    const live = createFakeLiveStream();
    const rows = [logRow(1, 'm1'), logRow(2, 'm2'), logRow(3, 'm3'), logRow(4, 'm4')];
    const fetchImpl = createBackfillFetch(rows);

    const source = createObserverEventSource({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
      createLiveStream: () => live.stream,
      fetch: fetchImpl,
      backfillPageSize: 2,
    });
    const received = collect(source);

    source.connect();
    await settle();

    const calls = (fetchImpl as unknown as ReturnType<typeof vi.fn>).mock.calls.map((call) =>
      String(call[0])
    );
    expect(calls).toEqual([
      'https://api.example.test/v1/workspace/events?since=0&limit=2',
      'https://api.example.test/v1/workspace/events?since=2&limit=2',
    ]);
    expect(messageIds(received)).toEqual(['m1', 'm2', 'm3', 'm4']);
  });

  it('resumes from sinceSeq and skips already-seen events', async () => {
    const live = createFakeLiveStream();
    const rows = [logRow(3, 'm3'), logRow(4, 'm4')];
    const fetchImpl = createBackfillFetch(rows, 4);

    const source = createObserverEventSource({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
      sinceSeq: 2,
      createLiveStream: () => live.stream,
      fetch: fetchImpl,
    });
    const received = collect(source);

    source.connect();
    await settle();

    const firstUrl = String((fetchImpl as unknown as ReturnType<typeof vi.fn>).mock.calls[0][0]);
    expect(firstUrl).toContain('since=2');
    expect(messageIds(received)).toEqual(['m3', 'm4']);
  });

  it('dedupes live frames at or below the cursor and passes seq-less frames through', async () => {
    const live = createFakeLiveStream();
    const fetchImpl = createBackfillFetch([logRow(1, 'm1'), logRow(2, 'm2')]);

    const source = createObserverEventSource({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
      createLiveStream: () => live.stream,
      fetch: fetchImpl,
    });
    const received = collect(source);

    source.connect();
    await settle();

    live.emit(liveFrame('m2', 2)); // duplicate of a backfilled event
    live.emit(liveFrame('m3', 3));
    live.emit(liveFrame('m3', 3)); // duplicate live redelivery
    live.emit(liveFrame('m-live-only')); // log append failed: no seq, live-only
    live.emit({ type: 'open' }); // transport frames have no seq

    expect(messageIds(received)).toEqual(['m1', 'm2', 'm3', 'm-live-only']);
    expect(received.some((event) => event.type === 'connected')).toBe(true);
  });

  it('sends the observer token as a bearer on backfill requests', async () => {
    const live = createFakeLiveStream();
    const fetchImpl = createBackfillFetch([]);

    createObserverEventSource({
      observerToken: 'ot_live_secret',
      baseUrl: 'https://api.example.test',
      createLiveStream: () => live.stream,
      fetch: fetchImpl,
    }).connect();
    await settle();

    const init = (fetchImpl as unknown as ReturnType<typeof vi.fn>).mock.calls[0][1] as RequestInit;
    expect(init.headers).toEqual({ Authorization: 'Bearer ot_live_secret' });
  });

  it.each([404, 503])('cancels the unread HTTP %i body and falls back to live delivery', async (status) => {
    const live = createFakeLiveStream();
    const cancel = vi.fn();
    const body = new ReadableStream<Uint8Array>({ cancel });
    const onError = vi.fn();
    const cursors: number[] = [];

    const source = createObserverEventSource({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
      createLiveStream: () => live.stream,
      fetch: async () => new Response(body, { status }),
      onError,
      onCursor: (seq) => cursors.push(seq),
    });
    const received = collect(source);

    source.connect();
    live.emit(liveFrame('m1', 1));
    await settle();
    live.emit(liveFrame('m2', 2));

    expect(messageIds(received)).toEqual(['m1', 'm2']);
    expect(cancel).toHaveBeenCalledTimes(1);
    if (status === 404) {
      // A missing endpoint is expected on older engines.
      expect(onError).not.toHaveBeenCalled();
    } else {
      expect(onError).toHaveBeenCalledTimes(1);
      expect(String(onError.mock.calls[0][0])).toContain('HTTP 503');
    }
    // The cursor still tracks live seq so callers can persist it.
    expect(cursors).toEqual([1, 2]);
  });

  it('reports backfill failures and still delivers the live stream', async () => {
    const live = createFakeLiveStream();
    const fetchImpl = vi.fn(async () => {
      throw new Error('network down');
    }) as unknown as typeof fetch;
    const onError = vi.fn();

    const source = createObserverEventSource({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
      createLiveStream: () => live.stream,
      fetch: fetchImpl,
      onError,
    });
    const received = collect(source);

    source.connect();
    await settle();
    live.emit(liveFrame('m1', 1));

    expect(onError).toHaveBeenCalledTimes(1);
    expect(messageIds(received)).toEqual(['m1']);
  });

  it('orders a seq-less frame between out-of-order seq frames without dropping either', async () => {
    // Regression: a non-total sort could let a higher seq advance the cursor
    // before a lower seq buffered behind a seq-less frame was delivered.
    const live = createFakeLiveStream();
    let releaseBackfill!: () => void;
    const gate = new Promise<void>((resolve) => {
      releaseBackfill = resolve;
    });
    const rows = [logRow(1, 'm1'), logRow(2, 'm2')];
    const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
      await gate;
      const url = new URL(String(input));
      const since = Number(url.searchParams.get('since') ?? '0');
      return jsonResponse(
        rows.filter((row) => (row.seq as number) > since),
        2
      );
    }) as unknown as typeof fetch;

    const source = createObserverEventSource({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
      createLiveStream: () => live.stream,
      fetch: fetchImpl,
    });
    const received = collect(source);

    source.connect();
    // Arrival order: seq 4, then a seq-less frame, then seq 3.
    live.emit(liveFrame('m4', 4));
    live.emit(liveFrame('m-live-only'));
    live.emit(liveFrame('m3', 3));

    releaseBackfill();
    await settle();

    // seq 3 is delivered (not dropped by seq 4 advancing the cursor first), the
    // seq-less frame keeps its arrival slot, and everything arrives seq-ordered.
    expect(messageIds(received)).toEqual(['m1', 'm2', 'm3', 'm-live-only', 'm4']);
  });

  it('surfaces a warning instead of silently skipping when a scoped backfill makes no progress', async () => {
    // Older engine: a fully filtered page returns no visible events, no
    // next_since, and latest_seq still ahead — the loop must stop AND warn.
    const live = createFakeLiveStream();
    const fetchImpl = vi.fn(async () => jsonResponse([], 5)) as unknown as typeof fetch;
    const onError = vi.fn();

    createObserverEventSource({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
      createLiveStream: () => live.stream,
      fetch: fetchImpl,
      onError,
    }).connect();
    await settle();

    expect(onError).toHaveBeenCalledTimes(1);
    expect(String(onError.mock.calls[0][0])).toContain('observer backfill stopped early');
  });

  it.each(['request', 'body'])('falls back to live delivery if the backfill %s stalls', async (phase) => {
    vi.useFakeTimers();
    try {
      const live = createFakeLiveStream();
      const onError = vi.fn();
      const cursors: number[] = [];
      const stalledRequest: typeof fetch = (_input, init) =>
        new Promise<Response>((_resolve, reject) => {
          const signal = init?.signal;
          signal?.addEventListener('abort', () => reject(signal.reason), { once: true });
        });

      const source = createObserverEventSource({
        observerToken: 'ot_live_test',
        baseUrl: 'https://api.example.test',
        createLiveStream: () => live.stream,
        fetch: phase === 'request' ? stalledRequest : STALLED_BODY_FETCH,
        backfillTimeoutMs: 50,
        onError,
        onCursor: (seq) => cursors.push(seq),
      });
      const received = collect(source);

      source.connect();
      live.emit(liveFrame('m1', 1)); // buffered while the backfill hangs
      expect(received).toHaveLength(0);
      await vi.advanceTimersByTimeAsync(60);

      expect(onError).toHaveBeenCalledTimes(1);
      expect(onError.mock.calls[0][0]).toMatchObject({ name: 'AbortError' });
      expect(messageIds(received)).toEqual(['m1']);
      live.emit(liveFrame('m2', 2));
      expect(messageIds(received)).toEqual(['m1', 'm2']);
      expect(cursors).toEqual([1, 2]);
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it('does not flush past a reconnect gap when the previous body times out', async () => {
    vi.useFakeTimers();
    try {
      const live = createFakeLiveStream();
      let open!: () => void;
      live.stream.on.open = (handler) => {
        open = handler;
        return () => {};
      };
      const onError = vi.fn();
      const cursors: number[] = [];
      const fetchImpl = vi
        .fn<typeof fetch>()
        .mockImplementationOnce(STALLED_BODY_FETCH)
        .mockImplementationOnce(async () => {
          await new Promise((resolve) => setTimeout(resolve, 40));
          return jsonResponse([logRow(1, 'm1'), logRow(2, 'm2')], 2);
        });
      const source = createObserverEventSource({
        observerToken: 'ot_live_test',
        createLiveStream: () => live.stream,
        fetch: fetchImpl,
        backfillTimeoutMs: 50,
        onCursor: (seq) => cursors.push(seq),
        onError,
      });
      const received = collect(source);
      source.connect();
      open();
      live.emit(liveFrame('m1', 1));
      await vi.advanceTimersByTimeAsync(20);
      open(); // m2 was missed while the socket was down.
      live.emit(liveFrame('m3', 3));
      await vi.advanceTimersByTimeAsync(30);
      expect(received).toHaveLength(0);
      await vi.advanceTimersByTimeAsync(10);
      expect(messageIds(received)).toEqual(['m1', 'm2', 'm3']);
      expect(cursors).toEqual([1, 2, 3]);
      expect(onError).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it('retries the live stream after a connect-time failure', async () => {
    // A throw during live-stream setup must clear `live` so the next connect()
    // builds a fresh stream instead of returning early.
    const good = createFakeLiveStream();
    let attempt = 0;
    const onError = vi.fn();
    const source = createObserverEventSource({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
      fetch: createBackfillFetch([]),
      onError,
      createLiveStream: () => {
        attempt += 1;
        if (attempt === 1) throw new Error('live boom');
        return good.stream;
      },
    });
    const received = collect(source);

    source.connect();
    await settle();
    expect(onError).toHaveBeenCalledTimes(1);

    source.connect(); // must retry, not no-op
    await settle();
    expect(good.stream.connect).toHaveBeenCalledTimes(1);

    good.emit(liveFrame('m1', 1));
    expect(messageIds(received)).toEqual(['m1']);
  });

  it('disconnect stops the live stream; reconnect backfills from the cursor', async () => {
    const live = createFakeLiveStream();
    const fetchImpl = createBackfillFetch([logRow(1, 'm1'), logRow(2, 'm2')]);

    const source = createObserverEventSource({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
      createLiveStream: () => live.stream,
      fetch: fetchImpl,
    });
    const received = collect(source);

    source.connect();
    await settle();
    await source.disconnect();
    expect(live.stream.disconnect).toHaveBeenCalledTimes(1);

    live.emit(liveFrame('m-late', 3)); // detached: must not emit
    expect(messageIds(received)).toEqual(['m1', 'm2']);

    source.connect();
    await settle();
    const calls = (fetchImpl as unknown as ReturnType<typeof vi.fn>).mock.calls.map((call) =>
      String(call[0])
    );
    expect(calls[calls.length - 1]).toContain('since=2');
  });
});

describe('AgentRelay observer mode', () => {
  function createObserverRelay(overrides: Record<string, unknown> = {}) {
    // A partial messaging fake: observer mode never uses the workspace
    // client's event stream and register/reconnect throw at the facade.
    const messaging = {
      workspace: { info: vi.fn(async () => ({})) },
      agents: {},
      events: undefined,
    } as unknown as RelayMessaging;
    return new AgentRelay({ observerToken: 'ot_live_test', messaging, ...overrides });
  }

  it('workspace.register() throws a read-only error', async () => {
    const relay = createObserverRelay();
    await expect(async () => relay.workspace.register('Reviewer')).rejects.toThrow(
      /observer tokens are read-only; use a workspace key to register agents/
    );
  });

  it('workspace.reconnect() throws a read-only error', async () => {
    const relay = createObserverRelay();
    await expect(relay.workspace.reconnect({ apiToken: 'rat_test' })).rejects.toThrow(
      /observer tokens are read-only; use a workspace key to register agents/
    );
  });

  it('workspace.release() throws a read-only error instead of reaching the messaging client', async () => {
    // Regression guard: the observer-mode facade overrides register/reconnect
    // but historically forwarded release() through the `...facade` spread
    // unguarded, letting a read-only observer token release/delete agents.
    const relay = createObserverRelay();
    await expect(
      relay.workspace.release({ name: 'chief', reason: 'test', deleteAgent: true })
    ).rejects.toThrow(/observer tokens are read-only; use a workspace key to register agents/);
  });

  it('keeps the token out of the URL on Node and reports abnormal closes', async () => {
    // Security regression guard: a pre-open close on Node (which supports header
    // auth) must not permanently downgrade to a `?token=` URL, and abnormal
    // closes must surface through onError rather than looping silently.
    const sockets: Array<{ url: string; options: unknown; onclose: ((e?: unknown) => void) | null }> = [];
    class FakeWebSocket {
      url: string;
      options: unknown;
      onopen: (() => void) | null = null;
      onmessage: ((message: { data: string }) => void) | null = null;
      onclose: ((e?: unknown) => void) | null = null;
      onerror: (() => void) | null = null;
      close = vi.fn();
      constructor(url: string, options?: unknown) {
        this.url = url;
        this.options = options;
        sockets.push(this);
      }
    }
    const onError = vi.fn();
    const source = createObserverEventSource({
      observerToken: 'ot_live_secret',
      baseUrl: 'https://api.example.test',
      fetch: createBackfillFetch([]),
      webSocketImpl: FakeWebSocket as unknown as typeof WebSocket,
      onError,
    });
    source.connect();
    await settle();

    expect(sockets).toHaveLength(1);
    expect(sockets[0].url).toBe('wss://api.example.test/v1/ws');
    expect(sockets[0].options).toEqual({ headers: { authorization: 'Bearer ot_live_secret' } });

    // Socket closes abnormally before ever opening.
    sockets[0].onclose?.({ code: 1006, wasClean: false });

    expect(onError).toHaveBeenCalled();
    expect(String(onError.mock.calls[0][0])).toContain('closed unexpectedly');
    // No token was ever leaked into a URL, on this or any reconnect socket.
    expect(sockets.every((socket) => !socket.url.includes('token='))).toBe(true);
    await source.disconnect();
  });

  it('streams observer events through relay.addListener', async () => {
    // The default live leg is a raw WebSocket (it must see the top-level
    // `seq`, which higher-level clients strip); stub the global constructor.
    const sockets: FakeWebSocket[] = [];
    class FakeWebSocket {
      url: string;
      onopen: (() => void) | null = null;
      onmessage: ((message: { data: string }) => void) | null = null;
      onclose: (() => void) | null = null;
      onerror: (() => void) | null = null;
      close = vi.fn();
      options: unknown;
      constructor(url: string, options?: unknown) {
        this.url = url;
        this.options = options;
        sockets.push(this);
      }
    }
    vi.stubGlobal('WebSocket', FakeWebSocket);
    vi.stubGlobal('fetch', createBackfillFetch([logRow(1, 'm1')]));

    const relay = new AgentRelay({
      observerToken: 'ot_live_test',
      baseUrl: 'https://api.example.test',
    });

    const received: unknown[] = [];
    relay.addListener('message.created', (event) => {
      received.push(event);
    });
    await settle();

    expect(sockets).toHaveLength(1);
    // Header auth keeps the token out of the URL; the query downgrade only
    // fires on runtimes whose WebSocket rejects constructor options.
    expect(sockets[0].url).toBe('wss://api.example.test/v1/ws');
    expect(sockets[0].options).toEqual({ headers: { authorization: 'Bearer ot_live_test' } });
    sockets[0].onopen?.();
    sockets[0].onmessage?.({ data: JSON.stringify(liveFrame('m2', 2)) });

    expect(received).toHaveLength(2);
  });
});
