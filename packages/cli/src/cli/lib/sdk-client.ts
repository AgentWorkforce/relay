import path from 'node:path';

import { AgentRelay, type AgentRelayAgent } from '@agent-relay/sdk';
import { readSetting } from '@agent-relay/session';
import {
  AGENT37_RELAYCAST_ORIGIN,
  ARMADILLO_RELAYCAST_ORIGIN,
  CANONICAL_RELAYCAST_ORIGIN,
  DEV_CLOUD_API_URL,
  DEV_RELAYCAST_ORIGIN,
} from '@agent-relay/cloud';
import {
  resolveWorkspaceSelection as resolveCloudWorkspaceSelection,
  writeProjectWorkspaceTargetIfSelectionCurrent,
  type WorkspaceSelection,
  type WorkspaceKeySource,
} from '@agent-relay/cloud/workspace-key';

import { savedAgentToken } from './agent-token-store.js';
import { localEnvCredential, localEnvCredentials, localEnvPair } from './local-env.js';
import { explicitIdentityOption, explicitUrlOption } from './explicit-url-option.js';
import {
  acceptDerivedDestination,
  configuredOrigin,
  guardCredentialOrigin,
} from './relaycast-origin-binding.js';

/** Options shared by the SDK-backed (Relaycast) CLI command groups. */
export interface SdkClientOptions {
  workspaceKey?: string;
  token?: string;
  /** Act as this agent, using the token `agent register` saved for it. */
  asAgent?: string;
  /** Non-authoritative session URL used only when no persisted route or explicit URL exists. */
  fallbackBaseUrl?: string;
  baseUrl?: string;
  /** The server that minted a new credential is derived from a verified workspace connection. */
  baseUrlSource?: 'minted';
  env?: NodeJS.ProcessEnv;
  /** Explicit project root for nested invocations such as packages/web. */
  projectRoot?: string;
  /** Use the canonical gateway instead of a persisted server-selected route. */
  ignorePersistedRelaycastTarget?: boolean;
}

function env(options: SdkClientOptions): NodeJS.ProcessEnv {
  return options.env ?? process.env;
}

function trimOrUndefined(value: string | undefined): string | undefined {
  const trimmed = value?.trim();
  return trimmed ? trimmed : undefined;
}

/** Where a resolved workspace key came from, in precedence order. */
export type { WorkspaceKeySource };
export type { WorkspaceSelection };

export type WorkspaceTransport = {
  workspaceKey: string;
  baseUrl?: string;
  source: WorkspaceKeySource;
};

/** Resolve the selected key and any previously persisted Relay workspace identity. */
export function resolveWorkspaceSelection(options: SdkClientOptions = {}): WorkspaceSelection | undefined {
  const explicitProject = readSetting(env(options).AGENT_RELAY_PROJECT);
  const projectRoot = explicitProject ? path.resolve(explicitProject) : options.projectRoot;
  const launchEnv = { ...env(options) };
  // A named launch key is intentional. With a launch address, an unresolved
  // value must never be replaced by a key from the person's saved workspace.
  const workspaceKeyNames = ['RELAY_WORKSPACE_KEY', 'AGENT_RELAY_WORKSPACE_KEY', 'RELAY_API_KEY'] as const;
  if (
    readSetting(launchEnv.RELAY_BASE_URL) &&
    options.workspaceKey === undefined &&
    options.token === undefined &&
    !workspaceKeyNames.some((name) => readSetting(launchEnv[name]))
  ) {
    const missingName = workspaceKeyNames.find(
      (name) => launchEnv[name] !== undefined && !readSetting(launchEnv[name])
    );
    if (missingName) throw new Error(`${missingName} is set but empty or an unresolved placeholder.`);
  }
  for (const name of workspaceKeyNames) {
    if (launchEnv[name] !== undefined && !readSetting(launchEnv[name])) delete launchEnv[name];
  }
  return resolveCloudWorkspaceSelection({
    workspaceKey: explicitIdentityOption(options.workspaceKey, '--workspace-key'),
    env: { ...localEnvCredentials('RELAY_BASE_URL', env(options)), ...launchEnv },
    ...(projectRoot ? { projectRoot } : {}),
  });
}

/**
 * Resolve the workspace key and report which source it came from. Precedence:
 * explicit flag → `RELAY_WORKSPACE_KEY`/`RELAY_API_KEY` env → the workspace
 * pinned to this project → the machine-global active workspace. Callers use the
 * source to warn when the key was inferred from the project pin rather than
 * named explicitly.
 */
