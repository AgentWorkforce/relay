import { randomUUID } from 'node:crypto';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { setTimeout as delay } from 'node:timers/promises';

import { buildApiUrl } from './api-client.js';
import { CloudApiClient, type CloudApiClientOptions, type CloudApiClientSnapshot } from './api-client.js';
import { appendAgentRelayTelemetryHeaders } from './telemetry-headers.js';
import {
  clearStoredIdentity,
  identityFilePath,
  identityRevision,
  isCloudAnalyticsEnabled,
  readStoredIdentity,
  writeStoredIdentity,
  type CloudIdentity,
} from './identity.js';
import { isHeadlessEnvironment, runDeviceAuthorizationFlow, type DeviceFlowHooks } from './device-auth.js';
import {
  AUTH_FILE_PATH,
  DEFAULT_REFRESH_TIMEOUT_MS,
  REFRESH_TOKEN_WINDOW_MS,
  REFRESH_WINDOW_MS,
  CloudAuthError,
  defaultApiUrl,
  type CloudSession,
  type CloudSessionOptions,
  type StoredAuth,
  type WhoAmIResponse,
} from './types.js';

const WHOAMI_PATH = '/api/v1/auth/whoami';
const AUTH_DIR_PATH = path.dirname(AUTH_FILE_PATH);
const AUTH_LOCK_PATH = `${AUTH_FILE_PATH}.lock`;
const AUTH_LOCK_RETRY_DELAY_MS = 50;
const AUTH_LOCK_STALE_MS = 30_000;
const AUTH_LOCK_TIMEOUT_MS = 30_000;

const envBackedAuth = new WeakSet<StoredAuth>();

function markEnvBackedAuth(auth: StoredAuth): StoredAuth {
  envBackedAuth.add(auth);
  return auth;
}

function isEnvBackedAuth(auth: StoredAuth): boolean {
  return envBackedAuth.has(auth);
}

function readEnvAuth(env: NodeJS.ProcessEnv = process.env): StoredAuth | null {
  const apiUrl = env.CLOUD_API_URL?.trim();
  const accessToken = env.CLOUD_API_ACCESS_TOKEN?.trim();
  const refreshToken = env.CLOUD_API_REFRESH_TOKEN?.trim();
  const accessTokenExpiresAt = env.CLOUD_API_ACCESS_TOKEN_EXPIRES_AT?.trim();
  const refreshTokenExpiresAt = env.CLOUD_API_REFRESH_TOKEN_EXPIRES_AT?.trim();

  if (!apiUrl || !accessToken || !refreshToken || !accessTokenExpiresAt) {
    return null;
  }

  try {
    new URL(apiUrl);
  } catch {
    return null;
  }

  if (Number.isNaN(Date.parse(accessTokenExpiresAt))) {
    return null;
  }

  return markEnvBackedAuth({
    apiUrl,
    accessToken,
    refreshToken,
    accessTokenExpiresAt,
    ...(refreshTokenExpiresAt && !Number.isNaN(Date.parse(refreshTokenExpiresAt))
      ? { refreshTokenExpiresAt }
      : {}),
  });
}

function toEnvAuthRefreshError(error: unknown): Error {
  if (error instanceof CloudAuthError && error.code === 'AUTH_REFRESH_TIMEOUT') {
    return error;
  }

  const message = error instanceof Error && error.message ? `${error.message}. ` : '';

  return new CloudAuthError(
    'AUTH_ENV_REPROVISION_REQUIRED',
    `${message}Env-backed cloud auth could not be refreshed interactively; re-provision CLOUD_API_URL, CLOUD_API_ACCESS_TOKEN, CLOUD_API_REFRESH_TOKEN, CLOUD_API_ACCESS_TOKEN_EXPIRES_AT, and optionally CLOUD_API_REFRESH_TOKEN_EXPIRES_AT.`,
    { cause: error }
  );
}

function isValidStoredAuth(value: unknown): value is StoredAuth {
  if (!value || typeof value !== 'object') {
    return false;
  }

  const auth = value as Partial<StoredAuth>;
  return (
    typeof auth.accessToken === 'string' &&
    typeof auth.refreshToken === 'string' &&
    typeof auth.accessTokenExpiresAt === 'string' &&
    typeof auth.apiUrl === 'string' &&
    (auth.refreshTokenExpiresAt === undefined || typeof auth.refreshTokenExpiresAt === 'string') &&
    !Number.isNaN(Date.parse(auth.accessTokenExpiresAt)) &&
    (auth.refreshTokenExpiresAt === undefined || !Number.isNaN(Date.parse(auth.refreshTokenExpiresAt)))
  );
}

