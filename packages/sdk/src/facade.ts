import { RelayError } from '@relaycast/sdk';

import type {
  RelayMessaging,
  RelayMessage,
  RelayMessageReaction,
  RelayAgentRegistration,
  RelayAgentType,
  RelayMessageAttachmentInput,
  RelayMessageBlock,
  RelayMessageMode,
  RelayReleaseAgentInput,
  RelayAgentReleaseResult,
  RelaySendChannelMessageInput,
  RelayWorkspaceInfo,
  RelayOwnerApprovalInput,
} from './messaging/index.js';
import {
  actionSchemaToJsonSchema,
  type AgentRelayActions,
  type ActionContext,
  type ActionPolicy,
  type ActionSchema,
} from './actions/index.js';
import type { DeliveryMode } from './delivery/index.js';
import { mentionsAgent } from './mentions.js';
import {
  createTypedActionHandle,
  type RelayAgentHandle,
  type RelayErrorHook,
  type TypedActionHandle,
} from './listeners.js';

/**
 * A reference to an agent accepted by the high-level facade APIs. Agents may be
 * passed as a bare name/handle string, or as an object carrying any of
 * `name`, `handle`, `id`, and (for acting-as sends) `token`.
 */
export interface AgentRef {
  name?: string;
  handle?: string;
  id?: string;
  token?: string;
  type?: RelayAgentType;
  persona?: string;
  metadata?: Record<string, unknown>;
}

export type AgentLike = string | AgentRef;

/** Resolve an agent reference to its bare name (sigils such as `@`/`#` stripped). */
export function resolveAgentName(ref: AgentLike): string {
  if (typeof ref === 'string') return stripSigil(ref);
  const value = ref.handle ?? ref.name ?? ref.id;
  if (!value) {
    throw new Error('Unable to resolve agent name: reference has no name, handle, or id.');
  }
  return stripSigil(value);
}

/** Resolve an agent reference to its auth token, when one is available (for acting-as sends). */
export function resolveAgentToken(ref: AgentLike | undefined): string | undefined {
  return ref && typeof ref !== 'string' ? ref.token : undefined;
}

function stripSigil(value: string): string {
  return value.startsWith('@') || value.startsWith('#') ? value.slice(1) : value;
}

function isChannelTarget(to: string): boolean {
  return to.startsWith('#');
}

function deliveryToMode(delivery: DeliveryMode | undefined): RelayMessageMode | undefined {
  if (!delivery) return undefined;
  // `immediate` / `next-tool-call` interrupt the running agent; the rest queue.
  return delivery === 'immediate' || delivery === 'next-tool-call' ? 'steer' : 'wait';
}

function buildText(text: string | undefined, mentions: AgentLike[] | undefined): string {
  let body = text ?? '';
  if (mentions?.length) {
    const missing = mentions
      .map(resolveAgentName)
      .filter((name) => !mentionsAgent(body, name))
      .map((name) => `@${name}`);
    if (missing.length) {
      body = body ? `${missing.join(' ')} ${body}` : missing.join(' ');
    }
  }
  return body;
}

/** Resolve a `thread`/`messageId` reference to a parent message id. */
function resolveMessageId(ref: string | { id?: string; threadId?: string } | undefined): string {
  if (!ref) {
    throw new Error('reply requires a `messageId` or `thread`.');
  }
  if (typeof ref === 'string') return ref;
  const value = ref.id ?? ref.threadId;
  if (!value) {
    throw new Error('Unable to resolve a message id from the provided thread reference.');
  }
  return value;
}

export interface RelaySendMessageInput {
  /** `#channel`, `@handle` (DM), or an array of `@handle`s (group DM). */
  to: string | string[];
  from?: AgentLike;
  text?: string;
  /** README shorthand for `text`. */
  msg?: string;
  mentions?: AgentLike[];
  mode?: RelayMessageMode;
  attachments?: RelayMessageAttachmentInput[];
  blocks?: RelayMessageBlock[];
  idempotencyKey?: string;
  metadata?: Record<string, unknown> | null;
  /**
   * Sent as a delegate quoting the owner's approval for these actions
   * (channel or direct message; not a group DM).
   */
  ownerApproval?: RelayOwnerApprovalInput;
}