export function resolveWorkspaceKeyWithSource(options: SdkClientOptions = {}): {
  key: string;
  source: WorkspaceKeySource;
} {
  const transport = resolveWorkspaceTransport(options);
  return { key: transport.workspaceKey, source: transport.source };
}

export function resolveWorkspaceKey(options: SdkClientOptions = {}): string {
  return resolveWorkspaceKeyWithSource(options).key;
}

/**
 * Resolve the base URL for the selected workspace credential, applying the
 * same origin binding as {@link resolveWorkspaceTransport}.
 * @param options - CLI SDK options.
 * @returns The base URL, or `undefined` for the hosted default.
 */
export function resolveBaseUrl(options: SdkClientOptions = {}): string | undefined {
  const selection = selectionForTransport(options);
  return resolveAddressWithSource(selection, selection ? selectionCredential(selection) : undefined, options)
    .baseUrl;
}

function selectionCredential(selection: WorkspaceSelection): string {
  return trimOrUndefined(selection.relaycastApiKey) ?? selection.key;
}

type AddressSource = 'explicit' | 'project' | 'derived' | 'implicit' | 'minted';
type ResolvedAddress = { baseUrl: string | undefined; source: AddressSource };

function assertPersistedRouteMatches(explicit: string, persisted: string): void {
  let parsed: URL;
  try {
    parsed = new URL(explicit);
  } catch {
    throw new Error('The requested Relaycast base URL is invalid.');
  }
  const authority = /^https:\/\/([^/?#]+)/i.exec(explicit)?.[1] ?? '';
  if (
    !/^https:\/\/[^/?#]+\/?$/i.test(explicit) ||
    parsed.protocol !== 'https:' ||
    parsed.username ||
    parsed.password ||
    parsed.port ||
    /:\d+$/.test(authority) ||
    parsed.search ||
    parsed.hash ||
    (parsed.pathname !== '' && parsed.pathname !== '/')
  ) {
    throw new Error('The requested Relaycast base URL is not a trusted origin.');
  }
  if (parsed.origin !== persisted) {
    throw new Error('The requested Relaycast base URL does not match the persisted workspace route.');
  }
}

function selectionForTransport(options: SdkClientOptions): WorkspaceSelection | undefined {
  const selection = resolveWorkspaceSelection(options);
  if (!selection || !options.ignorePersistedRelaycastTarget) return selection;
  const {
    relaycastRoute: _relaycastRoute,
    relaycastBaseUrl: _relaycastBaseUrl,
    relaycastApiKey: _relaycastApiKey,
    relaycastApiKeyRef: _relaycastApiKeyRef,
    ...canonicalSelection
  } = selection;
  return canonicalSelection;
}

/** Resolve the address and its provenance in the same step, then guard the credential. */
function resolveAddressWithSource(
  selection: WorkspaceSelection | undefined,
  credential: string | undefined,
  options: SdkClientOptions,
  inherited?: { baseUrl: string | undefined }
): ResolvedAddress {
  const explicit = explicitUrlOption(options.baseUrl, '--base-url');
  const fallback = explicitUrlOption(options.fallbackBaseUrl, 'the fallback base URL');
  if (options.baseUrlSource === 'minted') {
    configuredOrigin(explicit, 'The Relaycast base URL (--base-url or RELAY_BASE_URL)');
    return {
      baseUrl: credential ? guardCredentialOrigin(credential, explicit, env(options), 'minted') : explicit,
      source: 'minted',
    };
  }
  const persisted = validatePersistedRelaycastBaseUrl(selection);
  // Precedence is explicit --base-url (validated against a persisted route),
  // then the persisted route, fallbackBaseUrl, and finally RELAY_BASE_URL.
  if (persisted && explicit) assertPersistedRouteMatches(explicit, persisted);
  const pairAddress = localEnvPair('RELAY_BASE_URL', env(options))?.address;
  const launchAddress = readSetting(env(options).RELAY_BASE_URL);
  let chosen: ResolvedAddress;
  if (persisted) chosen = { baseUrl: persisted, source: explicit ? 'explicit' : 'derived' };
  else if (explicit) chosen = { baseUrl: explicit, source: 'explicit' };
  else if (fallback) chosen = { baseUrl: fallback, source: 'explicit' };
  else if (pairAddress) chosen = { baseUrl: pairAddress, source: 'project' };
  else if (launchAddress) chosen = { baseUrl: launchAddress, source: 'explicit' };
  else
    chosen = {
      baseUrl: inherited?.baseUrl,
      source: inherited ? 'derived' : 'implicit',
    };

  // A workspace can reject a project address and retain its recorded server.
  // An agent acting in that workspace must follow the server actually chosen.
  if (inherited && trimOrUndefined(inherited.baseUrl) !== trimOrUndefined(chosen.baseUrl)) {
    // A person-selected server may never be replaced by the workspace's
    // inherited server. Refuse the call before sending the agent token.
    if (explicit) {
      throw new Error('The requested Relaycast base URL does not match the selected workspace server.');
    }
    chosen = { baseUrl: inherited.baseUrl, source: 'derived' };
  }
  const label = 'The Relaycast base URL (--base-url or RELAY_BASE_URL)';
  if (!credential) {
    configuredOrigin(chosen.baseUrl, label);
    return chosen;
  }
  if (chosen.source === 'derived') {
    configuredOrigin(chosen.baseUrl, label);
    acceptDerivedDestination(credential, chosen.baseUrl, env(options));
    return chosen;
  }
  const guarded = guardCredentialOrigin(
    credential,
    chosen.baseUrl,
    env(options),
    chosen.source === 'implicit' ? 'explicit' : chosen.source
  );
  return {
    baseUrl: guarded,
    source:
      chosen.source === 'project' && trimOrUndefined(guarded) !== trimOrUndefined(chosen.baseUrl)
        ? 'derived'
        : chosen.source,
  };
}

/** Resolve one credential/origin pair from one workspace selection. */
export function resolveWorkspaceTransport(options: SdkClientOptions = {}): WorkspaceTransport {
  const selection = selectionForTransport(options);
  if (!selection) {
    throw new Error(
      'No workspace key found. Pass --workspace-key, set RELAY_WORKSPACE_KEY, or run `relay workspace set_key <name> <key>`.'
    );
  }
  const { baseUrl } = resolveAddressWithSource(selection, selectionCredential(selection), options);
  // Project-session loading already validates the reference against the
  // project/workspace/route/base tuple. Never re-read a ref here: doing so
  // would let a tampered ref bypass that binding and pair an unrelated key
  // with this route.
  const routeCredential = trimOrUndefined(selection.relaycastApiKey);
  if (selection.relaycastRoute === 'agent37-isolated' && !routeCredential) {
    throw new Error(
      'The persisted isolated Relaycast credential is unavailable or mismatched; rerun the sandbox command to mint a fresh route.'
    );
  }
  return {
    workspaceKey: routeCredential ?? selection.key,
    ...(baseUrl ? { baseUrl } : {}),
    source: selection.source,
  };
}

function validatePersistedRelaycastBaseUrl(selection: WorkspaceSelection | undefined): string | undefined {
  const baseUrl = trimOrUndefined(selection?.relaycastBaseUrl);
  const route = selection?.relaycastRoute;
  const relaycastApiKey = trimOrUndefined(selection?.relaycastApiKey);
  const relaycastCloudApiUrl = trimOrUndefined(selection?.relaycastCloudApiUrl);
  if (!baseUrl && !route && !relaycastApiKey) return undefined;
  if (!baseUrl || !route) {
    throw new Error('The persisted Relaycast workspace route is incomplete.');
  }
  let parsed: URL;
  try {
    parsed = new URL(baseUrl);
  } catch {
    throw new Error('The persisted Relaycast workspace route is invalid.');
  }
  const expectedOrigins =
    route === 'canonical'
      ? relaycastCloudApiUrl === DEV_CLOUD_API_URL
        ? [DEV_RELAYCAST_ORIGIN]
        : [CANONICAL_RELAYCAST_ORIGIN, ARMADILLO_RELAYCAST_ORIGIN]
      : route === 'agent37-isolated'
        ? [AGENT37_RELAYCAST_ORIGIN]
        : [];
  if (
    !expectedOrigins.includes(parsed.origin) ||
    parsed.protocol !== 'https:' ||
    parsed.username ||
    parsed.password ||
    parsed.port ||
    parsed.search ||
    parsed.hash ||
    (parsed.pathname !== '' && parsed.pathname !== '/')
  ) {
    throw new Error('The persisted Relaycast workspace route is not trusted.');
  }
  return parsed.origin;
}

/** Persist a server-selected target only while the captured project selection is still current. */
export function persistWorkspaceRelaycastTarget(
  selection: WorkspaceSelection | undefined,
  target: {
    route: 'canonical' | 'agent37-isolated';
    baseUrl: string;
    workspaceId: string;
    relaycastApiKey: string;
  },
  relaycastCloudApiUrl?: string
): boolean {
  if (!selection) return false;
  if (
    target.route === 'canonical' &&
    target.baseUrl === DEV_RELAYCAST_ORIGIN &&
    relaycastCloudApiUrl !== DEV_CLOUD_API_URL
  ) {
    return false;
  }
  const selectionWithProjectDir = selection as WorkspaceSelection & { projectDataDir?: string };
  const dataDir =
    selectionWithProjectDir?.projectDataDir ??
    (selection?.source === 'project' && selection.origin ? path.dirname(selection.origin) : undefined);
  if (!dataDir) return false;
  return writeProjectWorkspaceTargetIfSelectionCurrent(dataDir, selection, {
    workspaceId: target.workspaceId,
    relaycastRoute: target.route,
    relaycastBaseUrl: target.baseUrl,
    ...(relaycastCloudApiUrl ? { relaycastCloudApiUrl } : {}),
    relaycastApiKey: target.relaycastApiKey,
  });
}

export function resolveAgentToken(options: SdkClientOptions = {}): string | undefined {
  const explicit = explicitIdentityOption(options.token, '--token');
  const asAgent = explicitIdentityOption(options.asAgent, '--as');
  if (explicit && asAgent) throw new Error('Pass either --token or --as, not both.');
  if (explicit) return explicit;
  if (asAgent) {
    const { workspaceKey, baseUrl } = resolveWorkspaceTransport({ ...options, asAgent: undefined });
    const saved = savedAgentToken(workspaceKey, baseUrl, asAgent, env(options));
    if (!saved) {
      throw new Error(
        `No saved token for "${asAgent}" in this workspace. Run \`agent-relay agent register ${asAgent}\` first.`
      );
    }
    return saved;
  }
  return trimOrUndefined(
    readSetting(env(options).RELAY_AGENT_TOKEN) ??
      localEnvCredential('RELAY_AGENT_TOKEN', 'RELAY_BASE_URL', env(options))
  );
}

/** Workspace-scoped client (no agent token). */
export function createWorkspaceRelay(options: SdkClientOptions = {}): AgentRelay {
  const { workspaceKey, baseUrl } = resolveWorkspaceTransport(options);
  return new AgentRelay({ workspaceKey, baseUrl });
}

/**
 * Agent-scoped client. When an agent token is available (flag or
 * `RELAY_AGENT_TOKEN`), operations are attributed to that agent; otherwise the
 * workspace-scoped client is returned.
 */
export function createAgentRelay(options: SdkClientOptions = {}): AgentRelayAgent {
  explicitIdentityOption(options.workspaceKey, '--workspace-key');
  explicitIdentityOption(options.token, '--token');
  explicitIdentityOption(options.asAgent, '--as');
  if (trimOrUndefined(options.workspaceKey) && !trimOrUndefined(options.asAgent)) {
    if (trimOrUndefined(options.token)) {
      throw new Error('Pass either --workspace-key or --token, not both.');
    }
    // A deliberate workspace credential wins over an ambient participant token.
    // Inferred project/store credentials must still never elevate a participant.
    return createWorkspaceRelay(options);
  }
  const token = resolveAgentToken(options);
  if (token && trimOrUndefined(options.asAgent)) {
    // A saved token goes to the server of the workspace it was saved under.
    // Only an explicit URL may move the token's binding; otherwise the
    // workspace's server must agree with it.
    const { baseUrl } = resolveWorkspaceTransport({ ...options, asAgent: undefined });
    const address = resolveAddressWithSource(selectionForTransport(options), token, options, { baseUrl });
    return new AgentRelay({ agentToken: token, baseUrl: address.baseUrl });
  }
  // Agent tokens are valid Relaycast transport credentials and already bind
  // the caller to exactly one workspace. Prefer the scoped token itself over
  // every ambient workspace-key source so invited humans cannot accidentally
  // inherit the local owner's rk_live credential from this project or machine.
  if (token) {
    const address = resolveAddressWithSource(
      options.baseUrlSource === 'minted'
        ? undefined
        : selectionForTransport({ ...options, ignorePersistedRelaycastTarget: true }),
      token,
      options
    );
    return new AgentRelay({
      agentToken: token,
      // An agent token is already scoped by the caller, whether supplied by a
      // flag or RELAY_AGENT_TOKEN. Do not let a persisted project route
      // silently select a different gateway; only an explicit/ambient base URL
      // may choose the token's origin.
      baseUrl: address.baseUrl,
    });
  }
  const { workspaceKey, baseUrl } = resolveWorkspaceTransport(options);
  return new AgentRelay({ workspaceKey, baseUrl });
}
