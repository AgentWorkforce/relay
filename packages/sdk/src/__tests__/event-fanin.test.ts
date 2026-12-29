import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { AgentRelay, ActionRegistry } from '../index.js';
import { createEventFanIn } from '../messaging/event-fanin.js';
import type { RelayMessaging, RelayMessagingEvent, RelayMessagingEventsSurface } from '../messaging/index.js';

/**
 * Fake events surface mirroring RelaycastMessagingClient's emit semantics:
 * every event fans out to its own type key AND to 'any'.
 */
function createFakeEventsSurface() {
  const handlers = new Map<string, Set<(event: RelayMessagingEvent) => void>>();
  const on = vi.fn((type: string, handler: (event: RelayMessagingEvent) => void) => {
    const set = handlers.get(type) ?? new Set();
    set.add(handler);
    handlers.set(type, set);
    return () => set.delete(handler);
  });
  const emit = (event: RelayMessagingEvent) => {
    // Relaycast snapshots both sets before invoking the first handler.
    const pending = [...(handlers.get(event.type) ?? []), ...(handlers.get('any') ?? [])];
    for (const handler of pending) handler(event);
  };
  const surface = {
    connect: vi.fn(),
    disconnect: vi.fn(async () => {}),
    subscribe: vi.fn(),
    unsubscribe: vi.fn(),
    on,
  } as unknown as RelayMessagingEventsSurface & {
    connect: ReturnType<typeof vi.fn>;
    disconnect: ReturnType<typeof vi.fn>;
    subscribe: ReturnType<typeof vi.fn>;
  };
  return { surface, emit, on, listenerCount: () => handlers.get('any')?.size ?? 0 };
}

function messageCreated(messageId: string, text = 'hi', channel = 'general'): RelayMessagingEvent {
  return {
    type: 'messageCreated',
    channel,
    message: { messageId, text } as never,
  } as RelayMessagingEvent;
}

