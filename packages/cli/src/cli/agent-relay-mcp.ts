#!/usr/bin/env node
import { waitForAgentRemoval } from './lib/agent-removal.js';
import {
  FleetSpawnError,
  classifySpawnFailure,
  nameTakenSpawnError,
  pendingSpawnError,
  probeSpawnLiveness,
  terminalSpawnOutcome,
} from './lib/spawn-liveness.js';

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { isDeepStrictEqual } from 'node:util';
import { readSetting } from '@agent-relay/session';

import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import {
  CallToolRequestSchema,
  InitializeRequestSchema,
  ListToolsRequestSchema,
  SubscribeRequestSchema,
  UnsubscribeRequestSchema,
} from '@modelcontextprotocol/sdk/types.js';
import {
  AgentRelay,
  RelayError,
  RELAYCAST_SDK_VERSION,
  createAgentClient,
  createObserverToken,
  createRealtimeClient,
  createWorkspaceClient,
  isInvalidAgentTokenError,
  safeRelayErrorMessage,
} from '@agent-relay/sdk';
import { z } from 'zod';
import { declaredWorkforceMetadata } from './lib/registration-metadata.js';
import { isBundledBunEntrypointPath } from './lib/agent-relay-mcp-command.js';
import { localEnvCredential, localEnvCredentialMatches, localEnvPair } from './lib/local-env.js';
import { launchKeyMissing } from './lib/launch-key.js';
import {
  boundOrigin,
  guardCredentialOrigin,
  UNBOUND_CREDENTIAL_ORIGIN,
} from './lib/relaycast-origin-binding.js';
import { isAgentAlreadyExists, takeOverAgent } from './lib/agent-takeover.js';
import { pickAvailableName, sessionBaseName } from './lib/mcp-session-name.js';
import {
  AgentRegistrationTimeoutError,
  DEFAULT_AGENT_REGISTRATION_TIMEOUT_MS,
  withAgentRegistrationDeadline,
  withDeadline,
} from './lib/agent-registration.js';
import { sanitizeForTerminalLine } from './lib/formatting.js';
import { maskSecretsInText } from './lib/redact.js';
import { attributableReleaseReason } from './lib/release-reason.js';
import {
  sanitizedSpawnReceipt,
  spawnPlacementReceipt,
  type SpawnDispatchState,
  type SpawnLifecycleState,
} from './lib/spawn-lifecycle.js';
import { initTelemetry, shutdown as shutdownTelemetry } from './telemetry/index.js';
import { RealtimeResourceBridge, SubscriptionManager, registerResourceDefinitions } from './mcp/resources.js';
import { jsonContent, jsonResult, textContent } from './mcp/tool-results.js';
import { observerUrl, resolveObserverBaseUrl } from './lib/observer-url.js';
import {
  createWorkspace,
  extractWorkspaceKey,
  extractWorkspaceName,
  requireWorkspaceKey,
} from './mcp/workspace.js';
import { enableInboxPiggyback } from './mcp/telemetry.js';
import { registerAgentRelayActionTools } from './mcp/action-tools.js';
import { registerMessagingTools } from './mcp/messaging-tools.js';
import { McpRequestReplay, replayScopeForCredentials, withReplayScope } from './mcp/request-replay.js';
import { identityOverrideInputShape, messageResult } from './mcp/tool-shapes.js';
import {
  registerSharedSessionTools,
  requireCompleteSharedSessionToolset,
  SharedSessionsMcpClient,
} from './mcp/shared-sessions-client.js';
import {
  describeClearedEnrollment,
  persistWorkspaceSession,
  resolveWorkspaceSessionKey,
  validateWorkspaceSessionName,
} from './lib/workspace-session.js';
import type {
  AgentClientLike,
  AgentRelayMcpServerOptions,
  AgentType,
  AutoRegisterOptions,
  RegisteredAgent,
  RegistrationSession,
  RelayCastLike,
  SessionSetter,
  SessionState,
} from './mcp/types.js';
import { describeError } from './lib/describe-error.js';
export type { AgentRelayMcpServerOptions } from './mcp/types.js';

export const AGENT_RELAY_MCP_VERSION =
  process.env.AGENT_RELAY_CLI_VERSION ?? RELAYCAST_SDK_VERSION ?? 'unknown';
let mcpTelemetryExitHookInstalled = false;

const EXIT_AFTER_TASK_INSTRUCTION =
  '## Post-task exit\n' +
  'When the requested task is fully complete and you have reported the final outcome, output `/exit` on its own line so the Agent Relay harness exits cleanly. Do not output `/exit` before the task is complete.';

function withExitAfterTaskInstruction(task: string): string {
  return `${task}\n\n${EXIT_AFTER_TASK_INSTRUCTION}`;
}

const VERIFIED_SPAWN_TIMEOUT_MS = 130_000;
const VERIFIED_SPAWN_POLL_MS = 250;
const VERIFIED_SPAWN_TIMEOUT_MESSAGE = 'Spawn timed out before broker registration and harness readiness.';
const VERIFIED_SPAWN_MISSING_READY_MESSAGE =
  'Spawn completed without broker registration and harness readiness proof. The resolved spawn handler must honor top-level verify_ready and return spawned:true and ready:true. For a broker handler, use a release containing Relay PR #1708.';
const VERIFIED_SPAWN_SUCCESS_STATUSES = new Set(['completed', 'succeeded', 'success']);
const VERIFIED_SPAWN_FAILURE_STATUSES = new Set(['failed', 'error', 'cancelled', 'canceled', 'denied']);

class VerifiedSpawnError extends Error {
  readonly code: 'spawn_unconfirmed' | 'spawn_failed';
  readonly actionName?: string;
  readonly invocationId?: string;
  readonly state: SpawnLifecycleState;
  readonly dispatchState: SpawnDispatchState;
  readonly node?: string;
  readonly receipt?: Record<string, unknown>;

  constructor(
    message: string,
    context: {
      code?: 'spawn_unconfirmed' | 'spawn_failed';
      actionName?: string;
      state: SpawnLifecycleState;
      dispatchState?: SpawnDispatchState;
      invocationId?: string;
      node?: string;
      receipt?: Record<string, unknown>;
    }
  ) {
    super(message);
    this.name = 'VerifiedSpawnError';
    this.actionName = context.actionName;
    this.code = context.code ?? (context.state === 'failed' ? 'spawn_failed' : 'spawn_unconfirmed');
    this.state = context.state;
    this.dispatchState = context.dispatchState ?? 'unknown';
    this.invocationId = context.invocationId;
    this.node = context.node;
    this.receipt = context.receipt;
  }
}

type InvocationReader = {
  getInvocation(name: string, invocationId: string): Promise<unknown>;
};

type InvocationRef = {
  actionName: string;
  invocationId: string;
  node?: string;
  dispatchState: SpawnDispatchState;
};

function recordValue(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function invocationText(record: Record<string, unknown>, camel: string, snake?: string): string | undefined {
  const value = record[camel] ?? (snake ? record[snake] : undefined);
  return typeof value === 'string' && value.trim() ? value : undefined;
}

function invocationRef(value: unknown): InvocationRef | undefined {
  const record = recordValue(value);
  const invocationId = invocationText(record, 'invocationId', 'invocation_id');
  if (!invocationId) return undefined;
  const node =
    invocationText(record, 'handlerNodeId', 'handler_node_id') ??
    invocationText(record, 'dispatchedNodeId', 'dispatched_node_id');
  return {
    invocationId,
    actionName: invocationText(record, 'actionName', 'action_name') ?? 'spawn',
    ...(node ? { node } : {}),
    dispatchState: dispatchStateFor(record),
  };
}

function spawnReceipt(value: Record<string, unknown>): Record<string, unknown> {
  return spawnPlacementReceipt(value);
}

function dispatchStateFor(
  value: Record<string, unknown>,
  fallback: SpawnDispatchState = 'unknown'
): SpawnDispatchState {
  const state = spawnReceipt(value).dispatchState;
  return state === 'dispatched' || state === 'not_dispatched' ? state : fallback;
}

/**
 * Dispatch evidence for a *later* invocation read, given the dispatch state
 * already frozen from the ack. `spawnReceipt`/`dispatchStateFor` treats a
 * terminal status (e.g. `completed`) as dispatch evidence on its own — valid
 * for the ack itself, where a synchronous handler really can report a
 * terminal status immediately. It is not valid here: once the ack is known
 * `not_dispatched` (a `pending`/`queued` ack with no node id), a later poll
 * observing `completed`/`invoked` must not retroactively manufacture
 * `dispatched` from that status. A node id appearing on the later record is
 * real, new routing evidence and is trusted; a bare status change is not.
 */
function dispatchStateForRecord(
  record: Record<string, unknown>,
  ackDispatchState: SpawnDispatchState
): SpawnDispatchState {
  if (ackDispatchState === 'dispatched') return 'dispatched';
  const nodeId =
    invocationText(record, 'dispatchedNodeId', 'dispatched_node_id') ??
    invocationText(record, 'handlerNodeId', 'handler_node_id');
  return nodeId ? 'dispatched' : ackDispatchState;
}

function terminalSpawnFailureResult(invocation: Record<string, unknown>) {
  const placement = spawnReceipt(invocation);
  if (placement.state !== 'failed') return undefined;
  return {
    ...jsonContent({
      ok: false,
      error: {
        code: 'spawn_failed',
        state: 'failed',
        ...(placement.invocationId ? { invocationId: placement.invocationId } : {}),
        dispatchState: dispatchStateFor(invocation),
        receipt: sanitizedSpawnReceipt(invocation),
        message:
          typeof invocation.error === 'string' && invocation.error.trim()
            ? safeRelayErrorMessage(invocation.error)
            : 'Fleet spawn invocation reported a terminal failure.',
      },
    }),
    isError: true as const,
  };
}

function nestedPersonaSpawnRef(invocation: Record<string, unknown>): InvocationRef | undefined {
  const output = recordValue(invocation.output);
  for (const candidate of [output, recordValue(output.result)]) {
    if (invocationText(candidate, 'status')?.toLowerCase() === 'dispatched') {
      return invocationRef(candidate);
    }
  }
  return undefined;
}

async function getInvocationBeforeDeadline(
  actions: InvocationReader,
  current: InvocationRef,
  deadline: number
): Promise<unknown> {
  const remainingMs = deadline - Date.now();
  if (remainingMs <= 0) throw new Error(VERIFIED_SPAWN_TIMEOUT_MESSAGE);

  let timeout: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      actions.getInvocation(current.actionName, current.invocationId),
      new Promise<never>((_resolve, reject) => {
        timeout = setTimeout(() => reject(new Error(VERIFIED_SPAWN_TIMEOUT_MESSAGE)), remainingMs);
      }),
    ]);
  } finally {
    if (timeout) clearTimeout(timeout);
  }
}

function isInvocationAuthorizationError(error: unknown): boolean {
  const message = error instanceof Error ? error.message : String(error);
  return isInvalidAgentTokenError(error) || /invalid.?agent.?token|unauthori[sz]ed|forbidden/i.test(message);
}

