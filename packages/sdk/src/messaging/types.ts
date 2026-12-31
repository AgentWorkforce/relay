import type * as wire from '@relaycast/types';
import type { AgentSessionEvent } from '../session/index.js';

// The `Relay*` types below are derived from the canonical wire contract in
// `@relaycast/types` (snake_case zod schemas shared with the Relaycast
// engine). Where the relay surface deliberately reshapes a wire type
// (camelCase fields, renames, optional-instead-of-null, enrichment), the
// reshaped fields still index into the canonical type so a wire-contract
// change surfaces as a compile error here instead of silent drift.

type WireAgentChannel = NonNullable<wire.Agent['channels']>[number];
type WireInboxChannelSummary = wire.InboxResponse['unread_channels'][number];
type WireInboxDirectSummary = wire.InboxResponse['unread_dms'][number];
type WireInboxLastMessage = NonNullable<WireInboxDirectSummary['last_message']>;
type WireInboxReactionSummary = wire.InboxResponse['recent_reactions'][number];

export type RelayAgentType = wire.AgentType;
/** Canonical agent statuses plus the relay-only `unknown` fallback. */
export type RelayAgentStatus = wire.AgentStatus | 'unknown';
export type RelayChannelMemberRole = wire.ChannelMemberInfo['role'];
/**
 * Message injection policy. `wait` (the default when omitted) queues for the
 * recipient's next safe idle boundary and can remain unread while they are
 * busy. `steer` requests immediate injection and may interrupt active work.
 * A successful send confirms enqueue only; use read receipts to confirm
 * consumption.
 */
export type RelayMessageMode = wire.MessageInjectionMode;
export type RelayMessageKind = 'channel' | 'dm' | 'group_dm' | 'thread_reply' | 'unknown';

export interface RelayAgentChannel {
  id: WireAgentChannel['id'];
  name: WireAgentChannel['name'];
  role: WireAgentChannel['role'];
  joinedAt?: WireAgentChannel['joined_at'];
}

export interface RelayAgent {
  id: wire.Agent['id'];
  name: wire.Agent['name'];
  type: RelayAgentType;
  status: RelayAgentStatus;
  persona?: NonNullable<wire.Agent['persona']>;
  metadata: wire.Agent['metadata'];
  lastSeenAt?: wire.Agent['last_seen'];
  createdAt?: NonNullable<wire.Agent['created_at']>;
  channels: RelayAgentChannel[];
}

export interface RelayAgentRegistration {
  id: wire.CreateAgentResponse['id'];
  name: wire.CreateAgentResponse['name'];
  token: wire.CreateAgentResponse['token'];
  status: RelayAgentStatus;
  createdAt?: wire.CreateAgentResponse['created_at'];
}

export type RelayNodeStatus = 'online' | 'offline' | 'unknown';

export interface RelayNodeCapability {
  name: string;
  kind?: string;
  metadata?: Record<string, unknown>;
}

export interface RelayNode {
  id?: string;
  nodeId?: string;
  name: string;
  status: RelayNodeStatus;
  live?: boolean;
  capabilities: RelayNodeCapability[];
  /** Repository keys from NodeConfig.repoPaths that this node can service. */
  repoKeys?: string[];
  maxAgents?: number;
  activeAgents?: number;
  handlersLive?: boolean;
  load?: number;
  lastHeartbeatAt?: string;
  createdAt?: string;
  tags?: string[];
  version?: string;
}

export interface RelayListNodesOptions {
  capability?: string;
  name?: string;
}

export interface RelayTrigger {
  id?: string;
  channel?: string;
  pattern?: string;
  mention?: boolean | string;
  actionName: string;
  enabled: boolean;
}

export interface RelayTriggerInput {
  channel?: string;
  pattern?: string;
  mention?: boolean | string;
  actionName: string;
  enabled?: boolean;
}

export interface RelayAgentPresence {
  agentId: wire.AgentPresenceInfo['agent_id'];
  agentName: wire.AgentPresenceInfo['agent_name'];
  status: wire.AgentPresenceInfo['status'];
}

export interface RelayChannelMember {
  agentId: wire.ChannelMemberInfo['agent_id'];
  agentName: wire.ChannelMemberInfo['agent_name'];
  role: wire.ChannelMemberInfo['role'];
  joinedAt?: wire.ChannelMemberInfo['joined_at'];
  muted: NonNullable<wire.ChannelMemberInfo['is_muted']>;
}

export interface RelayChannel {
  id: wire.Channel['id'];
  name: wire.Channel['name'];
  topic?: NonNullable<wire.Channel['topic']>;
  metadata: NonNullable<wire.Channel['metadata']>;
  createdBy?: NonNullable<wire.Channel['created_by']>;
  createdAt?: wire.Channel['created_at'];
  archived: NonNullable<wire.Channel['is_archived']>;
  memberCount?: wire.Channel['member_count'];
  members: RelayChannelMember[];
}

/** A stored file attachment; mirrors the canonical `FileAttachment` with `file_id` exposed as `id`. */
export interface RelayStoredAttachment {
  id: wire.FileAttachment['file_id'];
  type?: 'stored';
  filename?: wire.FileAttachment['filename'];
  contentType?: wire.FileAttachment['content_type'];
  sizeBytes?: wire.FileAttachment['size_bytes'];
}