export interface RelayReplyInput {
  messageId?: string;
  thread?: string | { id?: string; threadId?: string };
  from?: AgentLike;
  text: string;
  blocks?: RelayMessageBlock[];
  idempotencyKey?: string;
  metadata?: Record<string, unknown> | null;
}

export interface RelayReactInput {
  message: string | { id: string };
  agent?: AgentLike;
  emoji: string;
}

export interface RelayDirectInput {
  to: string;
  from?: AgentLike;
  text?: string;
  msg?: string;
  attachments?: RelayMessageAttachmentInput[];
  mode?: RelayMessageMode;
  idempotencyKey?: string;
  metadata?: Record<string, unknown> | null;
  /** Sent as a delegate quoting the owner's approval for these actions. */
  ownerApproval?: RelayOwnerApprovalInput;
}

/** Messaging surface plus the high-level overloads documented in the README. */
export type EnrichedMessages = RelayMessaging['messages'] & {
  send(input: RelaySendChannelMessageInput | RelaySendMessageInput): Promise<RelayMessage>;
  reply(input: RelayReplyInput): Promise<RelayMessage>;
  react(input: RelayReactInput): Promise<RelayMessageReaction>;
  react(messageId: string, emoji: string): Promise<RelayMessageReaction>;
  dm(input: RelayDirectInput): Promise<RelayMessage>;
};

/** Emoji reaction input on the live agent client. */
export interface RelayClientReactInput {
  messageId: string;
  emoji: string;
}

/**
 * A live, registered agent. Returned by `relay.workspace.register(...)` /
 * `reconnect(...)` and by harness `create(...)`. Carries the agent's identity
 * and status/tool predicate builders alongside a messaging surface scoped to
 * that agent.
 */
export interface RelayAgentClient extends RelayAgentHandle {
  readonly agents: RelayMessaging['agents'];
  readonly channels: RelayMessaging['channels'];
  readonly messages: EnrichedMessages;
  readonly threads: RelayMessaging['threads'];
  readonly inbox: RelayMessaging['inbox'];
  readonly files: RelayMessaging['files'];
  sendMessage(input: RelaySendMessageInput): Promise<RelayMessage>;
  reply(input: RelayReplyInput): Promise<RelayMessage>;
  react(input: RelayClientReactInput): Promise<RelayMessageReaction>;
}

/** Dependencies that let the workspace facade mint live agent clients. */
export interface WorkspaceFacadeDeps {
  buildAgentClient(registration: RelayAgentRegistration): RelayAgentClient;
  reconnectAgent(apiToken: string): Promise<RelayAgentClient>;
}

export interface RelayRegisterOptions {
  /**
   * Call the backend's plain `register` instead of its `registerOrRotate`
   * compatibility path. Relaycast registration is create-only either way: an
   * existing name is rejected with `name_conflict` and its token is unchanged.
   */
  strict?: boolean;
}

export interface RelayWorkspace {
  /**
   * Register one or more new agents. Registration is create-only: if an
   * agent with the same name already exists, this rejects with
   * `name_conflict` (HTTP 409), with or without `{ strict: true }`, and the
   * existing identity and its token are left unchanged.
   *
   * To resume an existing agent, persist the token it was issued and call
   * `reconnect({ apiToken })`. To get a new token for an existing name (for
   * example after losing it), run `relay agent rotate <name>` (or
   * `relay agent register <name>` again), which uses the Relaycast owner
   * takeover and retires the previous token.
   */
  register<T extends AgentLike | AgentLike[]>(
    agents: T,
    options?: RelayRegisterOptions
  ): Promise<T extends AgentLike[] ? RelayAgentClient[] : RelayAgentClient>;
  /** Release an agent, optionally freeing its name for re-registration. */
  release(input: RelayReleaseAgentInput): Promise<RelayAgentReleaseResult>;
  reconnect(input: { apiToken: string }): Promise<RelayAgentClient>;
  info(): Promise<RelayWorkspaceInfo>;
}

export interface NotifyOptions {
  type?: string;
  action?: string;
  subject?: AgentLike;
  delivery?: DeliveryMode;
  text?: string;
}

export type NotifyHandler = (event?: unknown) => Promise<void>;