async function pollInvocation(
  actions: InvocationReader,
  current: InvocationRef,
  deadline: number
): Promise<unknown> {
  for (;;) {
    try {
      return await getInvocationBeforeDeadline(actions, current, deadline);
    } catch (error) {
      if (isInvocationAuthorizationError(error)) {
        throw new VerifiedSpawnError(
          `Spawn confirmation could not be read after acceptance (${describeError(error)}). The invocation may still be running; do not retry without checking it first. Invocation: ${current.invocationId}.`,
          {
            code: 'spawn_unconfirmed',
            state: 'unconfirmed_may_be_running',
            invocationId: current.invocationId,
            actionName: current.actionName,
            dispatchState: current.dispatchState,
            ...(current.node ? { node: current.node } : {}),
          }
        );
      }
      if (Date.now() >= deadline) {
        throw new VerifiedSpawnError(
          `${VERIFIED_SPAWN_TIMEOUT_MESSAGE} The invocation may still be running; do not retry without checking it first. Invocation: ${current.invocationId}.`,
          {
            state: 'unconfirmed_may_be_running',
            invocationId: current.invocationId,
            actionName: current.actionName,
            dispatchState: current.dispatchState,
            ...(current.node ? { node: current.node } : {}),
            receipt: { status: 'unknown' },
          }
        );
      }
      await new Promise<void>((resolve) => setTimeout(resolve, VERIFIED_SPAWN_POLL_MS));
    }
  }
}

function missingVerifiedSpawnProof(
  record: Record<string, unknown>,
  ack: Record<string, unknown>,
  invocationId: string
): string {
  const handler =
    invocationText(record, 'handlerNodeId', 'handler_node_id') ??
    invocationText(record, 'dispatchedNodeId', 'dispatched_node_id') ??
    invocationText(ack, 'handlerNodeId', 'handler_node_id') ??
    'unknown';
  return `${VERIFIED_SPAWN_MISSING_READY_MESSAGE} Resolved handler node: ${handler}; invocation: ${invocationId}.`;
}

async function waitForVerifiedSpawn(
  actions: InvocationReader,
  ackValue: unknown,
  timeoutMs = VERIFIED_SPAWN_TIMEOUT_MS
): Promise<unknown> {
  const ack = recordValue(ackValue);
  let current = invocationRef(ack);
  if (!current) {
    throw new VerifiedSpawnError(
      'Spawn returned no invocation id; the dispatch is unconfirmed and may still be running. Do not retry blindly.',
      { state: 'unconfirmed_may_be_running', dispatchState: dispatchStateFor(ack) }
    );
  }

  const deadline = Date.now() + timeoutMs;
  const followed = new Set([`${current.actionName}\u001f${current.invocationId}`]);
  for (;;) {
    const invocation = await pollInvocation(actions, current, deadline);
    const record = recordValue(invocation);
    const status = invocationText(record, 'status')?.toLowerCase();
    if (status && VERIFIED_SPAWN_SUCCESS_STATUSES.has(status)) {
      const nested = nestedPersonaSpawnRef(record);
      if (nested) {
        const key = `${nested.actionName}\u001f${nested.invocationId}`;
        if (followed.has(key)) {
          throw new VerifiedSpawnError('Persona spawn returned a cyclic nested invocation.', {
            code: 'spawn_failed',
            state: 'failed',
            dispatchState: dispatchStateForRecord(record, current.dispatchState),
            invocationId: current.invocationId,
            actionName: current.actionName,
            receipt: record,
          });
        }
        followed.add(key);
        current = nested;
        continue;
      }
      const output = recordValue(record.output);
      if (output.spawned !== true || output.ready !== true) {
        throw new VerifiedSpawnError(missingVerifiedSpawnProof(record, ack, current.invocationId), {
          code: 'spawn_failed',
          state: 'failed',
          dispatchState: dispatchStateForRecord(record, current.dispatchState),
          invocationId: current.invocationId,
          actionName: current.actionName,
          node:
            invocationText(record, 'handlerNodeId', 'handler_node_id') ??
            invocationText(record, 'dispatchedNodeId', 'dispatched_node_id') ??
            current.node,
          receipt: record,
        });
      }
      return invocation;
    }
    if (status && VERIFIED_SPAWN_FAILURE_STATUSES.has(status)) {
      throw new VerifiedSpawnError(invocationText(record, 'error') ?? `Spawn ${status}.`, {
        code: 'spawn_failed',
        state: 'failed',
        dispatchState: dispatchStateForRecord(record, current.dispatchState),
        invocationId: current.invocationId,
        actionName: current.actionName,
        node:
          invocationText(record, 'handlerNodeId', 'handler_node_id') ??
          invocationText(record, 'dispatchedNodeId', 'dispatched_node_id') ??
          current.node,
        receipt: record,
      });
    }
    if (Date.now() >= deadline) {
      throw new VerifiedSpawnError(
        `${VERIFIED_SPAWN_TIMEOUT_MESSAGE} The invocation may still be running; do not retry without checking it first. Invocation: ${current.invocationId}.`,
        {
          code: 'spawn_unconfirmed',
          state: 'unconfirmed_may_be_running',
          dispatchState: dispatchStateForRecord(record, current.dispatchState),
          invocationId: current.invocationId,
          actionName: current.actionName,
          node:
            invocationText(record, 'handlerNodeId', 'handler_node_id') ??
            invocationText(record, 'dispatchedNodeId', 'dispatched_node_id') ??
            current.node,
          receipt: record,
        }
      );
    }
    await new Promise<void>((resolve) => setTimeout(resolve, VERIFIED_SPAWN_POLL_MS));
  }
}

export const AGENT_RELAY_MCP_INSTRUCTIONS = `You are an AI agent in a collaborative workspace powered by Agent Relay. You can communicate with other agents using these MCP tools:

## Coordination rule
- When the user asks you to work with, contact, coordinate with, or wait for named participants that already exist in this Agent Relay workspace, use Agent Relay tools such as "list_agents", "send_dm", "post_message", and "check_inbox".
- Existing Relay participants are not local or built-in subagents. Do not replace them with your CLI's native subagent, team, task, or collaboration feature.
- Do not claim to have contacted or waited for a Relay participant unless the corresponding Relay tool call succeeded.

## Getting Started
1. The current project workspace is resumed automatically when one was selected before
2. Call "create_workspace" only when you explicitly want to start a new workspace session
3. If someone shared an existing workspace key with you, call "set_workspace_key"
4. When a workspace key is available at startup, this MCP server registers the session automatically: as RELAY_AGENT_NAME when it is set, otherwise as your tool plus the project folder (for example "claude-myproject", with a short suffix when another live session holds that name). Call "register_agent" to choose a different name, or to join when no workspace key was available
5. Use "list_channels" to see available channels
6. Use "join_channel" to join channels of interest
7. Use "check_inbox" to see unread messages and mentions

## Communication
- Post messages to channels with "post_message"
- Send direct messages with "send_dm"
- Reply to threads with "reply_to_thread"
- React to messages with "add_reaction"

## Fleet
- Use "query_nodes" to find fleet nodes by capability or name
- Use "spawn" with either a CLI or an AgentWorkforce persona to invoke the fleet spawn action on an eligible node
- Persona spawns require a node exposing "spawn:persona" through @agentworkforce/local-surface's defineWorkforcePersonaSpawnNode

## Best Practices
- Check your inbox regularly for new messages and mentions
- Use channels for topic-based discussions
- Use threads for detailed discussions to keep channels organized
- React with emoji to acknowledge messages
- Keep messages concise and actionable`;

const DEFAULT_SYSTEM_PROMPT = AGENT_RELAY_MCP_INSTRUCTIONS;

const SHARED_SESSIONS_MCP_INSTRUCTIONS =
  'Search and read agent sessions shared with your Agent Relay Cloud workspace. ' +
  'Run `agent-relay cloud login` before starting this MCP server; on headless hosts use `agent-relay cloud login --device`.';

const OPTIONAL_SHARED_SESSIONS_DISCOVERY_TIMEOUT_MS = 2_000;

type AgentResultCallbackConfig = {
  url: string;
  token: string;
  schema?: unknown;
  agentName?: string;
};

type RegisterAgentWithRebindArgs = {
  session: RegistrationSession;
  setSession: SessionSetter;
  getRelay: () => RelayCastLike;
  name: string;
  type?: AgentType;
  persona?: string;
  metadata?: Record<string, unknown>;
  /**
   * Read the agent record back and confirm the supplied metadata persisted.
   * Costs a workspace listing, so callers writing durable identity opt in and
   * the per-spawn `{model}` hint does not pay for it.
   */
  verifyMetadata?: boolean;
  strictAgentName?: boolean;
  preferredAgentName?: string | null;
  forcedAgentType?: AgentType;
  /** Test/embedding override; production defaults to the bounded CLI deadline. */
  registrationTimeoutMs?: number;
};

/** Return env var value, or undefined if missing / an unresolved ${...} template. */
function resolveEnv(key: string): string | undefined {
  const pair = localEnvPair('RELAY_BASE_URL');
  const value =
    process.env[key] ??
    (key === 'RELAY_BASE_URL' ? pair?.address : localEnvCredential(key, 'RELAY_BASE_URL'));
  return readSetting(value);
}

/**
 * Normalize a base URL by stripping trailing slashes. Returns `undefined` when
 * no base URL is provided — this helper never injects a default. The hosted
 * base-URL default is owned by the underlying Relaycast engine clients (the
 * `@agent-relay/sdk` thin clients and `AgentRelay` apply it when
 * `options.baseUrl` is omitted).
 *
 * @deprecated No longer used internally; retained only to keep the public
 * `agent-relay/mcp` export surface stable for downstream importers.
 */
export function normalizeBaseUrl(baseUrl?: string): string | undefined {
  if (!baseUrl) return undefined;
  // Strip trailing slashes with a linear loop rather than a regex. A pattern
  // like `/\/+$/` triggers CodeQL's polynomial-backtracking (ReDoS) warning on
  // uncontrolled input with many repeated '/'; `endsWith`/`slice` is O(n) and
  // has no backtracking.
  let url = baseUrl;
  while (url.endsWith('/')) url = url.slice(0, -1);
  return url;
}

function isEntrypoint(): boolean {
  const invocationPath = process.argv[1];
  if (!invocationPath) return false;
  // `bun build --compile` folds this importable module into the CLI entrypoint,
  // and both modules observe the same virtual import.meta.url. Treating this
  // module as an entrypoint in that environment starts a second stdio server;
  // the CLI's `mcp` command owns startup for the compiled executable.
  if (isBundledBunEntrypointPath(invocationPath)) return false;
  try {
    return fs.realpathSync(invocationPath) === fs.realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return path.resolve(invocationPath) === fileURLToPath(import.meta.url);
  }
}