/** A stored Relaycast file, as returned by `files.upload`/`files.get`. */
export interface RelayFileInfo {
  id: wire.FileInfo['id'];
  filename: wire.FileInfo['filename'];
  contentType: wire.FileInfo['content_type'];
  sizeBytes: wire.FileInfo['size_bytes'];
  status?: NonNullable<wire.FileInfo['status']>;
  /** Short-lived URL to GET the bytes; present once the upload is complete. */
  downloadUrl?: string;
  uploadedBy?: NonNullable<wire.FileInfo['uploaded_by']>;
  createdAt?: NonNullable<wire.FileInfo['created_at']>;
}

export interface RelayUploadFileInput {
  filename: string;
  /** Defaults to `application/octet-stream`. */
  contentType?: string;
  data: Uint8Array | ArrayBuffer;
}

/** Cancellation and timeout controls for the signed byte-transfer request. */
export interface RelayFileTransferOptions {
  signal?: AbortSignal;
  /** Signed PUT/GET timeout in milliseconds. Defaults to 30 seconds. */
  timeoutMs?: number;
}

export interface RelayDownloadedFile {
  file: RelayFileInfo;
  data: Uint8Array;
}

export interface RelayTextAttachment {
  type: 'text';
  text: string;
  label?: string;
}

export interface RelayImageAttachment {
  type: 'image';
  url?: string;
  data?: string;
  mimeType?: string;
  alt?: string;
  label?: string;
}

export interface RelayLinkAttachment {
  type: 'link';
  url: string;
  title?: string;
  label?: string;
}

export interface RelayFileAttachment {
  type: 'file';
  path: string;
  line?: number;
  label?: string;
}

export interface RelayJsonAttachment {
  type: 'json';
  value: unknown;
  label?: string;
}

export interface RelayDiffAttachment {
  type: 'diff';
  patch: string;
  label?: string;
}

export interface RelayArtifactAttachment {
  type: 'artifact';
  id: string;
  url?: string;
  label?: string;
}

export type RelayMessageAttachment =
  | RelayStoredAttachment
  | RelayTextAttachment
  | RelayImageAttachment
  | RelayLinkAttachment
  | RelayFileAttachment
  | RelayJsonAttachment
  | RelayDiffAttachment
  | RelayArtifactAttachment;

export type RelayMessageAttachmentInput = string | RelayMessageAttachment;

export type RelayMessageBlock = Record<string, unknown>;

export type RelayMessageReaction = wire.ReactionGroup;

export interface RelayMessageSender {
  id?: string;
  name?: string;
}

export interface RelayMessageChannelRef {
  id?: string;
  name?: string;
}

export type RelayMessageTarget =
  | { kind: 'agent'; agentName: string; agentId?: string }
  | { kind: 'channel'; channelName: string; channelId?: string }
  | { kind: 'dm'; conversationId: string }
  | { kind: 'group_dm'; conversationId: string }
  | { kind: string; [key: string]: unknown };

/** Action classes a delegate's owner approval may name (wire contract v1). */
export type RelayDelegationActionClass =
  | 'merge'
  /** Pull request operations: target `owner/repo#N:<op>` (`open`, `close`, `reopen`, `label=<name>`, `unlabel=<name>`, `request_review=<login>`, `rerun_ci`, `comment`). */
  | 'pr_ops'
  | 'deploy'
  | 'release'
  | 'secret_change'
  | 'destructive'
  | 'spend'
  | 'external_comms'
  /** Approve or deny one pending core request: target `<session agent id>:<ref>:approve` or `:deny`; no conditions. */
  | 'prompt_approval'
  /**
   * Change one setting of the recipient session: target
   * `<agent id>:<setting>=<value>`, exact. Single use; the recipient redeems
   * it, then makes the change itself.
   */
  | 'config_change'
  /** Push one commit to a feature branch (`owner/repo:<branch>@<sha40>`) or open a pull request (`owner/repo:pr-open:<head>[-><base>]`). */
  | 'push';

/** A structured condition Agent Relay Cloud checks when an approval is redeemed. */
export type RelayDelegationCondition =
  | { type: 'ci_green' }
  | { type: 'head_sha'; sha: string }
  | { type: 'reviews_approved'; min: number }
  | { type: 'mergeable' }
  | { type: 'not_before'; at: string };

/** One action an owner approval names. */
export interface RelayDelegationAction {
  class: RelayDelegationActionClass;
  target: string;
  conditions?: RelayDelegationCondition[];
  note?: string;
}

/**
 * The structured approval a delegate sends with a message, quoting its
 * owner. Relaycast stores it immutably; recipients never see it unverified.
 */
export interface RelayOwnerApprovalInput {
  ownerId: string;
  actions: RelayDelegationAction[];
  quote?: string;
  quotedAt?: string;
  quoteSource?: string;
  expiresAt?: string;
  approvalRef?: string | null;
}

/**
 * A delegate approval this SDK or the recipient's node verified: Agent
 * Relay Cloud's signed attestation, checked against Cloud's published keys.
 * Present on a message only when verified.
 */
export interface RelayMessageDelegation {
  verified: true;
  tier: 'D' | 'O';
  standing: 'own_owner' | 'code_owner';
  ownerId: string;
  ownerDisplay?: string;
  delegateAgentId: string;
  grantId: string;
  approvalId: string;
  actions: RelayDelegationAction[];
  singleUse: boolean;
  /** The owner's words as the delegate quoted them (signed); absent once redacted. */
  quote?: string;
  /** When the attestation expires (ISO 8601). */
  expiresAt: string;
  jws: string;
}

export interface RelayDeliveryRecipient {
  agent_id: string;
  agent_name: string;
  delivery_id: string;
}

/** Provenance reported by Relaycast after a recipient writes v1 evidence. */
export interface RelayRecordedDeliveryEvidence {
  message_id: string;
  delivery_id: string;
  recipient_agent_id: string;
  evidence_id: string;
  adapter: string;
  session_id: string;
  turn_id: string | null;
  source_at: string | null;
  source_authority: string | null;
  observed_at: string;
  recorded_at: string;
}