export interface RegisterActionInput<TInput = unknown, TOutput = unknown> {
  name: string;
  description?: string;
  input?: ActionSchema<TInput>;
  inputSchema?: ActionSchema<TInput>;
  output?: ActionSchema<TOutput>;
  outputSchema?: ActionSchema<TOutput>;
  visibility?: 'agent' | 'human' | 'internal';
  /** Restrict which agents may invoke this action. Omit to allow everyone. */
  availableTo?: AgentLike[];
  policy?: ActionPolicy;
  handler(args: {
    input: TInput;
    agent: ActionContext['caller'];
    ctx: ActionContext;
  }): Promise<TOutput> | TOutput;
}

/**
 * Resolves the messaging client to act through for a given `from` agent. When
 * the agent carries a token, sends are attributed to that agent; otherwise the
 * default (workspace) messaging client is used.
 */
export type MessagingResolver = (from: AgentLike | undefined) => RelayMessaging['messages'];

export function createEnrichedMessages(
  base: RelayMessaging['messages'],
  resolveFrom: MessagingResolver
): EnrichedMessages {
  const enriched: EnrichedMessages = Object.create(base) as EnrichedMessages;

  enriched.send = async (input: RelaySendChannelMessageInput | RelaySendMessageInput) => {
    if ('channel' in input && input.channel) {
      return base.send(input);
    }
    const sendInput = input as RelaySendMessageInput;
    const messages = resolveFrom(sendInput.from);
    const text = buildText(sendInput.text ?? sendInput.msg, sendInput.mentions);
    if (Array.isArray(sendInput.to)) {
      if (sendInput.ownerApproval) {
        throw new Error('ownerApproval goes on a channel or direct message, not a group DM.');
      }
      return messages.groupDirect({
        participants: sendInput.to.map(resolveAgentName),
        text,
        attachments: sendInput.attachments,
        mode: sendInput.mode,
        idempotencyKey: sendInput.idempotencyKey,
        metadata: sendInput.metadata,
      });
    }
    if (isChannelTarget(sendInput.to)) {
      return messages.send({
        channel: stripSigil(sendInput.to),
        text,
        blocks: sendInput.blocks,
        attachments: sendInput.attachments,
        mode: sendInput.mode,
        idempotencyKey: sendInput.idempotencyKey,
        metadata: sendInput.metadata,
        ownerApproval: sendInput.ownerApproval,
      });
    }
    return messages.direct({
      to: resolveAgentName(sendInput.to),
      text,
      attachments: sendInput.attachments,
      mode: sendInput.mode,
      idempotencyKey: sendInput.idempotencyKey,
      metadata: sendInput.metadata,
      ownerApproval: sendInput.ownerApproval,
    });
  };

  enriched.reply = async (input: RelayReplyInput) => {
    const messages = resolveFrom(input.from);
    return messages.reply({
      messageId: resolveMessageId(input.messageId ?? input.thread),
      text: input.text,
      blocks: input.blocks,
      idempotencyKey: input.idempotencyKey,
      metadata: input.metadata,
    });
  };

  enriched.react = (async (arg1: string | RelayReactInput, arg2?: string): Promise<RelayMessageReaction> => {
    if (typeof arg1 === 'string') {
      return base.react(arg1, arg2 as string);
    }
    const messageId = typeof arg1.message === 'string' ? arg1.message : arg1.message.id;
    const messages = resolveFrom(arg1.agent);
    return messages.react(messageId, arg1.emoji);
  }) as EnrichedMessages['react'];

  enriched.dm = async (input: RelayDirectInput) => {
    const messages = resolveFrom(input.from);
    return messages.direct({
      to: resolveAgentName(input.to),
      text: input.text ?? input.msg ?? '',
      attachments: input.attachments,
      mode: input.mode,
      idempotencyKey: input.idempotencyKey,
      metadata: input.metadata,
      ownerApproval: input.ownerApproval,
    });
  };

  return enriched;
}