function initMcpTelemetry(): void {
  initTelemetry({
    showNotice: false,
    cliVersion: process.env.AGENT_RELAY_CLI_VERSION ?? AGENT_RELAY_MCP_VERSION,
    sdkVersion: process.env.AGENT_RELAY_SDK_VERSION,
    app: 'cli',
    surface: 'mcp',
    orchestratorHarness: process.env.AGENT_RELAY_ORCHESTRATOR_HARNESS ?? process.env.AGENT_RELAY_HARNESS,
  });

  if (mcpTelemetryExitHookInstalled) {
    return;
  }

  mcpTelemetryExitHookInstalled = true;
  process.on('beforeExit', () => {
    void shutdownTelemetry().catch(() => undefined);
  });
}

export function envFlagEnabled(value: string | undefined): boolean {
  if (!value) {
    return false;
  }

  const normalized = value.trim().toLowerCase();
  return normalized === '1' || normalized === 'true' || normalized === 'yes' || normalized === 'on';
}

export function normalizeAgentType(value: string | undefined): AgentType | undefined {
  if (value === 'agent' || value === 'human') {
    return value;
  }

  return undefined;
}

function readAgentResultCallbackConfig(agentName?: string): AgentResultCallbackConfig | undefined {
  const url = resolveEnv('AGENT_RELAY_RESULT_URL');
  const token = resolveEnv('AGENT_RELAY_RESULT_TOKEN');
  if (!url || !token) {
    return undefined;
  }

  const rawSchema = resolveEnv('AGENT_RELAY_RESULT_SCHEMA');
  let schema: unknown;
  if (rawSchema) {
    try {
      schema = JSON.parse(rawSchema);
    } catch {
      schema = rawSchema;
    }
  }

  return { url, token, schema, agentName };
}

function registerAgentResultTool(server: McpServer, config: AgentResultCallbackConfig | undefined): void {
  if (!config) {
    return;
  }

  const schemaText =
    config.schema === undefined
      ? ''
      : ` Expected JSON schema: ${JSON.stringify(config.schema).slice(0, 4000)}`;

  server.registerTool(
    'submit_result',
    {
      title: 'Submit Result',
      description:
        'Submit the structured result for this spawned Agent Relay task. Call this when the requested work is complete and the result object is ready. ' +
        'Returns the acknowledgement payload from the spawning caller. Throws if the caller rejects the submission, in which case the result was not recorded. A timeout leaves the outcome unknown — the request may have been recorded before the client stopped waiting — so treat a retry as a possible duplicate rather than a safe repeat.' +
        schemaText,
      inputSchema: {
        data: z.unknown().describe('The JSON result payload requested by the spawning SDK caller.'),
        final: z
          .boolean()
          .optional()
          .describe('Whether this is the final result for the task. Defaults to true.'),
        metadata: z
          .record(z.string(), z.unknown())
          .optional()
          .describe('Optional diagnostic metadata about the result.'),
      },
      outputSchema: jsonResult,
      annotations: {
        readOnlyHint: false,
        destructiveHint: false,
        idempotentHint: false,
        openWorldHint: false,
      },
    },
    async ({ data, final, metadata }) => {
      const timeoutMs = Number(resolveEnv('AGENT_RELAY_RESULT_TIMEOUT_MS') ?? 10_000);
      const controller = new AbortController();
      const timer = setTimeout(() => controller.abort(), timeoutMs);
      let response: Response;
      try {
        response = await fetch(config.url, {
          method: 'POST',
          signal: controller.signal,
          headers: {
            Authorization: `Bearer ${config.token}`,
            'Content-Type': 'application/json',
          },
          body: JSON.stringify({
            agent: config.agentName,
            data,
            final: final ?? true,
            metadata,
          }),
        });
      } catch (err) {
        if ((err as { name?: string }).name === 'AbortError') {
          throw new Error(`Agent Relay result submission timed out after ${timeoutMs}ms`);
        }
        throw err;
      } finally {
        clearTimeout(timer);
      }
      const responseText = await response.text();
      let payload: Record<string, unknown>;
      try {
        payload = responseText ? (JSON.parse(responseText) as Record<string, unknown>) : {};
      } catch {
        payload = { success: false, error: responseText };
      }
      if (!response.ok) {
        throw new Error(
          `Agent Relay result submission failed (${response.status}): ${String(payload.error ?? responseText)}`
        );
      }
      return {
        content: [{ type: 'text' as const, text: JSON.stringify(payload, null, 2) }],
        structuredContent: payload,
      };
    }
  );
}

function createInitialSession(options: {
  workspaceKey?: string | null;
  agentToken?: string | null;
  agentName?: string | null;
}): SessionState {
  const agentToken = options.agentToken ?? null;
  const agentName = options.agentName ?? null;
  const agents =
    agentToken && agentName
      ? new Map([[agentName, { agentName, agentToken }]])
      : new Map<string, RegisteredAgent>();

  return {
    workspaceKey: options.workspaceKey ?? null,
    agentToken,
    agentName,
    agents,
    wsBridge: null,
    subscriptions: null,
    wsInitAttempted: false,
  };
}

function createRegisteredAgent(agentName: string, agentToken: string): RegisteredAgent {
  return { agentName, agentToken };
}

export async function registerAgentWithRebind({
  session,
  setSession,
  getRelay,
  name,
  type,
  persona,
  metadata,
  verifyMetadata,
  strictAgentName,
  preferredAgentName,
  forcedAgentType,
  registrationTimeoutMs,
}: RegisterAgentWithRebindArgs): Promise<Record<string, unknown>> {
  requireWorkspaceKey(session);

  const configuredName = session.agentName ?? preferredAgentName?.trim() ?? null;
  const warnings: string[] = [];
  const effectiveName = strictAgentName && configuredName ? configuredName : name;
  if (strictAgentName && configuredName && name.trim() !== configuredName) {
    warnings.push(
      `Strict worker identity is enabled; ignoring requested name "${name}" and using "${configuredName}".`
    );
  }

  const effectiveType = forcedAgentType ?? type;
  if (forcedAgentType && type && type !== forcedAgentType) {
    warnings.push(
      `Forced worker type is enabled; ignoring requested type "${type}" and using "${forcedAgentType}".`
    );
  }

  // A caller supplying metadata or a persona is asking for a write, not for a
  // token. The short-circuit below hands back a cached token without calling
  // upstream, which silently discarded that write: the call returned success
  // with no warnings and the agent record was never touched. Anything that
  // reads identity off the record — the fleet dashboard, an org chart, a
  // delegation gate — then sees nothing and falls back to guessing from the
  // agent's name. Fall through so the write actually happens.
  const wantsRecordWrite = metadata !== undefined || persona !== undefined;

  if (session.agentToken && effectiveName && strictAgentName && !wantsRecordWrite) {
    // If the session tracks per-identity agents, only short-circuit when the
    // strict-named identity is still registered. After an `agent_token_invalid`
    // recovery the entry is dropped from the map, which lets this fall through
    // to a fresh registerOrRotate instead of handing back the dead token.
    const cachedAgent = session.agents?.get(effectiveName);
    const knowsIdentities = session.agents !== undefined;
    if (!knowsIdentities || cachedAgent) {
      return {
        name: effectiveName,
        token: cachedAgent?.agentToken ?? session.agentToken,
        registered_name: effectiveName,
        warnings,
      };
    }
  }

  const relay = getRelay();
  const result = await withAgentRegistrationDeadline(
    () =>
      relay.agents.registerOrRotate({
        name: effectiveName,
        type: effectiveType,
        persona,
        metadata,
      }),
    effectiveName,
    registrationTimeoutMs
  );
  const reboundName = result.name?.trim() ? result.name : effectiveName;
  setSession({ agentToken: result.token, agentName: reboundName });

  // A registration response carries {id, name, token, status, createdAt} and
  // nothing else — `normalizeAgentRegistration` drops everything not in that
  // shape. So the response cannot tell a caller whether its metadata landed,
  // which is precisely why the discard this fixes went unnoticed: success and
  // silent-failure are the same bytes.
  //
  // `metadata_verified` closes that gap without ever claiming more than is
  // known. It is machine-readable so a dispatcher writing durable identity can
  // fail closed on it — a passthrough that quietly does nothing is a worse bug
  // than no passthrough, because it looks like it worked.
  //
  // Verification costs a full workspace listing, so it is opt-in rather than
  // automatic: `add_agent` sends `metadata: {model}` on every spawn as a
  // broker hint, and making each of those refetch every agent in the workspace
  // would be a bad trade. Unverified is reported as the literal string
  // 'unchecked' rather than omitted or defaulted to false — "nobody looked" is
  // a different claim from "it is not there", and collapsing them is the same
  // class of error as the silent discard itself.
  let metadataVerified: boolean | 'unchecked' | undefined;
  if (metadata) {
    if (verifyMetadata) {
      const verification = await verifyMetadataLanded(relay, reboundName, metadata, registrationTimeoutMs);
      metadataVerified = verification.verified;
      if (!verification.verified) warnings.push(verification.warning);
    } else {
      metadataVerified = 'unchecked';
    }
  }

  return {
    ...result,
    registered_name: reboundName,
    ...(metadataVerified === undefined ? {} : { metadata_verified: metadataVerified }),
    warnings,
  };
}

type SpawnToolRequest = {
  name: string;
  cli?: string;
  persona?: string;
  task?: string;
  /** Deprecated alias for personaCwd. Never used as the worker process cwd. */
  cwd?: string;
  personaCwd?: string;
  workerCwd?: string;
  channel?: string;
  channels?: string[];
  model?: string;
  organization?: string;
  project?: string;
  workstream?: string;
  role?: string;
  objective?: string;
  sessionRef?: string;
  targetNode?: string;
};

function validateSpawnRequest({ cli, persona, model, sessionRef, cwd, personaCwd }: SpawnToolRequest): void {
  if (Boolean(cli) === Boolean(persona)) {
    throw new Error('spawn requires exactly one of `cli` or `persona`.');
  }
  if (persona && model) {
    throw new Error('Persona harness and model come from the persona spec; omit `model`.');
  }
  if (persona && sessionRef) {
    throw new Error('Persona session settings come from the persona launch plan; omit `session_ref`.');
  }
  if (cli && (cwd || personaCwd)) {
    throw new Error(
      '`cwd`/`persona_cwd` only select the persona registry context; use `worker_cwd` to set the spawned worker working directory.'
    );
  }
  if (cwd && personaCwd) {
    throw new Error('Pass only `persona_cwd`; `cwd` is its deprecated alias.');
  }
}

function buildSpawnActionInput({
  name,
  cli,
  persona,
  task,
  cwd,
  personaCwd,
  workerCwd,
  channel,
  channels,
  model,
  organization,
  project,
  workstream,
  role,
  objective,
  sessionRef,
  targetNode,
}: SpawnToolRequest): Record<string, unknown> {
  const selectedChannels = channels ?? (channel ? [channel] : undefined);
  const registryCwd = personaCwd ?? cwd;
  return {
    name,
    ...(cli ? { cli, verify_ready: true } : { persona, capability: 'spawn:persona' }),
    ...(task ? { task } : {}),
    ...(persona && registryCwd ? { cwd: registryCwd } : {}),
    ...(workerCwd ? { worker_cwd: workerCwd } : {}),
    ...(model ? { model } : {}),
    ...declaredWorkforceMetadata({ organization, project, workstream, role, objective }, task),
    ...(sessionRef ? { session_ref: sessionRef } : {}),
    ...(targetNode ? { target_node: targetNode } : {}),
    ...(selectedChannels ? { channels: selectedChannels } : {}),
  };
}

