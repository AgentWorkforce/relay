/** Thin entry points for commands owned by the locally installed Desktop helper. */
import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import { constants } from 'node:os';
import type { Command } from 'commander';

import { findDesktopProbe, InvalidDesktopProbeError } from '../lib/desktop-presence.js';

/** Commands implemented by an installed Desktop helper. */
export type HelperVerb = 'share' | 'connect';

/**
 * Check whether a top-level argument belongs to the Desktop helper.
 * @param value - Argument to inspect.
 * @returns True for a Desktop-owned command.
 */
export function isHelperVerb(value: string | undefined): value is HelperVerb {
  return value === 'share' || value === 'connect';
}

type ProbeSpawn = typeof spawnSync;
type ChildSpawn = typeof spawn;
type SignalSource = Pick<NodeJS.Process, 'on' | 'off'>;
const INITIAL_HELPER_ENV = { ...process.env };

/**
 * Forward argv directly so links and message text never enter Commander or a shell.
 * @param name - Desktop command to run.
 * @param args - Arguments to forward unchanged.
 * @param env - Environment captured before loading project settings.
 * @param find - Helper lookup, replaceable in tests.
 * @param probeSpawn - Synchronous availability probe.
 * @param childSpawn - Command launcher.
 * @param signals - Parent signal source.
 * @returns The helper's exit status.
 */
export async function runDesktopHelper(
  name: HelperVerb,
  args: string[],
  env: NodeJS.ProcessEnv,
  find: (env: NodeJS.ProcessEnv) => string | null = (snapshot) =>
    findDesktopProbe(undefined, undefined, snapshot),
  probeSpawn: ProbeSpawn = spawnSync,
  childSpawn: ChildSpawn = spawn,
  signals: SignalSource = process
): Promise<number> {
  let helper: string | null;
  try {
    helper = find(env);
  } catch (error) {
    if (!(error instanceof InvalidDesktopProbeError)) throw error;
    process.stderr.write(`${error.message}\n`);
    return 1;
  }
  if (!helper) {
    process.stderr.write('Install Agent Relay Desktop to use this command, then try again.\n');
    return 1;
  }
  // Keep the resolved executable when an installer switches a `current` link.
  try {
    if (fs.existsSync(helper)) helper = fs.realpathSync(helper);
  } catch {
    process.stderr.write('Agent Relay Desktop helper changed before it could run. Try again.\n');
    return 1;
  }
  const available = probeSpawn(helper, [name, '--help'], {
    stdio: 'ignore',
    shell: false,
    windowsHide: true,
    timeout: 5000,
    killSignal: 'SIGKILL',
    env,
  });
  if (available.error || available.status === null) {
    process.stderr.write('Agent Relay Desktop did not respond. Try the command again.\n');
    return 1;
  }
  if (available.status !== 0) {
    process.stderr.write('Update Agent Relay Desktop to use this command.\n');
    return 1;
  }
  try {
    const child = childSpawn(helper, [name, ...args], {
      stdio: 'inherit',
      shell: false,
      windowsHide: true,
      env,
    });
    return await new Promise<number>((resolve) => {
      let settled = false;
      const forwardedSignals = ['SIGINT', 'SIGTERM', 'SIGHUP'] as const;
      const forwarders = {
        SIGINT: () => {
          child.kill('SIGINT');
        },
        SIGTERM: () => {
          child.kill('SIGTERM');
        },
        SIGHUP: () => {
          child.kill('SIGHUP');
        },
      };
      const finish = (code: number) => {
        if (settled) return;
        settled = true;
        for (const signal of forwardedSignals) signals.off(signal, forwarders[signal]);
        resolve(code);
      };
      for (const signal of forwardedSignals) signals.on(signal, forwarders[signal]);
      child.once('error', () => {
        process.stderr.write('Agent Relay Desktop could not run this command.\n');
        finish(1);
      });
      child.once('close', (code, signal) => {
        finish(signal ? 128 + (constants.signals[signal] ?? 1) : (code ?? 1));
      });
    });
  } catch {
    process.stderr.write('Agent Relay Desktop could not run this command.\n');
    return 1;
  }
}

/** Dependencies supplied when registering Desktop commands. */
export interface DesktopHelperDependencies {
  /** Environment captured before project settings are read. */
  env: NodeJS.ProcessEnv;
  /** Helper runner, replaceable without starting a process. */
  run: (name: HelperVerb, args: string[], env: NodeJS.ProcessEnv) => Promise<number>;
}

/**
 * Register the Desktop command stubs in Commander.
 * @param program - Command tree to extend.
 * @param overrides - Environment and runner overrides for tests.
 * @returns Nothing.
 */
export function registerDesktopHelperCommands(
  program: Command,
  overrides: Partial<DesktopHelperDependencies> = {}
): void {
  const deps: DesktopHelperDependencies = {
    env: overrides.env ?? INITIAL_HELPER_ENV,
    run: overrides.run ?? runDesktopHelper,
  };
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
      .action(async (args: string[]) => {
        process.exitCode = await deps.run(name, args, deps.env);
      });
  }
}