/** Persisted sender-scoped evidence, using Relaycast's wire field names. */
export interface RelaySentDelivery {
  id: string;
  agent_id: string;
  agent_name: string;
  status: string;
  state: string;
  created_at: string;
  delivered_at: string | null;
  accepted_at: string | null;
  /** Legacy transport consumers can ACK automatically. This is not semantic acknowledgement. */
  acked_at: string | null;
  /** Relaycast's read marker, which can also be written by legacy auto-ACK. */
  read_at: string | null;
  /** Attested native acceptance with exact-row settlement. */
  settlement?: (RelayRecordedDeliveryEvidence & { kind: 'native_accepted' }) | null;
  /** Independently attested consumption, possibly in a later turn of the same session. */
  explicit_consume?:
    | (RelayRecordedDeliveryEvidence & {
        kind: 'explicit_consume';
        consume_turn_id?: string;
      })
    | null;
  replied_at: string | null;
  reply_message_id: string | null;
  dead_lettered_at: string | null;
  error: string | null;
}

/** Persisted disposition returned by a direct send. The response identifies the recipient. */
export interface RelayDirectSendDelivery {
  id: string;
  status: string;
  state: string;
  accepted_at: string | null;
  replied_at: string | null;
  reply_message_id: string | null;
  expires_at: string | null;
  error: string | null;
}

export interface RelaySentDeliverySnapshot {
  message_id: string;
  deliveries: RelaySentDelivery[];
}

export interface RelayMessage {
  id: wire.MessageWithMeta['id'];
  /** Public identifier for the message; mirrors `id`. */
  messageId: wire.MessageWithMeta['id'];
  kind?: RelayMessageKind;
  text: wire.MessageWithMeta['text'];
  from: RelayMessageSender;
  target?: RelayMessageTarget;
  channel?: RelayMessageChannelRef;
  conversationId?: string;
  deliveryRecipients?: RelayDeliveryRecipient[];
  delivery?: RelayDirectSendDelivery | null;
  threadId?: NonNullable<wire.MessageWithMeta['thread_id']>;
  parentId?: string;
  mode?: RelayMessageMode;
  createdAt?: wire.MessageWithMeta['created_at'];
  updatedAt?: NonNullable<wire.Message['updated_at']>;
  metadata?: NonNullable<wire.MessageWithMeta['metadata']>;
  blocks?: RelayMessageBlock[];
  attachments?: RelayMessageAttachment[];
  replyCount?: wire.MessageWithMeta['reply_count'];
  reactions?: RelayMessageReaction[];
  readByCount?: wire.MessageWithMeta['read_by_count'];
  mentions?: NonNullable<wire.MessageWithMeta['mentions']>;
  /** A verified delegate approval (`verifyDelegationAttestation`); never set unverified. */
  delegation?: RelayMessageDelegation;
}

export interface RelayThread {
  parent: RelayMessage;
  replies: RelayMessage[];
}

export interface RelayInboxChannelSummary {
  channelName: WireInboxChannelSummary['channel_name'];
  unreadCount: WireInboxChannelSummary['unread_count'];
}

export interface RelayInboxLastMessage {
  id: WireInboxLastMessage['id'];
  text: WireInboxLastMessage['text'];
  createdAt?: WireInboxLastMessage['created_at'];
}

export interface RelayInboxDirectSummary {
  conversationId: WireInboxDirectSummary['conversation_id'];
  from: WireInboxDirectSummary['from'];
  unreadCount: WireInboxDirectSummary['unread_count'];
  lastMessage?: RelayInboxLastMessage;
}

export interface RelayInboxReactionSummary {
  messageId: WireInboxReactionSummary['message_id'];
  channelName: WireInboxReactionSummary['channel_name'];
  emoji: WireInboxReactionSummary['emoji'];
  agentName: WireInboxReactionSummary['agent_name'];
  createdAt?: WireInboxReactionSummary['created_at'];
}

export interface RelayInbox {
  unreadChannels: RelayInboxChannelSummary[];
  mentions: RelayMessage[];
  unreadDms: RelayInboxDirectSummary[];
  recentReactions: RelayInboxReactionSummary[];
}

export interface RelayReadReceipt {
  messageId: wire.ReadReceipt['message_id'];
  agentId?: wire.ReadReceipt['agent_id'];
  agentName?: wire.ReaderInfo['agent_name'];
  readAt?: wire.ReadReceipt['read_at'];
}

export interface RelayChannelReadStatus {
  agentName: wire.ChannelReadStatus['agent_name'];
  lastReadId?: NonNullable<wire.ChannelReadStatus['last_read_id']>;
  lastReadAt?: NonNullable<wire.ChannelReadStatus['last_read_at']>;
}

export interface RelaySearchResult {
  id: wire.SearchMessageResult['id'];
  channelName: wire.SearchMessageResult['channel_name'];
  agentName: wire.SearchMessageResult['agent_name'];
  text: wire.SearchMessageResult['text'];
  createdAt?: wire.SearchMessageResult['created_at'];
  relevanceScore: wire.SearchMessageResult['relevance_score'];
}

export interface RelayListAgentsOptions {
  status?: NonNullable<wire.AgentListQuery['status']>;
}

export interface RelayRegisterAgentInput {
  name: wire.CreateAgentRequest['name'];
  type?: RelayAgentType;
  persona?: NonNullable<wire.CreateAgentRequest['persona']>;
  metadata?: wire.CreateAgentRequest['metadata'];
}