export function createWorkspaceFacade(messaging: RelayMessaging, deps?: WorkspaceFacadeDeps): RelayWorkspace {
  const register = async (
    agents: AgentLike | AgentLike[],
    options?: RelayRegisterOptions
  ): Promise<RelayAgentClient | RelayAgentClient[]> => {
    if (!deps) {
      throw new Error('register() is only available on the workspace client.');
    }
    const list = Array.isArray(agents) ? agents : [agents];
    const inputs = list.map((agent) =>
      typeof agent === 'string'
        ? { name: stripSigil(agent) }
        : {
            name: resolveAgentName(agent),
            type: agent.type,
            persona: agent.persona,
            metadata: agent.metadata,
          }
    );

    // Fail fast on in-batch duplicates so a batch can't partially register
    // before the relay rejects a later duplicate name.
    const seen = new Set<string>();
    for (const { name } of inputs) {
      if (seen.has(name)) {
        throw new RelayError('name_conflict', `Duplicate agent name in register(): "${name}".`);
      }
      seen.add(name);
    }

    // Default calls go through `registerOrRotate` when the backend exposes it;
    // `strict` uses plain `register`. Current Relaycast SDKs implement
    // `registerOrRotate` as a create-only alias, so an existing name is
    // rejected with `name_conflict` in both modes.
    const registerOne =
      !options?.strict && messaging.agents.registerOrRotate
        ? messaging.agents.registerOrRotate.bind(messaging.agents)
        : messaging.agents.register.bind(messaging.agents);

    const clients: RelayAgentClient[] = [];
    for (const input of inputs) {
      clients.push(deps.buildAgentClient(await registerOne(input)));
    }
    return Array.isArray(agents) ? clients : clients[0];
  };

  return {
    info: () => messaging.workspace.info(),
    register: register as RelayWorkspace['register'],
    release: async (input) => {
      // async so an unavailable-on-this-client error is always a rejected
      // Promise, matching register()/reconnect() below — a plain (non-async)
      // arrow function would throw synchronously instead, breaking every
      // caller that assumes `.catch(...)`/`.rejects` semantics.
      if (!deps) {
        throw new Error('release() is only available on the workspace client.');
      }
      return messaging.agents.release(input);
    },
    reconnect: async ({ apiToken }) => {
      if (!deps) {
        throw new Error('reconnect() is only available on the workspace client.');
      }
      return deps.reconnectAgent(apiToken);
    },
  };
}

/**
 * Optional relay wiring for {@link registerFacadeAction}. When present and the
 * messaging client carries an agent-scoped action surface, `registerAction`
 * additionally registers the descriptor on the relay and subscribes the handler
 * agent to `action.invoked` so it can run the handler and post the result back.
 */
export interface ActionRelayWiring {
  messaging: RelayMessaging;
  /** The agent that owns and runs the handler (descriptor `handler_agent`). */
  handlerAgent?: string;
  /** Receives action wiring errors; defaults to console.error when unset. */
  onError?: RelayErrorHook;
}

/** Route an action wiring failure through the hook, or console.error by default. */
function reportActionError(
  wiring: ActionRelayWiring,
  action: string,
  operation: string,
  message: string,
  error: unknown
): void {
  if (wiring.onError) {
    try {
      wiring.onError(error, { source: 'action', action, operation });
    } catch {
      // Error hooks must not throw into action wiring.
    }
    return;
  }
  console.error(`[agent-relay] ${message}`, error);
}

export function registerFacadeAction<TInput, TOutput>(
  actions: AgentRelayActions,
  def: RegisterActionInput<TInput, TOutput>,
  wiring?: ActionRelayWiring
): TypedActionHandle<TInput, TOutput> {
  const allowed = def.availableTo?.map(resolveAgentName);
  const policy: ActionPolicy | undefined =
    allowed || def.policy
      ? async (input, ctx) => {
          if (allowed && !allowed.includes(ctx.caller.name)) {
            return {
              allowed: false,
              reason: `${ctx.caller.name} is not permitted to call ${def.name}.`,
            };
          }
          return def.policy ? def.policy(input, ctx) : { allowed: true };
        }
      : undefined;

  const localHandle = actions.register<TInput, TOutput>({
    name: def.name,
    description: def.description,
    input: def.input,
    inputSchema: def.inputSchema,
    output: def.output,
    outputSchema: def.outputSchema,
    visibility: def.visibility,
    policy,
    handler: (input, ctx) => def.handler({ input, agent: ctx.caller, ctx }),
  });

  const relayUnsubscribe = wireRelayAction(actions, def, wiring, allowed);

  return createTypedActionHandle<TInput, TOutput>(def.name, () => {
    relayUnsubscribe?.();
    localHandle.unregister();
  });
}