function isNodeErrorWithCode(error: unknown, code: string): boolean {
  return (
    typeof error === 'object' &&
    error !== null &&
    'code' in error &&
    (error as { code: unknown }).code === code
  );
}

async function readCanonicalStoredAuth(): Promise<StoredAuth | null> {
  try {
    const file = await fs.readFile(AUTH_FILE_PATH, 'utf8');
    const parsed = JSON.parse(file) as unknown;
    return isValidStoredAuth(parsed) ? parsed : null;
  } catch {
    return null;
  }
}

export async function readStoredAuth(env: NodeJS.ProcessEnv = process.env): Promise<StoredAuth | null> {
  const envAuth = readEnvAuth(env);
  if (envAuth) {
    return envAuth;
  }

  return readCanonicalStoredAuth();
}

export async function writeStoredAuth(auth: StoredAuth): Promise<void> {
  await fs.mkdir(AUTH_DIR_PATH, {
    recursive: true,
    mode: 0o700,
  });

  const temporaryPath = path.join(
    AUTH_DIR_PATH,
    `.${path.basename(AUTH_FILE_PATH)}.${process.pid}.${Date.now()}.${randomUUID()}.tmp`
  );

  try {
    await fs.writeFile(temporaryPath, `${JSON.stringify(auth, null, 2)}\n`, {
      encoding: 'utf8',
      mode: 0o600,
    });
    await fs.chmod(temporaryPath, 0o600);
    await fs.rename(temporaryPath, AUTH_FILE_PATH);
  } finally {
    await fs.rm(temporaryPath, { force: true });
  }
}

export async function clearStoredAuth(): Promise<void> {
  await fs.rm(AUTH_FILE_PATH, { force: true });
  await clearStoredIdentity();
}

// ── Identity ────────────────────────────────────────────────────────────────

/**
 * Resolve who the stored credentials belong to and persist it alongside them.
 *
 * Called on login. A failure leaves telemetry anonymous and must never
 * prevent the command from completing.
 */
export async function refreshStoredCloudIdentity(
  auth: StoredAuth,
  options: {
    env?: NodeJS.ProcessEnv;
    /** Apply the caller's credential transport policy to the whoami request. */
    validateApiUrl?: (apiUrl: string) => void;
  } = {}
): Promise<CloudIdentity | null> {
  const env = options.env ?? process.env;
  const revision = identityRevision(env);

  try {
    const eligible = isCloudAnalyticsEnabled(env) && !env.CLOUD_API_ACCESS_TOKEN?.trim();
    const { response } = await authorizedApiFetch(
      auth,
      WHOAMI_PATH,
      {
        method: 'GET',
        signal: AbortSignal.timeout(DEFAULT_REFRESH_TIMEOUT_MS),
        headers: eligible ? { 'X-Agent-Relay-Analytics': 'enabled' } : {},
        ...(options.validateApiUrl ? { redirect: 'error' as const } : {}),
      },
      { interactive: false, validateApiUrl: options.validateApiUrl }
    );
    return await storeWhoamiResponse(response, auth.apiUrl, env, revision);
  } catch {
    return null;
  }
}

async function storeWhoamiResponse(
  response: Response,
  apiUrl: string,
  env: NodeJS.ProcessEnv,
  revision: string
): Promise<CloudIdentity | null> {
  if (!response.ok) return null;

  const payload = (await response.json().catch(() => null)) as WhoAmIResponse | null;
  if (!payload?.authenticated || !payload.user?.id) return null;

  const identity = toCloudIdentity(payload, apiUrl);
  if (!identity) return null;

  // Env-backed sessions never replace the unrelated local operator cache.
  if (env.CLOUD_API_ACCESS_TOKEN?.trim()) return identity;
  if (identityRevision(env) !== revision) return null;
  await writeStoredIdentity(identity, env, revision);
  return identityRevision(env) === revision ? identity : null;
}

/** Only the configured Cloud endpoint can receive credentials during startup. */
function analyticsRepairBase(env: NodeJS.ProcessEnv, storedApiUrl: string): string | null {
  const configured = new URL(defaultApiUrl(env));
  if (
    configured.protocol !== 'https:' ||
    configured.username ||
    configured.password ||
    configured.search ||
    configured.hash
  )
    return null;
  return buildApiUrl(configured.href, WHOAMI_PATH).href === buildApiUrl(storedApiUrl, WHOAMI_PATH).href
    ? configured.href
    : null;
}