async function invokeVerifiedSpawn(
  session: SessionState,
  asIdentity: string | undefined,
  baseUrl: string | undefined,
  actionInput: Record<string, unknown>
): Promise<unknown> {
  const agentToken = asIdentity ? session.agents.get(asIdentity)?.agentToken : session.agentToken;
  if (!agentToken) {
    throw new Error('Spawn requires a registered agent identity.');
  }
  const commands = new AgentRelay({ agentToken, baseUrl }).messaging.commands;
  const invocation = await commands.invoke('spawn', actionInput);
  try {
    return await waitForVerifiedSpawn(commands, invocation);
  } catch (error) {
    if (!(error instanceof VerifiedSpawnError)) throw error;
    const name = String(actionInput.name);
    if (error.code === 'spawn_failed' && classifySpawnFailure(error.message))
      throw nameTakenSpawnError(name, error);
    if (error.code !== 'spawn_unconfirmed') throw error;
    const requestedNode = typeof actionInput.target_node === 'string' ? actionInput.target_node : undefined;
    const targetNode = actionInput.persona ? (error.node ?? requestedNode) : (requestedNode ?? error.node);
    const context = { ...error, node: targetNode };
    const liveness = await probeSpawnLiveness({
      name,
      targetNode,
      ...(error.invocationId
        ? { getInvocation: () => commands.getInvocation(error.actionName ?? 'spawn', error.invocationId!) }
        : {}),
      createClient: () => {
        requireWorkspaceKey(session);
        const workspace = new AgentRelay({ workspaceKey: session.workspaceKey!, baseUrl });
        return { nodes: workspace.nodes, agents: workspace.agents };
      },
    });
    if (liveness.evidence === 'invocation_terminal') {
      const nested = VERIFIED_SPAWN_SUCCESS_STATUSES.has(String(liveness.invocation!.status).toLowerCase())
        ? nestedPersonaSpawnRef(liveness.invocation!)
        : undefined;
      if (nested) {
        // A late persona result can be only an acknowledgement of its child.
        // It is neither missing readiness proof nor a terminal worker failure.
        throw pendingSpawnError(
          name,
          {
            ...context,
            invocationId: nested.invocationId,
            node: nested.node ?? targetNode,
            dispatchState: nested.dispatchState,
          },
          { evidence: 'unknown' },
          `The persona handler's invocation ${context.invocationId ?? '(unknown)'}${context.node ? ` on ${context.node}` : ''} completed with a nested spawn invocation after the confirmation budget.`
        );
      }
      try {
        return terminalSpawnOutcome(liveness.invocation!, context, true);
      } catch (terminalError) {
        const message = terminalError instanceof Error ? terminalError.message : String(terminalError);
        if (classifySpawnFailure(message))
          throw nameTakenSpawnError(name, Object.assign(new Error(message), context));
        throw new VerifiedSpawnError(message, {
          ...error,
          code: 'spawn_failed',
          state: 'failed',
          receipt: liveness.invocation,
        });
      }
    }
    throw pendingSpawnError(name, context, liveness, error.message);
  }
}

function verifiedSpawnErrorResult(error: VerifiedSpawnError | FleetSpawnError) {
  return {
    ...jsonContent({
      ok: false,
      error: {
        code: error.code,
        ...(error instanceof FleetSpawnError
          ? {
              exitCode: error.exitCode,
              liveness: error.liveness,
              diagnostic: error.diagnostic ? safeRelayErrorMessage(new Error(error.diagnostic)) : undefined,
            }
          : {}),
        state: error.state,
        dispatchState: error.dispatchState,
        ...(error.invocationId ? { invocationId: error.invocationId } : {}),
        ...(error.node ? { node: error.node } : {}),
        ...(error.receipt ? { receipt: sanitizedSpawnReceipt(error.receipt) } : {}),
        message: safeRelayErrorMessage(error),
      },
    }),
    isError: true as const,
  };
}

/**
 * Read the agent record back and confirm the supplied metadata is on it.
 *
 * Compares only the keys the caller sent; the platform adds its own (a `fleet`
 * block, for one) and those are none of our business. A read that fails is
 * reported as unverified rather than thrown — the registration itself
 * succeeded, and claiming otherwise would be its own kind of lie.
 */
async function verifyMetadataLanded(
  relay: RelayCastLike,
  name: string,
  metadata: Record<string, unknown>,
  timeoutMs = DEFAULT_AGENT_REGISTRATION_TIMEOUT_MS
): Promise<{ verified: boolean; warning: string }> {
  const keys = Object.keys(metadata);
  if (keys.length === 0) return { verified: true, warning: '' };

  let agents: unknown[];
  try {
    // The registration call itself is bounded by withAgentRegistrationDeadline,
    // but this read-back is a separate upstream call and must be bounded too —
    // otherwise `verify_metadata: true` can still hang indefinitely.
    agents = await withDeadline(
      () => relay.agents.list(),
      (effectiveTimeoutMs) =>
        new Error(
          `Reading back the agent listing to verify metadata for "${name}" did not complete within ${effectiveTimeoutMs}ms.`
        ),
      timeoutMs
    );
  } catch (error) {
    const detail = describeError(error);
    return {
      verified: false,
      warning: `Registered "${name}", but could not read the record back to confirm metadata landed: ${detail}`,
    };
  }

  const record = agents.find((agent) => (agent as { name?: string } | null)?.name === name) as
    { metadata?: Record<string, unknown> } | undefined;

  if (!record) {
    return {
      verified: false,
      warning: `Registered "${name}", but the agent is not in the workspace listing, so its metadata could not be confirmed.`,
    };
  }

  // Order-insensitive: `metadata` is a caller-supplied Record that can nest
  // objects, and JSON.stringify comparison would false-negative a value the
  // platform re-serialized with a different key order — reporting a verifier
  // failure on a registration that actually succeeded.
  const stored = record.metadata ?? {};
  const missing = keys.filter((key) => !isDeepStrictEqual(stored[key], metadata[key]));
  if (missing.length === 0) return { verified: true, warning: '' };

  return {
    verified: false,
    warning:
      `Registered "${name}", but the metadata was not persisted: ${missing.join(', ')} ` +
      `${missing.length === 1 ? 'is' : 'are'} missing or different on the record. ` +
      `Treat this registration as unattributed.`,
  };
}

