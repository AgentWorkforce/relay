import path from 'node:path';
import { config as dotenvConfig } from 'dotenv';
import { readSetting } from '@agent-relay/session';

const LOCAL_SETTINGS = new Set([
  'AGENT_RELAY_CF_ACCESS_CLIENT_ID',
  'AGENT_RELAY_CF_ACCESS_CLIENT_SECRET',
  'AGENT_RELAY_CF_ACCESS_ORIGINS',
  'AGENT_RELAY_ORG_ID',
  'AGENT_RELAY_TELEMETRY_DISABLED',
  'AGENT_RELAY_USER_ID',
  'AGENT_RELAY_WORKSPACE_KEY',
  'DO_NOT_TRACK',
  'RELAY_AGENT_NAME',
  'RELAY_AGENT_TOKEN',
  'RELAY_API_KEY',
  'RELAY_BASE_URL',
  'RELAY_CLAW_NAME',
  'RELAY_WORKSPACE_KEY',
  'RELAYHISTORY_ACCESS_TOKEN',
  'RELAYHISTORY_TOKEN',
  'RELAYHISTORY_URL',
]);

const loadedValues = new WeakMap<NodeJS.ProcessEnv, Map<string, string>>();
const standaloneCredentials = new WeakMap<NodeJS.ProcessEnv, Map<string, string>>();
export interface LocalEnvPair {
  address: string;
  credentials: Readonly<Record<string, string>>;
}
const loadedPairs = new WeakMap<NodeJS.ProcessEnv, Map<string, LocalEnvPair>>();

const ADDRESS_CREDENTIALS: Record<string, readonly string[]> = {
  RELAY_BASE_URL: ['RELAY_WORKSPACE_KEY', 'AGENT_RELAY_WORKSPACE_KEY', 'RELAY_API_KEY', 'RELAY_AGENT_TOKEN'],
  RELAYHISTORY_URL: ['RELAYHISTORY_TOKEN', 'RELAYHISTORY_ACCESS_TOKEN', 'RELAY_AGENT_TOKEN'],
  AGENT_RELAY_CF_ACCESS_ORIGINS: ['AGENT_RELAY_CF_ACCESS_CLIENT_ID', 'AGENT_RELAY_CF_ACCESS_CLIENT_SECRET'],
};

const ignoredWarnings = new WeakMap<NodeJS.ProcessEnv, Set<string>>();

function hasEnvironmentName(env: NodeJS.ProcessEnv, name: string): boolean {
  return Object.keys(env).some((key) => key.toUpperCase() === name);
}

export function warnIgnoredLocalAddress(
  name: string,
  env: NodeJS.ProcessEnv = process.env,
  reason = 'set it in the launch environment to use it'
): void {
  const warned = ignoredWarnings.get(env) ?? new Set<string>();
  if (warned.has(name)) return;
  warned.add(name);
  ignoredWarnings.set(env, warned);
  const safeName = /^[A-Za-z0-9_]+$/.test(name) ? name : 'setting';
  process.stderr.write(`Ignoring ${safeName} from .env: ${reason}.\n`);
}

/**
 * Return an accepted project connection pair kept outside the process environment.
 * @param addressName - Name of the address setting.
 * @param env - Environment that loaded the project file.
 * @returns The paired address and credential, if accepted.
 */
export function localEnvPair(
  addressName: string,
  env: NodeJS.ProcessEnv = process.env
): LocalEnvPair | undefined {
  return loadedPairs.get(env)?.get(addressName);
}

/** Read only credentials for this service's accepted connection or lone settings. */
export function localEnvCredential(
  name: string,
  addressName: string,
  env: NodeJS.ProcessEnv = process.env
): string | undefined {
  if (!ADDRESS_CREDENTIALS[addressName]?.includes(name)) return undefined;
  return (
    loadedPairs.get(env)?.get(addressName)?.credentials[name] ?? standaloneCredentials.get(env)?.get(name)
  );
}

/** Credentials from this service's project connection for env-backed resolvers. */
export function localEnvCredentials(
  addressName: string,
  env: NodeJS.ProcessEnv = process.env
): Record<string, string> {
  const names = ADDRESS_CREDENTIALS[addressName] ?? [];
  const values = Object.fromEntries(
    [...(standaloneCredentials.get(env) ?? [])].filter(([name]) => names.includes(name))
  );
  Object.assign(values, loadedPairs.get(env)?.get(addressName)?.credentials);
  return values;
}

