import type { Command } from 'commander';

import {
  AgentRelay,
  RelayPlacementError,
  safeRelayErrorMessage,
  type AgentRelayAgent,
} from '@agent-relay/sdk';

import { AgentRemovalPendingError } from './agent-removal.js';
import { FleetSpawnError } from './spawn-liveness.js';
import { defaultExit } from './exit.js';
import { ManagedCliInstallError } from './managed-cli-install.js';
import { createAgentRelay, createWorkspaceRelay, type SdkClientOptions } from './sdk-client.js';
import { sanitizedSpawnReceipt } from './spawn-lifecycle.js';

type ExitFn = (code: number) => never;

/** Shared dependencies for the SDK-backed (Relaycast) command groups. */
export interface SdkCommandDeps {
  createAgentRelay: (options?: SdkClientOptions) => AgentRelayAgent;
  createWorkspaceRelay: (options?: SdkClientOptions) => AgentRelayAgent;
  createWorkspace: (name: string, baseUrl?: string) => Promise<AgentRelay>;
  log: (...args: unknown[]) => void;
  error: (...args: unknown[]) => void;
  exit: ExitFn;
}

export function withSdkDefaults(overrides: Partial<SdkCommandDeps> = {}): SdkCommandDeps {
  return {
    createAgentRelay,
    createWorkspaceRelay,
    createWorkspace: (name, baseUrl) => AgentRelay.createWorkspace({ name, baseUrl }),
    log: (...args: unknown[]) => console.log(...args),
    error: (...args: unknown[]) => console.error(...args),
    exit: defaultExit,
    ...overrides,
  };
}

/** Add the common workspace/token/base-url options to a command. */
export function addSdkOptions(command: Command): Command {
  return (
    command
      .option(
        '--workspace-key <key>',
        'Workspace key (defaults to RELAY_WORKSPACE_KEY or the active workspace)'
      )
      .option('--wk <key>', 'Alias for --workspace-key')
      .option('--token <token>', 'Agent token (defaults to RELAY_AGENT_TOKEN)')
      .option('--as <name>', 'Act as an agent whose token `agent register` saved')
      .option('--base-url <url>', 'Override the API base URL (defaults to RELAY_BASE_URL)')
      // Fold the `--wk` alias into `workspaceKey` before the action runs, so every
      // downstream reader (`sdkOptionsFromOpts`, integration's `explicitWorkspaceKey`,
      // etc.) sees a single canonical option regardless of which spelling was used.
      // An explicit `--workspace-key` always wins over `--wk`.
      .hook('preAction', (thisCommand) => {
        const opts = thisCommand.opts();
        if (typeof opts.wk === 'string' && opts.wk.trim() && !opts.workspaceKey) {
          thisCommand.setOptionValue('workspaceKey', opts.wk);
        }
      })
  );
}

export function sdkOptionsFromOpts(opts: Record<string, unknown>): SdkClientOptions {
  return {
    workspaceKey: opts.workspaceKey as string | undefined,
    token: opts.token as string | undefined,
    asAgent: opts.as as string | undefined,
    baseUrl: opts.baseUrl as string | undefined,
  };
}

export function printJson(deps: SdkCommandDeps, value: unknown): void {
  deps.log(JSON.stringify(value, null, 2));
}

/** Run an SDK command body, formatting errors consistently and exiting non-zero. */
export async function runSdk(deps: SdkCommandDeps, fn: () => Promise<void>): Promise<void> {
  try {
    await fn();
  } catch (err) {
    const raw = safeRelayErrorMessage(err);
    // A bare network failure most often means the server is not running.
    const message =
      !(err instanceof ManagedCliInstallError) &&
      /fetch failed|ECONNREFUSED|Network request failed/i.test(raw)
        ? `${raw}\nCould not reach the Relay server. For a server on this machine run \`relay init\`; otherwise check the URL and your network.`
        : raw;
    if (err instanceof RelayPlacementError || err instanceof FleetSpawnError) {
      const structured = {
        error: {
          code: err.code,
          state: err.state ?? 'unknown',
          ...(err.invocationId ? { invocationId: err.invocationId } : {}),
          ...(err.node ? { node: err.node } : {}),
          ...(err.dispatchState ? { dispatchState: err.dispatchState } : {}),
          ...(err.receipt ? { receipt: sanitizedSpawnReceipt(err.receipt) } : {}),
          ...(err instanceof FleetSpawnError && err.liveness ? { liveness: err.liveness } : {}),
          ...(err instanceof FleetSpawnError && err.diagnostic
            ? { diagnostic: safeRelayErrorMessage(new Error(err.diagnostic)) }
            : {}),
          message,
        },
      };
      deps.error(`${message}\n${JSON.stringify(structured)}`);
    } else {
      deps.error(message);
    }
    deps.exit(err instanceof FleetSpawnError || err instanceof AgentRemovalPendingError ? err.exitCode : 1);
  }
}