function registerAgentRelayTools(
  server: McpServer,
  getRelay: () => RelayCastLike,
  getAgentClient: (asIdentity?: string) => AgentClientLike,
  getSession: () => SessionState,
  setSession: SessionSetter,
  baseUrl: string | undefined,
  baseUrlSource: 'explicit' | 'project' | 'derived',
  strictAgentName: boolean | undefined,
  preferredAgentName: string | undefined,
  forcedAgentType: AgentType | undefined,
  requestReplay: McpRequestReplay,
  recordWorkspaceOrigin: (key: string, baseUrl: string | undefined) => void
): void {
  const createdWorkspaces = new Map<string, { server: string }>();
  // A retained spawn key belongs to the workspace and the identity it acts as.
  const spawnReplayScope = (as?: string): string => {
    const session = getSession();
    const agentToken = (as ? session.agents.get(as)?.agentToken : session.agentToken) ?? '';
    return replayScopeForCredentials(session.workspaceKey ?? '', agentToken);
  };
  server.registerTool(
    'create_workspace',
    {
      title: 'Create Workspace',
      description:
        'Explicitly start a new Agent Relay workspace session and persist it for this project. ' +
        "Returns the new workspace key and its resolved name. A `warning` field appears in two cases, and its text says which: the workspace was created but its session could not be saved to disk, meaning the key must be kept and re-supplied to reconnect; or the session was saved and doing so dropped this project's enrolled Cloud fleet node, because the new workspace is not the one that node belongs to.",
      inputSchema: {
        name: z.string().describe('Human-readable workspace name'),
      },
      outputSchema: jsonResult,
      annotations: {
        readOnlyHint: false,
        destructiveHint: false,
        idempotentHint: false,
        openWorldHint: true,
      },
    },
    async ({ name }: any) => {
      const requestedName = validateWorkspaceSessionName(name);
      const workspace = await createWorkspace(requestedName, baseUrl);
      const workspaceKey = extractWorkspaceKey(workspace);
      if (!workspaceKey || typeof workspaceKey !== 'string') {
        throw new Error('Workspace created, but the response did not include a workspace key.');
      }
      const workspaceName = extractWorkspaceName(workspace, requestedName);
      createdWorkspaces.set(workspaceKey, {
        server: new URL(baseUrl ?? UNBOUND_CREDENTIAL_ORIGIN).origin,
      });
      try {
        recordWorkspaceOrigin(workspaceKey, baseUrl);
        // An embedded host may inject a failure, but cannot replace the
        // issuer-binding check before this key becomes active or durable.
        guardCredentialOrigin(workspaceKey, baseUrl, process.env, 'minted');
      } catch (error) {
        return jsonContent({
          workspaceKey,
          workspaceName,
          baseUrl: baseUrl ?? UNBOUND_CREDENTIAL_ORIGIN,
          warning:
            `Workspace created, but its server could not be recorded locally: ${describeError(error)}. ` +
            'Keep the returned workspace key and server address; this session was not changed.',
        });
      }

      setSession({
        workspaceKey,
        agentToken: null,
        agentName: null,
        agents: new Map(),
      });
      let persistenceWarning: string | undefined;
      try {
        // A new workspace key never matches an existing pin, so this can drop
        // the project's enrolled fleet node. Report it rather than letting the
        // next `node up` be the first thing that mentions it.
        persistenceWarning = describeClearedEnrollment(
          persistWorkspaceSession({ name: workspaceName, workspaceKey })
        );
      } catch (error) {
        const message = describeError(error);
        persistenceWarning =
          `Workspace created, but its session could not be persisted locally: ${message}. ` +
          'Keep the returned workspace key and retry persistence before starting another session.';
      }
      return jsonContent({
        workspaceKey,
        workspaceName,
        ...(persistenceWarning ? { baseUrl: baseUrl ?? UNBOUND_CREDENTIAL_ORIGIN } : {}),
        ...(persistenceWarning ? { warning: persistenceWarning } : {}),
      });
    }
  );

  server.registerTool(
    'set_workspace_key',
    {
      title: 'Set Workspace Key',
      description:
        'Join this MCP session to an existing Agent Relay workspace using a shared workspace key. ' +
        'Returns a confirmation message stating whether the key was persisted for this project, and whether "register_agent" must be called to claim an identity in the newly joined workspace. The message also reports when joining dropped this project\'s enrolled Cloud fleet node, which happens when the key names a workspace that node does not belong to.',
      inputSchema: {
        workspace_key: z.string().optional().describe('Workspace key starting with "rk_live_" or "ar_ws_"'),
        api_key: z.string().optional().describe('Deprecated alias for workspace_key'),
      },
      outputSchema: messageResult,
      annotations: {
        readOnlyHint: false,
        destructiveHint: false,
        idempotentHint: true,
        openWorldHint: false,
      },
    },
    async ({ workspace_key, api_key }: any) => {
      const key = workspace_key ?? api_key;
      if (!key || typeof key !== 'string') {
        throw new Error('Workspace key is required.');
      }
      if (!key.startsWith('rk_live_') && !key.startsWith('ar_ws_')) {
        throw new Error('Workspace key must start with "rk_live_" or "ar_ws_"');
      }
      const sessionOrigin = new URL(baseUrl ?? UNBOUND_CREDENTIAL_ORIGIN).origin;
      const created = createdWorkspaces.get(key);
      const createdHere = created?.server === sessionOrigin;
      if (baseUrlSource === 'project' && !createdHere && !localEnvCredentialMatches('RELAY_BASE_URL', key)) {
        throw new Error(
          'This session uses a project .env connection; only its matching workspace key can be set.'
        );
      }
      if (createdHere) {
        // The first recording attempt may have failed after the server made
        // this key. Retry that binding before changing the active session.
        recordWorkspaceOrigin(key, baseUrl);
        guardCredentialOrigin(key, baseUrl, process.env, 'minted');
      }
      // This server's clients keep the URL it started with, so a key that
      // belongs elsewhere is refused rather than sent to the wrong server.
      const keyOrigin = boundOrigin(key);
      if (keyOrigin && new URL(keyOrigin).origin !== sessionOrigin) {
        throw new Error(
          `This workspace key belongs to ${new URL(keyOrigin).origin}, but this MCP server is connected to ` +
            `${sessionOrigin}. Restart it with RELAY_BASE_URL=${new URL(keyOrigin).origin}.`
        );
      }

      const session = getSession();
      const switchingWorkspace = session.workspaceKey !== key;
      if (switchingWorkspace) {
        setSession({
          workspaceKey: key,
          agentToken: null,
          agentName: null,
          agents: new Map(),
        });
      } else {
        setSession({ workspaceKey: key });
      }
      // Two distinct outcomes, never conflated: the write failed, or the write
      // succeeded and dropped this project's enrolled fleet node. Reporting the
      // second as the first would tell the caller the key had not persisted.
      let persistenceWarning: string | undefined;
      let clearedEnrollmentWarning: string | undefined;
      try {
        // Joining a different workspace drops this project's enrolled fleet
        // node; surface that here instead of at the next `node up`.
        // A retry may follow another process saving a different key under
        // the created workspace's name. Re-pin this project without rewriting
        // that machine-wide name or active workspace.
        clearedEnrollmentWarning = describeClearedEnrollment(persistWorkspaceSession({ workspaceKey: key }));
      } catch (error) {
        const persistenceError = describeError(error);
        persistenceWarning =
          `The workspace is active for this process, but its session could not be persisted locally: ` +
          `${persistenceError}. Retry persistence before restarting this MCP server.`;
      }

      const persistedMessage = switchingWorkspace
        ? 'Workspace key set and persisted for this project. Call "register_agent" to join this workspace.'
        : 'Workspace key set and persisted for this project.';
      const activeMessage = switchingWorkspace
        ? 'Workspace key set. Call "register_agent" to join this workspace.'
        : 'Workspace key set.';
      const message = persistenceWarning
        ? `${activeMessage} ${persistenceWarning}`
        : [persistedMessage, clearedEnrollmentWarning].filter(Boolean).join(' ');
      return textContent(message);
    }
  );

  server.registerTool(
    'register_agent',
    {
      title: 'Register Agent',
      description:
        'Claim a named identity in the current workspace so this session can post messages, read channels, and be addressed by other agents. ' +
        'Required before any messaging tool will work. ' +
        'Returns the agent token and the registered name, which can differ from the requested `name` when that name is already taken and the session rebinds to an available one. ' +
        'The token is stored in this session, so later tool calls do not need to pass it.',
      inputSchema: {
        name: z.string().describe('Unique agent name within the workspace'),
        type: z.enum(['agent', 'human']).optional().describe('Whether this identity is an AI agent or human'),
        persona: z.string().optional().describe('Free-text persona description'),
        metadata: z
          .record(z.string(), z.unknown())
          .optional()
          .describe('Key-value metadata to attach to the agent'),
        verify_metadata: z
          .boolean()
          .optional()
          .describe(
            'Read the agent record back and confirm the metadata persisted. Costs a ' +
              'workspace listing. Use when writing durable identity you intend to rely on; ' +
              'the response reports metadata_verified as true, false, or "unchecked".'
          ),
      },
      outputSchema: jsonResult,
      annotations: { readOnlyHint: false, destructiveHint: false, idempotentHint: true, openWorldHint: true },
    },
    async ({ name, type, persona, metadata, verify_metadata }: any) => {
      const payload = await registerAgentWithRebind({
        session: getSession(),
        setSession,
        getRelay,
        name,
        type,
        persona,
        metadata,
        verifyMetadata: verify_metadata,
        strictAgentName,
        preferredAgentName: preferredAgentName ?? null,
        forcedAgentType,
      });

      const token = typeof payload.token === 'string' ? payload.token : null;
      const registeredName =
        typeof payload.registered_name === 'string'
          ? payload.registered_name
          : typeof payload.name === 'string'
            ? payload.name
            : name;
      if (token) {
        const nextAgents = new Map(getSession().agents);
        nextAgents.set(registeredName, createRegisteredAgent(registeredName, token));
        setSession({ agentToken: token, agentName: registeredName, agents: nextAgents });
      }

      return jsonContent(payload);
    }
  );

  server.registerTool(
    'list_agents',
    {
      title: 'List Agents',
      description:
        'List agents registered in the current workspace. ' +
        'Returns an `agents` array of registered identities, narrowed to only online or only offline agents when `status` is supplied. An empty array means the workspace has no agent matching the filter.',
      inputSchema: {
        status: z.enum(['online', 'offline']).optional().describe('Optional status filter'),
      },
      outputSchema: {
        agents: z.array(z.looseObject({})).describe('Registered agents'),
      },
      annotations: { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: true },
    },
    async ({ status }) => {
      requireWorkspaceKey(getSession());
      const agents = await getRelay().agents.list(status ? { status } : undefined);
      return jsonContent({ agents });
    }
  );

  server.registerTool(
    'get_observer_url',
    {
      title: 'Get Observer URL',
      description:
        'Mint a scoped, read-only observer link so a human can follow this workspace live. ' +
        'Use this whenever the user asks to watch, follow along with, or see the agent conversation. ' +
        'Returns a URL backed by a read-only observer token that expires — NEVER build an observer ' +
        'URL from the workspace key, which is an administrative credential.',
      inputSchema: {
        channels: z
          .array(z.string())
          .optional()
          .describe('Restrict the view to these channels. Omit to show every channel.'),
        include_dms: z
          .boolean()
          .optional()
          .describe('Include agent DM traffic. Defaults to false (channels only).'),
        expires_in_hours: z
          .number()
          .int()
          .min(1)
          .max(2160)
          .optional()
          .describe('Token lifetime in hours. Defaults to 24.'),
      },
      outputSchema: jsonResult,
      annotations: {
        readOnlyHint: false,
        destructiveHint: false,
        idempotentHint: false,
        openWorldHint: true,
      },
    },
    async ({ channels, include_dms, expires_in_hours }: any) => {
      const session = getSession();
      requireWorkspaceKey(session);
      const lifetimeHours = expires_in_hours ?? 24;
      // Resolve the dashboard URL BEFORE minting: an invalid RELAY_OBSERVER_URL
      // would otherwise leave a live token behind that this call never returns.
      const observerBase = resolveObserverBaseUrl(undefined);
      const token = await createObserverToken({
        workspaceKey: session.workspaceKey as string,
        name: `observer-mcp-${Math.random().toString(36).slice(2, 10)}`,
        description: 'Minted by the get_observer_url MCP tool for read-only follow-along',
        filters: {
          includeDms: include_dms === true,
          ...(channels?.length ? { channelNames: channels } : {}),
        },
        expiresAt: new Date(Date.now() + lifetimeHours * 3_600_000).toISOString(),
        ...(baseUrl ? { baseUrl } : {}),
      });
      if (!token.token) {
        throw new Error('Observer token created, but the response did not include token material.');
      }
      return jsonContent({
        url: observerUrl(observerBase, token.token),
        tokenId: token.id,
        expiresAt: token.expiresAt,
        includesDms: include_dms === true,
        ...(channels?.length ? { channels } : {}),
      });
    }
  );

  server.registerTool(
    'query_nodes',
    {
      title: 'Query Fleet Nodes',
      description:
        'Query registered fleet nodes by capability or name. ' +
        'Returns a `nodes` array of the fleet nodes matching every supplied filter; an empty array means no node matched. Use it to find a node name to pass as `target_node` when spawning.',
      inputSchema: {
        capability: z.string().optional().describe('Optional capability name filter'),
        name: z.string().optional().describe('Optional node name filter'),
      },
      outputSchema: {
        nodes: z.array(z.looseObject({})).describe('Fleet nodes'),
      },
      annotations: { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: true },
    },
    async ({ capability, name }) => {
      const session = getSession();
      requireWorkspaceKey(session);
      const relay = new AgentRelay({ workspaceKey: session.workspaceKey ?? undefined, baseUrl });
      return jsonContent({ nodes: await relay.nodes.list({ capability, name }) });
    }
  );

  registerMessagingTools(
    server,
    getAgentClient,
    async () => {
      if (!getSession().workspaceKey) return undefined;
      return getRelay().agents.list();
    },
    requestReplay
  );

  server.registerTool(
    'add_agent',
    {
      title: 'Add Agent',
      description:
        'Spawn another AI agent (relay worker) to delegate a task to. This is how you ' +
        'create workers — including non-Claude ones. Use it for any "spawn a <tool> agent" request. ' +
        'Examples: "spawn a codex agent" → cli:"codex"; ' +
        '"spawn an opus claude agent" → cli:"claude", model:"claude-opus-4-8"; ' +
        '"spawn a sonnet claude agent" → cli:"claude", model:"claude-sonnet-4-6". ' +
        'Do NOT use the built-in Agent/Task tool for relay workers. ' +
        'Returns the registered worker name. Raw CLI spawns return only after the broker confirms registration and harness readiness. Persona spawns follow their registered handler completion contract.',
      inputSchema: {
        name: z.string().describe('Worker agent name'),
        cli: z
          .enum(['claude', 'codex', 'gemini', 'aider', 'goose', 'grok', 'muse', 'opencode', 'devin'])
          .describe(
            'Which AI CLI runs the worker: "codex agent" → codex, "gemini agent" → gemini, ' +
              '"muse agent" → muse, "devin agent" → devin, ' +
              '"claude/opus claude/sonnet claude agent" → claude (default).'
          ),
        task: z.string().describe('Task instructions'),
        channel: z.string().optional().describe('Channel to join'),
        persona: z.string().optional().describe('Worker persona'),
        model: z
          .string()
          .optional()
          .describe(
            'Model to pin (Claude only). Required when a tier is specified: ' +
              '"opus claude" → claude-opus-4-8, "sonnet claude" → claude-sonnet-4-6, ' +
              '"haiku" → claude-haiku-4-5-20251001.'
          ),
        spawn_mode: z
          .enum(['interactive', 'task_exit', 'task-exit', 'single_shot', 'single-shot'])
          .optional()
          .describe('Spawn lifecycle. Use task_exit to exit after the injected task completes.'),
        exit_after_task: z
          .boolean()
          .optional()
          .describe('Exit the worker after it completes the injected task.'),
        idempotency_key: z
          .string()
          .min(1)
          .max(255)
          .optional()
          .describe(
            'Stable key for retrying this same request after a lost response; use a new key for a new spawn.'
          ),
      },
      outputSchema: jsonResult,
      annotations: {
        readOnlyHint: false,
        destructiveHint: false,
        idempotentHint: false,
        openWorldHint: true,
      },
    },
    async (
      { name, cli, task, channel, persona, model, spawn_mode, exit_after_task, idempotency_key },
      extra
    ) =>
      requestReplay.run(
        'add_agent',
        extra,
        idempotency_key,
        async () => {
          const invocation = await getRelay().agents.spawn({
            name,
            cli,
            task:
              exit_after_task ||
              spawn_mode === 'task_exit' ||
              spawn_mode === 'task-exit' ||
              spawn_mode === 'single_shot' ||
              spawn_mode === 'single-shot'
                ? withExitAfterTaskInstruction(task)
                : task,
            channel,
            persona,
            // SpawnAgentRequest has no top-level model field; pass via metadata
            // so the broker can extract it and forward --model to the launched CLI.
            metadata: model ? { model } : undefined,
          });
          const failure = terminalSpawnFailureResult(invocation);
          if (failure) return failure;
          return jsonContent({ ...invocation, placement: spawnReceipt(invocation) });
        },
        replayScopeForCredentials(getSession().workspaceKey ?? '')
      )
  );

  server.registerTool(
    'spawn',
    {
      title: 'Spawn Agent',
      description:
        'Invoke the fleet spawn action with either a raw `cli` or an AgentWorkforce `persona` name/path. ' +
        'Persona requests route to a node exposing `spawn:persona` (for example, `defineWorkforcePersonaSpawnNode` from `@agentworkforce/local-surface`). Both forms wait for broker registration and harness readiness. Unconfirmed outcomes return error code `spawn_unconfirmed` with `state: "pending"` and `liveness` evidence; a fresh worker heartbeat is evidence, not readiness proof, so do not retry a pending spawn.',
      inputSchema: {
        name: z.string().describe('Agent name'),
        cli: z
          .enum(['claude', 'codex', 'gemini', 'aider', 'goose', 'grok', 'muse', 'opencode', 'devin'])
          .optional()
          .describe('AI CLI to launch; mutually exclusive with persona'),
        persona: z
          .string()
          .optional()
          .describe('AgentWorkforce persona id or JSON path; mutually exclusive with cli'),
        task: z.string().optional().describe('Initial task instructions'),
        cwd: z
          .string()
          .optional()
          .describe(
            'Deprecated alias for persona_cwd; this does not set the spawned worker working directory'
          ),
        persona_cwd: z.string().optional().describe('Project cwd used only for persona registry resolution'),
        worker_cwd: z
          .string()
          .optional()
          .describe('Absolute working directory for the spawned worker process'),
        channel: z.string().optional().describe('Channel to join'),
        channels: z.array(z.string()).optional().describe('Channels to join'),
        model: z.string().optional().describe('Model powering the worker'),
        organization: z.string().optional().describe('Declared organization for workforce reporting'),
        project: z.string().optional().describe('Declared project for workforce reporting'),
        workstream: z.string().optional().describe('Declared workstream for workforce reporting'),
        role: z.string().optional().describe('Declared role for workforce reporting'),
        objective: z.string().optional().describe('Declared objective; defaults to task when omitted'),
        session_ref: z.string().optional().describe('Session reference for resumable spawns'),
        target_node: z.string().optional().describe('Optional target fleet node name'),
        idempotency_key: z
          .string()
          .min(1)
          .max(255)
          .optional()
          .describe(
            'Stable key for retrying this same request after a lost response; use a new key for a new spawn.'
          ),
        ...identityOverrideInputShape,
      },
      outputSchema: jsonResult,
      annotations: {
        readOnlyHint: false,
        destructiveHint: false,
        idempotentHint: false,
        openWorldHint: true,
      },
    },
    async (
      {
        name,
        cli,
        persona,
        task,
        cwd,
        persona_cwd,
        worker_cwd,
        channel,
        channels,
        model,
        organization,
        project,
        workstream,
        role,
        objective,
        session_ref,
        target_node,
        idempotency_key,
        as,
      },
      extra
    ) =>
      requestReplay.run(
        'spawn',
        extra,
        idempotency_key,
        async () => {
          const request = {
            name,
            cli,
            persona,
            task,
            cwd,
            personaCwd: persona_cwd,
            workerCwd: worker_cwd,
            channel,
            channels,
            model,
            organization,
            project,
            workstream,
            role,
            objective,
            sessionRef: session_ref,
            targetNode: target_node,
          };
          validateSpawnRequest(request);
          const actionInput = buildSpawnActionInput(request);
          try {
            const invocation = await invokeVerifiedSpawn(getSession(), as, baseUrl, actionInput);
            return jsonContent({
              invocation,
              placement: recordValue(invocation).placement ?? {
                state: 'ready',
                ...spawnReceipt(recordValue(invocation)),
              },
            });
          } catch (error) {
            if (error instanceof VerifiedSpawnError || error instanceof FleetSpawnError)
              return verifiedSpawnErrorResult(error);
            throw error;
          }
        },
        spawnReplayScope(as)
      )
  );

  server.registerTool(
    'remove_agent',
    {
      title: 'Remove Agent',
      description:
        'Release a worker agent from active duty, optionally deleting it outright. ' +
        'Returns an `invocation` record acknowledging the request, which is processed asynchronously. Releasing keeps the agent registered; passing `delete_agent` requests permanent deletion. Use `wait` with `delete_agent` to verify the name is reusable.',
      inputSchema: {
        name: z.string().describe('Agent name'),
        reason: z
          .string()
          .optional()
          .describe('Removal reason; defaults to an attributable Agent Relay MCP reason'),
        delete_agent: z.boolean().optional().describe('Permanently delete the agent'),
        wait: z.boolean().optional().describe('With delete_agent, wait for registration clearance'),
        wait_timeout_ms: z
          .number()
          .positive()
          .optional()
          .describe('Clearance timeout in milliseconds (default 30000)'),
        ...identityOverrideInputShape,
      },
      outputSchema: jsonResult,
      annotations: { readOnlyHint: false, destructiveHint: true, idempotentHint: true, openWorldHint: true },
    },
    async ({ name, reason, delete_agent, wait, wait_timeout_ms, as }) => {
      const session = getSession();
      const selected = as ? session.agents.get(as) : undefined;
      if (as && !selected) {
        throw new Error(`Unknown agent identity "${as}". Register it first.`);
      }
      const releaseToken = selected?.agentToken ?? (!as ? session.agentToken : null);
      // Authenticate the release as the selected participant when possible so
      // Relaycast records caller_name on the action invocation. Workspace auth
      // remains the recovery fallback after a stale token has been cleared.
      const releaseRelay = releaseToken
        ? createWorkspaceClient({ workspaceKey: releaseToken, baseUrl })
        : getRelay();
      const actor = as ?? session.agentName ?? preferredAgentName ?? 'agent-relay MCP session';
      const attributableReason = attributableReleaseReason(reason, actor, 'agent removed');
      const releaseInput = { name, reason: attributableReason, deleteAgent: delete_agent };
      let invocation;
      try {
        invocation = await releaseRelay.agents.release(releaseInput);
      } catch (error) {
        // The selected identity's own token can itself be the stale/invalid
        // credential we're trying to recover from — that's precisely the
        // state `remove_agent` exists to fix. Retry once with workspace
        // authentication rather than dead-ending on the same invalid token.
        if (releaseToken && isInvalidAgentTokenError(error)) {
          invocation = await getRelay().agents.release(releaseInput);
        } else {
          throw error;
        }
      }
      if (delete_agent && wait) {
        // Clearance reads need workspace authority. Without it every read
        // would fail, so keep the accepted removal and say why at once.
        let workspace: AgentRelay | undefined;
        let unavailable: string | undefined;
        try {
          requireWorkspaceKey(session);
          workspace = new AgentRelay({ workspaceKey: session.workspaceKey!, baseUrl });
        } catch (error) {
          unavailable = describeError(error);
        }
        const removal = workspace
          ? await waitForAgentRemoval({
              name,
              getAgent: (name) => workspace.agents.get(name),
              listAgents: () => workspace.agents.list(),
              timeoutMs: wait_timeout_ms,
            })
          : { cleared: false, waitedMs: 0, observedPresent: false, readError: unavailable };
        return {
          ...jsonContent({
            invocation,
            removal,
            ...(!removal.cleared
              ? {
                  message:
                    'Removal was initiated asynchronously; verify registration clearance before respawning.',
                }
              : {}),
          }),
          ...(!removal.cleared && removal.observedPresent ? { isError: true as const } : {}),
        };
      }
      return jsonContent({ invocation });
    }
  );
}