export interface RelayUpdateAgentInput {
  status?: wire.UpdateAgentRequest['status'];
  persona?: wire.UpdateAgentRequest['persona'];
  metadata?: wire.UpdateAgentRequest['metadata'];
}

export interface RelayReleaseAgentInput {
  name: wire.ReleaseAgentRequest['name'];
  reason?: NonNullable<wire.ReleaseAgentRequest['reason']>;
  deleteAgent?: wire.ReleaseAgentRequest['delete_agent'];
}

/** Raw action-invocation acknowledgement returned by the release endpoint. */
export interface RelayAgentReleaseResult {
  invocationId?: string;
  actionName?: string;
  status?: string;
  [key: string]: unknown;
}

export interface RelayListChannelsOptions {
  includeArchived?: boolean;
}

export interface RelayCreateChannelInput {
  name: wire.CreateChannelRequest['name'];
  topic?: wire.CreateChannelRequest['topic'];
  metadata?: wire.CreateChannelRequest['metadata'];
}

export interface RelayUpdateChannelInput {
  topic?: wire.UpdateChannelRequest['topic'];
  metadata?: wire.UpdateChannelRequest['metadata'];
}

export interface RelayMessageListOptions {
  limit?: number;
  before?: string;
  after?: string;
}

export interface RelaySendChannelMessageInput {
  channel: string;
  text: string;
  /** Sent as a delegate, quoting the owner's approval for these actions. */
  ownerApproval?: RelayOwnerApprovalInput;
  blocks?: RelayMessageBlock[];
  attachments?: RelayMessageAttachmentInput[];
  mode?: RelayMessageMode;
  idempotencyKey?: string;
  metadata?: Record<string, unknown> | null;
}

export interface RelayReplyMessageInput {
  messageId: string;
  text: string;
  blocks?: RelayMessageBlock[];
  idempotencyKey?: string;
  metadata?: Record<string, unknown> | null;
}

export interface RelaySendDirectMessageInput {
  to: string;
  text: string;
  /** Sent as a delegate, quoting the owner's approval for these actions. */
  ownerApproval?: RelayOwnerApprovalInput;
  attachments?: RelayMessageAttachmentInput[];
  mode?: RelayMessageMode;
  idempotencyKey?: string;
  metadata?: Record<string, unknown> | null;
}

export interface RelaySendGroupDirectMessageInput {
  conversationId?: string;
  participants?: string[];
  name?: string;
  text: string;
  attachments?: RelayMessageAttachmentInput[];
  mode?: RelayMessageMode;
  idempotencyKey?: string;
  metadata?: Record<string, unknown> | null;
}

export interface RelayListDirectMessagesInput extends RelayMessageListOptions {
  conversationId: string;
}

export interface RelayCreateGroupDirectMessageInput {
  participants: string[];
  name?: string;
  idempotencyKey?: string;
}

export interface RelayGroupDirectConversation {
  id: wire.CreateGroupDmResponse['id'];
  channelId?: wire.CreateGroupDmResponse['channel_id'];
  name?: NonNullable<wire.CreateGroupDmResponse['name']>;
  /**
   * Participant identifiers flattened from the canonical `{ agent_id }` rows.
   * Canonical rows carry only `agent_id`; when an enriched row also provides
   * `agent_name`, the name is preferred because the relay surface addresses
   * agents by name.
   */
  participants: Array<wire.CreateGroupDmResponse['participants'][number]['agent_id']>;
  createdAt?: wire.CreateGroupDmResponse['created_at'];
}

export interface RelayDeliveryUnsupportedResult {
  supported: false;
  action: 'ack' | 'fail' | 'defer';
  messageId: string;
  reason?: string;
  deferUntil?: string;
}

/** A durable delivery transition (ack/fail/defer) applied by the server. */
export interface RelayDeliverySupportedResult {
  supported: true;
  action: 'ack' | 'fail' | 'defer';
  /** Durable delivery ledger row the transition applied to. */
  deliveryId: string;
  /** Message the delivery carries. */
  messageId: string;
  /** Inbox state after the transition. */
  state: InboxItemState;
  /** When the delivery becomes available again (defer transitions). */
  deferUntil?: string;
}

export type RelayDeliveryResult = RelayDeliverySupportedResult | RelayDeliveryUnsupportedResult;

export interface RelayMessagingCapabilities {
  /** Server tracks per-recipient delivery state with ack/fail/defer transitions. */
  serverDeliveryState: boolean;
  /** Per-recipient delivery ledger with replay of non-terminal items. */
  durableDelivery: boolean;
  durableAck: boolean;
  durableFail: boolean;
  durableDefer: boolean;
}

// ── Integrations (webhooks + event subscriptions) ───────────────────────────

export interface RelayWebhook {
  id: string;
  url?: string;
  event?: string;
  createdAt?: string;
  [key: string]: unknown;
}

/**
 * Input for `integrations.webhooks.create`.
 *
 * The endpoint (`POST /v1/webhooks`) takes the channel to deliver into and
 * returns the generated URL. It previously declared a required `url` and an
 * `event`, neither of which the API accepts — `url` is part of the *response*,
 * and `event` belongs to subscriptions — so every call was rejected with
 * "channel is required".
 */
export interface RelayCreateWebhookInput {
  /** Channel the webhook posts into. A leading `#` is stripped. */
  channel: string;
  name?: string;
  [key: string]: unknown;
}

export interface RelayEventSubscription {
  id: string;
  events?: string[];
  event?: string;
  createdAt?: string;
  [key: string]: unknown;
}