describe('createEventFanIn', () => {
  it('keeps an already streaming source silent until the first connect', () => {
    const fanIn = createEventFanIn(undefined);
    const { surface, emit } = createFakeEventsSurface();
    fanIn.addSource(surface);

    const received: RelayMessagingEvent[] = [];
    fanIn.on('any', (event) => {
      received.push(event);
    });

    emit(messageCreated('before-connect'));
    expect(received).toHaveLength(0);
    expect(surface.on).not.toHaveBeenCalled();
    fanIn.connect();
    expect(surface.connect).toHaveBeenCalledTimes(1);

    emit(messageCreated('m1'));
    expect(received).toHaveLength(1);
    expect(received[0].type).toBe('messageCreated');
  });

  it('connects sources added after connect() was requested', () => {
    const fanIn = createEventFanIn(undefined, { noSourceWarningMs: 0 });
    const received: RelayMessagingEvent[] = [];
    fanIn.on('messageCreated', (event) => {
      received.push(event);
    });
    fanIn.connect();

    const { surface, emit } = createFakeEventsSurface();
    fanIn.addSource(surface);
    expect(surface.connect).toHaveBeenCalledTimes(1);

    emit(messageCreated('m1'));
    expect(received).toHaveLength(1);
  });

  it('dedupes the same message arriving from two sources, keeps distinct ones', () => {
    const fanIn = createEventFanIn(undefined);
    const a = createFakeEventsSurface();
    const b = createFakeEventsSurface();
    fanIn.addSource(a.surface);
    fanIn.addSource(b.surface);
    fanIn.connect();

    const received: RelayMessagingEvent[] = [];
    fanIn.on('any', (event) => {
      received.push(event);
    });

    a.emit(messageCreated('m1'));
    b.emit(messageCreated('m1'));
    expect(received).toHaveLength(1);

    a.emit(messageCreated('m2'));
    expect(received).toHaveLength(2);
  });

  it('passes genuine repeats from the same source while collapsing cross-source copies', () => {
    const fanIn = createEventFanIn(undefined);
    const a = createFakeEventsSurface();
    const b = createFakeEventsSurface();
    fanIn.addSource(a.surface);
    fanIn.addSource(b.surface);
    fanIn.connect();

    const received: RelayMessagingEvent[] = [];
    fanIn.on('any', (event) => {
      received.push(event);
    });

    const updated = (): RelayMessagingEvent =>
      ({ type: 'messageUpdated', channel: 'general', message: { messageId: 'm1', text: 'edit' } }) as never;

    // First edit: A delivers, B's copy collapses.
    a.emit(updated());
    b.emit(updated());
    expect(received).toHaveLength(1);

    // Second edit within the window: A already delivered the previous
    // occurrence, so this is a new occurrence — it must NOT be dropped.
    a.emit(updated());
    expect(received).toHaveLength(2);
    // ...and B's copy of the second edit collapses again.
    b.emit(updated());
    expect(received).toHaveLength(2);
  });

  it.each([
    { text: 'Passed', updatedAt: '2026-01-01T00:00:01Z' },
    { text: 'Passed', updatedAt: '2026-01-01T00:00:00Z' },
    { text: 'Pending', updatedAt: '2026-01-01T00:00:01Z' },
  ])('keeps a distinct edit from another source ($text at $updatedAt)', ({ text, updatedAt }) => {
    const fanIn = createEventFanIn(undefined, { now: () => 1000 });
    const a = createFakeEventsSurface();
    const b = createFakeEventsSurface();
    fanIn.addSource(a.surface);
    fanIn.addSource(b.surface);
    fanIn.connect();

    const received: RelayMessagingEvent[] = [];
    fanIn.on('messageUpdated', (event) => {
      received.push(event);
    });
    const edit = (text: string, updatedAt: string): RelayMessagingEvent => ({
      type: 'messageUpdated',
      channel: 'general',
      message: { id: 'm1', messageId: 'm1', from: { name: 'Reviewer' }, text, updatedAt },
    });
    const first = edit('Pending', '2026-01-01T00:00:00Z');
    const second = edit(text, updatedAt);

    a.emit(first);
    b.emit(second);
    expect(received).toEqual([first, second]);

    // Late copies from the other source still collapse.
    a.emit(second);
    b.emit(first);
    expect(received).toEqual([first, second]);
  });

  it('disconnect() stops forwarding; connect() resumes it', async () => {
    const fanIn = createEventFanIn(undefined);
    const { surface, emit } = createFakeEventsSurface();
    fanIn.addSource(surface);
    fanIn.connect();

    const received: RelayMessagingEvent[] = [];
    fanIn.on('any', (event) => {
      received.push(event);
    });

    emit(messageCreated('m1'));
    expect(received).toHaveLength(1);

    await fanIn.disconnect();
    expect(surface.disconnect).toHaveBeenCalledTimes(1);
    emit(messageCreated('m2'));
    expect(received).toHaveLength(1);

    fanIn.connect();
    emit(messageCreated('m3'));
    expect(received).toHaveLength(2);
  });

  it('keeps a source added after disconnect silent until reconnect', async () => {
    const fanIn = createEventFanIn(undefined);
    fanIn.addSource(createFakeEventsSurface().surface);
    const handler = vi.fn();
    fanIn.on('messageCreated', handler);
    fanIn.connect();
    await fanIn.disconnect();

    // Another owner can have an active connection to a newly registered source.
    const late = createFakeEventsSurface();
    fanIn.addSource(late.surface);
    late.emit(messageCreated('while-disconnected'));
    expect(handler).not.toHaveBeenCalled();

    fanIn.connect();
    late.emit(messageCreated('after-reconnect'));
    expect(handler).toHaveBeenCalledTimes(1);
    expect(handler).toHaveBeenCalledWith(messageCreated('after-reconnect'));
  });

  it('keeps a source added during teardown idle and forwards once per connection', async () => {
    const fanIn = createEventFanIn(undefined);
    const initial = createFakeEventsSurface();
    const late = createFakeEventsSurface();
    const handler = vi.fn();
    fanIn.on('any', handler);
    fanIn.addSource(initial.surface);
    fanIn.connect();
    const closing = fanIn.disconnect();
    fanIn.addSource(late.surface);
    late.emit(messageCreated('closing'));
    await closing;
    expect(late.surface.disconnect).not.toHaveBeenCalled();
    expect(late.surface.on).not.toHaveBeenCalled();

    for (let cycle = 1; cycle <= 2; cycle++) {
      fanIn.connect();
      fanIn.addSource(late.surface);
      fanIn.connect();
      late.emit(messageCreated('live'));
      await fanIn.disconnect();
      expect(late.listenerCount()).toBe(0);
      late.emit(messageCreated('idle'));
      expect(handler).toHaveBeenCalledTimes(cycle);
      expect(late.surface.on).toHaveBeenCalledTimes(cycle);
    }
  });

  it('stops connecting other sources when a synchronous listener disconnects', async () => {
    const fanIn = createEventFanIn(undefined);
    const first = createFakeEventsSurface();
    const second = createFakeEventsSurface();
    fanIn.addSource(first.surface);
    fanIn.addSource(second.surface);
    first.surface.connect.mockImplementationOnce(() => first.emit(messageCreated('stop')));
    let closing: Promise<void> | undefined;
    fanIn.on('messageCreated', () => {
      closing = fanIn.disconnect();
    });
    const handler = vi.fn();
    fanIn.on('any', handler);

    fanIn.connect();
    await closing;
    second.emit(messageCreated('idle'));
    expect(second.surface.connect).not.toHaveBeenCalled();
    expect(second.surface.on).not.toHaveBeenCalled();
    expect(handler).not.toHaveBeenCalled();
  });

  it('connects a source added synchronously by another source exactly once', () => {
    const fanIn = createEventFanIn(undefined);
    const first = createFakeEventsSurface();
    const late = createFakeEventsSurface();
    fanIn.addSource(first.surface);
    first.surface.connect.mockImplementationOnce(() => {
      fanIn.connect();
      fanIn.addSource(late.surface);
    });
    fanIn.connect();
    expect(first.surface.connect).toHaveBeenCalledTimes(1);
    expect(late.surface.connect).toHaveBeenCalledTimes(1);
  });

  it.each([false, true])(
    'drops a previously copied callback (immediate reconnect: %s)',
    async (reconnect) => {
      const fanIn = createEventFanIn(undefined);
      const source = createFakeEventsSurface();
      const handler = vi.fn();
      fanIn.on('any', handler);
      fanIn.addSource(source.surface);
      fanIn.connect();
      let closing: Promise<void> | undefined;
      const off = source.surface.on('messageCreated', () => {
        off();
        closing = fanIn.disconnect();
        if (reconnect) fanIn.connect();
      });
      source.emit(messageCreated('stale'));
      await closing;
      expect(handler).not.toHaveBeenCalled();
      expect(source.surface.disconnect).toHaveBeenCalledTimes(reconnect ? 0 : 1);
      source.emit(messageCreated('live'));
      expect(handler).toHaveBeenCalledTimes(reconnect ? 1 : 0);
    }
  );

  it('isolates subscription and cleanup failures so other sources can connect and detach', async () => {
    const onError = vi.fn();
    const fanIn = createEventFanIn(undefined, { onError });
    const broken = createFakeEventsSurface();
    const working = createFakeEventsSurface();
    const failure = new Error('subscription failed');
    broken.on.mockImplementationOnce(() => {
      throw failure;
    });
    fanIn.addSource(broken.surface);
    fanIn.addSource(working.surface);
    fanIn.connect();
    expect(onError).toHaveBeenCalledWith(failure);
    expect(working.listenerCount()).toBe(1);
    await fanIn.disconnect();

    const cleanupFailure = new Error('cleanup failed');
    broken.on.mockReturnValueOnce(() => {
      throw cleanupFailure;
    });
    fanIn.connect();
    await fanIn.disconnect();
    expect(onError).toHaveBeenCalledWith(cleanupFailure);
    expect(working.listenerCount()).toBe(0);
  });

  it('never dedupes per-source transport events', () => {
    const fanIn = createEventFanIn(undefined);
    const a = createFakeEventsSurface();
    const b = createFakeEventsSurface();
    fanIn.addSource(a.surface);
    fanIn.addSource(b.surface);
    fanIn.connect();

    const received: RelayMessagingEvent[] = [];
    fanIn.on('any', (event) => {
      received.push(event);
    });

    a.emit({ type: 'error' } as RelayMessagingEvent);
    b.emit({ type: 'error' } as RelayMessagingEvent);
    expect(received).toHaveLength(2);
  });

  it('uses the workspace fallback only until the first agent source connects', () => {
    const fallback = createFakeEventsSurface();
    const fanIn = createEventFanIn(fallback.surface, { noSourceWarningMs: 0 });

    const received: RelayMessagingEvent[] = [];
    fanIn.on('any', (event) => {
      received.push(event);
    });

    fanIn.connect();
    expect(fallback.surface.connect).toHaveBeenCalledTimes(1);
    fallback.emit(messageCreated('m1'));
    expect(received).toHaveLength(1);

    const agent = createFakeEventsSurface();
    fanIn.addSource(agent.surface);
    expect(agent.surface.connect).toHaveBeenCalledTimes(1);
    expect(fallback.surface.disconnect).toHaveBeenCalledTimes(1);

    // Detached fallback no longer forwards.
    fallback.emit(messageCreated('m2'));
    expect(received).toHaveLength(1);
    agent.emit(messageCreated('m3'));
    expect(received).toHaveLength(2);
  });

  it('replays desired channel subscriptions onto late sources', () => {
    const fanIn = createEventFanIn(undefined, { noSourceWarningMs: 0 });
    fanIn.subscribe(['general', 'ops']);
    fanIn.connect();

    const { surface } = createFakeEventsSurface();
    fanIn.addSource(surface);
    expect(surface.subscribe).toHaveBeenCalledWith(['general', 'ops']);
  });

  describe('no-source warning', () => {
    beforeEach(() => {
      vi.useFakeTimers();
    });
    afterEach(() => {
      vi.useRealTimers();
    });

    it('reports when connect() has no agent source within the window', () => {
      const onError = vi.fn();
      const fanIn = createEventFanIn(undefined, { onError, noSourceWarningMs: 1000 });
      fanIn.connect();

      vi.advanceTimersByTime(1001);
      expect(onError).toHaveBeenCalledTimes(1);
      expect(String(onError.mock.calls[0][0])).toContain('no registered agent');
    });

    it('does not revive the workspace fallback or warning for an agent added while idle', async () => {
      const fallback = createFakeEventsSurface();
      const agent = createFakeEventsSurface();
      const onError = vi.fn();
      const handler = vi.fn();
      const fanIn = createEventFanIn(fallback.surface, { onError, noSourceWarningMs: 1000 });
      fanIn.on('any', handler);
      fanIn.connect();
      await fanIn.disconnect();
      expect(vi.getTimerCount()).toBe(0);
      fanIn.addSource(agent.surface);
      expect(fanIn.hasAgentSources()).toBe(true);
      agent.emit(messageCreated('idle'));
      fanIn.connect();
      vi.advanceTimersByTime(1001);
      fallback.emit(messageCreated('fallback'));
      agent.emit(messageCreated('live'));
      expect(fallback.surface.connect).toHaveBeenCalledTimes(1);
      expect(onError).not.toHaveBeenCalled();
      expect(handler).toHaveBeenCalledTimes(1);
      expect(handler).toHaveBeenCalledWith(messageCreated('live'));
    });

    it('retires the fallback when its connect callback adds the first agent', () => {
      const fallback = createFakeEventsSurface();
      const fanIn = createEventFanIn(fallback.surface);
      const agent = createFakeEventsSurface();
      fallback.surface.connect.mockImplementationOnce(() => fanIn.addSource(agent.surface));
      fanIn.connect();
      expect(fallback.surface.disconnect).toHaveBeenCalledTimes(1);
      expect(agent.surface.connect).toHaveBeenCalledTimes(1);
      expect(vi.getTimerCount()).toBe(0);
    });

    it('stays silent when an agent source arrives in time', () => {
      const onError = vi.fn();
      const fanIn = createEventFanIn(undefined, { onError, noSourceWarningMs: 1000 });
      fanIn.connect();
      fanIn.addSource(createFakeEventsSurface().surface);

      vi.advanceTimersByTime(1001);
      expect(onError).not.toHaveBeenCalled();
    });
  });
});