/**
 * Ask Cloud to repair the local analytics profile at most once per eligible CLI bootstrap.
 * Successful snapshots refresh daily. Failures retry after five minutes. Opted-out clients
 * and delegated credentials never call whoami, and a token failure never becomes interactive login.
 * @param env - Process environment selecting consent, credentials, and the data directory
 * @returns Resolves when the repair attempt has finished or been skipped
 */
export async function recoverStoredCloudIdentity(env: NodeJS.ProcessEnv = process.env): Promise<void> {
  if (!isCloudAnalyticsEnabled(env) || env.CLOUD_API_ACCESS_TOKEN?.trim()) return;
  try {
    const revision = identityRevision(env);
    const auth = await readStoredAuth(env);
    if (!auth) return;
    const endpoint = analyticsRepairBase(env, auth.apiUrl);
    if (!endpoint) return;
    const existing = await readStoredIdentity(env);
    if (existing?.apiUrl === auth.apiUrl && Date.now() - Date.parse(existing.updatedAt) < 86_400_000) return;
    const marker = `${identityFilePath(env)}.repair`;
    const previous = await fs
      .readFile(marker, 'utf8')
      .then((raw) => JSON.parse(raw) as { revision: string; attempted: number })
      .catch(() => null);
    const now = Date.now();
    if (previous?.revision === revision && previous.attempted <= now && now - previous.attempted < 300_000)
      return;
    await fs.mkdir(path.dirname(marker), { recursive: true, mode: 0o700 });
    await fs.writeFile(marker, JSON.stringify({ revision, attempted: now }), { mode: 0o600 });
    if (
      identityRevision(env) !== revision ||
      !isCloudAnalyticsEnabled(env) ||
      env.CLOUD_API_ACCESS_TOKEN?.trim()
    )
      return;
    // A background 401 must never refresh credentials. Send no inherited
    // identity hints, since bootstrap has yet to replace them.
    const response = await apiFetch(
      endpoint,
      auth.accessToken,
      WHOAMI_PATH,
      {
        method: 'GET',
        headers: { 'X-Agent-Relay-Analytics': 'enabled' },
        redirect: 'error',
        signal: AbortSignal.timeout(2_000),
      },
      { includeTelemetryHints: false }
    );
    await storeWhoamiResponse(response, auth.apiUrl, env, revision);
  } catch {
    /* Analytics recovery must never prevent a command. */
  }
}

export function toCloudIdentity(payload: WhoAmIResponse, apiUrl: string): CloudIdentity | null {
  if (!payload.user?.id) return null;

  return {
    userId: payload.user.id,
    ...(payload.user.email ? { email: payload.user.email } : {}),
    ...(payload.user.name ? { name: payload.user.name } : {}),
    ...(payload.currentOrganization
      ? {
          organizationId: payload.currentOrganization.id,
          organizationSlug: payload.currentOrganization.slug,
          organizationName: payload.currentOrganization.name,
          organizationRole: payload.currentOrganization.role,
        }
      : {}),
    ...(payload.currentWorkspace ? { workspaceId: payload.currentWorkspace.id } : {}),
    apiUrl,
    updatedAt: new Date().toISOString(),
  };
}

/**
 * Whether the cached identity still matches the credentials in play.
 *
 * Deliberately *not* used to trigger a lazy whoami inside
 * {@link ensureCloudSession}: identity is analytics, and analytics must not add
 * an HTTP round trip to the auth path every command runs. Identity is captured
 * at login and refreshed by `agent-relay cloud whoami`; callers who want it
 * fresh call {@link refreshStoredCloudIdentity} explicitly.
 */
export async function hasCurrentStoredCloudIdentity(
  auth: StoredAuth,
  env: NodeJS.ProcessEnv = process.env
): Promise<boolean> {
  const existing = await readStoredIdentity(env);
  return Boolean(existing && existing.apiUrl === auth.apiUrl);
}

async function removeStaleStoredAuthLock(): Promise<boolean> {
  try {
    const lockStats = await fs.stat(AUTH_LOCK_PATH);
    if (Date.now() - lockStats.mtimeMs < AUTH_LOCK_STALE_MS) {
      return false;
    }
  } catch (error) {
    if (isNodeErrorWithCode(error, 'ENOENT')) {
      return true;
    }
    throw error;
  }

  await fs.rm(AUTH_LOCK_PATH, { recursive: true, force: true });
  return true;
}

