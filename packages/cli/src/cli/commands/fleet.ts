import { readTaskInput, validateTaskSize } from '../lib/task-input.js';
import { randomUUID } from 'node:crypto';
import path from 'node:path';

import { InvalidArgumentError, type Command } from 'commander';
import { findProjectRoot } from '@agent-relay/config';
import {
  CloudFleetSandboxProvisionError,
  DEV_CLOUD_API_URL,
  DEV_RELAYCAST_ORIGIN,
  deleteCloudFleetSandbox,
  attachCloudFleetSandboxRelayfile,
  ensureCloudFleetSandbox,
  materializeCloudRelayfileRepository,
  resolveWorkspaceByKey,
  type CloudFleetSandboxProviderId,
  type CloudRelayfileRepositoryMaterialization,
  type EnsureCloudFleetSandboxInput,
  type EnsureCloudFleetSandboxResult,
} from '@agent-relay/cloud';
import {
  createWorkspaceClient,
  RelayPlacementError,
  type RelayWorkspaceThinClient,
  type RelayNode,
} from '@agent-relay/sdk';

import { withDefaults, type CoreDependencies } from './core.js';
import {
  buildRows,
  formatPretty,
  readRemoteLiveAgents,
  type FleetNodeContribution,
  type RosterAgent,
} from './fleet-agent.js';
import { formatRelativeTime, sanitizeForTerminalLine } from '../lib/formatting.js';
import { removedBrokerCommandMessage } from '../lib/removed-broker-command.js';
import {
  AgentRemovalPendingError,
  parseRemovalWaitTimeout,
  waitForAgentRemoval,
} from '../lib/agent-removal.js';
import {
  classifySpawnFailure,
  FleetSpawnError,
  mayStillBeRunning,
  nameTakenSpawnError,
  pendingSpawnError,
  probeSpawnLiveness,
  terminalSpawnOutcome,
} from '../lib/spawn-liveness.js';
import { heartbeatAgeMs, MAX_LIVE_HEARTBEAT_AGE_MS, isAvailableFleetNode } from '../lib/fleet-live-agents.js';
import { declaredWorkforceMetadata } from '../lib/registration-metadata.js';
import { redactSecrets } from '../lib/redact.js';
import { attributableReleaseReason } from '../lib/release-reason.js';
import { retireOwnedIntegrationBindings } from './integration.js';
import { resolveSandboxRepository, type SandboxRepositorySelection } from '../lib/sandbox-repo.js';
import { sanitizedSpawnReceipt, spawnPlacementReceipt } from '../lib/spawn-lifecycle.js';
import {
  resolveAgentToken,
  resolveWorkspaceSelection,
  persistWorkspaceRelaycastTarget,
  resolveWorkspaceTransport,
  type SdkClientOptions,
} from '../lib/sdk-client.js';
import {
  addSdkOptions,
  printJson,
  runSdk,
  sdkOptionsFromOpts,
  withSdkDefaults,
  type SdkCommandDeps,
} from '../lib/sdk-command.js';
import { describeError } from '../lib/describe-error.js';

const FLEET_NODES_ALWAYS_ON_MESSAGE =
  'Fleet nodes need no per-workspace enablement; this command is a no-op.';

const LOCAL_SPAWN_REMOVED_MESSAGE =
  'Spawning on this machine without a target was removed together with the local broker. ' +
  "Run 'relay init' and spawn through the Agent Relay core (the Agent Relay MCP spawn tools or the " +
  'desktop app), or pass --node <name>, --auto-place or --sandbox to place the worker on the fleet.';

const FLEET_CLIS = new Set([
  'claude',
  'codex',
  'gemini',
  'aider',
  'goose',
  'grok',
  'muse',
  'opencode',
  'devin',
]);
/**
 * Floor for `--confirm-timeout` on a verified targeted spawn.
 *
 * A fleet node holds a verified spawn open for its 90s readiness window
 * (`VERIFIED_SPAWN_READY_TIMEOUT` on broker-backed nodes), but
 * starts that clock only after `spawn_worker_from_request` returns — i.e. after
 * process creation, the stability window, agent registration and token minting.
 * The requester's budget starts earlier, at the dispatch ack, so the two
 * windows only nest when the requester's is strictly larger. The 5s margin
 * covers the invoke round-trip, that launch work, and one
 * `DEFAULT_CONFIRM_POLL_MS` (500ms) confirmation poll. Below this floor a worker
 * the node already released with `spawn_readiness_timeout` is reported as
 * `spawn_unconfirmed` — the failure shape this confirmation exists to remove.
 */
