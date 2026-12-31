/**
 * Provider connect orchestration — provisions a Daytona sandbox via the
 * Cloud API, opens an interactive SSH session that runs the provider CLI,
 * and finalizes the auth state with Cloud.
 *
 * The CLI command in `agent-relay cloud connect <provider>` is a thin wrapper
 * around this function; other tools (e.g. `ricky connect <provider>`) can
 * import it directly and drive the same flow.
 */

import { CLI_AUTH_CONFIG } from '@agent-relay/config/cli-auth-config';

import { ensureAuthenticated, authorizedApiFetch } from './auth.js';
import { defaultApiUrl, DEFAULT_REFRESH_TIMEOUT_MS, type AuthSessionResponse } from './types.js';
import { runInteractiveSession } from './lib/ssh-interactive.js';
import { OPENSSH_MLKEM_KEX_REQUIRED, probeSystemOpenSsh, type AuthSshRuntime } from './lib/ssh-runtime.js';

const PROVIDER_ALIASES: Record<string, string> = {
  claude: 'anthropic',
  codex: 'openai',
  gemini: 'google',
};

export function getProviderHelpText(): string {
  return Object.keys(CLI_AUTH_CONFIG)
    .sort()
    .map((id) => {
      const alias = Object.entries(PROVIDER_ALIASES).find(([, target]) => target === id);
      return alias ? `${id} (alias: ${alias[0]})` : id;
    })
    .join(', ');
}

export function normalizeProvider(providerArg: string): string {
  const providerInput = providerArg.toLowerCase().trim();
  return PROVIDER_ALIASES[providerInput] || providerInput;
}

export interface ConnectProviderIo {
  log: (...args: unknown[]) => void;
  error: (...args: unknown[]) => void;
}

export interface ConnectProviderOptions {
  /** Provider id or alias (`anthropic`/`claude`, `openai`/`codex`, `google`/`gemini`, …). */
  provider: string;
  /** Override the Cloud API URL. Defaults to `defaultApiUrl()`. */
  apiUrl?: string;
  /** Sandbox language/image. Defaults to `'typescript'`. */
  language?: string;
  /** Auth timeout in milliseconds. Defaults to 5 minutes. */
  timeoutMs?: number;
  /** Logger sink. Defaults to `console.log` / `console.error`. */
  io?: ConnectProviderIo;
  /** Override SSH/network runtime hooks (used in tests). */
  runtime?: Partial<AuthSshRuntime>;
}

export interface ConnectProviderResult {
  /** Normalized provider id used for the request. */
  provider: string;
  /** Whether the interactive session reported a positive auth pattern match. */
  success: boolean;
}

const color = {
  cyan: (s: string) => `\x1b[36m${s}\x1b[0m`,
  green: (s: string) => `\x1b[32m${s}\x1b[0m`,
  yellow: (s: string) => `\x1b[33m${s}\x1b[0m`,
  red: (s: string) => `\x1b[31m${s}\x1b[0m`,
  dim: (s: string) => `\x1b[2m${s}\x1b[0m`,
};

async function resolveConnectSsh(runtime: Partial<AuthSshRuntime> | undefined): Promise<string | undefined> {
  if (runtime?.probeSystemOpenSsh) {
    const probed = await runtime.probeSystemOpenSsh();
    if (!probed?.offersMlkem768x25519 || !probed.executable) {
      throw new Error(OPENSSH_MLKEM_KEX_REQUIRED);
    }
    return probed.executable;
  }
  if (runtime?.systemOpenSshOffersMlkem768x25519) {
    if (!(await runtime.systemOpenSshOffersMlkem768x25519())) {
      throw new Error(OPENSSH_MLKEM_KEX_REQUIRED);
    }
    return runtime.sshExecutable;
  }
  const probed = await probeSystemOpenSsh();
  if (!probed?.offersMlkem768x25519 || !probed.executable) {
    throw new Error(OPENSSH_MLKEM_KEX_REQUIRED);
  }
  return probed.executable;
}

const DEFAULT_IO: ConnectProviderIo = {
  log: (...args: unknown[]) => console.log(...args),
  error: (...args: unknown[]) => console.error(...args),
};

async function getErrorDetails(response: Response): Promise<string> {
  let body: string;
  try {
    body = await response.text();
  } catch {
    return response.statusText;
  }
  if (!body) return response.statusText;
  try {
    const json = JSON.parse(body) as { error?: string; message?: string };
    return json.error || json.message || response.statusText;
  } catch {
    return body;
  }
}

/**
 * Connect a provider via interactive SSH session.
 *
 * Throws on any failure. Returns `{ provider, success }` when the auth flow
 * completed successfully — `success` is always `true` on resolved promises;
 * an unsuccessful auth attempt rejects with a descriptive Error.
 */