async function acquireStoredAuthLock(signal?: AbortSignal): Promise<void> {
  const startedAt = Date.now();

  while (true) {
    if (signal?.aborted) {
      throw signal.reason ?? new Error('Cloud auth lock acquisition aborted');
    }

    try {
      await fs.mkdir(AUTH_LOCK_PATH, { mode: 0o700 });
      return;
    } catch (error) {
      if (!isNodeErrorWithCode(error, 'EEXIST')) {
        throw error;
      }
    }

    if (await removeStaleStoredAuthLock()) {
      continue;
    }

    if (Date.now() - startedAt >= AUTH_LOCK_TIMEOUT_MS) {
      throw new Error(`Timed out waiting for cloud auth lock at ${AUTH_LOCK_PATH}`);
    }

    await delay(AUTH_LOCK_RETRY_DELAY_MS, undefined, { signal });
  }
}

async function withStoredAuthLock<T>(
  callback: () => Promise<T>,
  options: { signal?: AbortSignal } = {}
): Promise<T> {
  await fs.mkdir(AUTH_DIR_PATH, {
    recursive: true,
    mode: 0o700,
  });
  await acquireStoredAuthLock(options.signal);

  try {
    return await callback();
  } finally {
    await fs.rm(AUTH_LOCK_PATH, { recursive: true, force: true });
  }
}

function shouldRefresh(accessTokenExpiresAt: string): boolean {
  const expiresAt = Date.parse(accessTokenExpiresAt);
  if (Number.isNaN(expiresAt)) {
    return true;
  }

  return expiresAt - Date.now() <= REFRESH_WINDOW_MS;
}

function shouldRefreshStoredAuth(auth: StoredAuth): boolean {
  if (shouldRefresh(auth.accessTokenExpiresAt)) {
    return true;
  }

  if (!auth.refreshTokenExpiresAt) {
    return false;
  }

  const refreshExpiresAt = Date.parse(auth.refreshTokenExpiresAt);
  if (Number.isNaN(refreshExpiresAt)) {
    return true;
  }

  return refreshExpiresAt - Date.now() <= REFRESH_TOKEN_WINDOW_MS;
}

function openBrowser(url: string) {
  const platform = os.platform();

  if (platform === 'darwin') {
    return spawn('open', [url], { stdio: 'ignore', detached: true });
  }

  if (platform === 'win32') {
    return spawn('cmd', ['/c', 'start', '', url], { stdio: 'ignore', detached: true });
  }

  return spawn('xdg-open', [url], { stdio: 'ignore', detached: true });
}

function browserRequired(message: string): CloudAuthError {
  return new CloudAuthError('AUTH_BROWSER_REQUIRED', message);
}

function refreshExpired(message = 'Stored cloud login has expired'): CloudAuthError {
  return new CloudAuthError('AUTH_REFRESH_EXPIRED', message);
}

function isAbortLikeError(error: unknown): boolean {
  return (
    error instanceof Error &&
    (error.name === 'AbortError' || error.name === 'TimeoutError' || /aborted/i.test(error.message))
  );
}

function addAbortListener(signal: AbortSignal, listener: () => void): () => void {
  signal.addEventListener('abort', listener, { once: true });
  return () => signal.removeEventListener('abort', listener);
}

async function fetchWithRefreshTimeout(
  url: URL,
  init: RequestInit,
  options: { refreshTimeoutMs?: number; signal?: AbortSignal } = {}
): Promise<Response> {
  const refreshTimeoutMs = options.refreshTimeoutMs ?? DEFAULT_REFRESH_TIMEOUT_MS;
  const controller = new AbortController();
  const removers: Array<() => void> = [];
  let timedOut = false;
  let callerAborted = false;

  const abortFromCaller = () => {
    callerAborted = true;
    controller.abort();
  };

  for (const signal of [options.signal, init.signal]) {
    if (!signal) {
      continue;
    }

    if (signal.aborted) {
      callerAborted = true;
      controller.abort();
      break;
    }

    removers.push(addAbortListener(signal, abortFromCaller));
  }

  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, refreshTimeoutMs);

  try {
    return await fetch(url, {
      ...init,
      signal: controller.signal,
    });
  } catch (error) {
    if (timedOut || (!callerAborted && isAbortLikeError(error))) {
      throw new CloudAuthError(
        'AUTH_REFRESH_TIMEOUT',
        `Cloud auth refresh timed out after ${refreshTimeoutMs}ms`,
        { cause: error }
      );
    }
    throw error;
  } finally {
    clearTimeout(timer);
    for (const remove of removers) {
      remove();
    }
  }
}

