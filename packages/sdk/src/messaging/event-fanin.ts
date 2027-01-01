import { createHash } from 'node:crypto';

import type { RelayMessagingEvent, RelayMessagingEventMap, RelayMessagingEventsSurface } from './types.js';

/**
 * Options for {@link createEventFanIn}.
 */
export interface EventFanInOptions {
  /**
   * Window in which the same occurrence arriving from *different* sources is
   * collapsed into one emission. Cross-source duplicates of one server event
   * arrive within milliseconds of each other; a repeat from a source that
   * already delivered the previous occurrence is a new occurrence and always
   * passes through.
   */
  dedupeWindowMs?: number;
  /** Maximum number of tracked dedupe keys before the oldest are evicted. */
  dedupeCapacity?: number;
  /**
   * How long after `connect()` to wait for a registered-agent source before
   * reporting that the stream has nothing real to connect to.
   */
  noSourceWarningMs?: number;
  /** Receives source connect/subscribe failures and the no-source warning. */
  onError?: (error: unknown) => void;
  /** Clock override for tests. */
  now?: () => number;
}

/**
 * A {@link RelayMessagingEventsSurface} that fans in events from every
 * registered agent's messaging client.
 *
 * Relaycast v5 delivers events over each agent's node transport
 * (`/v1/node/ws`); the legacy workspace stream (`/v1/ws`) rejects workspace
 * keys, so a workspace-scoped client on its own can never receive channel
 * messages. The fan-in makes `relay.addListener(...)` work by streaming
 * through the registered agents instead: each agent client added via
 * `addSource` is connected (once `connect()` has been requested) and its
 * events are forwarded, deduplicated across sources so a message delivered to
 * several locally-registered agents surfaces once.
 */
export interface RelayEventFanIn extends RelayMessagingEventsSurface {
  /** Register once per surface. Forward only between connect() and disconnect(). */
  addSource(source: RelayMessagingEventsSurface): void;
  /** Whether any registered-agent sources have been added. */
  hasAgentSources(): boolean;
}

const DEFAULT_DEDUPE_WINDOW_MS = 30_000;
const DEFAULT_DEDUPE_CAPACITY = 2048;
const DEFAULT_NO_SOURCE_WARNING_MS = 10_000;

/**
 * Derive a cross-source identity for an event, or `null` for events that must
 * never be deduplicated (per-connection transport state, unknown frames).
 */
function dedupeKey(event: RelayMessagingEvent): string | null {
  switch (event.type) {
    case 'messageUpdated': {
      if (!event.message?.messageId) return null;
      const { messageId, updatedAt, text } = event.message;
      if (updatedAt == null) return `${event.type}:${messageId}`;
      // Edits can share a timestamp. Distinguish them without retaining message bodies in the cache.
      const textHash = createHash('sha256').update(text).digest('hex');
      return JSON.stringify([event.type, messageId, updatedAt, textHash]);
    }
    case 'messageCreated':
    case 'threadReply':
      return event.message?.messageId ? `${event.type}:${event.message.messageId}` : null;
    case 'dmReceived':
    case 'groupDmReceived':
      return event.message?.messageId
        ? `${event.type}:${event.conversationId}:${event.message.messageId}`
        : null;
    case 'sentDelivery':
      return JSON.stringify([event.type, event.deliveryId, event.status, event.at, event.accepted]);
    case 'messageRead':
      return `${event.type}:${event.messageId}:${event.agentName}`;
    case 'reactionAdded':
    case 'reactionRemoved':
      return `${event.type}:${event.messageId}:${event.emoji}:${event.agentName}`;
    case 'agentOnline':
    case 'agentOffline':
      return `${event.type}:${event.agent?.name}`;
    case 'agentSpawnRequested':
    case 'agentReleaseRequested':
      return `${event.type}:${event.agent?.name}`;
    case 'channelCreated':
    case 'channelUpdated':
    case 'channelArchived':
      return `${event.type}:${event.channel?.name}`;
    case 'memberJoined':
    case 'memberLeft':
    case 'channelMuted':
    case 'channelUnmuted':
      return `${event.type}:${event.channel}:${event.agentName}`;
    case 'actionInvoked':
      return `${event.type}:${event.invocationId}`;
    default:
      // connected / disconnected / error / reconnecting /
      // permanentlyDisconnected / unknown: per-source transport state.
      return null;
  }
}

/** One observed occurrence: when it was first seen and which sources delivered it. */
interface OccurrenceRecord {
  at: number;
  sources: Set<RelayMessagingEventsSurface>;
}

/** Identity also invalidates callbacks a source copied before unsubscribe. */
interface Connection {
  forwarding: Map<RelayMessagingEventsSurface, () => void>;
  connecting: boolean;
}