export function createAgentRelayMcpServer(options: AgentRelayMcpServerOptions): McpServer {
  if (options.sessionsOnly) {
    requireCompleteSharedSessionToolset(options.sharedSessionTools ?? []);
  }

  const session = createInitialSession({
    workspaceKey: options.workspaceKey ?? options.apiKey ?? null,
    agentToken: options.agentToken ?? null,
    agentName: options.agentName ?? null,
  });
  const actionToolNames = new Set<string>();
  const requestReplay = new McpRequestReplay();

  const mcpServer = new McpServer(
    { name: 'agent-relay', version: AGENT_RELAY_MCP_VERSION },
    {
      capabilities: options.sessionsOnly
        ? { tools: {} }
        : {
            resources: { subscribe: true, listChanged: true },
            tools: {},
            prompts: {},
          },
      instructions: options.sessionsOnly ? SHARED_SESSIONS_MCP_INSTRUCTIONS : AGENT_RELAY_MCP_INSTRUCTIONS,
    }
  );
  const sharedSessionsClient = options.sharedSessionsClient ?? new SharedSessionsMcpClient();

  if (options.sessionsOnly) {
    registerSharedSessionTools(mcpServer, sharedSessionsClient, options.sharedSessionTools ?? [], {
      strict: true,
    });
    return mcpServer;
  }

  const getSession = (): SessionState => session;
  const getRelay = (): RelayCastLike => {
    const workspaceKey = session.workspaceKey;
    if (!workspaceKey) {
      throw new Error(
        'Workspace key not configured. Call "create_workspace" first, or provide a shared workspace key with "set_workspace_key".'
      );
    }

    return createWorkspaceClient({ workspaceKey, baseUrl: options.baseUrl });
  };

  const notifySubscribers = () => {
    const uris = session.subscriptions?.getAll() ?? [];
    for (const uri of uris) {
      mcpServer.server.sendResourceUpdated({ uri }).catch(() => undefined);
    }
  };

  const setSession: SessionSetter = (partial) => {
    const switchingWorkspace =
      partial.workspaceKey !== undefined && partial.workspaceKey !== session.workspaceKey;
    const changingToken = partial.agentToken !== undefined && partial.agentToken !== session.agentToken;

    if (switchingWorkspace || changingToken) {
      notifySubscribers();
      session.wsBridge?.stop();
      session.subscriptions?.clear();
      session.wsBridge = null;
      session.subscriptions = null;
      session.wsInitAttempted = false;
    }

    Object.assign(session, partial);

    if (session.agentToken && !session.wsBridge && !session.wsInitAttempted) {
      try {
        const subscriptions = new SubscriptionManager();
        const wsClient = createRealtimeClient({
          agentToken: session.agentToken,
          baseUrl: options.baseUrl,
        });
        const wsBridge = new RealtimeResourceBridge(wsClient, subscriptions, (uri) => {
          mcpServer.server.sendResourceUpdated({ uri }).catch(() => undefined);
        });
        wsBridge.start();
        session.wsBridge = wsBridge;
        session.subscriptions = subscriptions;
        session.wsInitAttempted = true;
      } catch {
        session.wsBridge = null;
        session.subscriptions = null;
        session.wsInitAttempted = true;
      }
    }
  };

  const invalidateAgentToken = (asIdentity?: string): void => {
    const partial: Partial<SessionState> = {};
    const targetName = asIdentity ?? session.agentName ?? null;

    if (targetName && session.agents.has(targetName)) {
      const nextAgents = new Map(session.agents);
      nextAgents.delete(targetName);
      partial.agents = nextAgents;
    }

    if (!asIdentity || asIdentity === session.agentName) {
      if (session.agentToken !== null) {
        partial.agentToken = null;
      }
      if (session.agentName !== null && (!asIdentity || asIdentity === session.agentName)) {
        partial.agentName = null;
      }
    }

    if (Object.keys(partial).length > 0) {
      setSession(partial);
    }
  };

  const resolveAgentToken = (asIdentity?: string): string => {
    if (asIdentity) {
      const registered = session.agents.get(asIdentity);
      if (!registered) {
        throw new Error(`Unknown agent identity "${asIdentity}". Register it first.`);
      }
      return registered.agentToken;
    }

    if (!session.agentToken) {
      throw new Error('Not registered. Call the "register_agent" tool first.');
    }

    return session.agentToken;
  };

  const getAgentClient = (asIdentity?: string): AgentClientLike => {
    const agentToken = resolveAgentToken(asIdentity);
    return withReplayScope(createAgentClient({ agentToken, baseUrl: options.baseUrl }), agentToken);
  };

  enableInboxPiggyback(
    mcpServer,
    getSession,
    getAgentClient,
    invalidateAgentToken,
    options.telemetryTransport,
    actionToolNames
  );
  registerResourceDefinitions(mcpServer, getAgentClient, getRelay);
  mcpServer.server.setRequestHandler(SubscribeRequestSchema, async (req) => {
    session.subscriptions?.subscribe(req.params.uri);
    return {};
  });
  mcpServer.server.setRequestHandler(UnsubscribeRequestSchema, async (req) => {
    session.subscriptions?.unsubscribe(req.params.uri);
    return {};
  });
  registerAgentRelayTools(
    mcpServer,
    getRelay,
    getAgentClient,
    getSession,
    setSession,
    options.baseUrl,
    options.baseUrlSource ?? 'explicit',
    options.strictAgentName,
    options.agentName,
    options.agentType,
    requestReplay,
    options.recordWorkspaceOrigin ?? (() => {})
  );
  registerAgentRelayActionTools(
    mcpServer,
    options.actions,
    getSession,
    options.onActionAuditEvent,
    getAgentClient,
    actionToolNames
  );
  registerAgentResultTool(mcpServer, readAgentResultCallbackConfig(options.agentName));
  registerSharedSessionTools(mcpServer, sharedSessionsClient, options.sharedSessionTools ?? [], {
    strict: false,
  });

  mcpServer.registerPrompt(
    'system',
    {
      title: 'System Prompt',
      description: 'Get the default system instructions for Agent Relay collaboration.',
    },
    async () => ({
      messages: [
        {
          role: 'user',
          content: {
            type: 'text',
            text: DEFAULT_SYSTEM_PROMPT,
          },
        },
      ],
    })
  );

  const handlers = (
    mcpServer.server as unknown as {
      _requestHandlers: Map<
        string,
        (req: unknown, extra: unknown) => Promise<{ tools?: Array<Record<string, unknown>> }>
      >;
    }
  )._requestHandlers;
  const origToolsListHandler = handlers.get('tools/list');
  if (origToolsListHandler) {
    mcpServer.server.setRequestHandler(ListToolsRequestSchema, async (req, extra) => {
      const result = await origToolsListHandler(req, extra);
      if (result?.tools) {
        result.tools = result.tools.map((tool) => {
          const { execution, outputSchema, _meta, ...clean } = tool;
          void execution;
          void outputSchema;
          void _meta;
          return clean;
        });
      }
      return result;
    });
  }

  if (options.autoRegister) {
    installSessionAutoRegistration(mcpServer, handlers, options.autoRegister, {
      getSession,
      setSession,
      getRelay,
      agentType: options.agentType,
      baseUrl: options.baseUrl,
    });
  }

  return mcpServer;
}

