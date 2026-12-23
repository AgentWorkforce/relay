/**
 * Cloudflare Access service-token headers for a site behind Access.
 *
 * The Node.js twin of relay-node's `cf_access` module
 * (`crates/relay-node/src/relay/cf_access.rs`): same variables, same rules,
 * same messages, so both clients behave alike.
 *
 * A self-hosted site can sit behind Cloudflare Access. Browsers sign in
 * through the identity provider, but a headless CLI cannot, so Access
 * answers it with a login redirect or its own 403 page. Access admits a
 * machine that sends a service token: `CF-Access-Client-Id` and
 * `CF-Access-Client-Secret` on every request, under a Service Auth policy.
 *
 * ```text
 * AGENT_RELAY_CF_ACCESS_CLIENT_ID=<id>.access
 * AGENT_RELAY_CF_ACCESS_CLIENT_SECRET=<secret>        # or
 * AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE=/run/secrets/cf-access-secret
 * AGENT_RELAY_CF_ACCESS_ORIGINS=https://api.example.test,https://cast.example.test
 * ```
 *
 * - Set the id and a secret together, or neither: one alone, or both the
 *   secret and the secret file, is a startup error ({@link CfAccessConfigError}).
 * - The headers go only to the site's origins: for a site of its own, that
 *   site and its `api.`, `cast.` and `history.` hosts on the same scheme and
 *   port; always, the exact origins listed in `AGENT_RELAY_CF_ACCESS_ORIGINS`.
 *   The published CLI is the standard (agentrelay.com) build, which has no
 *   site of its own, so it needs that list. A request that carries the
 *   headers follows no redirect.
 * - Neither value is ever printed: errors name the variable (or an origin
 *   entry's position), never a value.
 * - Access's login redirect and block page become an actionable error
 *   ({@link isAccessBlock}, {@link blockedMessage}) instead of a generic failure.
 *
 * The CLI installs this process-wide ({@link installCfAccess}) by wrapping
 * `globalThis.fetch` and `globalThis.WebSocket`, because `@relaycast/sdk`
 * reaches the site through those globals and takes no headers of its own.
 * With no token configured nothing is wrapped and nothing changes.
 */

import fs from 'node:fs';
import type { ClientRequest, IncomingMessage } from 'node:http';

import WsWebSocket from 'ws';
import { localEnvPair } from './local-env.js';

export const CLIENT_ID_ENV = 'AGENT_RELAY_CF_ACCESS_CLIENT_ID';
export const CLIENT_SECRET_ENV = 'AGENT_RELAY_CF_ACCESS_CLIENT_SECRET';
export const CLIENT_SECRET_FILE_ENV = 'AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE';
export const ORIGINS_ENV = 'AGENT_RELAY_CF_ACCESS_ORIGINS';

export const CLIENT_ID_HEADER = 'CF-Access-Client-Id';
export const CLIENT_SECRET_HEADER = 'CF-Access-Client-Secret';

/**
 * The site's own service hosts, the only subdomains of the site that get the
 * token: Cloud's API, Relaycast and History. Any other subdomain may be a
 * third party's.
 */
const SITE_HOSTS = new Set(['api', 'cast', 'history']);

/** How much of a 403 page is read to look for Access's title. */
const BLOCK_PAGE_LIMIT = 64 * 1024;

/** Why the configuration cannot be used. Names variables, never values. */
export type CfAccessConfigErrorKind =
  | 'id_without_secret'
  | 'secret_without_id'
  | 'secret_and_secret_file'
  | 'secret_file_unreadable'
  | 'invalid_value'
  | 'invalid_origin'
  | 'no_origins';

export class CfAccessConfigError extends Error {
  readonly kind: CfAccessConfigErrorKind;
  /** The 1-based position of a bad origins entry (`invalid_origin`). */
  readonly position?: number;

