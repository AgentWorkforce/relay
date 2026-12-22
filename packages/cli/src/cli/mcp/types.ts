import type { RelayAgentThinClient, RelayWorkspaceThinClient } from '@agent-relay/sdk';
import type { ActionAuditEvent, AgentRelayActions } from '@agent-relay/sdk/actions';
import type { Tool } from '@modelcontextprotocol/sdk/types.js';

import type { RealtimeResourceBridge, SubscriptionManager } from './resources.js';
import type { SharedSessionsMcpClientLike } from './shared-sessions-client.js';

export type AgentType = 'agent' | 'human';
export type RelayCastLike = Pick<RelayWorkspaceThinClient, 'agents'>;
export type AgentClientLike = RelayAgentThinClient;

export interface AgentRelayMcpServerOptions {
  workspaceKey?: string;
  /** @deprecated Use workspaceKey. */
  apiKey?: string;
  baseUrl?: string;
  /** Provenance captured when the MCP process starts; session changes cannot alter it. */
  baseUrlSource?: 'explicit' | 'project' | 'derived';
  /** Optional preflight for an embedded server or a failure test; MCP always performs the issuer-binding check. */
  recordWorkspaceOrigin?: (key: string, baseUrl: string | undefined) => void;
  agentToken?: string;
  agentName?: string;
  agentType?: AgentType;
  strictAgentName?: boolean;
  telemetryTransport?: 'stdio' | 'http';
  skipBootstrap?: boolean;
  /** Expose only hosted shared-session tools; used by the installable plugin. */
  sessionsOnly?: boolean;
  /** Test/embedding seam for the hosted MCP client. */
  sharedSessionsClient?: SharedSessionsMcpClientLike;
  /** Hosted definitions discovered before the stdio server starts. */
  sharedSessionTools?: Tool[];
  actions?: AgentRelayActions;
  onActionAuditEvent?: (event: ActionAuditEvent) => Promise<void> | void;
  /**
   * Name and register this session once the MCP client says who it is, when
   * no agent name was configured: `<tool>-<project folder>` from the client's
   * `clientInfo.name`, with a short suffix when a live session holds it.
   */
  autoRegister?: AutoRegisterOptions;
}

export interface AutoRegisterOptions {
  /** The directory the agent tool started the server in. */
  cwd: string;
  /** AGENT_RELAY_CLIENT, used when the client name is generic. */
  clientHint?: string;
  /** Test seam for the presence and disconnect requests. */
  fetch?: typeof fetch;
}

export interface RegisteredAgent {
  agentName: string;
  agentToken: string;
}

export interface SessionState {
  workspaceKey: string | null;
  agentToken: string | null;
  agentName: string | null;
  agents: Map<string, RegisteredAgent>;
  wsBridge: RealtimeResourceBridge | null;
  subscriptions: SubscriptionManager | null;
  wsInitAttempted: boolean;
}

export type RegistrationSession = Pick<SessionState, 'workspaceKey' | 'agentToken' | 'agentName'> & {
  agents?: Map<string, RegisteredAgent>;
};

export type SessionSetter = (partial: Partial<SessionState>) => void;