describe('AgentRelay listener fan-in', () => {
  function createFakeMessaging(events: ReturnType<typeof createFakeEventsSurface>['surface']) {
    return {
      messages: {},
      events,
      workspace: {},
      agents: {
        register: vi.fn(async (input: { name: string }) => ({
          id: `id-${input.name}`,
          name: input.name,
          token: `tok-${input.name}`,
        })),
      },
    } as unknown as RelayMessaging;
  }

  function createHarness() {
    const workspaceEvents = createFakeEventsSurface();
    const agentEvents = new Map<string, ReturnType<typeof createFakeEventsSurface>>();
    const messaging = createFakeMessaging(workspaceEvents.surface);
    const relay = new AgentRelay({
      messaging,
      actions: new ActionRegistry(),
      createAgentMessaging: (token) => {
        const bus = createFakeEventsSurface();
        agentEvents.set(token, bus);
        return createFakeMessaging(bus.surface);
      },
    });
    return { relay, workspaceEvents, agentEvents };
  }

  it('relay.addListener receives channel messages via an agent registered first', async () => {
    const { relay, agentEvents } = createHarness();
    await relay.workspace.register({ name: 'listener' });

    const handler = vi.fn();
    relay.addListener('message.created', handler);

    const bus = agentEvents.get('tok-listener')!;
    expect(bus.surface.connect).toHaveBeenCalled();
    bus.emit(messageCreated('m1', 'hello', 'general'));

    expect(handler).toHaveBeenCalledTimes(1);
    expect(handler.mock.calls[0][0].envelope.channel).toEqual({ name: 'general' });
  });

  it('relay.addListener attached before register streams once the agent arrives', async () => {
    const { relay, agentEvents } = createHarness();
    const handler = vi.fn();
    relay.addListener('message.created', handler);

    await relay.workspace.register({ name: 'late' });
    const bus = agentEvents.get('tok-late')!;
    expect(bus.surface.connect).toHaveBeenCalled();

    bus.emit(messageCreated('m1'));
    expect(handler).toHaveBeenCalledTimes(1);
  });

  it('a message fanned to two registered agents surfaces once', async () => {
    const { relay, agentEvents } = createHarness();
    await relay.workspace.register(['one', 'two']);

    const handler = vi.fn();
    relay.addListener('message.created', handler);

    agentEvents.get('tok-one')!.emit(messageCreated('m1'));
    agentEvents.get('tok-two')!.emit(messageCreated('m1'));
    expect(handler).toHaveBeenCalledTimes(1);
  });
});