function redirectToHostedCliAuthPage(
  response: http.ServerResponse<http.IncomingMessage>,
  apiUrl: string,
  options: {
    status: 'success' | 'error';
    detail?: string;
  }
): void {
  const resultUrl = buildApiUrl(apiUrl, '/cli/auth-result');
  resultUrl.searchParams.set('status', options.status);
  if (options.detail) {
    resultUrl.searchParams.set('detail', options.detail);
  }

  response.statusCode = 302;
  response.setHeader('location', resultUrl.toString());
  response.end();
}

async function beginBrowserLogin(apiUrl: string): Promise<StoredAuth> {
  const state = randomUUID();

  return new Promise<StoredAuth>((resolve, reject) => {
    let settled = false;

    const server = http.createServer((request, response) => {
      const requestUrl = new URL(request.url || '/', 'http://127.0.0.1');

      if (requestUrl.pathname !== '/callback') {
        response.statusCode = 404;
        response.end('Not found');
        return;
      }

      const returnedState = requestUrl.searchParams.get('state');

      // Validate state parameter first (CSRF protection) — this check
      // must run unconditionally, before any user-controlled values.
      if (returnedState !== state) {
        response.statusCode = 400;
        response.setHeader('content-type', 'text/plain; charset=utf-8');
        response.end('Ignored invalid CLI login callback. Return to your terminal to continue login.');
        return;
      }

      const error = requestUrl.searchParams.get('error');
      if (error) {
        redirectToHostedCliAuthPage(response, apiUrl, {
          status: 'error',
          detail: error,
        });
        if (!settled) {
          settled = true;
          server.close();
          reject(new Error(error));
        }
        return;
      }

      const accessToken = requestUrl.searchParams.get('access_token');
      const refreshToken = requestUrl.searchParams.get('refresh_token');
      const accessTokenExpiresAt = requestUrl.searchParams.get('access_token_expires_at');
      const refreshTokenExpiresAt = requestUrl.searchParams.get('refresh_token_expires_at');
      const returnedApiUrl = requestUrl.searchParams.get('api_url');

      if (!accessToken || !refreshToken || !accessTokenExpiresAt || !returnedApiUrl) {
        redirectToHostedCliAuthPage(response, apiUrl, {
          status: 'error',
          detail: 'Expected access token, refresh token, API URL, and expiration timestamp.',
        });
        if (!settled) {
          settled = true;
          server.close();
          reject(new Error('CLI login callback was missing required fields'));
        }
        return;
      }

      redirectToHostedCliAuthPage(response, returnedApiUrl, {
        status: 'success',
        detail: `API endpoint: ${returnedApiUrl}`,
      });

      if (!settled) {
        settled = true;
        server.close();
        resolve({
          accessToken,
          refreshToken,
          accessTokenExpiresAt,
          ...(refreshTokenExpiresAt ? { refreshTokenExpiresAt } : {}),
          apiUrl: returnedApiUrl,
        });
      }
    });

    server.listen(0, '127.0.0.1', () => {
      const address = server.address();
      if (!address || typeof address === 'string') {
        if (!settled) {
          settled = true;
          server.close();
          reject(new Error('Failed to start local callback server'));
        }
        return;
      }

      const callbackUrl = new URL('/callback', `http://127.0.0.1:${address.port}`);
      const loginUrl = buildApiUrl(apiUrl, '/api/v1/cli/login');
      loginUrl.searchParams.set('redirect_uri', callbackUrl.toString());
      loginUrl.searchParams.set('state', state);

      console.log(`Opening browser for cloud login: ${loginUrl.toString()}`);
      console.log('If the browser does not open, paste this URL into your browser.');

      try {
        const child = openBrowser(loginUrl.toString());
        child.unref();
      } catch {
        // Browser open failure is non-fatal; user still has the URL.
      }
    });

    server.on('error', (error) => {
      if (!settled) {
        settled = true;
        reject(error);
      }
    });

    setTimeout(() => {
      if (!settled) {
        settled = true;
        server.close();
        reject(new Error('Timed out waiting for browser login'));
      }
    }, 5 * 60_000).unref();
  });
}

export async function refreshStoredAuth(
  auth: StoredAuth,
  options: {
    force?: boolean;
    refreshTimeoutMs?: number;
    signal?: AbortSignal;
    validateApiUrl?: (apiUrl: string) => void;
  } = {}
): Promise<StoredAuth> {
  if (isEnvBackedAuth(auth)) {
    const nextAuth = await requestStoredAuthRefresh(auth, options);
    options.validateApiUrl?.(nextAuth.apiUrl);
    return markEnvBackedAuth(nextAuth);
  }

  return withStoredAuthLock(async () => {
    const latestAuth = await readCanonicalStoredAuth();
    const refreshSource = latestAuth?.apiUrl === auth.apiUrl ? latestAuth : auth;

    if (!options.force && latestAuth?.apiUrl === auth.apiUrl && !shouldRefreshStoredAuth(latestAuth)) {
      return latestAuth;
    }

    const nextAuth = await requestStoredAuthRefresh(refreshSource, options);
    // Some credentialed callers impose a stricter transport contract than the
    // general Cloud client. Validate a refresh-selected host before persisting
    // the rotated credentials or allowing a retry to send them there.
    options.validateApiUrl?.(nextAuth.apiUrl);
    await writeStoredAuth(nextAuth);
    return nextAuth;
  }, options);
}