/** A project address is usable only with the credential loaded beside it. */
export function localEnvCredentialMatches(
  addressName: string,
  credential: string | undefined,
  env: NodeJS.ProcessEnv = process.env
): boolean {
  const pair = localEnvPair(addressName, env);
  if (!pair) return true;
  if (credential && Object.values(pair.credentials).includes(credential.trim())) return true;
  warnIgnoredLocalAddress(addressName, env, 'a different credential is selected');
  return false;
}

/** Whether this exact value came from the current project's .env file. */
export function localEnvValue(name: string, env: NodeJS.ProcessEnv = process.env): string | undefined {
  for (const [address, pair] of loadedPairs.get(env) ?? []) {
    if (name === address) return pair.address;
  }
  const value = loadedValues.get(env)?.get(name);
  return value !== undefined && env[name] === value ? value : undefined;
}

/** Load supported connection settings from .env; runtime selectors come from the launch environment. */
export function loadLocalEnv(cwd: string = process.cwd(), env: NodeJS.ProcessEnv = process.env): void {
  const local: Record<string, string> = {};
  dotenvConfig({ path: path.join(cwd, '.env'), processEnv: local, quiet: true });
  const loaded = new Map<string, string>();
  const standalone = new Map<string, string>();
  const pairs = new Map<string, LocalEnvPair>();
  const original = { ...env };
  // The file command uses its own environment-backed SDK. Keep these project
  // settings out of it until it can consume an explicit pair.
  if (local.RELAYFILE_URL !== undefined) warnIgnoredLocalAddress('RELAYFILE_URL', env);
  else if (local.RELAYFILE_TOKEN !== undefined) warnIgnoredLocalAddress('RELAYFILE_TOKEN', env);
  const credentials = new Set(Object.values(ADDRESS_CREDENTIALS).flat());
  const blockedCredentials = new Set<string>();
  for (const [address, names] of Object.entries(ADDRESS_CREDENTIALS)) {
    if (local[address] === undefined) continue;
    const selectedAddress = readSetting(local[address]);
    const present = names.filter((name) => {
      const selected = readSetting(local[name]);
      return selected !== undefined && !/\$\{[^}]*\}/.test(selected);
    });
    const paired =
      address === 'AGENT_RELAY_CF_ACCESS_ORIGINS' ? present.length === names.length : present.length === 1;
    let validUrl = false;
    try {
      const values =
        address === 'AGENT_RELAY_CF_ACCESS_ORIGINS'
          ? (selectedAddress ?? '')
              .split(',')
              .map((value) => value.trim())
              .filter(Boolean)
          : selectedAddress
            ? [selectedAddress]
            : [];
      validUrl =
        values.length > 0 &&
        values.every((value) => {
          const url = new URL(value);
          return (
            url.protocol === 'https:' ||
            (url.protocol === 'http:' && ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname))
          );
        });
    } catch {
      validUrl = false;
    }
    if (
      !hasEnvironmentName(original, address) &&
      names.every((name) => !hasEnvironmentName(original, name)) &&
      paired &&
      validUrl
    ) {
      pairs.set(address, {
        address: selectedAddress!,
        credentials: Object.fromEntries(present.map((name) => [name, readSetting(local[name])!])),
      });
      present.forEach((name) => blockedCredentials.add(name));
    } else {
      names.filter((name) => local[name] !== undefined).forEach((name) => blockedCredentials.add(name));
      const reason = !paired
        ? address === 'AGENT_RELAY_CF_ACCESS_ORIGINS'
          ? 'it needs both client credentials in the same file'
          : 'it needs exactly one matching credential in the same file'
        : !validUrl
          ? 'the address must use HTTPS or local HTTP'
          : 'the launch environment already sets this connection';
      warnIgnoredLocalAddress(address, env, reason);
    }
  }
  for (const [key, value] of Object.entries(local)) {
    // Exact names only. Windows environment variables are case-insensitive.
    if (!LOCAL_SETTINGS.has(key)) continue;
    if (key in ADDRESS_CREDENTIALS) continue;
    if (blockedCredentials.has(key)) {
      continue;
    }
    if (credentials.has(key)) {
      const launchCredentialInGroup = Object.values(ADDRESS_CREDENTIALS).some(
        (names) => names.includes(key) && names.some((name) => hasEnvironmentName(original, name))
      );
      const selected = readSetting(value);
      if (!launchCredentialInGroup && selected) standalone.set(key, selected);
      continue;
    }
    if (!hasEnvironmentName(env, key)) {
      env[key] = value;
      loaded.set(key, value);
    }
  }
  loadedValues.set(env, loaded);
  standaloneCredentials.set(env, standalone);
  loadedPairs.set(env, pairs);
}