export async function connectProvider(options: ConnectProviderOptions): Promise<ConnectProviderResult> {
  const io = options.io ?? DEFAULT_IO;
  const language = options.language ?? 'typescript';
  const timeoutMs = options.timeoutMs ?? 300_000;

  if (!process.stdin.isTTY || !process.stdout.isTTY) {
    throw new Error('connectProvider requires an interactive terminal (TTY).');
  }

  const provider = normalizeProvider(options.provider);
  const providerConfig = CLI_AUTH_CONFIG[provider];
  if (!providerConfig) {
    const known = Object.keys(CLI_AUTH_CONFIG).sort();
    throw new Error(`Unknown provider: ${options.provider}. Supported providers: ${known.join(', ')}`);
  }

  const apiUrl = options.apiUrl || defaultApiUrl();

  // Daytona cannot authenticate inside a sandbox: its `login` is a loopback-only
  // Auth0 flow with no device-code fallback, and Daytona's managed SSH gateway
  // won't forward the OAuth callback into the sandbox. Capture it locally instead
  // (browser + loopback both run on the user's machine) and upload to the store.
  if (provider === 'daytona') {
    const { connectDaytonaLocal } = await import('./connect-daytona-local.js');
    return connectDaytonaLocal({ apiUrl, io });
  }

  io.log('');
  io.log(color.cyan('═══════════════════════════════════════════════════'));
  io.log(color.cyan('      Provider Authentication (Daytona Connect)'));
  io.log(color.cyan('═══════════════════════════════════════════════════'));
  io.log('');
  io.log(`Provider: ${providerConfig.displayName} (${provider})`);
  io.log(`Language: ${color.dim(language)}`);
  io.log(color.dim(`Cloud: ${apiUrl}`));
  io.log('');

  // Reject an old OpenSSH before Cloud provisions a sandbox. A throw from
  // the session would skip the auth completion call and leave that sandbox up.
  // The executable from this probe is the one the session launches. The later
  // boolean override only skips a second probe; it must not search PATH again.
  const sshExecutable = await resolveConnectSsh(options.runtime);

  io.log('Requesting sandbox from cloud...');

  let auth = await ensureAuthenticated(apiUrl);

  const { response: createResponse, auth: refreshedAuth } = await authorizedApiFetch(
    auth,
    '/api/v1/cli/auth',
    {
      method: 'POST',
      body: JSON.stringify({ provider, language }),
    }
  );
  auth = refreshedAuth;

  const start = (await createResponse.json().catch(() => null)) as
    (AuthSessionResponse & { error?: string; message?: string }) | null;

  if (!createResponse.ok || !start?.sessionId) {
    const detail = start?.error || start?.message || `${createResponse.status} ${createResponse.statusText}`;
    throw new Error(detail);
  }

  const sshPort =
    typeof start.ssh?.port === 'string'
      ? Number.parseInt(start.ssh.port as unknown as string, 10)
      : start.ssh?.port;
  if (!start.ssh?.host || !sshPort || !start.ssh.user || !start.ssh.password) {
    throw new Error('Cloud returned invalid SSH session details.');
  }

  io.log(color.green('✓ Sandbox ready'));
  io.log(color.dim(`  SSH: ${start.ssh.user}@${start.ssh.host}:${sshPort}`));
  io.log('');
  io.log(color.yellow('Connecting via SSH...'));
  io.log(color.dim(`  Running: ${start.remoteCommand}`));
  io.log('');

  let sessionResult;
  try {
    sessionResult = await runInteractiveSession({
      ssh: {
        host: start.ssh.host,
        port: sshPort,
        user: start.ssh.user,
        password: start.ssh.password,
      },
      remoteCommand: start.remoteCommand,
      successPatterns: providerConfig.successPatterns || [],
      errorPatterns: providerConfig.errorPatterns || [],
      timeoutMs,
      io,
      runtime: {
        ...options.runtime,
        ...(sshExecutable ? { sshExecutable } : {}),
        systemOpenSshOffersMlkem768x25519: async () => true,
      },
    });
  } catch (error) {
    try {
      const { response } = await authorizedApiFetch(
        auth,
        '/api/v1/cli/auth/complete',
        {
          method: 'POST',
          body: JSON.stringify({ sessionId: start.sessionId, success: false }),
          // This POST has no other deadline. The same signal bounds a refresh
          // that reuses this init, so a stall cannot hold the session error.
          signal: AbortSignal.timeout(DEFAULT_REFRESH_TIMEOUT_MS),
        },
        { interactive: false }
      );
      // This helper resolves on HTTP errors. A rejected cleanup is reported
      // here; the catch below still rethrows the SSH error.
      if (!response.ok) {
        io.error(color.dim(`Could not mark the sandbox session failed: ${await getErrorDetails(response)}`));
      }
    } catch {
      // A failed completion request must not replace the session error.
    }
    throw error;
  }

  io.log('');
  const authSuccess = sessionResult.authDetected;

  io.log('Finalizing authentication with cloud...');
  const { response: completeResponse } = await authorizedApiFetch(
    auth,
    '/api/v1/cli/auth/complete',
    {
      method: 'POST',
      body: JSON.stringify({ sessionId: start.sessionId, success: authSuccess }),
      // Same budget as the failure report. This POST and its token refresh use it.
      signal: AbortSignal.timeout(DEFAULT_REFRESH_TIMEOUT_MS),
    },
    // Login can outlast that signal. Only this completion retry gets a new one.
    { retryAfterLoginTimeoutMs: DEFAULT_REFRESH_TIMEOUT_MS }
  );

  if (!completeResponse.ok) {
    throw new Error(await getErrorDetails(completeResponse));
  }

  if (!authSuccess) {
    const exitCode = sessionResult.exitCode;
    if (typeof exitCode === 'number' && exitCode !== 0) {
      io.error(color.red(`Remote auth command exited with code ${exitCode}.`));
    }
    if (sessionResult.exitCode === 127) {
      io.log(
        color.yellow(
          `The ${providerConfig.displayName} CLI ("${providerConfig.command}") is not installed on the sandbox.`
        )
      );
      io.log(color.dim('Check the sandbox snapshot includes the required CLI tools.'));
    }
    throw new Error(`Provider auth for ${provider} did not complete successfully`);
  }

  io.log('');
  io.log(color.green('═══════════════════════════════════════════════════'));
  io.log(color.green('          Authentication Complete!'));
  io.log(color.green('═══════════════════════════════════════════════════'));
  io.log('');
  io.log(`${providerConfig.displayName} credentials are now stored and encrypted.`);
  io.log(color.dim('Your workflows will automatically use these credentials.'));
  io.log('');

  return { provider, success: true };
}