async function requestStoredAuthRefresh(
  auth: StoredAuth,
  options: {
    refreshTimeoutMs?: number;
    signal?: AbortSignal;
    validateApiUrl?: (apiUrl: string) => void;
  } = {}
): Promise<StoredAuth> {
  options.validateApiUrl?.(auth.apiUrl);
  const response = await fetchWithRefreshTimeout(
    buildApiUrl(auth.apiUrl, '/api/v1/auth/token/refresh'),
    {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
      },
      body: JSON.stringify({ refreshToken: auth.refreshToken }),
      // An opt-in host policy also refuses HTTP redirects so a 307 cannot
      // replay the refresh token to an unvalidated destination.
      ...(options.validateApiUrl ? { redirect: 'error' as const } : {}),
    },
    options
  );

  const payload = (await response.json().catch(() => null)) as {
    accessToken?: string;
    refreshToken?: string;
    accessTokenExpiresAt?: string;
    refreshTokenExpiresAt?: string;
    apiUrl?: string;
  } | null;

  if (!response.ok || !payload?.accessToken || !payload?.refreshToken || !payload?.accessTokenExpiresAt) {
    throw refreshExpired();
  }

  const nextRefreshTokenExpiresAt =
    typeof payload.refreshTokenExpiresAt === 'string' && payload.refreshTokenExpiresAt.trim()
      ? payload.refreshTokenExpiresAt.trim()
      : auth.refreshTokenExpiresAt;

  const nextAuth: StoredAuth = {
    apiUrl: typeof payload.apiUrl === 'string' && payload.apiUrl.trim() ? payload.apiUrl.trim() : auth.apiUrl,
    accessToken: payload.accessToken,
    refreshToken: payload.refreshToken,
    accessTokenExpiresAt: payload.accessTokenExpiresAt,
    ...(nextRefreshTokenExpiresAt ? { refreshTokenExpiresAt: nextRefreshTokenExpiresAt } : {}),
  };

  return nextAuth;
}

/**
 * Persist a freshly obtained session and announce who it belongs to. Shared by
 * the browser and device flows so both write `cloud-auth.json` through the same
 * path — that is what keeps `cloud session --json --reveal-token` working
 * regardless of how the machine logged in.
 */
async function completeLogin(
  auth: StoredAuth,
  options: { validateApiUrl?: (apiUrl: string) => void } = {}
): Promise<StoredAuth> {
  // Validate the server-selected host before either persisting its credentials
  // or sending its new bearer to whoami. This is the final common boundary for
  // both browser callbacks and device-code grants.
  options.validateApiUrl?.(auth.apiUrl);
  await writeStoredAuth(auth);
  await clearStoredIdentity();
  // Record who just logged in so subsequent CLI runs can attribute
  // telemetry to this user and org. Never blocks the login from succeeding.
  const identity = await refreshStoredCloudIdentity(auth, {
    validateApiUrl: options.validateApiUrl,
  });
  console.log(`Logged in to ${auth.apiUrl}`);
  if (identity?.email) {
    const org = identity.organizationName ?? identity.organizationSlug;
    console.log(`Signed in as ${identity.email}${org ? ` (${org})` : ''}`);
  }
  return auth;
}

async function loginWithBrowser(
  apiUrl: string,
  options: { validateApiUrl?: (apiUrl: string) => void } = {}
): Promise<StoredAuth> {
  options.validateApiUrl?.(apiUrl);
  return completeLogin(await beginBrowserLogin(apiUrl), options);
}

/**
 * Device-code login for machines with no browser. Each run mints its own
 * session row on the server, so this machine's refresh-token rotation is
 * independent of every other machine's — which is the reason copying
 * `cloud-auth.json` between hosts is not a valid substitute.
 */
