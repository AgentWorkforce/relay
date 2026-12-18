import { readSetting } from '@agent-relay/session';

const WORKSPACE_KEY_NAMES = ['RELAY_WORKSPACE_KEY', 'AGENT_RELAY_WORKSPACE_KEY', 'RELAY_API_KEY'] as const;

/**
 * Find a named but unusable launch key that must not be replaced by a saved key.
 * @param env - Launch environment to inspect.
 * @returns The first missing key name, or undefined when a usable key is present.
 */
export function launchKeyMissing(env: NodeJS.ProcessEnv): string | undefined {
  if (WORKSPACE_KEY_NAMES.some((name) => readSetting(env[name]))) return undefined;
  return WORKSPACE_KEY_NAMES.find((name) => env[name] !== undefined && !readSetting(env[name]));
}

export { WORKSPACE_KEY_NAMES };