  constructor(kind: CfAccessConfigErrorKind, detail: { variable?: string; position?: number } = {}) {
    super(configErrorMessage(kind, detail));
    this.name = 'CfAccessConfigError';
    this.kind = kind;
    if (detail.position !== undefined) this.position = detail.position;
  }
}

function configErrorMessage(
  kind: CfAccessConfigErrorKind,
  detail: { variable?: string; position?: number }
): string {
  switch (kind) {
    case 'id_without_secret':
      return `${CLIENT_ID_ENV} is set without a secret: set ${CLIENT_SECRET_ENV} (or ${CLIENT_SECRET_FILE_ENV}) too, or unset both`;
    case 'secret_without_id':
      return `a Cloudflare Access client secret is set without ${CLIENT_ID_ENV}: set both, or unset both`;
    case 'secret_and_secret_file':
      return `set only one of ${CLIENT_SECRET_ENV} and ${CLIENT_SECRET_FILE_ENV}`;
    case 'secret_file_unreadable':
      return `the file named by ${CLIENT_SECRET_FILE_ENV} could not be read, or is empty`;
    case 'invalid_value':
      return `${detail.variable} must be printable ASCII with no spaces (the value is not shown)`;
    case 'invalid_origin':
      return `${ORIGINS_ENV} entry ${detail.position} is not an origin (the value is not shown): use https://host[:port] (http only for localhost or 127.0.0.1), with no credentials or path`;
    case 'no_origins':
      return `a Cloudflare Access service token is set, but this build has no site of its own: list the site's origins in ${ORIGINS_ENV} (for example https://api.<domain>,https://cast.<domain>)`;
  }
}

/** One origin the headers may go to. */
interface Allowed {
  scheme: string;
  host: string;
  port: number;
  /** The site's own entry also admits its service hosts ({@link SITE_HOSTS}). */
  subdomains: boolean;
}

function allowedAdmits(allowed: Allowed, scheme: string, host: string, port: number): boolean {
  if (allowed.scheme !== scheme || allowed.port !== port) return false;
  if (host === allowed.host) return true;
  if (!allowed.subdomains || !host.endsWith(`.${allowed.host}`)) return false;
  return SITE_HOSTS.has(host.slice(0, host.length - allowed.host.length - 1));
}

function headerSafe(value: string): boolean {
  if (value.length === 0 || value.length > 4096) return false;
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code < 0x21 || code > 0x7e) return false;
  }
  return true;
}

function loopback(host: string): boolean {
  return host === 'localhost' || host === '127.0.0.1' || host === '[::1]';
}

function parseUrl(raw: string): URL | undefined {
  try {
    return new URL(raw);
  } catch {
    return undefined;
  }
}

/**
 * The https (or loopback http) origin of `url`, with `ws`/`wss` read as
 * `http`/`https`.
 */
function originParts(url: URL): { scheme: 'http' | 'https'; host: string; port: number } | undefined {
  let scheme: 'http' | 'https';
  switch (url.protocol) {
    case 'https:':
    case 'wss:':
      scheme = 'https';
      break;
    case 'http:':
    case 'ws:':
      scheme = 'http';
      break;
    default:
      return undefined;
  }
  const host = url.hostname.toLowerCase();
  if (!host) return undefined;
  if (scheme === 'http' && !loopback(host)) return undefined;
  const port = url.port ? Number(url.port) : scheme === 'https' ? 443 : 80;
  return { scheme, host, port };
}

/** A bare https (or loopback http) origin: no credentials, path, query or fragment. */
function parseOrigin(raw: string): URL | undefined {
  const url = parseUrl(raw);
  if (!url) return undefined;
  // WHATWG URLs drop an empty `?` or `#` from `search`/`hash` but keep them
  // in `href`; neither can appear in a host, so `href` tells.
  const bare =
    url.username === '' &&
    url.password === '' &&
    !url.href.includes('?') &&
    !url.href.includes('#') &&
    (url.pathname === '' || url.pathname === '/');
  const parts = originParts(url);
  if (!bare || !parts || (url.protocol !== 'https:' && url.protocol !== 'http:')) return undefined;
  return url;
}