export interface RelayCreateSubscriptionInput {
  event: string;
  [key: string]: unknown;
}

// ── Webhooks (inbound triggers + outbound subscriptions) ─────────────────────

export interface RelayCreateInboundWebhookInput {
  /** Channel the inbound webhook posts into. A leading `#` is stripped. */
  channel: string;
  name?: string;
}

export interface RelayInboundWebhook {
  webhookId: string;
  url: string;
  token: string;
  channel: string;
  name?: string;
  createdAt?: string;
}

export interface RelaySubscribeInput {
  url: string;
  /** Canonical dotted event names, e.g. `'message.created'`, `'action.completed'`. */
  events: string[];
  secret?: string;
  headers?: Record<string, string>;
}

export interface RelayWebhookSubscription {
  id: string;
  url?: string;
  events?: string[];
  createdAt?: string;
}

// ── Capabilities (agent commands) ───────────────────────────────────────────

export interface RelayCapability {
  command: string;
  description?: string;
  handlerAgent?: string;
  parameters?: unknown;
  [key: string]: unknown;
}

export interface RelayRegisterCapabilityInput {
  command: string;
  description: string;
  handlerAgent: string;
  parameters?: unknown;
  /** JSON Schema describing the action input, sent as the descriptor `input_schema`. */
  inputSchema?: Record<string, unknown>;
  /** JSON Schema describing the action output, sent as the descriptor `output_schema`. */
  outputSchema?: Record<string, unknown>;
  /** Resolved agent names allowed to invoke. Omit to allow everyone. */
  availableTo?: string[];
}

// ── Actions (agent-to-agent RPC) ────────────────────────────────────────────

/** Async invocation handle returned by the relay when an agent invokes an action. */
export interface RelayActionInvocationAck {
  invocationId: string;
  actionName: string;
  handlerAgentId?: string;
  handlerNodeId?: string | null;
  dispatchedNodeId?: string | null;
  input?: Record<string, unknown>;
  output?: Record<string, unknown> | null;
  status?: string;
  createdAt?: string;
}

/** A single action invocation record, including its input and (once complete) result. */
export interface RelayActionInvocation {
  invocationId: string;
  actionName: string;
  callerId?: string | null;
  callerName?: string | null;
  handlerNodeId?: string | null;
  dispatchedNodeId?: string | null;
  input?: Record<string, unknown>;
  output?: Record<string, unknown> | null;
  status: string;
  error?: string | null;
  durationMs?: number | null;
  createdAt?: string;
  completedAt?: string | null;
}

/** Result payload the handler agent reports for a completed invocation. */
export interface RelayCompleteInvocationInput {
  output?: Record<string, unknown>;
  error?: string;
  durationMs?: number;
}

export type RelayPlacementRejectReason =
  | 'capability_mismatch'
  | 'placement_queue_full'
  | 'placement_ttl_expired'
  | 'no_eligible_node'
  | 'node_unavailable'
  | 'sandbox_policy_mismatch'
  | 'unmapped_repo';

export type RelayPlacementReconcileReason =
  'no_eligible_node' | 'target_offline' | 'unmapped_repo' | 'sandbox_policy_mismatch';

export interface RelayPlacementReconcileEvent {
  action: 'queued' | 'failed';
  reason: RelayPlacementReconcileReason;
  capability: string;
  node?: string;
  repo?: string;
  attempts: number;
  message: string;
}

export interface RelaySpawnPlacementInput {
  /** Node capability to dispatch, e.g. `spawn:claude` or `workflow:run`. */
  capability: string;
  /**
   * Optional exact node target. `self` resolves through `selfNodeName` on this
   * input, then the messaging client default self node name.
   */
  node?: string | 'self';
  /** Explicit self-node name used when `node: "self"` is requested. */
  selfNodeName?: string;
  /** Repo label/key that must be present in the selected node's repo map. */
  repo?: string;
  /** Action name to invoke once placement is resolved. Defaults to the capability. */
  actionName?: string;
  /** Action payload passed to the node after placement metadata is added. */
  input?: Record<string, unknown>;
  /** Per-placement queue TTL. Defaults to the client placement TTL. */
  ttlMs?: number;
  /** RFC-compatible alias for `ttlMs`. */
  ttlOverrideMs?: number;
  /** Poll cadence while a placement is queued. */
  pollIntervalMs?: number;
  /**
   * Fail immediately instead of queueing when no currently eligible node exists.
   * Defaults to `true`; pass `false` to opt into bounded queue/reconcile behavior.
   */
  failFast?: boolean;
  /**
   * Restrict eligibility to Cloud-provisioned sandbox nodes. Overrides the
   * client default; the client default is `false`.
   */
  sandboxOnly?: boolean;
  /**
   * Wait for the target node's terminal action result before resolving.
   *
   * Placement only proves the engine accepted the dispatch. A node running an
   * obsolete broker advertises `spawn:<harness>` capacity, acknowledges the
   * invocation, and launches nothing — without this the ack is identical to a
   * real spawn. Defaults to `false` so plain dispatch keeps its semantics for
   * non-spawn capabilities; agent-spawning callers should set it.
   * Spawn success is judged against whichever contract this request asked the
   * node for — see `verifyReady`. Either way a terminal success must carry
   * `spawned:true` and an explicit `ready` boolean, so a handler that reports
   * nothing is still a failure.
   */
  confirm?: boolean;
  /**
   * Request proven harness readiness from the broker. Defaults to `true` for
   * spawn harnesses when `confirm: true` is set, and `false` otherwise
   * (including `spawn:persona`, whose child is engine-owned and never reads
   * `verify_ready`).
   *
   * Verified success carries `spawned:true, ready:true`; unverified success
   * carries `spawned:true, ready:false`. Confirmation judges whichever contract
   * was requested, so `verifyReady: false` with `confirm: true` accepts a
   * launched-but-not-yet-ready worker.
   *
   * Setting this to `true` without `confirm: true` asks the broker to hold the
   * action open until the harness is ready — and to release the worker if it
   * never is — while this call returns as soon as the dispatch is accepted. Only
   * do that if something else reads the invocation back.
   */
  verifyReady?: boolean;
  /**
   * How long to wait for that terminal result. Must exceed the node's own
   * readiness window (the broker's `verify_ready` mode holds the action open
   * for up to 90s, and starts that clock only once the launch completes).
   * Defaults to 360000; `fleet spawn` enforces a 95000 floor for verified
   * targeted spawns so the two windows nest.
   */
  confirmTimeoutMs?: number;
  /** Poll cadence while awaiting confirmation. Defaults to 500. */
  confirmPollIntervalMs?: number;
  /** Placement log sink. Defaults to the client placement logger. */
  log?: (message: string) => void;
  /** Reconcile hook for queue/fail visibility, e.g. Slack surfacing by callers. */
  onReconcile?: (event: RelayPlacementReconcileEvent) => void | Promise<void>;
}

