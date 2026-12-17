/** Thin entry points for commands owned by the locally installed Desktop helper. */
import { spawnSync } from 'node:child_process';
import { constants } from 'node:os';
import type { Command } from 'commander';

import { findDesktopProbe } from '../lib/desktop-presence.js';

export type HelperVerb = 'share' | 'connect';
export function isHelperVerb(value: string | undefined): value is HelperVerb {
  return value === 'share' || value === 'connect';
}

type Spawn = typeof spawnSync;

/** Forward argv directly so links and message text never enter Commander or a shell. */
export function runDesktopHelper(
  name: HelperVerb,
  args: string[],
  find: () => string | null = findDesktopProbe,
  spawn: Spawn = spawnSync
): number {
  const helper = find();
  if (!helper) {
    process.stderr.write(
      'Install Agent Relay Desktop to use this command, then run agent-relay-probe setup --json --wait.\n'
    );
    return 1;
  }
  const available = spawn(helper, [name, '--help'], {
    stdio: 'ignore',
    shell: false,
    windowsHide: true,
    timeout: 5000,
  });
  if (available.error || available.status === null) {
    process.stderr.write('Agent Relay Desktop did not respond. Try the command again.\n');
    return 1;
  }
  if (available.status !== 0) {
    process.stderr.write('Update Agent Relay Desktop to use this command.\n');
    return 1;
  }
  const child = spawn(helper, [name, ...args], { stdio: 'inherit', shell: false, windowsHide: true });
  if (child.error) {
    process.stderr.write('Agent Relay Desktop could not run this command.\n');
    return 1;
  }
  if (child.signal) return 128 + (constants.signals[child.signal] ?? 1);
  return child.status ?? 1;
}

export function registerDesktopHelperCommands(program: Command): void {
  for (const [name, description] of [
    ['share', 'Share one session transcript'],
    ['connect', 'Use an expiring Relay Connect room'],
  ] as const) {
    program
      .command(name)
      .description(description)
      .helpOption(false)
      .allowUnknownOption(true)
      .allowExcessArguments(true)
      .passThroughOptions()
      .argument('[args...]')
      .action((args: string[]) => {
        process.exitCode = runDesktopHelper(name, args);
      });
  }
}