function allowedFromOrigin(url: URL, subdomains: boolean): Allowed | undefined {
  const parts = originParts(url);
  return parts ? { ...parts, subdomains } : undefined;
}

function nonBlank(value: string | undefined): string | undefined {
  return value !== undefined && value.trim() !== '' ? value : undefined;
}

/** The secret, from its variable or its file; both set is an error. */
function readSecret(
  value: string | undefined,
  file: string | undefined,
  readFile: (path: string) => string = (path) => fs.readFileSync(path, 'utf8')
): string | undefined {
  if (value !== undefined && file !== undefined) throw new CfAccessConfigError('secret_and_secret_file');
  if (value !== undefined) return value.trim();
  if (file === undefined) return undefined;
  let read: string;
  try {
    read = readFile(file.trim()).trim();
  } catch {
    throw new CfAccessConfigError('secret_file_unreadable');
  }
  if (read === '') throw new CfAccessConfigError('secret_file_unreadable');
  return read;
}

/** The build's own site (with its service hosts) and the listed origins. */
function loadOrigins(site: string | undefined, listed: string | undefined): Allowed[] {
  const origins: Allowed[] = [];
  const siteUrl = site === undefined ? undefined : parseOrigin(site);
  if (siteUrl) {
    // A loopback site's subdomains are not the site's.
    const allowed = allowedFromOrigin(siteUrl, !loopback(siteUrl.hostname.toLowerCase()));
    if (allowed) origins.push(allowed);
  }
  // Positions count every comma-separated item, empty ones too, so they
  // match the operator's list.
  (listed ?? '').split(',').forEach((raw, index) => {
    const entry = raw.trim();
    if (entry === '') return;
    const url = parseOrigin(entry);
    const allowed = url && allowedFromOrigin(url, false);
    if (!allowed) throw new CfAccessConfigError('invalid_origin', { position: index + 1 });
    origins.push(allowed);
  });
  return origins;
}

export interface CfAccessLoadOptions {
  /** Reads a variable. An empty (or blank) value counts as unset. */
  env: Record<string, string | undefined>;
  /** Reads the secret file. */
  readFile?: (path: string) => string;
  /**
   * The build's own site, when it has one. The published CLI is the standard
   * build and passes none, so it needs `AGENT_RELAY_CF_ACCESS_ORIGINS`.
   */
  site?: string;
}

/** A configured service token and the origins it is sent to. */
export class CfAccessConfig {
  readonly #clientId: string;
  readonly #clientSecret: string;
  readonly #origins: Allowed[];

  private constructor(clientId: string, clientSecret: string, origins: Allowed[]) {
    this.#clientId = clientId;
    this.#clientSecret = clientSecret;
    this.#origins = origins;
  }

  /**
   * Reads the configuration: `undefined` when no token is set, else the
   * token and its origins. Throws {@link CfAccessConfigError} when the
   * configuration cannot be used.
   * @param options - The environment, the secret-file reader and the build's site.
   * @returns The configuration, or `undefined` when no token is set.
   */
  static load(options: CfAccessLoadOptions): CfAccessConfig | undefined {
    const pair = localEnvPair(ORIGINS_ENV, options.env);
    const get = (name: string): string | undefined =>
      nonBlank(
        name === ORIGINS_ENV
          ? (pair?.address ?? options.env[name])
          : (pair?.credentials[name] ?? options.env[name])
      );
    const id = get(CLIENT_ID_ENV);
    const secret = readSecret(get(CLIENT_SECRET_ENV), get(CLIENT_SECRET_FILE_ENV), options.readFile);
    if (id === undefined && secret === undefined) return undefined;
    if (secret === undefined) throw new CfAccessConfigError('id_without_secret');
    if (id === undefined) throw new CfAccessConfigError('secret_without_id');
    const clientId = id.trim();
    if (!headerSafe(clientId)) throw new CfAccessConfigError('invalid_value', { variable: CLIENT_ID_ENV });
    if (!headerSafe(secret)) throw new CfAccessConfigError('invalid_value', { variable: CLIENT_SECRET_ENV });
    const origins = loadOrigins(options.site, get(ORIGINS_ENV));
    if (origins.length === 0) throw new CfAccessConfigError('no_origins');
    return new CfAccessConfig(clientId, secret, origins);
  }