export interface RelaySpawnPlacementAck extends RelayActionInvocationAck {
  /** Resolved roster node when the dispatch acknowledgment identifies one. */
  node?: RelayNode;
  placement: {
    capability: string;
    /** Resolved roster node name; absent when acknowledgment metadata is missing or not yet visible. */
    node?: string;
    repo?: string;
    attempts: number;
    queued: boolean;
    /** Evidence state for this placement receipt. */
    state: 'accepted' | 'ready';
    /**
     * `true` only when the node reported a terminal success for this
     * invocation. `false` means the dispatch was accepted but not confirmed —
     * it was not observed to have launched anything.
     */
    confirmed: boolean;
  };
  /** The node's terminal action result, present only when `confirm` was set. */
  confirmation?: RelayActionInvocation;
}

// ── Workspace ───────────────────────────────────────────────────────────────

export interface RelayWorkspaceInfo {
  id?: string;
  name?: string;
  [key: string]: unknown;
}

/**
 * Relay inbox states built on the canonical delivery-status lifecycle:
 * `queued`/`delivered`/`failed` surface directly, the terminal `acked` and
 * `dead_lettered` ledger states surface as `read` and `failed`, and
 * `deferred` is a relay-only extension (a deferred 6.x ledger row stays
 * `queued` with a future `available_at`; legacy engines report a `deferred`
 * status).
 */
export type InboxItemState =
  Extract<wire.DeliveryStatus, 'queued' | 'delivered' | 'failed'> | 'deferred' | 'read';

export interface InboxItem {
  id: string;
  recipient: {
    name: string;
    id?: string;
    type?: RelayAgentType;
  };
  state: InboxItemState;
  attempts: number;
  availableAt?: string;
  message: RelayMessage;
  metadata?: Record<string, unknown>;
}

export interface InboxListInput {
  agentName?: string;
  limit?: number;
  before?: string;
  after?: string;
}

export interface InboxListResult {
  items: InboxItem[];
  nextCursor?: string;
}

export interface InboxSubscribeInput {
  agentName?: string;
  signal?: AbortSignal;
}

export interface InboxAckInput {
  inboxItemId: string;
  state?: 'delivered' | 'read';
  metadata?: Record<string, unknown>;
}

export interface InboxFailInput {
  inboxItemId: string;
  error: string;
  retry?: boolean;
  metadata?: Record<string, unknown>;
}

export interface InboxDeferInput {
  inboxItemId: string;
  availableAt: string;
  reason?: string;
  metadata?: Record<string, unknown>;
}

export interface InboxMarkReadInput {
  inboxItemId: string;
  metadata?: Record<string, unknown>;
}

export interface RelayMessageCreatedEvent {
  type: 'messageCreated';
  channel: string;
  message: RelayMessage;
}

export interface RelayMessageUpdatedEvent {
  type: 'messageUpdated';
  channel: string;
  message: RelayMessage;
}

export interface RelayThreadReplyEvent {
  type: 'threadReply';
  channel: string;
  parentId: string;
  message: RelayMessage;
}

export interface RelayDirectMessageEvent {
  type: 'dmReceived' | 'groupDmReceived';
  conversationId: string;
  message: RelayMessage;
}

export interface RelayAgentPresenceEvent {
  type: 'agentOnline' | 'agentOffline';
  agent: { name: string };
}

/**
 * Spawn/release requests are legacy `api.relaycast.dev` engine events
 * (`agent.spawn_requested` / `agent.release_requested`). The 6.x wire contract
 * moved spawning to the fleet node-provider protocol, so these have no
 * canonical schemas to derive from; the shapes below match the last published
 * contract (`@relaycast/types` 3.x).
 */
export interface RelayAgentSpawnRequestedEvent {
  type: 'agentSpawnRequested';
  agent: {
    name: string;
    cli?: string;
    task?: string;
    channel?: string;
    model?: string;
    alreadyExisted: boolean;
  };
}

export interface RelayAgentReleaseRequestedEvent {
  type: 'agentReleaseRequested';
  agent: { name: string };
  reason?: string;
  deleted: boolean;
}

export interface RelayChannelChangedEvent {
  type: 'channelCreated' | 'channelUpdated';
  channel: { name: string; topic?: string };
}

export interface RelayChannelArchivedEvent {
  type: 'channelArchived';
  channel: { name: string };
}