export async function loginWithDevice(
  apiUrl: string,
  options: {
    clientName?: string;
    validateApiUrl?: (apiUrl: string) => void;
  } & DeviceFlowHooks = {}
): Promise<StoredAuth> {
  const { validateApiUrl, ...deviceOptions } = options;
  validateApiUrl?.(apiUrl);
  const deviceFetch = deviceOptions.fetchImpl ?? fetch;
  const policyDeviceOptions = validateApiUrl
    ? {
        ...deviceOptions,
        fetchImpl: ((input, init) =>
          deviceFetch(input, { ...init, redirect: 'error' })) satisfies typeof fetch,
      }
    : deviceOptions;
  return completeLogin(await runDeviceAuthorizationFlow(apiUrl, policyDeviceOptions), {
    validateApiUrl,
  });
}

/**
 * Pick a login style. `--device` is explicit; otherwise fall back to the device
 * flow when nothing here could open a browser, since the browser flow's
 * loopback callback is unreachable from another machine and would only hang
 * until it timed out.
 */
async function loginInteractive(
  apiUrl: string,
  options: {
    device?: boolean;
    env?: NodeJS.ProcessEnv;
    validateApiUrl?: (apiUrl: string) => void;
  } = {}
): Promise<StoredAuth> {
  const env = options.env ?? process.env;
  if (options.device === true || isHeadlessEnvironment(env)) {
    return loginWithDevice(apiUrl, { validateApiUrl: options.validateApiUrl });
  }
  return loginWithBrowser(apiUrl, { validateApiUrl: options.validateApiUrl });
}

export async function ensureAuthenticated(
  apiUrl: string,
  options?: {
    force?: boolean;
    interactive?: boolean;
    device?: boolean;
    refreshTimeoutMs?: number;
  }
): Promise<StoredAuth> {
  const session = await ensureCloudSession({
    apiUrl,
    force: options?.force,
    interactive: options?.interactive,
    device: options?.device,
    refreshTimeoutMs: options?.refreshTimeoutMs,
  });
  return session.auth;
}

export async function ensureCloudSession(options: CloudSessionOptions = {}): Promise<CloudSession> {
  options.signal?.throwIfAborted();
  const env = options.env ?? process.env;
  const apiUrl = options.apiUrl || defaultApiUrl(env);
  const force = options.force === true;
  const interactive = options.interactive !== false;
  const refreshTimeoutMs = options.refreshTimeoutMs;
  const stored = !force ? await readStoredAuth(env) : null;
  options.signal?.throwIfAborted();

  // Stored auth is authoritative on its own host. A host mismatch between
  // `apiUrl` (typically defaultApiUrl()) and `stored.apiUrl` is NOT a reason
  // to force a fresh browser login — the user already linked, and the default
  // may have drifted (e.g. CLOUD_API_URL env set/unset between sessions).
  // Only `--force` re-links to a different host.
  if (!stored) {
    if (!interactive) {
      // Point a headless host at the flow that can actually work there,
      // rather than at a browser it has no way to open.
      throw browserRequired(
        isHeadlessEnvironment(env)
          ? 'Cloud login required. Run `agent-relay cloud login --device`.'
          : 'Cloud login required. Run `agent-relay login`.'
      );
    }
    const auth = await loginInteractive(apiUrl, {
      device: options.device,
      env,
      validateApiUrl: options.validateApiUrl,
    });
    return createCloudSession(auth, {
      refreshTimeoutMs,
      validateApiUrl: options.validateApiUrl,
    });
  }

  // A caller-supplied transport policy must run before an expired stored
  // session can send its refresh token to the stored host.
  options.validateApiUrl?.(stored.apiUrl);

  if (!shouldRefreshStoredAuth(stored)) {
    return createCloudSession(stored, {
      refreshTimeoutMs,
      validateApiUrl: options.validateApiUrl,
    });
  }

  try {
    const auth = await refreshStoredAuth(stored, {
      signal: options.signal,
      refreshTimeoutMs,
      validateApiUrl: options.validateApiUrl,
    });
    return createCloudSession(auth, {
      refreshTimeoutMs,
      validateApiUrl: options.validateApiUrl,
    });
  } catch (error) {
    options.signal?.throwIfAborted();
    if (isEnvBackedAuth(stored)) {
      throw toEnvAuthRefreshError(error);
    }

    if (!interactive) {
      throw error;
    }

    const auth = await loginInteractive(stored.apiUrl, {
      device: options.device,
      env,
      validateApiUrl: options.validateApiUrl,
    });
    return createCloudSession(auth, {
      refreshTimeoutMs,
      validateApiUrl: options.validateApiUrl,
    });
  }
}