  /**
   * `text` with both token values replaced, for anything printed.
   * @param text - Text that may contain a token value.
   * @returns The text with each value replaced by `[redacted]`.
   */
  redact(text: string): string {
    return text.split(this.#clientSecret).join('[redacted]').split(this.#clientId).join('[redacted]');
  }

  /**
   * Whether `url` (http, https, ws or wss) is one of the site's origins.
   * @param url - The request or upgrade URL.
   * @returns True when the token may be sent there.
   */
  admits(url: string): boolean {
    const parsed = parseUrl(url);
    const parts = parsed && originParts(parsed);
    if (!parts) return false;
    return this.#origins.some((allowed) => allowedAdmits(allowed, parts.scheme, parts.host, parts.port));
  }

  /**
   * The two headers for a request to `url`.
   * @param url - The request or upgrade URL.
   * @returns Both header pairs, or none when `url` is not one of the site's origins.
   */
  headersFor(url: string): Array<[string, string]> {
    if (!this.admits(url)) return [];
    return [
      [CLIENT_ID_HEADER, this.#clientId],
      [CLIENT_SECRET_HEADER, this.#clientSecret],
    ];
  }

  /** Neither value: a config never prints its token, whatever prints it. */
  toString(): string {
    return 'CfAccessConfig { client_id: <redacted>, client_secret: <redacted> }';
  }

  toJSON(): string {
    return this.toString();
  }

  [Symbol.for('nodejs.util.inspect.custom')](): string {
    return this.toString();
  }
}

/**
 * Whether a redirect target is Access's login: a `*.cloudflareaccess.com`
 * host, or a `/cdn-cgi/access/login` path on any host (`/cdn-cgi/` is
 * reserved by Cloudflare on every host it serves).
 * @param target - The redirect target.
 * @returns True when it is Access's login.
 */
export function isAccessLogin(target: URL): boolean {
  const host = target.hostname.toLowerCase();
  return (
    host === 'cloudflareaccess.com' ||
    host.endsWith('.cloudflareaccess.com') ||
    target.pathname.startsWith('/cdn-cgi/access/login')
  );
}

/**
 * Whether `html` has a `<title>` naming Cloudflare Access.
 * @param html - The start of a page.
 * @returns True when the title names Cloudflare Access.
 */
export function hasAccessTitle(html: string): boolean {
  const lower = html.toLowerCase();
  const start = lower.indexOf('<title');
  if (start < 0) return false;
  const rest = lower.slice(start);
  const end = rest.indexOf('</title');
  return rest.slice(0, end < 0 ? rest.length : end).includes('cloudflare access');
}

function fromCloudflare(server: string | null | undefined): boolean {
  return server?.trim().toLowerCase() === 'cloudflare';
}

/**
 * Whether an answer is Access refusing the client: a redirect to its login
 * (`location` resolved against `url`), or its 403 page (`Server:
 * cloudflare` and a title naming Cloudflare Access).
 * @param url - The request URL.
 * @param status - The answer's status.
 * @param location - Its `Location` header.
 * @param server - Its `Server` header.
 * @param body - The start of its body.
 * @returns True when Access refused the client.
 */
export function isAccessBlock(
  url: string,
  status: number,
  location: string | null | undefined,
  server: string | null | undefined,
  body: string
): boolean {
  if (status >= 300 && status < 400) {
    if (!location) return false;
    let target: URL | undefined;
    try {
      target = new URL(location, parseUrl(url));
    } catch {
      target = undefined;
    }
    return target !== undefined && isAccessLogin(target);
  }
  return status === 403 && fromCloudflare(server) && hasAccessTitle(body.slice(0, BLOCK_PAGE_LIMIT));
}

/**
 * The error for a request to `url` that Access refused. Names the origin
 * only, never a path or query (a socket URL can carry a credential).
 * @param config - The configured token, if any.
 * @param url - The refused request's URL.
 * @returns The message, with the hint that fits the configuration.
 */
export function blockedMessage(config: CfAccessConfig | undefined, url: string): string {
  const parsed = parseUrl(url);
  const parts = parsed && originParts(parsed);
  if (!parts) {
    return config
      ? `blocked by Cloudflare Access: the site refused the service token in ${CLIENT_ID_ENV}, or the origin is not listed in ${ORIGINS_ENV}`
      : `blocked by Cloudflare Access: set ${CLIENT_ID_ENV} and ${CLIENT_SECRET_ENV} to a service token the site's Access policy admits`;
  }
  const origin = `${parts.scheme}://${parts.host}:${parts.port}`;
  if (!config) {
    return `blocked by Cloudflare Access at ${origin}: set ${CLIENT_ID_ENV} and ${CLIENT_SECRET_ENV} to a service token the site's Access policy admits`;
  }
  if (!config.admits(url)) {
    return `blocked by Cloudflare Access at ${origin}: the service token is not sent there; add the origin to ${ORIGINS_ENV}`;
  }
  return `blocked by Cloudflare Access at ${origin}: the site refused the service token in ${CLIENT_ID_ENV}; check that its Access application has a Service Auth policy for that token`;
}

/** A request Cloudflare Access refused. The message says what to set. */
export class CloudflareAccessBlockedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'CloudflareAccessBlockedError';
  }
}

/** Where a block is reported: once per process, so a reconnect loop does not repeat it. */
export type BlockReporter = (message: string) => void;

function onceReporter(write: (line: string) => void): BlockReporter {
  let reported = false;
  return (message) => {
    if (reported) return;
    reported = true;
    write(`agent-relay: ${message}\n`);
  };
}

const REDIRECT_STATUSES = new Set([301, 302, 303, 307, 308]);

/**
 * Whether `input` is a `Request`, from this or another copy of undici.
 * @param input - The first argument given to `fetch`.
 * @returns True for a Request-shaped object.
 */
function isRequestLike(input: string | URL | Request): input is Request {
  return typeof input === 'object' && typeof (input as Request).url === 'string' && 'headers' in input;
}

/**
 * The URL a `fetch` call goes to.
 * @param input - The first argument given to `fetch`.
 * @returns The absolute URL as a string.
 */
function requestUrl(input: string | URL | Request): string {
  if (typeof input === 'string') return input;
  if (isRequestLike(input)) return input.url;
  return input.href;
}

/**
 * Reads at most `limit` bytes of `response`'s body, for at most `readMs`,
 * so a page that never finishes cannot hold the request.
 * @param response - A clone (tee branch) of the response being checked.
 * @param limit - The most bytes to read.
 * @param readMs - How long to read.
 * @returns The bytes read, decoded as UTF-8.
 */
async function readPrefix(response: Response, limit: number, readMs: number): Promise<string> {
  const body = response.body;
  if (!body) return '';
  const reader = body.getReader();
  const chunks: Uint8Array[] = [];
  let length = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const expired = new Promise<{ done: true; value: undefined }>((resolve) => {
    timer = setTimeout(() => resolve({ done: true, value: undefined }), readMs);
    timer.unref?.();
  });
  try {
    while (length < limit) {
      const { done, value } = await Promise.race([reader.read(), expired]);
      if (done) break;
      chunks.push(value);
      length += value.byteLength;
    }
  } finally {
    clearTimeout(timer);
    // Not awaited: cancelling one branch of a tee settles only once the
    // other branch is consumed too, and the caller still holds that one.
    void reader.cancel().catch(() => undefined);
  }
  return new TextDecoder().decode(Buffer.concat(chunks).subarray(0, limit));
}

async function responseIsBlock(url: string, response: Response, readMs: number): Promise<boolean> {
  if (response.redirected && response.url) {
    // Followed to Access's login (a request that carries no token follows
    // redirects as before).
    const final = parseUrl(response.url);
    if (final && isAccessLogin(final)) return true;
  }
  const server = response.headers.get('server');
  if (response.status === 403 && fromCloudflare(server)) {
    const page = await readPrefix(response.clone(), BLOCK_PAGE_LIMIT, readMs);
    return isAccessBlock(url, 403, null, server, page);
  }
  return isAccessBlock(url, response.status, response.headers.get('location'), server, '');
}

/**
 * Sends a request that carries the token: headers added, no redirect followed.
 * @param baseFetch - The wrapped `fetch`.
 * @param input - The caller's first argument.
 * @param init - The caller's options.
 * @param token - The two header pairs.
 * @returns The response, and the redirect mode the caller asked for.
 */
async function sendWithToken(
  baseFetch: typeof globalThis.fetch,
  input: string | URL | Request,
  init: RequestInit | undefined,
  token: Array<[string, string]>
): Promise<{ response: Response; requestedRedirect: RequestInit['redirect'] }> {
  const request = isRequestLike(input) ? input : undefined;
  const headers = new Headers(init?.headers ?? request?.headers);
  for (const [name, value] of token) headers.set(name, value);
  const requestedRedirect = init?.redirect ?? request?.redirect ?? 'follow';
  const response = await baseFetch(input, { ...init, headers, redirect: 'manual' });
  return { response, requestedRedirect };
}

/**
 * `fetch` that sends the service token to the site's origins. A request
 * that carries it follows no redirect: a 3xx is returned as the response
 * (or fails, when the caller asked for `redirect: 'error'`), so neither the
 * token nor a bearer ever reaches another origin. Every other request is
 * sent unchanged. Either way, Access's login redirect or block page throws
 * {@link CloudflareAccessBlockedError}.
 * @param baseFetch - The `fetch` to wrap.
 * @param config - The configured token.
 * @param report - Called with the message when Access blocks a request.
 * @param blockPageReadMs - How long a Cloudflare 403 page is read for Access's title.
 * @returns The wrapping `fetch`.
 */
export function createCfAccessFetch(
  baseFetch: typeof globalThis.fetch,
  config: CfAccessConfig,
  report: BlockReporter = () => undefined,
  blockPageReadMs: number = REFUSED_UPGRADE_READ_MS
): typeof globalThis.fetch {
  const cfAccessFetch = async (input: string | URL | Request, init?: RequestInit): Promise<Response> => {
    const url = requestUrl(input);
    const token = config.headersFor(url);
    const { response, requestedRedirect } =
      token.length === 0
        ? { response: await baseFetch(input, init), requestedRedirect: undefined }
        : await sendWithToken(baseFetch, input, init, token);
    if (await responseIsBlock(url, response, blockPageReadMs)) {
      // Not awaited, for the same reason as in readPrefix.
      void response.body?.cancel().catch(() => undefined);
      const message = blockedMessage(config, url);
      report(message);
      throw new CloudflareAccessBlockedError(message);
    }
    if (requestedRedirect === 'error' && REDIRECT_STATUSES.has(response.status)) {
      void response.body?.cancel().catch(() => undefined);
      throw new TypeError('fetch failed', { cause: new Error('unexpected redirect') });
    }
    return response;
  };
  return cfAccessFetch as typeof globalThis.fetch;
}

/**
 * The second `WebSocket` argument: protocols, or (Node's undici extension,
 * used by the observer source) an init object with `protocols` and `headers`.
 */
type WebSocketSecondArgument =
  string | string[] | { protocols?: string | string[]; headers?: unknown } | undefined;

type WebSocketConstructor = new (url: string | URL, protocols?: WebSocketSecondArgument) => WebSocket;

/** How long a refused upgrade's body, or a 403 page, is read while looking for Access's title. */
const REFUSED_UPGRADE_READ_MS = 5_000;

/**
 * How long a WebSocket upgrade to the site may take before it fails, in the
 * range of the built-in WebSocket's own connect limits.
 */
const HANDSHAKE_TIMEOUT_MS = 30_000;

/**
 * Splits the second `WebSocket` argument into protocols and extra headers.
 * @param second - Protocols, or an init object with `protocols` and `headers`.
 * @returns The protocols for `ws`, and the caller's headers as a plain record.
 */
function splitWebSocketArgument(second: WebSocketSecondArgument): {
  protocols: string | string[] | undefined;
  headers: Record<string, string>;
} {
  if (second === undefined || typeof second === 'string' || Array.isArray(second)) {
    return { protocols: second, headers: {} };
  }
  const headers: Record<string, string> = {};
  if (second.headers) {
    new Headers(second.headers as ConstructorParameters<typeof Headers>[0]).forEach((value, name) => {
      headers[name] = value;
    });
  }
  return { protocols: second.protocols, headers };
}

/**
 * A `WebSocket` constructor that sends the service token on the upgrade to
 * the site's origins. Those upgrades use the `ws` package (which can set
 * headers) and follow no redirect; when Access refuses one, the block is
 * reported and the socket fails as any refused upgrade does. Every other
 * URL gets `Original` unchanged.
 * @param Original - The `WebSocket` constructor for every other URL.
 * @param config - The configured token.
 * @param report - Called with the message when Access blocks an upgrade.
 * @param Ws - The `ws` constructor used for the site's upgrades.
 * @returns The wrapping constructor.
 */
export function createCfAccessWebSocket(
  Original: WebSocketConstructor,
  config: CfAccessConfig,
  report: BlockReporter = () => undefined,
  Ws: typeof WsWebSocket = WsWebSocket
): WebSocketConstructor {
  class CfAccessWebSocket {
    static readonly CONNECTING = 0;
    static readonly OPEN = 1;
    static readonly CLOSING = 2;
    static readonly CLOSED = 3;

    constructor(url: string | URL, second?: WebSocketSecondArgument) {
      const target = typeof url === 'string' ? url : url.href;
      const token = config.headersFor(target);
      if (token.length === 0) {
        return new Original(url, second);
      }
      const { protocols, headers } = splitWebSocketArgument(second);
      // The token headers last, so a caller's header of the same name cannot
      // replace them; redirects stay off whatever the caller passed.
      const socket = new Ws(target, protocols, {
        headers: { ...headers, ...Object.fromEntries(token) },
        followRedirects: false,
        handshakeTimeout: HANDSHAKE_TIMEOUT_MS,
      });
      // A browser-style WebSocket reports errors as events and never throws
      // one; `ws` throws an error nobody listens for. Keep the global's
      // contract for callers that only set `onclose`.
      socket.on('error', () => undefined);
      socket.on('unexpected-response', (_request: ClientRequest, response: IncomingMessage) => {
        void classifyRefusedUpgrade(target, response).then((blocked) => {
          if (blocked) report(blockedMessage(config, target));
          // Fails the upgrade as `ws` does for any refused one: an error
          // event, then close.
          socket.terminate();
        });
      });
      return socket as unknown as CfAccessWebSocket;
    }
  }
  return CfAccessWebSocket as unknown as WebSocketConstructor;
}

/**
 * Whether a refused upgrade is Access's block. Reads at most 64 KiB of the
 * body, for at most {@link REFUSED_UPGRADE_READ_MS}, so a body that never
 * ends cannot hold the socket open.
 * @param url - The upgrade URL.
 * @param response - The non-101 answer.
 * @param readMs - How long to read the body.
 * @returns True when the answer is Access refusing the client.
 */
export async function classifyRefusedUpgrade(
  url: string,
  response: IncomingMessage,
  readMs: number = REFUSED_UPGRADE_READ_MS
): Promise<boolean> {
  const header = (name: string): string | undefined => {
    const value = response.headers[name];
    return Array.isArray(value) ? value[0] : value;
  };
  const status = response.statusCode ?? 0;
  const server = header('server');
  let page = '';
  if (status === 403 && fromCloudflare(server)) {
    page = await new Promise<string>((resolve) => {
      const chunks: Buffer[] = [];
      let length = 0;
      let settled = false;
      const done = () => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        response.destroy();
        resolve(Buffer.concat(chunks).subarray(0, BLOCK_PAGE_LIMIT).toString('utf8'));
      };
      const timer = setTimeout(done, readMs);
      timer.unref?.();
      response.on('data', (chunk: Buffer) => {
        if (settled) return;
        chunks.push(chunk);
        length += chunk.length;
        if (length >= BLOCK_PAGE_LIMIT) done();
      });
      response.on('end', done);
      response.on('error', done);
      response.on('close', done);
    });
  }
  return isAccessBlock(url, status, header('location'), server, page);
}