/**
 * Register the action descriptor on the relay and subscribe the handler agent
 * to its `action.invoked` events. Returns an unsubscribe callback, or
 * `undefined` when no agent-scoped relay connection is available (in which case
 * the action stays purely in-process, matching legacy behavior).
 */
function wireRelayAction<TInput, TOutput>(
  actions: AgentRelayActions,
  def: RegisterActionInput<TInput, TOutput>,
  wiring: ActionRelayWiring | undefined,
  allowed: string[] | undefined
): (() => void) | undefined {
  const commands = wiring?.messaging.commands;
  if (!wiring || !commands?.agentScoped?.() || !commands.available?.()) {
    return undefined;
  }

  const handlerAgent = wiring.handlerAgent;
  if (!handlerAgent) {
    return undefined;
  }

  // Register the descriptor on the relay (fire-and-forget; failures are
  // reported but do not break local registration).
  void commands
    .register({
      command: def.name,
      description: def.description ?? def.name,
      handlerAgent,
      inputSchema: actionSchemaToJsonSchema(def.inputSchema ?? def.input),
      outputSchema: actionSchemaToJsonSchema(def.outputSchema ?? def.output),
      ...(allowed ? { availableTo: allowed } : {}),
    })
    .catch((error) => {
      reportActionError(
        wiring,
        def.name,
        'register',
        `failed to register action descriptor "${def.name}":`,
        error
      );
    });

  // Subscribe to invocations routed to this handler agent, then open the event
  // stream — `events.on(...)` only registers the handler; the socket is opened
  // by `events.connect()`. Without this the handler never sees `action.invoked`.
  const unsubscribe = wiring.messaging.events.on('actionInvoked', async (event) => {
    if (event.actionName !== def.name) {
      return;
    }
    await handleActionInvoked(actions, commands, def.name, event, wiring);
  });
  try {
    wiring.messaging.events.connect();
  } catch (error) {
    reportActionError(
      wiring,
      def.name,
      'connect',
      `failed to open the event stream for action "${def.name}":`,
      error
    );
  }
  return unsubscribe;
}

async function handleActionInvoked(
  actions: AgentRelayActions,
  commands: RelayMessaging['commands'],
  actionName: string,
  event: { invocationId: string; actionName: string; callerName: string },
  wiring: ActionRelayWiring
): Promise<void> {
  let input: unknown = {};
  try {
    const invocation = await commands.getInvocation(actionName, event.invocationId);
    input = invocation.input ?? {};
  } catch (error) {
    reportActionError(
      wiring,
      actionName,
      'load_invocation',
      `failed to load invocation "${event.invocationId}":`,
      error
    );
  }

  const result = await actions.invoke({
    name: actionName,
    input,
    caller: { name: event.callerName, type: 'agent' },
  });

  try {
    await commands.completeInvocation(
      actionName,
      event.invocationId,
      result.ok
        ? { output: toOutputRecord(result.output) }
        : { error: result.error?.message ?? 'handler failed' }
    );
  } catch (error) {
    reportActionError(
      wiring,
      actionName,
      'complete_invocation',
      `failed to complete invocation "${event.invocationId}":`,
      error
    );
  }
}

/** Coerce a handler return value into the `output` object the relay accepts. */
function toOutputRecord(output: unknown): Record<string, unknown> {
  if (output !== null && typeof output === 'object' && !Array.isArray(output)) {
    return output as Record<string, unknown>;
  }
  return { value: output };
}

export function createNotifyHandler(
  messages: EnrichedMessages,
  target: AgentLike,
  options: NotifyOptions
): NotifyHandler {
  return async () => {
    const subject = options.subject ? `@${resolveAgentName(options.subject)}` : undefined;
    const label = options.type ?? options.action ?? 'notification';
    const text = options.text ?? [`[${label}]`, subject].filter(Boolean).join(' ');
    await messages.dm({
      to: resolveAgentName(target),
      text,
      mode: deliveryToMode(options.delivery),
    });
  };
}