function createCloudSession(
  auth: StoredAuth,
  options: {
    refreshTimeoutMs?: number;
    validateApiUrl?: (apiUrl: string) => void;
  } = {}
): CloudSession {
  const clientOptions: CloudApiClientOptions = {
    ...auth,
    refreshTimeoutMs: options.refreshTimeoutMs,
    validateApiUrl: options.validateApiUrl,
  };

  if (!isEnvBackedAuth(auth)) {
    clientOptions.refreshAuth = async (snapshot, refreshOptions) =>
      toCloudApiClientSnapshot(
        await refreshStoredAuth(toStoredAuth(snapshot), {
          force: refreshOptions.force,
          refreshTimeoutMs: options.refreshTimeoutMs,
          signal: refreshOptions.signal,
          validateApiUrl: options.validateApiUrl,
        })
      );
  }

  const client = new CloudApiClient(clientOptions);

  return { auth, client };
}

function toStoredAuth(snapshot: CloudApiClientSnapshot): StoredAuth {
  return {
    apiUrl: snapshot.apiUrl,
    accessToken: snapshot.accessToken,
    refreshToken: snapshot.refreshToken,
    accessTokenExpiresAt: snapshot.accessTokenExpiresAt,
    ...(snapshot.refreshTokenExpiresAt ? { refreshTokenExpiresAt: snapshot.refreshTokenExpiresAt } : {}),
  };
}

function toCloudApiClientSnapshot(auth: StoredAuth): CloudApiClientSnapshot {
  return auth;
}

function apiFetch(
  apiUrl: string,
  accessToken: string,
  requestPath: string,
  init: RequestInit,
  options: { includeTelemetryHints?: boolean } = {}
): Promise<Response> {
  const headers = new Headers(init.headers);
  if (!headers.has('content-type')) {
    headers.set('content-type', 'application/json');
  }
  headers.set('authorization', `Bearer ${accessToken}`);
  if (options.includeTelemetryHints !== false) appendAgentRelayTelemetryHeaders(headers);

  return fetch(buildApiUrl(apiUrl, requestPath), {
    ...init,
    headers,
  });
}

export async function authorizedApiFetch(
  auth: StoredAuth,
  requestPath: string,
  init: RequestInit,
  options: {
    interactive?: boolean;
    refreshTimeoutMs?: number;
    /**
     * Force the device flow for the re-login below. Callers here are mid-request
     * rather than mid-`login`, so nobody passes an explicit `--device`; left
     * unset, a headless host still picks the device flow automatically.
     */
    device?: boolean;
    env?: NodeJS.ProcessEnv;
    /** Validate every host before a bearer-authenticated request uses it. */
    validateApiUrl?: (apiUrl: string) => void;
  } = {}
): Promise<{ response: Response; auth: StoredAuth }> {
  let activeAuth = auth;
  const policyInit = options.validateApiUrl ? { ...init, redirect: 'error' as const } : init;
  options.validateApiUrl?.(activeAuth.apiUrl);
  let response = await apiFetch(activeAuth.apiUrl, activeAuth.accessToken, requestPath, policyInit);

  if (response.status !== 401) {
    return { response, auth: activeAuth };
  }

  let refreshableAuth: StoredAuth = activeAuth;
  try {
    refreshableAuth = await refreshStoredAuth(refreshableAuth, {
      force: true,
      refreshTimeoutMs: options.refreshTimeoutMs,
      signal: init.signal ?? undefined,
      validateApiUrl: options.validateApiUrl,
    });
    activeAuth = refreshableAuth;
  } catch (error) {
    if (isEnvBackedAuth(refreshableAuth)) {
      throw toEnvAuthRefreshError(error);
    }

    if (options.interactive === false) {
      throw error;
    }

    // A caller that already aborted gets its cancellation back, not a login.
    // The device flow blocks for the grant lifetime — minutes — so starting one
    // here would leave a cancelled CLI or workflow waiting on authorization it
    // never asked for. The browser flow masked this by resolving sooner.
    if (init.signal?.aborted) {
      throw init.signal.reason ?? new Error('Cloud request aborted before re-authentication');
    }

    // Must go through the same selector `ensureCloudSession` uses. Calling the
    // browser flow directly here stranded exactly the machine this feature
    // exists for: a headless host completes the device flow once, then its
    // first re-auth sits on a loopback callback it can never reach.
    activeAuth = await loginInteractive(activeAuth.apiUrl, {
      device: options.device,
      env: options.env,
      validateApiUrl: options.validateApiUrl,
    });
  }

  options.validateApiUrl?.(activeAuth.apiUrl);
  response = await apiFetch(activeAuth.apiUrl, activeAuth.accessToken, requestPath, policyInit);
  return { response, auth: activeAuth };
}