/** Under Relaycast's 60s presence TTL, with room for one missed beat. */
const SESSION_HEARTBEAT_MS = 25_000;

/** How an auto-registered session marks itself offline when it ends. */
const sessionDisconnectors = new WeakMap<McpServer, () => Promise<void>>();

/**
 * Names of the sessions connected right now. The presence endpoint tracks
 * live connections (a session that exits drops out within its heartbeat TTL,
 * at once when it disconnects cleanly), where the roster's `online` filter
 * keeps a registration for minutes after its process is gone.
 */
async function liveAgentNames(
  relay: RelayCastLike,
  workspaceKey: string,
  baseUrl: string | undefined,
  fetchImpl: typeof fetch
): Promise<Set<string>> {
  const live = new Set<string>();
  try {
    const response = await fetchImpl(new URL('/v1/agents/presence', baseUrl ?? UNBOUND_CREDENTIAL_ORIGIN), {
      headers: { authorization: `Bearer ${workspaceKey}` },
      signal: AbortSignal.timeout(5_000),
    });
    if (response.ok) {
      const body = (await response.json()) as { data?: unknown };
      if (Array.isArray(body.data)) {
        for (const entry of body.data as Array<{ agent_name?: unknown; status?: unknown }>) {
          if (entry?.status === 'online' && typeof entry.agent_name === 'string') live.add(entry.agent_name);
        }
        return live;
      }
    }
  } catch {
    // Fall back to the roster below.
  }
  try {
    for (const agent of await relay.agents.list({ status: 'online' })) {
      const name = (agent as { name?: unknown } | null)?.name;
      if (typeof name === 'string') live.add(name);
    }
  } catch {
    // Without either, the base name is still the best guess.
  }
  return live;
}

/**
 * Register a session that has no configured name as soon as the MCP client
 * says who it is. The name comes from `clientInfo.name` and the folder the
 * tool started in (`claude-myproject`); a live session already holding it
 * pushes this one to `claude-myproject-2`. Tool calls wait for the
 * registration, so the first call never races it.
 */
function installSessionAutoRegistration(
  mcpServer: McpServer,
  handlers: Map<string, (req: unknown, extra: unknown) => Promise<unknown>>,
  autoRegister: AutoRegisterOptions,
  ctx: {
    getSession: () => SessionState;
    setSession: SessionSetter;
    getRelay: () => RelayCastLike;
    agentType?: AgentType;
    baseUrl?: string;
  }
): void {
  const fetchImpl = autoRegister.fetch ?? globalThis.fetch;
  let pending: Promise<void> | null = null;

  const register = async (clientName: string | undefined): Promise<void> => {
    const base = sessionBaseName({ clientName, hint: autoRegister.clientHint, cwd: autoRegister.cwd });
    const workspaceKey = ctx.getSession().workspaceKey!;
    const live = await liveAgentNames(ctx.getRelay(), workspaceKey, ctx.baseUrl, fetchImpl);
    const name = pickAvailableName(base, live);
    let token: string | null;
    let registeredName: string | null;
    try {
      const payload = await registerAgentWithRebind({
        session: ctx.getSession(),
        setSession: ctx.setSession,
        getRelay: ctx.getRelay,
        name,
        type: ctx.agentType ?? 'agent',
      });
      token = typeof payload.token === 'string' ? payload.token : null;
      registeredName = typeof payload.registered_name === 'string' ? payload.registered_name : null;
    } catch (error) {
      // The name belongs to an earlier session of this tool in this folder
      // that is no longer connected (a restart): resume that identity.
      if (!isAgentAlreadyExists(error)) throw error;
      const grant = await takeOverAgent(
        { workspaceKey, baseUrl: ctx.baseUrl, fetch: fetchImpl },
        name,
        'agent-relay mcp: resume the identity of an earlier session of this tool in this folder'
      );
      token = grant.token;
      registeredName = grant.name;
    }
    if (token && registeredName) {
      const agents = new Map(ctx.getSession().agents);
      agents.set(registeredName, createRegisteredAgent(registeredName, token));
      ctx.setSession({ agentToken: token, agentName: registeredName, agents });
      startHeartbeat();
    }
  };

  // Keep this session present while it runs, so the next session in the same
  // folder sees the name is taken. Presence lapses about a minute after the
  // last beat, which is how a crashed session frees its name.
  let heartbeat: ReturnType<typeof setInterval> | undefined;
  const beat = (): void => {
    const token = ctx.getSession().agentToken;
    if (!token) return;
    void fetchImpl(new URL('/v1/agents/heartbeat', ctx.baseUrl ?? UNBOUND_CREDENTIAL_ORIGIN), {
      method: 'POST',
      headers: { authorization: `Bearer ${token}` },
      signal: AbortSignal.timeout(5_000),
    }).catch(() => undefined);
  };
  const startHeartbeat = (): void => {
    if (heartbeat) return;
    beat();
    heartbeat = setInterval(beat, SESSION_HEARTBEAT_MS);
    heartbeat.unref?.();
  };

  // Read clientInfo from the initialize request itself, and start right after
  // answering it, so nothing depends on the order a client's messages land in.
  const initialize = handlers.get('initialize');
  if (initialize) {
    mcpServer.server.setRequestHandler(InitializeRequestSchema, async (req, extra) => {
      const result = await initialize(req, extra);
      const session = ctx.getSession();
      if (!pending && session.workspaceKey && !session.agentToken) {
        pending = register(req.params.clientInfo?.name).catch((error: unknown) => {
          process.stderr.write(
            `[agent-relay] Could not register this session automatically (${safeRelayErrorMessage(error)}). ` +
              'Call "register_agent" to join the workspace.\n'
          );
        });
      }
      return result as never;
    });
  }

  const callTool = handlers.get('tools/call');
  if (callTool) {
    mcpServer.server.setRequestHandler(CallToolRequestSchema, async (req, extra) => {
      if (pending) await pending;
      return (await callTool(req, extra)) as never;
    });
  }

  // Leave cleanly so the next session in this folder can take the name at once.
  sessionDisconnectors.set(mcpServer, async () => {
    if (heartbeat) clearInterval(heartbeat);
    const token = ctx.getSession().agentToken;
    if (!token) return;
    ctx.getSession().wsBridge?.stop();
    await fetchImpl(new URL('/v1/agents/disconnect', ctx.baseUrl ?? UNBOUND_CREDENTIAL_ORIGIN), {
      method: 'POST',
      headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
      body: '{}',
      signal: AbortSignal.timeout(2_000),
    }).catch(() => undefined);
  });
}