export interface RelayChannelMembershipEvent {
  type: 'memberJoined' | 'memberLeft' | 'channelMuted' | 'channelUnmuted';
  channel: string;
  agentName: string;
}

export interface RelayMessageReadEvent {
  type: 'messageRead';
  messageId: wire.MessageReadEvent['message_id'];
  agentName: wire.MessageReadEvent['agent_name'];
  readAt?: wire.MessageReadEvent['read_at'];
}

/** A sender receipt is a snapshot invalidation hint. Query the persisted row for current state. */
export interface RelaySentDeliveryEvent {
  type: 'sentDelivery';
  status: 'delivered' | 'acked' | 'replied';
  deliveryId: string;
  messageId: string;
  recipientId: string;
  recipientName: string;
  at: string;
  accepted?: boolean;
  replyMessageId?: string;
}

export interface RelayReactionEvent {
  type: 'reactionAdded' | 'reactionRemoved';
  messageId: wire.MessageReactedEvent['message_id'];
  emoji: wire.MessageReactedEvent['emoji'];
  agentName: wire.MessageReactedEvent['agent_name'];
}

export interface RelayActionInvokedEvent {
  type: 'actionInvoked';
  invocationId: wire.ActionInvokedEvent['invocation_id'];
  actionName: wire.ActionInvokedEvent['action_name'];
  callerName: wire.ActionInvokedEvent['caller_name'];
  handlerAgentId: wire.ActionInvokedEvent['handler_agent_id'];
}

export interface RelayConnectionEvent {
  type: 'connected' | 'disconnected' | 'error';
}

export interface RelayReconnectEvent {
  type: 'reconnecting' | 'permanentlyDisconnected';
  attempt: number;
}

export interface RelayUnknownEvent {
  type: 'unknown';
  sourceType?: string;
  raw: unknown;
}

export type RelayMessagingEvent =
  | RelayMessageCreatedEvent
  | RelayMessageUpdatedEvent
  | RelayThreadReplyEvent
  | RelayDirectMessageEvent
  | RelayAgentPresenceEvent
  | RelayAgentSpawnRequestedEvent
  | RelayAgentReleaseRequestedEvent
  | RelayChannelChangedEvent
  | RelayChannelArchivedEvent
  | RelayChannelMembershipEvent
  | RelayMessageReadEvent
  | RelaySentDeliveryEvent
  | RelayReactionEvent
  | RelayActionInvokedEvent
  | RelayConnectionEvent
  | RelayReconnectEvent
  | RelayUnknownEvent;

export type RelayMessagingEventMap = {
  [K in RelayMessagingEvent['type']]: [Extract<RelayMessagingEvent, { type: K }>];
} & {
  any: [RelayMessagingEvent];
};

export interface RelayMessagingEventsSurface {
  connect(): void;
  disconnect(): Promise<void>;
  subscribe(channels: string[]): void;
  unsubscribe(channels: string[]): void;
  on<K extends keyof RelayMessagingEventMap>(
    event: K,
    handler: (...args: RelayMessagingEventMap[K]) => void | Promise<void>
  ): () => void;
}

