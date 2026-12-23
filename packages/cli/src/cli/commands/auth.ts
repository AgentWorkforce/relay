/**
 * `relay auth lease`: a short-lived, scoped provider credential for the
 * calling session (relay#2536). It hands off to the Agent Relay core's
 * `agent-relay-node auth lease` with the same arguments and standard
 * streams, so the credential goes straight from the core to this process's
 * standard output and the CLI never holds or logs it.
 *
 *   eval "$(relay auth lease --provider gcp --scope prod:readonly)"
 *   relay auth lease --provider gcp --scope prod:write --approval-ref apv_…
 *   relay auth lease --list
 *   relay auth lease --revoke cl_…
 *
 * Exit status: 0 issued, 3 the owner must approve first (the link is on
 * standard error and nothing is printed to evaluate), 1 otherwise.
 */

import { spawnSync } from 'node:child_process';

import type { Command } from 'commander';

import { findDesktopProbe, InvalidDesktopProbeError } from '../lib/desktop-presence.js';
import { defaultExit } from '../lib/exit.js';
import { RELAY_NODE_PATH_ENV, getCanonicalRelayNodePath, isUsableBinary } from '../lib/install-paths.js';

export interface AuthDependencies {
  /** The explicit core binary (`AGENT_RELAY_NODE_PATH`), else the canonical slot. */
  relayNodePath: () => string;
  /** Whether `relayNodePath` named the binary explicitly (never replaced by a fallback). */
  relayNodeExplicit: () => boolean;
  /** The Agent Relay desktop app's own helper, the same core under another name, or null. */
  desktopProbe: () => string | null;
  isUsable: (file: string) => boolean;
  /** Runs `file args` with inherited standard streams; its exit status. */
  run: (file: string, args: string[]) => number;
  error: (...args: unknown[]) => void;
  exit: (code: number) => never;
}

function defaultDependencies(): AuthDependencies {
  return {
    relayNodePath: () => process.env[RELAY_NODE_PATH_ENV]?.trim() || getCanonicalRelayNodePath(),
    relayNodeExplicit: () => Boolean(process.env[RELAY_NODE_PATH_ENV]?.trim()),
    desktopProbe: () => {
      try {
        return findDesktopProbe();
      } catch (error) {
        if (error instanceof InvalidDesktopProbeError) return null;
        throw error;
      }
    },
    isUsable: isUsableBinary,
    run: (file, args) => {
      const result = spawnSync(file, args, { stdio: 'inherit' });
      if (result.error) return 1;
      return result.status ?? 1;
    },
    error: (...args) => console.error(...args),
    exit: defaultExit,
  };
}

/**
 * The core to run: an explicit `AGENT_RELAY_NODE_PATH` (only that), else the
 * CLI's own core in its canonical slot, else the desktop app's helper
 * (`relay init` attaches to a running desktop core without installing its
 * own). Null when none is runnable.
 */
export function coreBinary(deps: AuthDependencies): string | null {
  const binary = deps.relayNodePath();
  if (deps.isUsable(binary)) return binary;
  if (deps.relayNodeExplicit()) return null;
  return deps.desktopProbe();
}

export function registerAuthCommands(program: Command, overrides: Partial<AuthDependencies> = {}): void {
  const deps = { ...defaultDependencies(), ...overrides };
  const auth = program.command('auth').description('Short-lived provider credentials for this session');
  auth
    .command('lease')
    .description(
      'Lease a scoped provider credential (GCP, Cloudflare, Azure, PostHog) as the calling session; --list or --revoke <id> to manage leases'
    )
    .helpOption(false)
    .allowUnknownOption()
    .allowExcessArguments()
    .argument('[args...]', 'Arguments for agent-relay-node auth lease (see --help)')
    .action((args: string[] = []) => {
      const binary = coreBinary(deps);
      if (!binary) {
        deps.error(
          `The Agent Relay core is not installed at ${deps.relayNodePath()} and no Agent Relay desktop app was found. Run \`relay init\`, or set ${RELAY_NODE_PATH_ENV}.`
        );
        deps.exit(1);
        return;
      }
      deps.exit(deps.run(binary, ['auth', 'lease', ...args]));
    });
}