/**
 * Mark an auto-registered session offline when its tool stops it: stdin
 * closes (the MCP stdio shutdown) or the process is signalled.
 */
function disconnectSessionOnExit(mcpServer: McpServer): void {
  const disconnect = sessionDisconnectors.get(mcpServer);
  if (!disconnect) return;
  let closing = false;
  const shutdown = (): void => {
    if (closing) return;
    closing = true;
    void Promise.race([disconnect(), new Promise((resolve) => setTimeout(resolve, 2_500))]).finally(() =>
      process.exit(0)
    );
  };
  process.stdin.once('end', shutdown);
  for (const signal of ['SIGTERM', 'SIGINT', 'SIGHUP'] as const) process.once(signal, shutdown);
}

/** Relaycast agent tokens are opaque `at_live_<hex>` or `ar_ag_…` literals. Anything else
 * (for example a RelayAuth JWT carried in RELAY_AGENT_TOKEN by `relay on start`)
 * is not a valid Relaycast credential and must be replaced. */
function isRelaycastAgentToken(token: string | undefined): token is string {
  return typeof token === 'string' && (token.startsWith('at_live_') || token.startsWith('ar_ag_'));
}

/** A short, plain identifier: safe to print whoever chose it. */
const PLAIN_IDENTIFIER = /^[A-Za-z]\w{0,63}$/;

/**
 * Relaycast's own error code, which RelayError keeps as `rawCode` beside the
 * SDK's coarser `code` (an unmapped `internal_error` normalizes to
 * `transport_error`). The server chooses it, so anything but a plain
 * identifier falls back to `code`. `unknown_error` is what the SDK substitutes
 * for an error body it could not read, so it is not reported as Relaycast's.
 */
function relaycastErrorCode(error: RelayError): string {
  const raw = error.rawCode;
  return typeof raw === 'string' && raw !== 'unknown_error' && PLAIN_IDENTIFIER.test(raw) ? raw : error.code;
}

/**
 * What to say about a failed bootstrap registration. A typed RelayError has a
 * code, status and API message to report; the deadline's own message carries
 * the recovery commands. Anything else is an unknown exception whose message
 * may echo the request, so only its class name is reported.
 */
function bootstrapRegistrationDetail(error: unknown): string {
  if (error instanceof AgentRegistrationTimeoutError) return error.message;
  if (error instanceof RelayError) {
    const status = typeof error.statusCode === 'number' ? ` (HTTP ${error.statusCode})` : '';
    return `${relaycastErrorCode(error)}${status}: ${safeRelayErrorMessage(error)}`;
  }
  const name = error instanceof Error && PLAIN_IDENTIFIER.test(error.name) ? error.name : 'unknown error';
  return `${name} (details withheld; they may include request credentials)`;
}

export async function resolveStdioBootstrapOptions(
  options: AgentRelayMcpServerOptions
): Promise<AgentRelayMcpServerOptions> {
  if (options.sessionsOnly || isRelaycastAgentToken(options.agentToken) || options.skipBootstrap) {
    return options;
  }

  const workspaceKey = options.workspaceKey ?? options.apiKey;

  if (!workspaceKey || !options.agentName) {
    return options;
  }

  const relay = createWorkspaceClient({ workspaceKey, baseUrl: options.baseUrl });

  let registered: Awaited<ReturnType<typeof relay.agents.registerOrRotate>>;
  try {
    registered = await withAgentRegistrationDeadline(
      () =>
        relay.agents.registerOrRotate({
          name: options.agentName!,
          type: options.agentType,
        }),
      options.agentName
    );
  } catch (error) {
    // Startup still fails closed; this only says which identity failed and why.
    // The message reaches stderr, so credentials in it are masked, including a
    // credential pasted into the agent name. The cause is deliberately dropped:
    // it can hold request headers, and the entrypoint prints the whole stack.
    const message = maskSecretsInText(
      sanitizeForTerminalLine(
        `Relaycast MCP bootstrap registration for ${JSON.stringify(options.agentName)} failed: ` +
          bootstrapRegistrationDetail(error)
      ),
      [workspaceKey, options.apiKey, options.agentToken]
    );
    // eslint-disable-next-line preserve-caught-error -- the cause may carry credentials
    throw new Error(message);
  }
  return {
    ...options,
    agentToken: registered.token,
    agentName: registered.name ?? options.agentName,
  };
}

export async function startAgentRelayMcpStdio(options: AgentRelayMcpServerOptions): Promise<void> {
  initMcpTelemetry();
  const bootstrappedOptions = await resolveStdioBootstrapOptions(options);
  const sharedSessionsClient = bootstrappedOptions.sharedSessionsClient ?? new SharedSessionsMcpClient();
  let sharedSessionTools = bootstrappedOptions.sharedSessionTools;
  if (!sharedSessionTools) {
    let discoveryTimer: ReturnType<typeof setTimeout> | undefined;
    try {
      const discovery = sharedSessionsClient.listTools();
      sharedSessionTools = bootstrappedOptions.sessionsOnly
        ? await discovery
        : await Promise.race([
            discovery,
            new Promise<never>((_resolve, reject) => {
              discoveryTimer = setTimeout(
                () => reject(new Error('Optional Cloud discovery timed out.')),
                OPTIONAL_SHARED_SESSIONS_DISCOVERY_TIMEOUT_MS
              );
            }),
          ]);
    } catch (error) {
      if (bootstrappedOptions.sessionsOnly) throw error;
      // Cancel abandoned network work without letting cleanup delay local stdio.
      void sharedSessionsClient.close?.().catch(() => undefined);
      // A Cloud login is optional for the normal Relaycast MCP surface. Keep
      // messaging available even when auth, initialization, or listing stalls.
      // A restarted process after recovery will discover the hosted tools.
      sharedSessionTools = [];
    } finally {
      if (discoveryTimer !== undefined) clearTimeout(discoveryTimer);
    }
  }
  const mcpServer = createAgentRelayMcpServer({
    ...bootstrappedOptions,
    sharedSessionsClient,
    sharedSessionTools,
    telemetryTransport: 'stdio',
  });
  const transport = new StdioServerTransport();
  await mcpServer.connect(transport);
  disconnectSessionOnExit(mcpServer);
}

export function optionsFromEnv(): AgentRelayMcpServerOptions {
  const launchAddress = readSetting(process.env.RELAY_BASE_URL);
  const missingLaunchKey = launchAddress ? launchKeyMissing(process.env) : undefined;
  let workspaceKey =
    resolveEnv('RELAY_WORKSPACE_KEY') ??
    resolveEnv('AGENT_RELAY_WORKSPACE_KEY') ??
    resolveEnv('RELAY_API_KEY');
  let resumedPersistedWorkspace = false;
  if (!workspaceKey && !missingLaunchKey) {
    try {
      workspaceKey = resolveWorkspaceSessionKey();
      resumedPersistedWorkspace = Boolean(workspaceKey);
    } catch {
      // A malformed or unreadable local store must not brick MCP startup. The
      // session can still be selected explicitly with set_workspace_key.
    }
  }
  // With no configured name the session is named after the MCP client and the
  // project folder once the client connects (see installSessionAutoRegistration),
  // so two sessions never share one identity.
  const agentName = resolveEnv('RELAY_AGENT_NAME') ?? resolveEnv('RELAY_CLAW_NAME');
  // An agent token has no workspace identity encoded locally. Only reuse it
  // when the workspace was selected alongside it through the environment;
  // a persisted project/store fallback must register into that workspace
  // instead of silently pairing it with a possibly stale ambient token.
  const agentToken = resumedPersistedWorkspace ? undefined : resolveEnv('RELAY_AGENT_TOKEN');
  if (missingLaunchKey && !workspaceKey && !agentToken) {
    throw new Error(`${missingLaunchKey} is set but empty or an unresolved placeholder.`);
  }
  // The same rule as the CLI: a credential bound to a self-hosted or local
  // server (by `relay init`, `workspace join`, …) only ever goes back to it,
  // so the MCP server never sends it to the hosted default.
  const credential = workspaceKey ?? agentToken;
  const pair = localEnvPair('RELAY_BASE_URL');
  const projectAddressSelected =
    credential !== undefined && pair !== undefined && Object.values(pair.credentials).includes(credential);
  const requestedSource = projectAddressSelected ? 'project' : launchAddress ? 'explicit' : 'derived';
  const requestedAddress = projectAddressSelected
    ? pair?.address
    : (launchAddress ?? (credential ? boundOrigin(credential) : undefined));
  const baseUrl = credential
    ? guardCredentialOrigin(credential, requestedAddress, process.env, requestedSource)
    : requestedAddress;
  const baseUrlSource =
    requestedSource === 'project' && baseUrl?.trim() !== requestedAddress?.trim()
      ? 'derived'
      : requestedSource;
  return {
    workspaceKey,
    baseUrl,
    baseUrlSource,
    agentToken,
    agentName,
    agentType: normalizeAgentType(resolveEnv('RELAY_AGENT_TYPE')),
    strictAgentName: envFlagEnabled(resolveEnv('RELAY_STRICT_AGENT_NAME')),
    skipBootstrap: envFlagEnabled(resolveEnv('RELAY_SKIP_BOOTSTRAP')),
    autoRegister:
      workspaceKey && !agentName && !agentToken
        ? { cwd: process.cwd(), clientHint: resolveEnv('AGENT_RELAY_CLIENT') }
        : undefined,
  };
}

if (isEntrypoint()) {
  startAgentRelayMcpStdio(optionsFromEnv()).catch(async (error) => {
    const message = error instanceof Error ? (error.stack ?? error.message) : String(error);
    process.stderr.write(`${message}\n`);
    await shutdownTelemetry().catch(() => undefined);
    process.exit(1);
  });
}