const MIN_VERIFIED_CONFIRM_TIMEOUT_MS = 95_000;
const CLOUD_SANDBOX_ID_PATTERN =
  /^sbx_[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

function spawnInvocationWithPlacement(invocation: Record<string, unknown>): Record<string, unknown> {
  return { ...invocation, placement: spawnPlacementReceipt(invocation) };
}

function assertSandboxRepositoryRevision(
  sandbox: EnsureCloudFleetSandboxResult,
  selection: SandboxRepositorySelection | undefined
): void {
  if (!selection) return;
  const expected = { [selection.repository]: selection.revision };
  if (sandbox.outcome === 'provisioning_timeout') {
    throw new Error(
      `Sandbox node '${sandbox.nodeName}' did not become ready within ${sandbox.waitedMs}ms; the repository revision was not verified.`
    );
  }
  const actual = sandbox.repoRevisions?.[selection.repository];
  if (actual !== selection.revision || Object.keys(sandbox.repoRevisions ?? {}).length !== 1) {
    throw new Error(
      `Cloud did not echo the requested repository revision for ${selection.repository}; update Cloud before retrying this sandbox launch.`
    );
  }
  // Keep the shape check explicit at the CLI boundary too: injected/test
  // implementations and older Cloud clients must not bypass the attestation.
  if (JSON.stringify(sandbox.repoRevisions) !== JSON.stringify(expected)) {
    throw new Error(`Cloud returned an unexpected repository revision for ${selection.repository}.`);
  }
}

function pathContains(parent: string, child: string): boolean {
  const relative = path.relative(path.resolve(parent), path.resolve(child));
  return (
    relative === '' ||
    (relative !== '..' && !relative.startsWith(`..${path.sep}`) && !path.isAbsolute(relative))
  );
}

function liveRelayfileRepositoryRoots(repository: string): {
  contentRoot: string;
  sentinelRoot: string;
} {
  // Mirror of expectedRelayfileRepositoryPaths in @agent-relay/cloud; the
  // materialization response is asserted against the same paths, so the
  // predicted roots are authoritative even before materialization runs.
  const [owner, repo] = repository.split('/');
  const root = `/github/repos/${encodeURIComponent(owner!)}/${encodeURIComponent(repo!)}`;
  return { contentRoot: `${root}/contents`, sentinelRoot: `${root}/.relayfile` };
}

function liveRelayfileMountPaths(roots: { contentRoot: string; sentinelRoot: string }): string[] {
  return [`${roots.contentRoot}/**`, `${roots.sentinelRoot}/**`, '/.skills/**'];
}

function scopedSandboxRelayfilePaths(
  requested: readonly string[],
  inferredContentRoot: string | undefined
): string[] {
  // Cloud accepts at most 16 mount paths; an explicit list carries no implicit
  // repository roots, so the full budget is available here.
  if (requested.length > 16) {
    throw new Error('--sandbox-relayfile-path accepts at most 16 paths.');
  }
  if (inferredContentRoot !== undefined) {
    const contentAncestor = requested.find((candidate) => {
      const normalized = candidate.trim();
      if (normalized === `${inferredContentRoot}/**`) return false;
      const root = normalized.replace(/\/\*\*$/, '').replace(/\/$/, '');
      return inferredContentRoot === root || inferredContentRoot.startsWith(`${root}/`);
    });
    if (contentAncestor) {
      throw new Error(
        `Relayfile path ${JSON.stringify(contentAncestor)} contains the repository source root; mount ${inferredContentRoot}/** explicitly to include the decoded working tree.`
      );
    }
  }
  return [...new Set(requested)];
}

function liveRelayfileWorkerCwd(
  mountRoot: string,
  materialization: CloudRelayfileRepositoryMaterialization,
  relativeCwd: string
): string {
  const root = mountRoot.replace(/\/+$/, '') || '/';
  const sourceRoot = `${root === '/' ? '' : root}${materialization.contentRoot}`;
  return relativeCwd ? `${sourceRoot}/${relativeCwd}` : sourceRoot;
}

function mountedRelayfilePath(mountRoot: string, remotePath: string): string {
  const root = mountRoot.replace(/\/+$/, '') || '/';
  return `${root === '/' ? '' : root}${remotePath}`;
}

// The targeted spawn path (relay.messaging.placement.spawn) returns an
// invocation whose `placement` is the SDK's own evidence object
// (`state: 'accepted' | 'ready'`, `confirmed`). `spawnPlacementReceipt`
// derives a *different* lifecycle receipt from top-level invocation fields
// (`state: SpawnLifecycleState`, `dispatchState`, ...) — replacing the SDK
// placement with it would silently downgrade a confirmed `accepted` result
// to `unconfirmed_may_be_running` under `--no-confirm`. Preserve the SDK
// placement and only augment it with the normalized `dispatchState` and
// `invocationId`.
function spawnInvocationWithMergedPlacement(invocation: Record<string, unknown>): Record<string, unknown> {
  const receipt = spawnPlacementReceipt(invocation);
  const sdkPlacement =
    invocation.placement !== null && typeof invocation.placement === 'object'
      ? (invocation.placement as Record<string, unknown>)
      : undefined;
  const invocationId = typeof receipt.invocationId === 'string' ? receipt.invocationId : undefined;
  return {
    ...invocation,
    placement: {
      ...(sdkPlacement ?? {}),
      dispatchState: sdkPlacement?.dispatchState ?? receipt.dispatchState,
      ...(invocationId ? { invocationId } : {}),
    },
  };
}

function throwForTerminalSpawnFailure(invocation: Record<string, unknown>, name: string): void {
  const placement = spawnPlacementReceipt(invocation);
  if (placement.state !== 'failed') return;
  const invocationId = typeof placement.invocationId === 'string' ? placement.invocationId : undefined;
  const message =
    typeof invocation.error === 'string' && invocation.error.trim()
      ? invocation.error
      : 'Fleet spawn invocation reported a terminal failure.';
  const error = new RelayPlacementError('spawn_failed', message, {
    capability: typeof invocation.capability === 'string' ? invocation.capability : 'spawn',
    attempts: 1,
    ...(invocationId ? { invocationId } : {}),
    state: 'failed',
    dispatchState: placement.dispatchState as 'dispatched' | 'not_dispatched' | 'unknown',
    receipt: invocation,
  });
  throw classifySpawnFailure(message) ? nameTakenSpawnError(name, error) : error;
}

// Keep placement codes, receipts and cleanup behavior intact while explaining
// why releasing a process alone does not make its Relaycast name reusable.
async function runFleetSpawn(
  deps: SdkCommandDeps,
  fn: () => Promise<void>,
  options: Record<string, unknown> = {}
): Promise<void> {
  await runSdk(deps, async () => {
    const selection = resolveAgentToken(sdkOptionsFromOpts(options))
      ? undefined
      : safeResolveFleetSelection(options);
    try {
      await fn();
    } catch (error) {
      if (error instanceof Error && /\bagent_already_exists\b/.test(error.message)) {
        error.message +=
          ' Fleet release keeps the Relaycast identity unless --delete-agent is passed.' +
          ' To free a name you own, run `agent-relay fleet release <name> --delete-agent --wait`' +
          ' in the same workspace, then retry spawning once it reports clearance. This permanently' +
          ' deletes the identity and retires its provider bindings.';
      }
      rethrowWithStoreAuthHint(selection, error);
    }
  });
}

async function withStoreAuthHint<T>(
  selection: ResolvedWorkspaceSelection | undefined,
  fn: () => Promise<T>
): Promise<T> {
  try {
    return await fn();
  } catch (error) {
    rethrowWithStoreAuthHint(selection, error);
  }
}

async function runFleetSdk(
  deps: FleetCommandDependencies,
  options: Record<string, unknown>,
  fn: (selection: ResolvedWorkspaceSelection | undefined) => Promise<void>
): Promise<void> {
  await runSdk(deps.sdk, async () => {
    const selection = safeResolveFleetSelection(options);
    warnIfInferredWorkspaceSession(selection, deps.warn);
    await withStoreAuthHint(selection, () => fn(selection));
  });
}

export interface FleetCommandDependencies {
  core: CoreDependencies;
  sdk: SdkCommandDeps;
  createFleetWorkspaceClient: (options: SdkClientOptions) => RelayWorkspaceThinClient;
  resolveWorkspaceSelection: typeof resolveWorkspaceSelection;
  resolveSandboxRepository: typeof resolveSandboxRepository;
  findProjectRoot: typeof findProjectRoot;
  resolveWorkspaceByKey: typeof resolveWorkspaceByKey;
  persistWorkspaceRelaycastTarget: typeof persistWorkspaceRelaycastTarget;
  ensureCloudFleetSandbox: typeof ensureCloudFleetSandbox;
  materializeCloudRelayfileRepository: typeof materializeCloudRelayfileRepository;
  deleteCloudFleetSandbox: typeof deleteCloudFleetSandbox;
  attachCloudFleetSandboxRelayfile: typeof attachCloudFleetSandboxRelayfile;
  log: (...args: unknown[]) => void;
  warn: (...args: unknown[]) => void;
  error: (...args: unknown[]) => void;
  exit: (code: number) => never;
  retireOwnedBindings: typeof retireOwnedIntegrationBindings;
}

function withFleetDefaults(overrides: Partial<FleetCommandDependencies> = {}): FleetCommandDependencies {
  const core = overrides.core ?? withDefaults();
  const sdk = overrides.sdk ?? withSdkDefaults();
  return {
    core,
    sdk,
    createFleetWorkspaceClient: (options) => {
      const { workspaceKey, baseUrl } = resolveWorkspaceTransport(options);
      return createWorkspaceClient({ workspaceKey, baseUrl });
    },
    resolveWorkspaceSelection,
    resolveSandboxRepository,
    findProjectRoot,
    resolveWorkspaceByKey,
    persistWorkspaceRelaycastTarget,
    ensureCloudFleetSandbox,
    materializeCloudRelayfileRepository,
    deleteCloudFleetSandbox,
    attachCloudFleetSandboxRelayfile,
    log: (...args: unknown[]) => console.log(...args),
    warn: (...args: unknown[]) => console.warn(...args),
    error: (...args: unknown[]) => console.error(...args),
    exit: core.exit,
    retireOwnedBindings: retireOwnedIntegrationBindings,
    ...overrides,
  };
}

/** Render fleet-node inventory as a terminal-safe, aligned table. */
function formatFleetNodesPretty(nodes: RelayNode[]): string {
  if (nodes.length === 0) return 'No fleet nodes found.';

  const present = (value: boolean | undefined): string =>
    value === undefined ? 'unknown' : value ? 'yes' : 'no';
  const count = (value: number | undefined): string =>
    typeof value === 'number' && Number.isFinite(value) ? String(value) : '?';
  const rows = nodes.map((node) => ({
    name: sanitizeForTerminalLine(node.name || '(unnamed)'),
    id: sanitizeForTerminalLine(node.id ?? node.nodeId ?? '-'),
    status: node.status,
    live: present(node.live),
    handlers: present(node.handlersLive),
    agents: `${count(node.activeAgents)}/${node.maxAgents === 0 ? 'unlimited' : count(node.maxAgents)}`,
    version: sanitizeForTerminalLine(node.version ?? '-'),
    heartbeat: formatRelativeTime(node.lastHeartbeatAt),
  }));
  const columns = [
    { header: 'NODE', values: rows.map((row) => row.name) },
    { header: 'NODE ID', values: rows.map((row) => row.id) },
    { header: 'STATUS', values: rows.map((row) => row.status) },
    { header: 'LIVE', values: rows.map((row) => row.live) },
    { header: 'HANDLERS', values: rows.map((row) => row.handlers) },
    { header: 'AGENTS', values: rows.map((row) => row.agents) },
    { header: 'VERSION', values: rows.map((row) => row.version) },
    { header: 'LAST HEARTBEAT', values: rows.map((row) => row.heartbeat) },
  ];
  const widths = columns.map((column) =>
    Math.max(column.header.length, ...column.values.map((value) => value.length))
  );
  const format = (values: string[]): string =>
    values
      .map((value, index) => value.padEnd(widths[index]!))
      .join('  ')
      .trimEnd();

  return [
    format(columns.map((column) => column.header)),
    format(columns.map((_, index) => '-'.repeat(widths[index]!))),
    ...rows.map((_row, rowIndex) => format(columns.map((column) => column.values[rowIndex]!))),
  ].join('\n');
}

/** Fetch, filter, and render the fleet-node inventory for either command spelling. */
async function runFleetNodesList(
  deps: FleetCommandDependencies,
  options: Record<string, unknown>
): Promise<void> {
  await runFleetSdk(deps, options, async () => {
    const relay = deps.sdk.createWorkspaceRelay(sdkOptionsFromOpts(options));
    const nodes = await relay.nodes.list({
      capability: options.capability as string | undefined,
      name: options.name as string | undefined,
    });
    const liveNodes = nodes.filter(isAvailableFleetNode);
    const historyNodes = nodes.filter((node) => !isAvailableFleetNode(node));
    const visibleNodes = options.all === true ? [...liveNodes, ...historyNodes] : liveNodes;
    const hiddenCount = historyNodes.length;
    if (hiddenCount > 0 && options.all !== true) {
      deps.warn(
        `${hiddenCount} offline or non-fleet records hidden. ` +
          'Run `agent-relay fleet nodes list --all` to include history.'
      );
    }
    if (options.pretty === true) {
      deps.log(formatFleetNodesPretty(visibleNodes));
      return;
    }
    printJson(deps.sdk, { nodes: visibleNodes });
  });
}

/** Attach the shared output, filter, and workspace options to a fleet-node list command. */
function addFleetNodeListOptions(command: Command): Command {
  return addSdkOptions(
    command
      .option('--pretty', 'Render as a human-readable table')
      .option('--json', 'Render JSON output (default; explicit for scripts)')
      .option('--capability <name>', 'Filter by capability name')
      .option('--name <name>', 'Filter by node name')
      .option('--all', 'Include offline and direct history records')
  );
}

/** Merge options parsed before and after the optional `list` subcommand. */
function mergeFleetNodeListOptions(
  parentOptions: Record<string, unknown>,
  childOptions: Record<string, unknown>
): Record<string, unknown> {
  const merged = { ...parentOptions };
  for (const [key, value] of Object.entries(childOptions)) {
    // Commander supplies false for omitted boolean child options. Those
    // defaults must not erase a matching flag parsed before the `list`
    // subcommand; every boolean here is positive-only, so only true is
    // meaningful as an override.
    if (value !== undefined && value !== false) merged[key] = value;
  }
  return merged;
}

/** Register fleet lifecycle and sandbox commands on the root CLI program. */
export function registerFleetCommands(
  program: Command,
  overrides: Partial<FleetCommandDependencies> = {}
): void {
  const deps = withFleetDefaults(overrides);
  const group = program.command('fleet').description('Inspect and manage Agent Relay fleet nodes');

  // `fleet serve` and `fleet status` drove the local broker, which was retired.
  // Keep hidden stubs so existing invocations fail loudly with migration
  // guidance instead of an "unknown command" error. `allowUnknownOption` lets
  // them swallow the old flags.
  for (const command of ['serve', 'status']) {
    group
      .command(command, { hidden: true })
      .argument('[args...]')
      .allowUnknownOption(true)
      .allowExcessArguments(true)
      .helpOption(false)
      .action(() => {
        deps.error(removedBrokerCommandMessage(`fleet ${command}`));
        deps.exit(1);
      });
  }

  const nodes = group
    .command('nodes')
    .description('List fleet nodes in the workspace')
    .enablePositionalOptions();
  addFleetNodeListOptions(nodes).action(async (options: Record<string, unknown>) => {
    await runFleetNodesList(deps, options);
  });
  addFleetNodeListOptions(nodes.command('list').description('List fleet nodes in the workspace')).action(
    async (options: Record<string, unknown>) => {
      await runFleetNodesList(deps, mergeFleetNodeListOptions(nodes.opts(), options));
    }
  );

  group
    .command('relayfile')
    .description('Attach optional sandbox context')
    .command('attach')
    .description('Attach live Relayfile context to an existing sandbox using Cloud sign-in')
    .requiredOption('--cloud-workspace-id <id>', 'Cloud workspace UUID returned by sandbox provisioning')
    .requiredOption('--sandbox-id <id>', 'Exact Cloud sandbox identity (sbx_<UUID>)')
    .option('--path <path...>', 'Only these exact context roots (for example /linear)')
    .option('--cloud-api-url <url>', 'Cloud API origin, including /cloud when required')
    .option('--timeout <ms>', 'Attachment timeout in milliseconds', '300000')
    .action(async (options: Record<string, unknown>) => {
      await runSdk(deps.sdk, async () => {
        const result = await deps.attachCloudFleetSandboxRelayfile(
          {
            cloudWorkspaceId: requiredText(options.cloudWorkspaceId, 'Cloud workspace ID'),
            sandboxId: requiredText(options.sandboxId, 'Sandbox ID'),
            ...(options.path === undefined
              ? {}
              : { paths: optionalTextList(options.path, 'Relayfile context path') }),
          },
          {
            timeoutMs: Number(requiredText(options.timeout, 'Attachment timeout')),
            ...(options.cloudApiUrl === undefined
              ? {}
              : { apiUrl: requiredText(options.cloudApiUrl, 'Cloud API URL') }),
          }
        );
        printJson(deps.sdk, result);
      });
    });

  // `fleet agent list` — which agents run on which fleet node.
  // See relay#1553 for the gap this fills and packages/cli/src/cli/commands/
  // fleet-agent.ts for the join logic (three name spaces, per-node contributions).
  const agent = group.command('agent').description('Inspect agents across the fleet');
  addSdkOptions(
    agent
      .command('list')
      .description('List agents on every reachable fleet node, joined against the workspace roster')
      .option('--pretty', 'Render as a human-readable table')
      .option('--json', 'Render JSON output (default; explicit so the flag advertised in --help works)')
      .option('--node <name>', 'Return only this node and its live agents')
      .option('--all', 'Include offline/history nodes the way `fleet nodes --all` does')
  ).action(async (options: Record<string, unknown>) => {
    await runFleetAgentList(deps, options);
  });

  addSdkOptions(
    group
      .command('spawn-status')
      .description('Read an existing spawn dispatch without launching another agent')
      .argument('<invocation-id>', 'Invocation ID returned by fleet spawn')
  ).action(async (invocationId: string, options: Record<string, unknown>) => {
    await runSdk(deps.sdk, async () => {
      const clientOptions = sdkOptionsFromOpts(options);
      let token = resolveAgentToken(clientOptions);
      const selection = token ? undefined : safeResolveFleetSelection(options);
      if (!token) {
        warnIfInferredWorkspaceSession(selection, deps.warn);
      }
      let launcherName: string | undefined;
      let workspace: ReturnType<FleetCommandDependencies['sdk']['createWorkspaceRelay']> | undefined;
      try {
        if (!token) {
          workspace = deps.sdk.createWorkspaceRelay(clientOptions);
          const name = `fleet-status-launcher-${randomUUID().slice(0, 8)}`;
          const launcher = await withStoreAuthHint(selection, () =>
            workspace!.workspace.register(
              { name, metadata: { purpose: 'fleet-spawn-status' } },
              { strict: true }
            )
          );
          launcherName = name;
          token = launcher.token;
          if (!token) throw new Error('The temporary fleet status launcher did not receive an agent token.');
        }
        // A minted launcher token must read from the gateway that minted it, and
        // never alongside the workspace key that minted it (createAgentRelay
        // rejects that pair), matching the spawn path's minted-token client.
        const relay = deps.sdk.createAgentRelay(
          launcherName
            ? {
                token,
                baseUrl: resolveWorkspaceTransport(clientOptions).baseUrl,
                baseUrlSource: 'minted' as const,
              }
            : { ...clientOptions, token }
        );
        const invocation = await relay.messaging.commands.getInvocation('spawn', invocationId);
        // Keep this read-only surface on the existing safe receipt projection.
        const receipt = sanitizedSpawnReceipt(invocation as unknown as Record<string, unknown>);
        const result = spawnInvocationWithPlacement(receipt);
        const output = receipt.output as Record<string, unknown> | undefined;
        // --no-confirm dispatches may legitimately report launch without readiness.
        // Preserve that evidence instead of claiming the launched worker failed.
        if (
          ['completed', 'success', 'succeeded'].includes(String(receipt.status).toLowerCase()) &&
          output?.spawned === true &&
          output.ready === false
        ) {
          result.placement = { ...spawnPlacementReceipt(receipt), state: 'accepted' };
        }
        printJson(deps.sdk, { invocation: result });
      } finally {
        if (launcherName && workspace) {
          await workspace.workspace
            .release({
              name: launcherName,
              reason: 'Temporary fleet spawn status launcher completed',
              deleteAgent: true,
            })
            .catch((error) => deps.warn(redactSecrets(String(error))));
        }
      }
    });
  });

  addSdkOptions(
    group
      .command('spawn')
      .description('Spawn on a fleet node (--node or --auto-place) or a fresh Cloud sandbox (--sandbox)')
      .argument('<cli>', 'AI CLI to launch', parseFleetCli)
      .requiredOption('--name <name>', 'Worker agent name')
      .option('--task <text>', 'Initial task instructions')
      .option('--task-file <path>', 'Read the initial task from a local UTF-8 file')
      .option('--auto-place', 'Request automatic eligible-node placement in the Relay workspace')
      .option('--node <name>', 'Target a specific fleet node')
      .option('--target-node <name>', 'Alias for --node')
      .option('--sandbox', 'Provision a fresh Cloud sandbox; Git repositories start from an exact checkout')
      .option(
        '--checkout',
        'Materialize the current Git checkout at its exact pushed HEAD (static; requires --sandbox)'
      )
      .option(
        '--sandbox-name <name>',
        'Explicit sandbox node name (custom unless --sandbox-id requires matching fleet-sandbox-<UUID>)'
      )
      .option(
        '--sandbox-id <id>',
        'Reuse a caller-declared sbx_<UUID> identity for an exact replay; re-run an interrupted --sandbox spawn with the identity it printed to resume it'
      )
      .option('--workspace-id <id>', 'Explicit Relay workspace identity required for sandbox provisioning')
      .option('--sandbox-provider <provider>', 'Sandbox provider: daytona, e2b, or agent37')
      .option(
        '--sandbox-relayfile-path <path...>',
        'Mount only these Relayfile subtrees (each path must end in /**)'
      )
      .option('--sandbox-relayfile', 'Require live Relayfile context before starting the task')
      .option('--no-sandbox-relayfile', 'Provision the sandbox without mounting Relayfile')
      .option('--channel <name>', 'Channel for the worker to join')
      .option('--persona <persona>', 'Worker persona (automatic placement)')
      .option('--model <model>', 'Model powering the worker')
      .option(
        '--cwd <path>',
        'Working directory: maps a local repo-relative path with --sandbox; otherwise selects a path on the remote node'
      )
      .option('--organization <organization>', 'Declared organization for workforce reporting')
      .option('--project <project>', 'Declared project for workforce reporting')
      .option('--workstream <workstream>', 'Declared workstream for workforce reporting')
      .option('--role <role>', 'Declared role for workforce reporting')
      .option('--objective <objective>', 'Declared objective (defaults to --task when omitted)')
      .option('--session-ref <reference>', 'Session reference for a resumable targeted spawn')
      .option(
        '--no-confirm',
        'Report a targeted spawn as soon as the node accepts it, without waiting for the node to confirm the agent actually launched'
      )
      .option(
        '--confirm-timeout <ms>',
        `How long a targeted spawn waits for harness readiness (minimum ${MIN_VERIFIED_CONFIRM_TIMEOUT_MS}ms)`,
        '360000'
      )
  ).action(async (cli: string, options: Record<string, unknown>) => {
    await runFleetSpawn(
      deps.sdk,
      async () => {
        const clientOptions = sdkOptionsFromOpts(options);
        const name = requiredText(options.name, 'Worker name');
        const task = (await readTaskInput(options.task, options.taskFile, true))!;
        let targetNode =
          optionalText(options.targetNode, 'Target node') ?? optionalText(options.node, 'Node');
        const useSandbox = options.sandbox === true;
        // Explicit hosted credentials/transport and personas retain their legacy
        // automatic-placement contract. Ambient credentials and a persisted
        // Cloud target must never turn a flag-free local spawn into a remote one.
        const automaticPlacement =
          options.autoPlace === true ||
          ['workspaceKey', 'token', 'baseUrl', 'persona'].some((key) => options[key] !== undefined);
        if (options.autoPlace === true && (useSandbox || targetNode)) {
          throw new Error('--auto-place cannot be combined with --sandbox, --node, or --target-node.');
        }
        if (useSandbox || targetNode || automaticPlacement) {
          warnIfInferredWorkspaceSession(safeResolveFleetSelection(options), deps.warn);
        }
        let checkoutRepository = options.checkout === true;
        const sandboxName = optionalText(options.sandboxName, 'Sandbox name');
        const sandboxIdOption = optionalText(options.sandboxId, 'Sandbox ID');
        // An explicit sandbox identity is a retained/replayable resource. Never
        // delete it as collateral when a later verification or dispatch step
        // fails; only clean up sandboxes whose identity this invocation minted.
        const shouldCleanupSandbox = sandboxIdOption === undefined;
        const explicitWorkspaceId = optionalText(options.workspaceId, 'Workspace ID');
        if (sandboxIdOption !== undefined && !CLOUD_SANDBOX_ID_PATTERN.test(sandboxIdOption)) {
          throw new Error('--sandbox-id must match lowercase sbx_<UUID> using an RFC 4122 UUID.');
        }
        const sandboxProviderText = optionalText(options.sandboxProvider, 'Sandbox provider');
        const sandboxProvider: CloudFleetSandboxProviderId | undefined =
          sandboxProviderText === undefined
            ? undefined
            : sandboxProviderText === 'daytona' ||
                sandboxProviderText === 'e2b' ||
                sandboxProviderText === 'agent37'
              ? sandboxProviderText
              : undefined;
        if (sandboxProviderText !== undefined && sandboxProvider === undefined) {
          throw new Error('--sandbox-provider must be daytona, e2b, or agent37.');
        }
        let mountSandboxRelayfile = options.sandboxRelayfile !== false;
        const sandboxRelayfilePaths = optionalTextList(
          options.sandboxRelayfilePath,
          'Sandbox Relayfile path'
        );
        if (useSandbox && targetNode) {
          throw new Error('--sandbox cannot be combined with --node or --target-node.');
        }
        if (!useSandbox && sandboxName) {
          throw new Error('--sandbox-name requires --sandbox.');
        }
        if (!useSandbox && checkoutRepository) {
          throw new Error('--checkout requires --sandbox.');
        }
        if (!useSandbox && sandboxIdOption) {
          throw new Error('--sandbox-id requires --sandbox.');
        }
        if (!useSandbox && explicitWorkspaceId) {
          throw new Error('--workspace-id requires --sandbox.');
        }
        if (!useSandbox && sandboxProvider) {
          throw new Error('--sandbox-provider requires --sandbox.');
        }
        if (!useSandbox && options.sandboxRelayfile !== undefined) {
          throw new Error('--sandbox-relayfile and --no-sandbox-relayfile require --sandbox.');
        }
        if (!useSandbox && sandboxRelayfilePaths) {
          throw new Error('--sandbox-relayfile-path requires --sandbox.');
        }
        if (!mountSandboxRelayfile && sandboxRelayfilePaths) {
          throw new Error('--sandbox-relayfile-path cannot be combined with --no-sandbox-relayfile.');
        }
        const channel = optionalText(options.channel, 'Channel');
        const model = optionalText(options.model, 'Model');
        const requestedCwd = optionalText(options.cwd, 'Worker cwd');
        let workerCwd = requestedCwd;
        const organization = optionalText(options.organization, 'Organization');
        const project = optionalText(options.project, 'Project');
        const workstream = optionalText(options.workstream, 'Workstream');
        const role = optionalText(options.role, 'Role');
        const objective = optionalText(options.objective, 'Objective');
        const sessionRef = optionalText(options.sessionRef, 'Session reference');
        const registrationMetadata = declaredWorkforceMetadata(
          { organization, project, workstream, role, objective },
          task
        );
        const confirmTimeoutText = optionalText(options.confirmTimeout, 'Confirm timeout') ?? '360000';
        const confirmTimeoutMs = Number(confirmTimeoutText);
        if (!Number.isFinite(confirmTimeoutMs) || confirmTimeoutMs <= 0) {
          throw new Error('--confirm-timeout must be a positive number of milliseconds.');
        }
        // Checked after the numeric guard so a negative value reports what is
        // actually wrong with it rather than the floor.
        if (
          (targetNode || useSandbox) &&
          options.confirm !== false &&
          confirmTimeoutMs < MIN_VERIFIED_CONFIRM_TIMEOUT_MS
        ) {
          throw new Error(
            `--confirm-timeout must be at least ${MIN_VERIFIED_CONFIRM_TIMEOUT_MS}ms for verified targeted spawns; ` +
              "the node's own readiness window is 90000ms and starts after the launch completes."
          );
        }

        let sandbox: EnsureCloudFleetSandboxResult | undefined;
        let sandboxRepository: SandboxRepositorySelection | undefined;
        let liveRepository: CloudRelayfileRepositoryMaterialization | undefined;
        let sandboxMountPaths: string[] | undefined;
        let workspaceRelay: ReturnType<FleetCommandDependencies['sdk']['createWorkspaceRelay']> | undefined;
        let workspaceRelayTransport: ReturnType<typeof resolveWorkspaceTransport> | undefined;
        let relaycastClientOptions = clientOptions;
        let legacyWorkspaceClientOptions = clientOptions;
        if (useSandbox) {
          const coreProjectRoot = deps.core.getProjectPaths().projectRoot;
          const hasExplicitProjectOverride = Boolean(
            deps.core.env?.AGENT_RELAY_PROJECT?.trim() || process.env.AGENT_RELAY_PROJECT?.trim()
          );
          // AGENT_RELAY_PROJECT selects the workspace namespace, while static
          // checkout and live Relayfile source inference remain anchored to
          // the actual Git tree. This also lets --cwd point at a sibling
          // checkout when explicitly asked.
          const repositoryRootHint = hasExplicitProjectOverride ? process.cwd() : coreProjectRoot;
          // An explicit --sandbox-relayfile-path list only needs the repository
          // identity for mount scoping and project inference — a clean, pushed
          // HEAD is re-verified strictly below only when the repository is
          // actually materialized or checked out.
          const repositoryIdentityOnly = !checkoutRepository && sandboxRelayfilePaths !== undefined;
          if (checkoutRepository || mountSandboxRelayfile) {
            sandboxRepository = deps.resolveSandboxRepository(
              repositoryRootHint,
              requestedCwd,
              undefined,
              repositoryIdentityOnly ? 'identity' : 'strict'
            );
            // A repo-backed task can start from Git without waiting for the
            // optional context mirror. Explicit mount intent keeps live mode.
            if (
              sandboxRepository &&
              options.sandboxRelayfile === undefined &&
              sandboxRelayfilePaths === undefined
            ) {
              checkoutRepository = true;
              mountSandboxRelayfile = false;
            }
            if (
              checkoutRepository &&
              options.sandboxRelayfile !== true &&
              sandboxRelayfilePaths === undefined
            ) {
              mountSandboxRelayfile = false;
            }
            if (checkoutRepository && !sandboxRepository) {
              throw new Error('--checkout requires a GitHub checkout with a clean, pushed commit.');
            }
            if (checkoutRepository && sandboxRepository) {
              workerCwd = sandboxRepository.workerCwd;
            } else if (sandboxRepository) {
              // Relative/local --cwd values were consumed by repository
              // inference and must be remapped beneath the remote live source
              // root after Cloud returns its provider-specific mount path.
              workerCwd =
                requestedCwd && /^\/(?:srv\/agent-workforce|workspace)(?:\/|$)/.test(requestedCwd)
                  ? requestedCwd
                  : undefined;
            }
          }
          const localCwdIsHostPath =
            requestedCwd !== undefined && !/^\/(?:srv\/agent-workforce|workspace)(?:\/|$)/.test(requestedCwd);
          const localRequestedCwd =
            sandboxRepository && localCwdIsHostPath
              ? path.resolve(process.cwd(), requestedCwd as string)
              : undefined;
          // With --checkout, `--cwd` selects both the local checkout subdirectory
          // and its Relay project namespace. Resolve an intentional nested pin
          // before mapping that path to the static remote checkout; only
          // placement-safe Git identity crosses the Cloud boundary.
          const workspaceProjectRoot = hasExplicitProjectOverride
            ? coreProjectRoot
            : localRequestedCwd
              ? deps.findProjectRoot(localRequestedCwd)
              : sandboxRepository && pathContains(sandboxRepository.projectRoot, coreProjectRoot)
                ? coreProjectRoot
                : (sandboxRepository?.projectRoot ?? coreProjectRoot);
          const sandboxClientOptions = {
            ...clientOptions,
            projectRoot: workspaceProjectRoot,
          };
          relaycastClientOptions = sandboxClientOptions;
          // Cloud must be the first network authority for a sandbox invocation.
          // A canonical Relaycast info call would both leak the workspace key and
          // make it impossible to prove that Cloud's isolated target is the one
          // subsequently used for registration and dispatch.
          const workspaceSelection = deps.resolveWorkspaceSelection({
            ...sandboxClientOptions,
          });
          legacyWorkspaceClientOptions = {
            ...sandboxClientOptions,
            ...(sandboxProvider === 'agent37' ? {} : { ignorePersistedRelaycastTarget: true }),
          };
          let relayWorkspaceId = explicitWorkspaceId ?? workspaceSelection?.workspaceId?.trim();
          // Older/rebound project pins contain only the canonical key. Resolve
          // that exact selection with Cloud using a POST body, never a key URL
          // or an ambient active workspace. Successful target persistence below
          // records the identity for the next invocation.
          if (
            !relayWorkspaceId &&
            workspaceSelection?.key &&
            (sandboxProvider === undefined || sandboxProvider === 'agent37')
          ) {
            const resolved = await deps.resolveWorkspaceByKey(workspaceSelection.key);
            relayWorkspaceId = resolved.cloudWorkspaceId;
          }
          // Legacy providers remain backward compatible: they may resolve the
          // workspace from canonical Relaycast. Agent37 may not, because even a
          // read there mutates rate-limit/presence accounting on the shared
          // service and defeats the zero-shared-traffic canary proof.
          if (!relayWorkspaceId && sandboxProvider === undefined) {
            throw new Error(
              'Sandbox provisioning without --sandbox-provider requires a persisted Relay workspace identity; run `relay workspace rebind <name>` or pass --workspace-id.'
            );
          }
          if (!relayWorkspaceId && sandboxProvider !== undefined && sandboxProvider !== 'agent37') {
            workspaceRelayTransport = resolveWorkspaceTransport(legacyWorkspaceClientOptions);
            workspaceRelay = deps.sdk.createWorkspaceRelay(legacyWorkspaceClientOptions);
            const workspaceInfo = await workspaceRelay.workspace.info();
            relayWorkspaceId = workspaceInfo.id?.trim();
          }
          if (!relayWorkspaceId) {
            throw new Error(
              sandboxProvider === 'agent37'
                ? 'Agent37 sandbox provisioning requires a persisted Relay workspace identity; run `relay workspace rebind <name>` or pass --workspace-id.'
                : 'The current Relay workspace did not report an ID for Cloud provisioning.'
            );
          }
          if (
            explicitWorkspaceId !== undefined &&
            workspaceSelection?.workspaceId !== undefined &&
            explicitWorkspaceId !== workspaceSelection.workspaceId.trim()
          ) {
            throw new Error('--workspace-id does not match the captured workspace identity.');
          }
          const inferredRelayfileRoots =
            !checkoutRepository && mountSandboxRelayfile && sandboxRepository
              ? liveRelayfileRepositoryRoots(sandboxRepository.repository)
              : undefined;
          // --sandbox-relayfile-path is the complete subtree list: an explicit
          // selection replaces the inferred repository/skills roots instead of
          // unioning with them, so a scoped spawn from inside a large checkout
          // is not forced to mount the whole repository.
          sandboxMountPaths =
            sandboxRelayfilePaths === undefined
              ? inferredRelayfileRoots
                ? liveRelayfileMountPaths(inferredRelayfileRoots)
                : undefined
              : scopedSandboxRelayfilePaths(sandboxRelayfilePaths, inferredRelayfileRoots?.contentRoot);
          const mountsInferredRepository =
            inferredRelayfileRoots !== undefined &&
            (sandboxMountPaths?.includes(`${inferredRelayfileRoots.contentRoot}/**`) ?? false);
          // A local --cwd is only meaningful when it maps into a mounted
          // repository. With an explicit scoped list it must be rejected whether
          // the repository was resolved-but-excluded or never resolved at all —
          // otherwise the host path leaks through verbatim as worker_cwd.
          if (
            localCwdIsHostPath &&
            sandboxRelayfilePaths !== undefined &&
            !checkoutRepository &&
            !mountsInferredRepository
          ) {
            throw new Error(
              inferredRelayfileRoots !== undefined
                ? `--cwd ${JSON.stringify(requestedCwd)} resolves inside the inferred repository, but --sandbox-relayfile-path does not mount it; include ${inferredRelayfileRoots.contentRoot}/** or omit --cwd.`
                : `--cwd ${JSON.stringify(requestedCwd)} is a local path and no repository is mounted; use an absolute sandbox path or omit --cwd.`
            );
          }
          if (sandboxRepository && mountsInferredRepository) {
            if (repositoryIdentityOnly) {
              // The scoped mount does include the inferred repository, so the
              // exact pushed HEAD is required after all — re-resolve strictly.
              const strictSelection = deps.resolveSandboxRepository(repositoryRootHint, requestedCwd);
              if (!strictSelection) {
                throw new Error(
                  'The inferred repository is no longer resolvable; run from its checkout or remove its contents/** path from --sandbox-relayfile-path.'
                );
              }
              if (strictSelection.repository !== sandboxRepository.repository) {
                throw new Error(
                  'The repository identity changed between mount planning and materialization; retry the spawn.'
                );
              }
              sandboxRepository = strictSelection;
            }
            liveRepository = await deps.materializeCloudRelayfileRepository({
              workspaceId: relayWorkspaceId,
              repository: sandboxRepository.repository,
              revision: sandboxRepository.revision,
            });
          }
          const sandboxId =
            sandboxIdOption ?? (sandboxName === undefined ? `sbx_${randomUUID()}` : undefined);
          const deterministicSandboxName =
            sandboxId === undefined ? undefined : `fleet-sandbox-${sandboxId.slice('sbx_'.length)}`;
          if (
            sandboxIdOption !== undefined &&
            sandboxName !== undefined &&
            sandboxName !== deterministicSandboxName
          ) {
            throw new Error(
              `--sandbox-name must be '${deterministicSandboxName}' when --sandbox-id is supplied; custom names cannot preserve the one-to-one sandbox identity.`
            );
          }
          const effectiveSandboxName = deterministicSandboxName ?? sandboxName;
          // The unpinned/Agent37 path deliberately carries the measured heavy
          // 8 CPU / 16 GiB / 20 GiB profile. Daytona and E2B cannot satisfy that
          // shape, so an explicit legacy-provider selection must request the
          // provider-neutral durable profile instead of becoming unroutable by
          // construction.
          const workloadProfile =
            sandboxProvider === undefined || sandboxProvider === 'agent37'
              ? 'long-running-agent'
              : 'standard-long-running-agent';
          const useAsyncPreparation =
            sandboxId !== undefined && (sandboxProvider === undefined || sandboxProvider === 'agent37');
          if (useAsyncPreparation && sandboxIdOption === undefined) {
            // The generated identity is not persisted. Print it before Cloud work
            // starts so an interrupted run can be resumed instead of duplicated.
            deps.warn(
              `Cloud sandbox identity: ${sandboxId}. If this command is interrupted, re-run it with --sandbox-id ${sandboxId} to resume the same sandbox instead of creating another.`
            );
          }
          try {
            const ensureInput: EnsureCloudFleetSandboxInput = {
              workspaceId: relayWorkspaceId,
              requiredCapability: `spawn:${cli}`,
              ...(useAsyncPreparation ? { preparationMode: 'async-v1' as const } : {}),
              maxAgents: 1,
              mountRelayfile: mountSandboxRelayfile,
              ...(sandboxMountPaths === undefined ? {} : { relayfilePaths: sandboxMountPaths }),
              ...(sandboxId === undefined ? {} : { sandboxId }),
              forceProvision: true,
              ...(sandboxProvider === undefined ? {} : { providerId: sandboxProvider }),
              workloadProfile,
              waitTimeoutMs: 90_000,
              ...(effectiveSandboxName === undefined ? {} : { name: effectiveSandboxName }),
              ...(checkoutRepository && sandboxRepository ? { repos: [sandboxRepository.repository] } : {}),
              ...(checkoutRepository && sandboxRepository
                ? { repoRevisions: { [sandboxRepository.repository]: sandboxRepository.revision } }
                : {}),
            };
            sandbox = useAsyncPreparation
              ? await deps.ensureCloudFleetSandbox(ensureInput, {
                  onPreparationProgress: (progress) => {
                    deps.warn(
                      `Cloud sandbox preparation: ${progress.phase} (${progress.state}, generation ${progress.generation}).`
                    );
                  },
                })
              : await deps.ensureCloudFleetSandbox(ensureInput);
            assertSandboxRepositoryRevision(sandbox, checkoutRepository ? sandboxRepository : undefined);
          } catch (error) {
            if (error instanceof CloudFleetSandboxProvisionError && error.sandboxAbsent) {
              // Cloud's terminal record for this exact identity already proves the
              // provider sandbox is gone; a delete here would only race its reaper.
              deps.warn(
                `${error.message} Cloud confirmed sandbox '${
                  error.sandboxId ?? sandboxId ?? 'the requested sandbox'
                }' is not running; no sandbox was left running.`
              );
            } else if (
              shouldCleanupSandbox &&
              error instanceof CloudFleetSandboxProvisionError &&
              error.confirmedProvisioned &&
              error.cloudWorkspaceId &&
              error.sandboxId
            ) {
              await deps
                .deleteCloudFleetSandbox({
                  cloudWorkspaceId: error.cloudWorkspaceId,
                  sandboxId: error.sandboxId,
                  ...(error.providerId === undefined ? {} : { providerId: error.providerId }),
                })
                .catch((cleanupError) => {
                  deps.warn(
                    `Provisioning failed after Cloud confirmed sandbox '${error.sandboxId}', and automatic cleanup failed: ${describeError(
                      cleanupError
                    )}`
                  );
                });
            } else if (error instanceof CloudFleetSandboxProvisionError && error.noSandboxCreated) {
              deps.warn(error.message);
            } else if (error instanceof CloudFleetSandboxProvisionError && error.outcomeUnknown) {
              deps.warn(
                `Cloud did not return a complete provisioning response. The outcome is unknown; check Cloud Fleet for node '${
                  error.nodeName ?? effectiveSandboxName ?? 'the requested sandbox'
                }'${
                  sandboxId === undefined ? '' : ` before retrying with --sandbox-id '${sandboxId}'`
                } so a sandbox is not left running.`
              );
            } else if (
              shouldCleanupSandbox &&
              error instanceof CloudFleetSandboxProvisionError &&
              error.cloudWorkspaceId &&
              error.sandboxId
            ) {
              await deps
                .deleteCloudFleetSandbox({
                  cloudWorkspaceId: error.cloudWorkspaceId,
                  sandboxId: error.sandboxId,
                  ...(error.providerId === undefined ? {} : { providerId: error.providerId }),
                })
                .catch((cleanupError) => {
                  deps.warn(
                    `Provisioning failed after Cloud created sandbox '${error.sandboxId}', and automatic cleanup failed: ${describeError(
                      cleanupError
                    )}`
                  );
                });
            }
            if (shouldCleanupSandbox && sandbox && sandbox.outcome !== 'reused') {
              await deps
                .deleteCloudFleetSandbox({
                  cloudWorkspaceId: sandbox.cloudWorkspaceId,
                  sandboxId: sandbox.sandboxId,
                  ...(sandbox.providerId === undefined ? {} : { providerId: sandbox.providerId }),
                })
                .catch((cleanupError) => {
                  deps.warn(
                    `Sandbox repository verification failed and cleanup also failed: ${describeError(
                      cleanupError
                    )}`
                  );
                });
            }
            throw error;
          }
          if (sandbox.outcome !== 'provisioning_timeout' && sandbox.relaycastTarget) {
            // When Cloud returns a closed, server-owned target, apply it for any
            // provider and outcome before registration, spawn, or launcher release.
            // Rebuild both credentials and origin before any registration, spawn,
            // or launcher release, then prove the authenticated client sees the
            // exact workspace Cloud returned.
            try {
              const target = sandbox.relaycastTarget;
              const returnedRelayWorkspaceId =
                'relayWorkspaceId' in sandbox ? sandbox.relayWorkspaceId?.trim() : undefined;
              if (
                (returnedRelayWorkspaceId !== undefined &&
                  target.workspaceId.trim() !== returnedRelayWorkspaceId) ||
                (sandbox.outcome === 'provisioned' && !returnedRelayWorkspaceId)
              ) {
                throw new Error('Cloud returned a Relaycast target for a different workspace.');
              }
              relaycastClientOptions = {
                ...relaycastClientOptions,
                workspaceKey: target.relaycastApiKey,
                baseUrl: target.baseUrl,
              };
              workspaceRelayTransport = resolveWorkspaceTransport(relaycastClientOptions);
              workspaceRelay = deps.sdk.createWorkspaceRelay(relaycastClientOptions);
              const postEnsureWorkspace = await workspaceRelay.workspace.info();
              const postEnsureWorkspaceId = postEnsureWorkspace.id?.trim();
              if (
                !postEnsureWorkspaceId ||
                (sandbox.outcome === 'provisioned' && postEnsureWorkspaceId !== returnedRelayWorkspaceId) ||
                postEnsureWorkspaceId !== target.workspaceId.trim()
              ) {
                throw new Error(
                  'Cloud returned a Relaycast workspace that could not be verified on the selected gateway.'
                );
              }
              const persistedTarget = sandbox.relaycastCloudApiUrl
                ? deps.persistWorkspaceRelaycastTarget(
                    workspaceSelection,
                    target,
                    sandbox.relaycastCloudApiUrl
                  )
                : deps.persistWorkspaceRelaycastTarget(workspaceSelection, target);
              if (!persistedTarget) {
                if (
                  target.route === 'canonical' &&
                  target.baseUrl === DEV_RELAYCAST_ORIGIN &&
                  sandbox.relaycastCloudApiUrl !== DEV_CLOUD_API_URL
                ) {
                  throw new Error(
                    `Cloud returned the DEV canonical Relaycast target, but relaycastCloudApiUrl was not exactly ${DEV_CLOUD_API_URL}; refusing to persist an untrusted route.`
                  );
                }
                throw new Error(
                  'Cloud returned a Relaycast target, but no durable project session is available for follow-up attach.'
                );
              }
            } catch (error) {
              if (shouldCleanupSandbox && sandbox.outcome === 'provisioned') {
                await deps
                  .deleteCloudFleetSandbox({
                    cloudWorkspaceId: sandbox.cloudWorkspaceId,
                    sandboxId: sandbox.sandboxId,
                    ...(sandbox.providerId === undefined ? {} : { providerId: sandbox.providerId }),
                  })
                  .catch((cleanupError) => {
                    deps.warn(
                      `Relaycast workspace verification failed and sandbox cleanup also failed: ${describeError(
                        cleanupError
                      )}`
                    );
                  });
              }
              throw error;
            }
          } else if (sandbox.outcome !== 'provisioning_timeout') {
            // Older non-Agent37 Cloud responses can omit a target. In that
            // compatibility case, keep every subsequent client on the canonical
            // workspace selection; a stale persisted Agent37 target must not
            // leak into registration, dispatch, or launcher release.
            relaycastClientOptions = legacyWorkspaceClientOptions;
          }
          if (sandbox.outcome === 'provisioning_timeout') {
            if (shouldCleanupSandbox) {
              await deps
                .deleteCloudFleetSandbox({
                  cloudWorkspaceId: sandbox.cloudWorkspaceId,
                  sandboxId: sandbox.sandboxId,
                  ...(sandbox.providerId === undefined ? {} : { providerId: sandbox.providerId }),
                })
                .catch((error) => {
                  deps.warn(
                    `The timed-out sandbox could not be cleaned up automatically: ${describeError(error)}`
                  );
                });
            }
            throw new Error(
              `Sandbox node '${sandbox.nodeName}' did not become ready within ${sandbox.waitedMs}ms.`
            );
          }
          if (
            mountSandboxRelayfile &&
            (sandbox.outcome !== 'provisioned' || sandbox.relayfileMounted !== true)
          ) {
            if (shouldCleanupSandbox && sandbox.outcome === 'provisioned') {
              await deps
                .deleteCloudFleetSandbox({
                  cloudWorkspaceId: sandbox.cloudWorkspaceId,
                  sandboxId: sandbox.sandboxId,
                  ...(sandbox.providerId === undefined ? {} : { providerId: sandbox.providerId }),
                })
                .catch((error) => {
                  deps.warn(
                    `The unmounted sandbox could not be cleaned up automatically and may still be running: ${describeError(
                      error
                    )}`
                  );
                });
            }
            throw new Error('Cloud returned a sandbox node without the required Relayfile mount.');
          }
          targetNode = sandbox.nodeName;
          if (
            liveRepository &&
            sandboxRepository &&
            !workerCwd &&
            sandbox.outcome === 'provisioned' &&
            sandbox.relayfileMounted
          ) {
            workerCwd = liveRelayfileWorkerCwd(
              sandbox.relayfileMountPath ?? '/workspace',
              liveRepository,
              sandboxRepository.repositoryRelativeCwd
            );
          }
          if (!workerCwd && sandbox.outcome === 'provisioned' && sandbox.relayfileMounted) {
            workerCwd = sandbox.relayfileMountPath ?? '/workspace';
          }
        }

        if (targetNode) {
          let launcherName: string | undefined;
          try {
            // Agent tokens are scoped to a Relaycast deployment. Never replay a
            // canonical token after Cloud has selected the isolated shard; mint
            // a temporary launcher on the validated target instead.
            // A sandbox dispatch always mints a launcher on the transport Cloud
            // selected (or the canonical compatibility transport when an older
            // non-Agent37 response omitted the target). Ambient agent tokens do
            // not carry enough provenance to prove they belong to that transport.
            let agentToken = sandbox ? undefined : resolveAgentToken(clientOptions);
            if (!agentToken) {
              if (!workspaceRelay) {
                const launcherOptions = sandbox?.relaycastTarget
                  ? relaycastClientOptions
                  : legacyWorkspaceClientOptions;
                workspaceRelayTransport = resolveWorkspaceTransport(launcherOptions);
                workspaceRelay = deps.sdk.createWorkspaceRelay(launcherOptions);
              }
              const pendingLauncherName = `fleet-spawn-launcher-${randomUUID().slice(0, 8)}`;
              const launcher = await workspaceRelay.workspace.register(
                {
                  name: pendingLauncherName,
                  metadata: { purpose: 'fleet-spawn-launcher' },
                },
                { strict: true }
              );
              launcherName = pendingLauncherName;
              agentToken = launcher.token;
              if (!agentToken) {
                throw new Error('The temporary fleet spawn launcher did not receive an agent token.');
              }
            }

            // A sandbox launcher token is already scoped to the exact workspace
            // and Relaycast deployment selected by Cloud. Keep the workspace key
            // only on `workspaceRelay`, where it mints and releases that token;
            // passing both authorities to the agent client is rejected by the
            // SDK and would prevent every sandbox placement from dispatching.
            const relay = deps.sdk.createAgentRelay(
              launcherName
                ? {
                    token: agentToken,
                    baseUrl: workspaceRelayTransport?.baseUrl,
                    baseUrlSource: 'minted' as const,
                  }
                : { ...relaycastClientOptions, token: agentToken }
            );
            // Placement alone only proves the node accepted the dispatch. A node
            // running an obsolete broker advertises `spawn:<cli>` capacity, acks
            // the invocation and launches nothing, which is indistinguishable from
            // success here — so wait for the node to confirm unless asked not to.
            const confirm = options.confirm !== false;
            const liveSandboxContext =
              sandbox?.outcome === 'provisioned' && liveRepository && sandboxRepository
                ? [
                    `Agent Relay sandbox context: ${liveRepository.repository} is mounted as a live Relayfile working tree at ${liveRelayfileWorkerCwd(
                      sandbox.relayfileMountPath ?? '/workspace',
                      liveRepository,
                      ''
                    )}. Its exact source revision is ${liveRepository.revision}.`,
                    ...(sandboxMountPaths?.includes(`${path.posix.dirname(liveRepository.sentinelPath)}/**`)
                      ? [
                          `The same attestation is recorded at ${mountedRelayfilePath(
                            sandbox.relayfileMountPath ?? '/workspace',
                            liveRepository.sentinelPath
                          )}.`,
                        ]
                      : []),
                    ...(sandboxMountPaths?.includes('/.skills/**')
                      ? [
                          `Workspace skills are under ${mountedRelayfilePath(
                            sandbox.relayfileMountPath ?? '/workspace',
                            '/.skills'
                          )}.`,
                        ]
                      : []),
                    'The Relayfile daemon synchronizes this tree; it intentionally has no .git directory.',
                  ].join(' ')
                : undefined;
            const spawnTask =
              sandbox &&
              checkoutRepository &&
              sandboxRepository &&
              mountSandboxRelayfile &&
              sandbox.outcome === 'provisioned'
                ? `${task}\n\nAgent Relay sandbox context: Relayfile records are available at ${sandbox.relayfileMountPath ?? '/workspace'}. The source checkout is separate; use ${workerCwd ?? 'the worker checkout'} for repository files and the mount for Relayfile records.`
                : liveSandboxContext
                  ? `${task}\n\n${liveSandboxContext}`
                  : task;
            // The sandbox context is appended after readTaskInput accepted the
            // task, so the composed task is what the worker must receive.
            validateTaskSize(spawnTask);
            let invocation;
            try {
              invocation = await relay.messaging.placement.spawn({
                capability: `spawn:${cli}`,
                node: targetNode,
                failFast: true,
                confirm,
                ...(confirm ? { confirmTimeoutMs: confirmTimeoutMs } : {}),
                input: {
                  name,
                  cli,
                  task: spawnTask,
                  ...(channel ? { channels: [channel] } : {}),
                  ...(model ? { model } : {}),
                  ...(workerCwd ? { worker_cwd: workerCwd } : {}),
                  ...registrationMetadata,
                  ...(sessionRef ? { session_ref: sessionRef } : {}),
                },
              });
            } catch (error) {
              if (!(error instanceof RelayPlacementError)) throw error;
              if (error.code === 'spawn_failed' && classifySpawnFailure(error.message))
                throw nameTakenSpawnError(name, error);
              if (error.code !== 'spawn_unconfirmed') throw error;
              const liveness = await probeSpawnLiveness({
                name,
                targetNode,
                ...(error.invocationId
                  ? {
                      getInvocation: () =>
                        relay.messaging.commands.getInvocation('spawn', error.invocationId!),
                    }
                  : {}),
                createClient: () => {
                  const workspace = deps.sdk.createWorkspaceRelay(relaycastClientOptions);
                  return { nodes: workspace.nodes, agents: workspace.agents };
                },
              });
              if (liveness.evidence === 'invocation_terminal') {
                try {
                  invocation = terminalSpawnOutcome(liveness.invocation!, error, confirm);
                } catch (terminalError) {
                  if (
                    terminalError instanceof RelayPlacementError &&
                    classifySpawnFailure(terminalError.message)
                  )
                    throw nameTakenSpawnError(name, terminalError);
                  throw terminalError;
                }
              } else {
                throw pendingSpawnError(name, error, liveness, error.message);
              }
            }
            const printableSandbox =
              (sandbox?.outcome === 'provisioned' || sandbox?.outcome === 'reused') && sandbox.relaycastTarget
                ? {
                    ...sandbox,
                    relaycastTarget: {
                      route: sandbox.relaycastTarget.route,
                      baseUrl: sandbox.relaycastTarget.baseUrl,
                      workspaceId: sandbox.relaycastTarget.workspaceId,
                    },
                  }
                : sandbox;
            printJson(deps.sdk, {
              ...(sandbox ? { sandbox: printableSandbox } : {}),
              invocation: spawnInvocationWithMergedPlacement(
                invocation as unknown as Record<string, unknown>
              ),
            });
          } catch (error) {
            if (shouldCleanupSandbox && sandbox?.outcome === 'provisioned' && !mayStillBeRunning(error)) {
              await deps
                .deleteCloudFleetSandbox({
                  cloudWorkspaceId: sandbox.cloudWorkspaceId,
                  sandboxId: sandbox.sandboxId,
                  ...(sandbox.providerId === undefined ? {} : { providerId: sandbox.providerId }),
                })
                .catch((cleanupError) => {
                  deps.warn(
                    `Spawn failed and the sandbox could not be cleaned up automatically: ${describeError(
                      cleanupError
                    )}`
                  );
                });
            }
            throw error;
          } finally {
            if (launcherName && workspaceRelay) {
              await workspaceRelay.workspace
                .release({
                  name: launcherName,
                  reason: 'Temporary fleet spawn launcher completed',
                  deleteAgent: true,
                })
                .catch((error) => {
                  deps.warn(`Temporary launcher cleanup failed: ${describeError(error)}`);
                });
            }
          }
          return;
        }

        if (sessionRef) {
          throw new Error('--session-ref requires --node or --target-node.');
        }
        const persona = optionalText(options.persona, 'Persona');
        if (!automaticPlacement) {
          throw new Error(LOCAL_SPAWN_REMOVED_MESSAGE);
        }
        const workspace = deps.createFleetWorkspaceClient(clientOptions);
        const invocation = await workspace.agents.spawn({
          name,
          cli,
          task,
          ...(channel ? { channel } : {}),
          ...(persona ? { persona } : {}),
          ...(model || workerCwd || Object.keys(registrationMetadata).length > 0
            ? {
                metadata: {
                  ...(model ? { model } : {}),
                  ...(workerCwd ? { worker_cwd: workerCwd } : {}),
                  ...registrationMetadata,
                },
              }
            : {}),
        });
        throwForTerminalSpawnFailure(invocation, name);
        printJson(deps.sdk, { invocation: spawnInvocationWithPlacement(invocation) });
      },
      options
    );
  });

  addSdkOptions(
    group
      .command('release')
      .description('Release a spawned fleet agent')
      .argument('<name>', 'Worker agent name')
      .option('--reason <reason>', 'Release reason')
      .option('--delete-agent', 'Permanently delete the agent after release so its name can be reused')
      .option('--wait', 'With --delete-agent, wait for registration clearance', false)
      .option('--no-wait', 'Return after release is accepted')
      .option('--wait-timeout <ms>', 'Registration clearance timeout', '30000')
      .option(
        '--unsubscribe-bindings',
        'Retire provider bindings owned by this identity (implied by --delete-agent)'
      )
  ).action(async (name: string, options: Record<string, unknown>) => {
    await runSdk(deps.sdk, async () => {
      const selection = safeResolveFleetSelection(options);
      warnIfInferredWorkspaceSession(selection, deps.warn);
      const workerName = requiredText(name, 'Worker name');
      const deleteAgent = options.deleteAgent === true;
      const waitTimeoutMs =
        deleteAgent && options.wait === true ? parseRemovalWaitTimeout(options.waitTimeout) : undefined;
      const sdkOpts = sdkOptionsFromOpts(options);
      // One transport for both cleanup and release, so cleanup can never
      // retire bindings in a different workspace than the one released from.
      const transport = resolveWorkspaceTransport(sdkOpts);
      const cleanupOpts: Record<string, unknown> = {
        ...options,
        workspaceKey: transport.workspaceKey,
        ...(transport.baseUrl ? { baseUrl: transport.baseUrl } : {}),
      };
      const workspace = deps.createFleetWorkspaceClient(sdkOpts);
      const reason = attributableReleaseReason(
        optionalText(options.reason, 'Reason'),
        process.env.RELAY_AGENT_NAME ?? 'agent-relay fleet CLI',
        'fleet agent released'
      );
      // Stop first so a failed release cannot drop bindings. Keep the roster
      // row until retirement succeeds; --owned-by cannot resolve a deleted
      // identity.
      const released = await withStoreAuthHint(selection, () =>
        workspace.agents.release({
          name: workerName,
          reason,
          deleteAgent: false,
        })
      );
      if (options.unsubscribeBindings === true || deleteAgent) {
        try {
          // Helper progress (`Retired ...`, `Unsubscribed ...`) must not land
          // on stdout: `fleet release` prints one JSON document there.
          await deps.retireOwnedBindings(workerName, cleanupOpts, {
            log: deps.warn,
            error: deps.error,
          });
        } catch (error) {
          const message = describeError(error);
          if (deleteAgent) {
            throw new Error(
              `Refusing to delete @${workerName}: could not retire provider bindings (${message}). Identity kept so \`agent-relay integration unsubscribe <provider> --owned-by @${workerName}\` can retry.`
            );
          }
          deps.sdk.error(`Warning: could not retire provider bindings for @${workerName}: ${message}`);
        }
      }
      if (deleteAgent) {
        const deleted = await withStoreAuthHint(selection, () =>
          workspace.agents.release({
            name: workerName,
            reason,
            deleteAgent: true,
          })
        );
        if (waitTimeoutMs !== undefined) {
          // Construct/read on the same selected transport; unavailable credentials are uncertainty.
          const removal = await waitForAgentRemoval({
            name: workerName,
            getAgent: (name) => deps.sdk.createWorkspaceRelay(transport).agents.get(name),
            listAgents: () => deps.sdk.createWorkspaceRelay(transport).agents.list(),
            timeoutMs: waitTimeoutMs,
          });
          printJson(deps.sdk, { ...deleted, removal });
          if (!removal.cleared && removal.observedPresent) throw new AgentRemovalPendingError(workerName);
          if (!removal.cleared)
            deps.warn(
              `Removal was initiated asynchronously; could not verify clearance: ${removal.readError}`
            );
          return;
        }
        printJson(deps.sdk, deleted);
        return;
      }
      printJson(deps.sdk, released);
    });
  });

  for (const command of ['config', 'enable', 'disable', 'inherit']) {
    addSdkOptions(
      group
        .command(command, { hidden: true })
        .description('Deprecated: fleet nodes need no per-workspace enablement')
    ).action(() => {
      deps.error(FLEET_NODES_ALWAYS_ON_MESSAGE);
      if (command === 'disable') deps.error('Fleet nodes have not been disabled.');
      if (command === 'config') {
        printJson(deps.sdk, {
          command: 'fleet config',
          status: 'deprecated',
          effect: 'none',
          message: FLEET_NODES_ALWAYS_ON_MESSAGE,
        });
      }
    });
  }
}

function parseFleetCli(value: string): string {
  const cli = value.trim().toLowerCase();
  if (!FLEET_CLIS.has(cli)) {
    throw new InvalidArgumentError(
      `unsupported CLI "${value}"; expected one of: ${[...FLEET_CLIS].join(', ')}`
    );
  }
  return cli;
}

function requiredText(value: unknown, label: string): string {
  const text = typeof value === 'string' ? value.trim() : '';
  if (!text) {
    throw new Error(`${label} is required.`);
  }
  return text;
}

function optionalText(value: unknown, label: string): string | undefined {
  if (value === undefined) return undefined;
  return requiredText(value, label);
}

function optionalTextList(value: unknown, label: string): string[] | undefined {
  if (value === undefined) return undefined;
  if (!Array.isArray(value) || value.length === 0) {
    throw new Error(`${label} is required.`);
  }
  const normalized = value.map((entry) => requiredText(entry, label));
  return [...new Set(normalized)];
}

/**
 * Warn (on stderr, so it never pollutes the JSON on stdout) when the workspace
 * key was inferred from the project's persisted session rather than named
 * explicitly. Surfacing the source lets the operator override with
 * `--workspace-key`/`--wk` or `RELAY_WORKSPACE_KEY` for a one-off query.
 * Resolution errors are swallowed: the SDK call below reports the real failure.
 */
type ResolvedWorkspaceSelection = NonNullable<ReturnType<typeof resolveWorkspaceSelection>>;

function safeResolveFleetSelection(options: Record<string, unknown>): ResolvedWorkspaceSelection | undefined {
  try {
    return resolveWorkspaceSelection(sdkOptionsFromOpts(options));
  } catch {
    return undefined;
  }
}

function isUnauthorizedApiKeyError(error: unknown, visited: WeakSet<object> = new WeakSet()): boolean {
  if (error instanceof RelayPlacementError || error instanceof FleetSpawnError) {
    return false;
  }
  if (!error || typeof error !== 'object') {
    return (
      typeof error === 'string' &&
      /^(?:invalid api key|unauthorized)\b|\b(?:status|http)\s*401\b|\b401\s+unauthorized\b/i.test(
        error.trim()
      )
    );
  }
  if (visited.has(error)) return false;
  visited.add(error);
  const candidate = error as {
    statusCode?: unknown;
    status?: unknown;
    code?: unknown;
    message?: unknown;
    cause?: unknown;
  };
  if (candidate.statusCode === 401 || candidate.status === 401) return true;
  if (
    typeof candidate.code === 'string' &&
    /^(?:unauthorized|invalid_api_key)$/i.test(candidate.code.trim())
  ) {
    return true;
  }
  if (
    typeof candidate.message === 'string' &&
    /^(?:invalid api key|unauthorized)\b|\b(?:status|http)\s*401\b|\b401\s+unauthorized\b/i.test(
      candidate.message.trim()
    )
  ) {
    return true;
  }
  return candidate.cause ? isUnauthorizedApiKeyError(candidate.cause, visited) : false;
}

function rethrowWithStoreAuthHint(selection: ResolvedWorkspaceSelection | undefined, error: unknown): never {
  if (selection?.source === 'store' && isUnauthorizedApiKeyError(error)) {
    const activeName = selection.workspaceName ?? 'active';
    throw new Error(
      `Key for active workspace "${activeName}" was rejected (${describeError(error)}); ` +
        'pass --workspace-key/--wk or run `agent-relay workspace switch <name>`.'
    );
  }
  throw error;
}

/**
 * Warn (on stderr, so it never pollutes the JSON on stdout) when the workspace
 * key was inferred from the project's persisted session or the machine-global
 * active workspace rather than named explicitly. Surfacing the source lets the
 * operator override with `--workspace-key`/`--wk` or `RELAY_WORKSPACE_KEY` for
 * a one-off query.
 */
function warnIfInferredWorkspaceSession(
  selection: ResolvedWorkspaceSelection | undefined,
  warn: (...args: unknown[]) => void
): void {
  if (!selection) return;
  if (selection.source === 'project') {
    warn(
      'Note: using the workspace session pinned to this project. ' +
        'Pass --workspace-key/--wk or set RELAY_WORKSPACE_KEY to override for this command.'
    );
  } else if (selection.source === 'store') {
    const workspaceLabel = selection.workspaceName ? ` "${selection.workspaceName}"` : '';
    warn(
      `Note: using the machine-global active workspace${workspaceLabel}. ` +
        'Pass --workspace-key/--wk or set RELAY_WORKSPACE_KEY to override for this command.'
    );
  }
}

/**
 * Fan-out for `fleet agent list`. Reads `nodes.list()` for the roster of
 * reachable fleet nodes and `agents.list()` for the workspace agent registry.
 * Live names arrive in the node heartbeat capabilities returned by the same
 * `nodes.list()` call. A node is never dropped from the output.
 *
 * The pure join lives in {@link ./fleet-agent.ts} so it can be tested against
 * fixtures without wiring up the SDK.
 */
async function runFleetAgentList(
  deps: FleetCommandDependencies,
  options: Record<string, unknown>
): Promise<void> {
  await runFleetSdk(deps, options, async (selection) => {
    const clientOptions = sdkOptionsFromOpts(options);
    const relay = deps.sdk.createWorkspaceRelay(clientOptions);
    const requestedNodeName = typeof options.node === 'string' && options.node ? options.node : undefined;

    // Enumerate fleet nodes exactly the way `fleet nodes` does. `nodes.list()`
    // failure is fatal — nothing to reconcile against.
    const nodes = await relay.nodes.list({
      ...(requestedNodeName ? { name: requestedNodeName } : {}),
    });
    const includeAll = options.all === true;
    const visibleNodes = (includeAll ? nodes : nodes.filter(isAvailableFleetNode)).filter(
      (node) => !requestedNodeName || node.name === requestedNodeName
    );

    // The workspace roster is separately fetched; a failure here is degraded
    // rather than fatal — the presence column just marks fewer rows as
    // roster-matched and warns.
    let roster: RosterAgent[] = [];
    // A targeted query must be a real filter, not a node row followed by
    // unrelated workspace sediment. It also avoids an unnecessary D1 roster
    // read on the path operators use to inspect one remote node.
    if (!requestedNodeName) {
      try {
        // Default to online-only. `--all` opens it up to the workspace's
        // full record set (>1600 today, most stale/offline) so a scripted diff
        // has the option, without making the default output unreadable. This
        // mirrors what `fleet nodes` does with node history.
        const relayAgents = await relay.agents.list(includeAll ? {} : { status: 'online' });
        roster = relayAgents.map((entry) => ({
          name: entry.name,
          ...(entry.status ? { status: entry.status } : {}),
          ...(entry.lastSeenAt ? { lastSeenAt: entry.lastSeenAt } : {}),
          ...(entry.metadata ? { metadata: entry.metadata } : {}),
        }));
      } catch (error) {
        const activeHint =
          selection?.source === 'store' && isUnauthorizedApiKeyError(error)
            ? ` (active workspace "${selection.workspaceName ?? 'active'}" key rejected; pass --workspace-key/--wk or run \`agent-relay workspace switch <name>\`)`
            : '';
        deps.warn(
          `roster unavailable (${describeError(error)})${activeHint}; ` +
            'PRESENCE column will not report roster membership.'
        );
      }
    } else {
      // A targeted `--node` listing intentionally skips the workspace roster
      // fetch, so the PRESENCE column cannot label roster membership on the
      // returned rows. Say so explicitly; a silent absence would look like a
      // confirmed negative result and let the same agent appear with
      // different PRESENCE values across `--node` and non-`--node` runs.
      deps.warn(
        'roster not queried for a targeted --node listing; PRESENCE reports node-local liveness only ' +
          'and does not prove absence from the workspace roster.'
      );
    }

    // Assemble per-node contributions. Nodes encode the live WorkerName set
    // in reserved heartbeat capabilities. This path is independent of agent
    // registration and adds no API call beyond nodes.list(): no workspace
    // roster and no node-binding read.
    const contributions: FleetNodeContribution[] = [];
    for (const node of visibleNodes) {
      const remote = readRemoteLiveAgents(node);
      if (remote.supported) {
        contributions.push({
          node,
          remoteAgents: remote.agents,
          ...(remote.warning ? { remoteWarning: remote.warning } : {}),
        });
      } else {
        contributions.push({
          node,
          remoteError: 'node heartbeat does not publish live agent names',
        });
      }
    }

    const now = new Date();
    const output = buildRows({ contributions, roster }, now);

    const heartbeatNodes = contributions.map(({ node }) => ({
      name: node.name,
      lastHeartbeatAt: node.lastHeartbeatAt ?? null,
      heartbeatAgeMs: heartbeatAgeMs(node, now.getTime()),
    }));
    if (
      heartbeatNodes.some(
        (node) => node.heartbeatAgeMs !== null && node.heartbeatAgeMs > MAX_LIVE_HEARTBEAT_AGE_MS
      )
    ) {
      deps.warn(
        'Some node heartbeats are older than 36 seconds. Listings are heartbeat snapshots and can differ within one heartbeat window.'
      );
    }
    if (options.pretty === true) {
      deps.log(formatPretty(output));
      return;
    }
    printJson(deps.sdk, {
      generatedAt: now.toISOString(),
      nodes: heartbeatNodes,
      perNode: output.perNode,
      unplacedRoster: output.unplacedRoster,
      errors: output.errors,
    });
  });
}
