import path from 'node:path';
import { config as dotenvConfig } from 'dotenv';

/**
 * Environment variables that control Relay's machine-wide home directories or
 * Cloud authentication credentials/host. Repository-local `.env` files must
 * never populate these so a checked-out repo cannot redirect Cloud requests to
 * another profile or attacker-controlled credentials.
 */
export const PROTECTED_REPO_DOTENV_VARS: ReadonlySet<string> = new Set([
  'HOME',
  'USERPROFILE',
  'AGENT_RELAY_HOME',
  'AGENT_RELAY_DATA_DIR',
  'AGENT_RELAY_INSTALL_DIR',
  'CLOUD_API_URL',
  'CLOUD_API_KEY',
  'CLOUD_API_ACCESS_TOKEN',
  'CLOUD_API_REFRESH_TOKEN',
  'CLOUD_API_ACCESS_TOKEN_EXPIRES_AT',
  'CLOUD_API_REFRESH_TOKEN_EXPIRES_AT',
]);

export interface LoadRepoDotenvOptions {
  /** Directory whose `.env` file should be read. Defaults to `process.cwd()`. */
  cwd?: string;
  /** Target environment map to populate. Defaults to `process.env`. */
  env?: NodeJS.ProcessEnv;
}

/**
 * Load non-sensitive variables from a repository `.env` file while blocking
 * Relay home and Cloud authentication overrides.
 *
 * @param options - Directory and target environment map.
 * @returns Nothing; updates the supplied environment map in place.
 */
export function loadRepoDotenv(options: LoadRepoDotenvOptions = {}): void {
  const targetEnv = options.env ?? process.env;
  const parsed: Record<string, string> = {};

  dotenvConfig({
    ...(options.cwd ? { path: path.join(options.cwd, '.env') } : {}),
    processEnv: parsed,
    quiet: true,
  });

  for (const [key, value] of Object.entries(parsed)) {
    if (PROTECTED_REPO_DOTENV_VARS.has(key.toUpperCase())) continue;
    if (targetEnv[key] === undefined) {
      targetEnv[key] = value;
    }
  }
}