const INSTALLED = Symbol.for('agent-relay.cf-access.installed');

export interface InstallCfAccessOptions {
  env?: Record<string, string | undefined>;
  readFile?: (path: string) => string;
  /** Where a block or a misconfiguration warning is written. Defaults to stderr. */
  writeErr?: (line: string) => void;
  /** The globals to wrap. Defaults to `globalThis`. */
  target?: { fetch?: typeof globalThis.fetch; WebSocket?: unknown };
}

/**
 * Reads the service token from the environment and, when one is set, wraps
 * the process's `fetch` and `WebSocket` so every request to the site carries
 * it. Returns the configuration, or `undefined` when no token is set (then
 * nothing is wrapped). Throws {@link CfAccessConfigError} when the
 * configuration cannot be used: call before anything connects, so a
 * half-set token is a startup error.
 * @param options - The environment, globals and error writer (defaults: the process's).
 * @returns The installed configuration, or `undefined` when no token is set.
 */
export function installCfAccess(options: InstallCfAccessOptions = {}): CfAccessConfig | undefined {
  const env = options.env ?? process.env;
  const writeErr = options.writeErr ?? ((line: string) => void process.stderr.write(line));
  const target = (options.target ?? globalThis) as {
    fetch?: typeof globalThis.fetch;
    WebSocket?: unknown;
    [INSTALLED]?: CfAccessConfig;
  };
  if (target[INSTALLED]) return target[INSTALLED];
  const config = CfAccessConfig.load({ env, readFile: options.readFile });
  if (!config) {
    if ((env[ORIGINS_ENV] ?? '').trim() !== '') {
      writeErr(
        `agent-relay: ${ORIGINS_ENV} is set but no Cloudflare Access service token is: set ${CLIENT_ID_ENV} and ${CLIENT_SECRET_ENV} too, or unset ${ORIGINS_ENV}\n`
      );
    }
    return undefined;
  }
  const report = onceReporter(writeErr);
  if (typeof target.fetch === 'function') {
    target.fetch = createCfAccessFetch(target.fetch, config, report);
  }
  const Original = (
    typeof target.WebSocket === 'function' ? target.WebSocket : WsWebSocket
  ) as WebSocketConstructor;
  target.WebSocket = createCfAccessWebSocket(Original, config, report);
  target[INSTALLED] = config;
  return config;
}

/**
 * `text` with the installed token's values replaced.
 * @param text - Text about to be printed.
 * @param target - The globals the token was installed on.
 * @returns The redacted text (unchanged when no token is installed).
 */
export function redactCfAccess(text: string, target: object = globalThis): string {
  const config = (target as { [INSTALLED]?: CfAccessConfig })[INSTALLED];
  return config ? config.redact(text) : text;
}