/**
 * Create an events fan-in.
 *
 * @param fallback - The workspace-scoped client's events surface, used only
 *   while no agent sources exist (it may still work against servers that
 *   accept the workspace stream). It is detached as soon as the first agent
 *   source connects.
 */
export function createEventFanIn(
  fallback: RelayMessagingEventsSurface | undefined,
  options: EventFanInOptions = {}
): RelayEventFanIn {
  const dedupeWindowMs = options.dedupeWindowMs ?? DEFAULT_DEDUPE_WINDOW_MS;
  const dedupeCapacity = options.dedupeCapacity ?? DEFAULT_DEDUPE_CAPACITY;
  const noSourceWarningMs = options.noSourceWarningMs ?? DEFAULT_NO_SOURCE_WARNING_MS;
  const now = options.now ?? (() => Date.now());

  const handlers = new Map<string, Set<(event: RelayMessagingEvent) => void | Promise<void>>>();
  const sources: RelayMessagingEventsSurface[] = [];
  const seenSources = new Set<RelayMessagingEventsSurface>();
  const desiredChannels = new Set<string>();
  /** Dedupe keys → current occurrence, insertion-ordered for eviction. */
  const seenEvents = new Map<string, OccurrenceRecord>();

  let connection: Connection | undefined;
  let fallbackForwarding: (() => void) | undefined;
  let fallbackConnected = false;
  let noSourceTimer: ReturnType<typeof setTimeout> | undefined;

  const report = (error: unknown): void => {
    if (options.onError) {
      try {
        options.onError(error);
      } catch {
        // Error hooks must not throw into the event source.
      }
      return;
    }
    console.warn('[agent-relay] event stream:', error);
  };

  const emitLocal = (event: RelayMessagingEvent): void => {
    const current = connection;
    for (const key of [event.type, 'any'] as const) {
      for (const handler of handlers.get(key) ?? []) {
        if (connection !== current) return;
        try {
          void Promise.resolve(handler(event)).catch(report);
        } catch (error) {
          report(error);
        }
      }
    }
  };

  /**
   * Forward an event from one source, collapsing cross-source duplicates.
   *
   * The engine emits one delivery per locally-registered recipient, so N
   * sources produce N copies of one occurrence — only the first is emitted.
   * A copy from a source that already delivered the previous occurrence is a
   * genuine repeat (message edit, re-reaction, presence flap) and starts a
   * new occurrence, so same-source repeats are never dropped.
   */
  const forward = (source: RelayMessagingEventsSurface, event: RelayMessagingEvent): void => {
    const key = dedupeKey(event);
    if (key) {
      const at = now();
      const record = seenEvents.get(key);
      if (record && at - record.at < dedupeWindowMs && !record.sources.has(source)) {
        record.sources.add(source);
        return;
      }
      seenEvents.delete(key);
      seenEvents.set(key, { at, sources: new Set([source]) });
      while (seenEvents.size > dedupeCapacity) {
        const oldest = seenEvents.keys().next().value;
        if (oldest === undefined) break;
        seenEvents.delete(oldest);
      }
    }
    emitLocal(event);
  };

  const clearNoSourceTimer = (): void => {
    if (noSourceTimer !== undefined) {
      clearTimeout(noSourceTimer);
      noSourceTimer = undefined;
    }
  };

  const scheduleNoSourceWarning = (): void => {
    if (noSourceTimer !== undefined || noSourceWarningMs <= 0) return;
    noSourceTimer = setTimeout(() => {
      noSourceTimer = undefined;
      if (!connection || sources.length > 0) return;
      report(
        new Error(
          'Listening for relay events, but no registered agent is connected. ' +
            "Relaycast delivers events over each agent's node transport, and the " +
            'workspace-key stream cannot receive them. Register an agent first ' +
            '(`relay.workspace.register(...)` / `workspace.reconnect(...)`) so the ' +
            'listener has a live connection to stream through.'
        )
      );
    }, noSourceWarningMs);
    (noSourceTimer as { unref?: () => void }).unref?.();
  };

  const stopForwarding = (off: () => void): void => {
    try {
      off();
    } catch (error) {
      // A faulty source must not prevent us from detaching the others.
      report(error);
    }
  };

  const listen = (current: Connection, source: RelayMessagingEventsSurface, isFallback = false) => {
    const active = () => connection === current && (!isFallback || sources.length === 0);
    try {
      const off = source.on('any', (event) => {
        if (active()) forward(source, event);
      });
      // A surface may deliver synchronously inside on(), before we have its off function.
      if (active()) return off;
      stopForwarding(off);
    } catch (error) {
      report(error);
    }
  };

  const connectSource = (current: Connection, source: RelayMessagingEventsSurface): void => {
    if (!current.forwarding.has(source)) {
      const off = listen(current, source);
      if (!off) return;
      current.forwarding.set(source, off);
    }
    if (typeof source.connect === 'function') {
      try {
        source.connect();
      } catch (error) {
        report(error);
      }
    }
    if (connection === current && desiredChannels.size > 0 && typeof source.subscribe === 'function') {
      try {
        source.subscribe([...desiredChannels]);
      } catch (error) {
        report(error);
      }
    }
  };

  const attachFallback = (current: Connection): void => {
    // Injected fakes may carry a partial surface; only a stream that can be
    // observed is worth attaching.
    if (!fallback || fallbackForwarding || typeof fallback.on !== 'function') return;
    const off = listen(current, fallback, true);
    if (!off) return;
    fallbackForwarding = off;
    if (typeof fallback.connect === 'function') {
      try {
        fallbackConnected = true;
        fallback.connect();
      } catch (error) {
        if (connection === current) fallbackConnected = false;
        // A workspace-key client may have no stream at all; agent sources can
        // still arrive later, so surface the failure without giving up.
        report(error);
      }
    }
  };

  const detachFallback = (): void => {
    const off = fallbackForwarding;
    if (!off) return;
    fallbackForwarding = undefined;
    const connected = fallbackConnected;
    fallbackConnected = false;
    stopForwarding(off);
    if (connected && typeof fallback?.disconnect === 'function') {
      try {
        void fallback.disconnect().catch(() => {});
      } catch {
        // Fallback surfaces whose disconnect misbehaves are left as-is.
      }
    }
  };

  const connectSources = (current: Connection, start = 0): void => {
    // addSource connects new arrivals itself. A synchronous callback can
    // also disconnect this entire batch before we reach the next source.
    const count = sources.length;
    const wasConnecting = current.connecting;
    current.connecting = true;
    try {
      if (count === 0) {
        scheduleNoSourceWarning();
        attachFallback(current);
      }
      for (let i = start; i < count && connection === current; i++) {
        connectSource(current, sources[i]);
      }
    } finally {
      current.connecting = wasConnecting;
    }
  };

  return {
    addSource: (source) => {
      // A source without a subscribable stream (partial fakes injected via
      // `createAgentMessaging`) contributes nothing; skip it entirely.
      if (!source || typeof source.on !== 'function') return;
      if (seenSources.has(source)) return;
      seenSources.add(source);
      sources.push(source);
      const current = connection;
      if (current) {
        clearNoSourceTimer();
        connectSources(current, sources.length - 1);
        // The agent transport is the real event stream; stop the workspace
        // fallback so it does not sit in a doomed reconnect loop.
        detachFallback();
      }
    },

    hasAgentSources: () => sources.length > 0,

    connect: () => {
      if (connection?.connecting) return;
      connection ??= { forwarding: new Map(), connecting: false };
      connectSources(connection);
    },

    disconnect: async () => {
      const current = connection;
      if (!current) return;
      connection = undefined;
      clearNoSourceTimer();
      detachFallback();
      // Stop forwarding first so a source another owner reconnects later
      // cannot feed listeners that were explicitly disconnected.
      for (const off of current.forwarding.values()) stopForwarding(off);
      // A new connect() can supersede this teardown before the microtask runs.
      const pending = Array.from(current.forwarding.keys(), (source) =>
        Promise.resolve().then(() => {
          if (!connection && typeof source.disconnect === 'function') return source.disconnect();
        })
      );
      current.forwarding.clear();
      await Promise.allSettled(pending);
    },

    subscribe: (channels) => {
      for (const channel of channels) desiredChannels.add(channel);
      for (const source of sources) {
        if (typeof source.subscribe !== 'function') continue;
        try {
          source.subscribe(channels);
        } catch (error) {
          report(error);
        }
      }
    },

    unsubscribe: (channels) => {
      for (const channel of channels) desiredChannels.delete(channel);
      for (const source of sources) {
        if (typeof source.unsubscribe !== 'function') continue;
        try {
          source.unsubscribe(channels);
        } catch (error) {
          report(error);
        }
      }
    },

    on: <K extends keyof RelayMessagingEventMap>(
      event: K,
      handler: (...args: RelayMessagingEventMap[K]) => void | Promise<void>
    ): (() => void) => {
      const set = handlers.get(event) ?? new Set();
      set.add(handler as (event: RelayMessagingEvent) => void | Promise<void>);
      handlers.set(event, set);
      return () => {
        set.delete(handler as (event: RelayMessagingEvent) => void | Promise<void>);
      };
    },
  };
}
