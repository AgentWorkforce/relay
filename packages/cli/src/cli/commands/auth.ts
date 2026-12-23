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

import { RELAY_NODE_PATH_ENV, getCanonicalRelayNodePath, isUsableBinary } from '../lib/install-paths.js';

export interface AuthDependencies {
  /** The core binary: `AGENT_RELAY_NODE_PATH`, else the canonical slot. */
  relayNodePath: () => string;
  isUsable: (file: string) => boolean;
  /** Runs `file args` with inherited standard streams; its exit status. */
  run: (file: string, args: string[]) => number;
  error: (...args: unknown[]) => void;
  exit: (code: number) => never;
}

function defaultDependencies(): AuthDependencies {
  return {
    relayNodePath: () => process.env[RELAY_NODE_PATH_ENV]?.trim() || getCanonicalRelayNodePath(),
    isUsable: isUsableBinary,
    run: (file, args) => {
      const result = spawnSync(file, args, { stdio: 'inherit' });
      if (result.error) return 1;
      return result.status ?? 1;
    },
    error: (...args) => console.error(...args),
    exit: (code) => process.exit(code),
  };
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
      const binary = deps.relayNodePath();
      if (!deps.isUsable(binary)) {
        deps.error(
          `The Agent Relay core is not installed at ${binary}. Run \`relay init\`, or set ${RELAY_NODE_PATH_ENV}.`
        );
        deps.exit(1);
        return;
      }
      deps.exit(deps.run(binary, ['auth', 'lease', ...args]));
    });
}