export interface RelayMessagingClient {
  readonly capabilities: RelayMessagingCapabilities;
  readonly agents: {
    list(options?: RelayListAgentsOptions): Promise<RelayAgent[]>;
    get(name: string): Promise<RelayAgent>;
    register(input: RelayRegisterAgentInput): Promise<RelayAgentRegistration>;
    /**
     * Compatibility alias for `register`. Current Relaycast SDKs implement it
     * as create-only registration: an existing name is rejected with
     * `name_conflict` and its token is not rotated. Optional: when absent,
     * callers fall back to plain `register`.
     */
    registerOrRotate?(input: RelayRegisterAgentInput): Promise<RelayAgentRegistration>;
    /** Resolve the identity of the agent the client is authenticated as. */
    me(): Promise<RelayAgent>;
    update(name: string, input: RelayUpdateAgentInput): Promise<RelayAgent>;
    delete(name: string): Promise<void>;
    /** Release an agent lifecycle, optionally freeing its registered name. */
    release(input: RelayReleaseAgentInput): Promise<RelayAgentReleaseResult>;
    presence(): Promise<RelayAgentPresence[]>;
  };
  /** Durable canonical harness events stored on the Relaycast agent record. */
  readonly sessionEvents?: {
    emit(agentName: string, event: AgentSessionEvent): Promise<unknown>;
    list(
      agentName: string,
      options?: { type?: AgentSessionEvent['type']; limit?: number }
    ): Promise<unknown[]>;
  };
  readonly channels: {
    list(options?: RelayListChannelsOptions): Promise<RelayChannel[]>;
    get(name: string): Promise<RelayChannel>;
    create(input: RelayCreateChannelInput): Promise<RelayChannel>;
    update(name: string, input: RelayUpdateChannelInput): Promise<RelayChannel>;
    archive(name: string): Promise<void>;
    join(name: string): Promise<void>;
    leave(name: string): Promise<void>;
    invite(channel: string, agent: string): Promise<void>;
    members(name: string): Promise<RelayChannelMember[]>;
    mute(name: string): Promise<void>;
    unmute(name: string): Promise<void>;
  };
  readonly messages: {
    send(input: RelaySendChannelMessageInput): Promise<RelayMessage>;
    list(channel: string, options?: RelayMessageListOptions): Promise<RelayMessage[]>;
    get(id: string): Promise<RelayMessage>;
    /**
     * Retrieve the persisted per-recipient delivery snapshot using the original
     * sending agent's credential in the workspace where the message was sent.
     *
     * @param messageId - The message ID returned by the original send.
     * @returns The message ID and its recipient delivery records.
     */
    sentDeliveries?(messageId: string): Promise<RelaySentDeliverySnapshot>;
    reply(input: RelayReplyMessageInput): Promise<RelayMessage>;
    direct(input: RelaySendDirectMessageInput): Promise<RelayMessage>;
    groupDirect(input: RelaySendGroupDirectMessageInput): Promise<RelayMessage>;
    createGroupDirect(input: RelayCreateGroupDirectMessageInput): Promise<RelayGroupDirectConversation>;
    listDirect(input: RelayListDirectMessagesInput): Promise<RelayMessage[]>;
    markRead(messageId: string): Promise<RelayReadReceipt>;
    readers(messageId: string): Promise<RelayReadReceipt[]>;
    readStatus(channel: string): Promise<RelayChannelReadStatus[]>;
    reactions(messageId: string): Promise<RelayMessageReaction[]>;
    react(messageId: string, emoji: string): Promise<RelayMessageReaction>;
    unreact(messageId: string, emoji: string): Promise<void>;
    search(
      query: string,
      options?: { channel?: string; from?: string; limit?: number; before?: string; after?: string }
    ): Promise<RelaySearchResult[]>;
  };
  readonly threads: {
    get(messageId: string, options?: RelayMessageListOptions): Promise<RelayThread>;
    reply(input: RelayReplyMessageInput): Promise<RelayMessage>;
  };
  readonly inbox: {
    get(options?: { limit?: number }): Promise<RelayInbox>;
    list(input?: InboxListInput): Promise<InboxListResult>;
    subscribe(input?: InboxSubscribeInput): AsyncIterable<InboxItem>;
    ack(input: InboxAckInput): Promise<RelayDeliveryResult>;
    fail(input: InboxFailInput): Promise<RelayDeliveryResult>;
    defer(input: InboxDeferInput): Promise<RelayDeliveryResult>;
    markRead(input: InboxMarkReadInput): Promise<RelayDeliveryResult>;
  };
  readonly events: RelayMessagingEventsSurface;
  readonly deliveries: {
    ack(messageId: string): Promise<RelayDeliveryResult>;
    fail(messageId: string, reason?: string): Promise<RelayDeliveryResult>;
    defer(messageId: string, deferUntil?: string): Promise<RelayDeliveryResult>;
  };
  readonly integrations: {
    webhooks: {
      create(input: RelayCreateWebhookInput): Promise<RelayWebhook>;
      list(): Promise<RelayWebhook[]>;
      delete(id: string): Promise<void>;
      trigger(id: string, payload?: Record<string, unknown>): Promise<unknown>;
    };
    subscriptions: {
      create(input: RelayCreateSubscriptionInput): Promise<RelayEventSubscription>;
      list(): Promise<RelayEventSubscription[]>;
      get(id: string): Promise<RelayEventSubscription>;
      delete(id: string): Promise<void>;
    };
  };
  readonly webhooks: {
    createInbound(input: RelayCreateInboundWebhookInput): Promise<RelayInboundWebhook>;
    subscribe(input: RelaySubscribeInput): Promise<RelayWebhookSubscription>;
    list(): Promise<RelayInboundWebhook[]>;
    delete(webhookId: string): Promise<void>;
    subscriptions(): Promise<RelayWebhookSubscription[]>;
    unsubscribe(id: string): Promise<void>;
  };
  readonly commands: {
    register(input: RelayRegisterCapabilityInput): Promise<RelayCapability>;
    list(): Promise<RelayCapability[]>;
    delete(command: string): Promise<void>;
    /** True when the relay action surface (descriptor registry) is available. */
    available(): boolean;
    /**
     * Fire-and-forget invoke of a registered action. Requires an agent-scoped
     * connection; returns an immediate ack with the invocation id.
     */
    invoke(name: string, input?: Record<string, unknown>): Promise<RelayActionInvocationAck>;
    /** Read an action invocation (including its input) by id. Agent-scoped. */
    getInvocation(name: string, invocationId: string): Promise<RelayActionInvocation>;
    /** Report a handler result for an invocation. Agent-scoped (handler agent). */
    completeInvocation(
      name: string,
      invocationId: string,
      data: RelayCompleteInvocationInput
    ): Promise<RelayActionInvocation>;
    /** True when this client carries an agent-scoped connection (can invoke/complete/subscribe). */
    agentScoped(): boolean;
  };
  readonly nodes: {
    list(options?: RelayListNodesOptions): Promise<RelayNode[]>;
    get(name: string): Promise<RelayNode | null>;
  };
  readonly placement: {
    spawn(input: RelaySpawnPlacementInput): Promise<RelaySpawnPlacementAck>;
  };
  readonly triggers: {
    list(): Promise<RelayTrigger[]>;
    create(input: RelayTriggerInput): Promise<RelayTrigger>;
    update(id: string, input: Partial<RelayTriggerInput>): Promise<RelayTrigger>;
    delete(id: string): Promise<void>;
  };
  readonly workspace: {
    info(): Promise<RelayWorkspaceInfo>;
  };
  /**
   * Stored file attachments. `upload` runs the full upload (request, byte
   * PUT, complete) and returns a file whose `id` can be passed in a message's
   * `attachments`.
   */
  readonly files?: {
    upload(input: RelayUploadFileInput, options?: RelayFileTransferOptions): Promise<RelayFileInfo>;
    get(id: string): Promise<RelayFileInfo>;
    download(id: string, options?: RelayFileTransferOptions): Promise<RelayDownloadedFile>;
  };
}

export type RelayMessaging = RelayMessagingClient;
