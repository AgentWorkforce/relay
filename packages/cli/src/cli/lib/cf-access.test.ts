import fs from 'node:fs';
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { inspect } from 'node:util';

import { afterEach, describe, expect, it, vi } from 'vitest';
import { WebSocketServer } from 'ws';
import os from 'node:os';
import { loadLocalEnv } from './local-env.js';

import {
  blockedMessage,
  CfAccessConfig,
  CfAccessConfigError,
  classifyRefusedUpgrade,
  CLIENT_ID_ENV,
  CLIENT_SECRET_ENV,
  CLIENT_SECRET_FILE_ENV,
  CloudflareAccessBlockedError,
  createCfAccessFetch,
  createCfAccessWebSocket,
  hasAccessTitle,
  installCfAccess,
  isAccessBlock,
  ORIGINS_ENV,
  redactCfAccess,
} from './cf-access.js';

const ID = 'synthetic-id.access';
const CLIENT_ID_HEADER_LOWER = 'cf-access-client-id';
const SECRET = 'synthetic-secret-value';

/** A real Access 403 page head, shared with relay-node's tests. */
const ACCESS_PAGE = fs.readFileSync(
  path.resolve(
    path.dirname(fileURLToPath(import.meta.url)),
    '../../../../../crates/relay-node/tests/fixtures/cloudflare-access/403-head.html'
  ),
  'utf8'
);

function readFile(file: string): string {
  if (file === '/synthetic/secret') return `${SECRET}\n`;
  if (file === '/synthetic/empty') return '\n';
  throw new Error('ENOENT');
}

function load(env: Record<string, string>, site?: string): CfAccessConfig | undefined {
  return CfAccessConfig.load({ env, readFile, site });
}

function loadError(env: Record<string, string>, site?: string): CfAccessConfigError {
  try {
    load(env, site);
  } catch (err) {
    if (err instanceof CfAccessConfigError) return err;
    throw err;
  }
  throw new Error('expected a configuration error');
}

const TOKEN = { [CLIENT_ID_ENV]: ID, [CLIENT_SECRET_ENV]: SECRET };

function siteConfig(): CfAccessConfig {
  return load(TOKEN, 'https://relay.example.test')!;
}

function originsConfig(origins: string): CfAccessConfig {
  return load({ ...TOKEN, [ORIGINS_ENV]: origins })!;
}

describe('CfAccessConfig.load', () => {
  it('uses an accepted project pair without placing its origins or secrets in process.env', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-cf-pair-'));
    try {
      fs.writeFileSync(
        path.join(folder, '.env'),
        `${ORIGINS_ENV}=https://api.example.test\n${CLIENT_ID_ENV}=${ID}\n${CLIENT_SECRET_ENV}=${SECRET}\n`
      );
      const env: NodeJS.ProcessEnv = {};
      loadLocalEnv(folder, env);
      expect(env).toEqual({});
      expect(CfAccessConfig.load({ env })?.headersFor('https://api.example.test/v1')).toEqual([
        ['CF-Access-Client-Id', ID],
        ['CF-Access-Client-Secret', SECRET],
      ]);
    } finally {
      fs.rmSync(folder, { recursive: true, force: true });
    }
  });
  it('is unset when no variable is set, and blank values count as unset', () => {
    expect(load({})).toBeUndefined();
    expect(load({ [CLIENT_ID_ENV]: ' ', [CLIENT_SECRET_ENV]: '' })).toBeUndefined();
    expect(load({ [ORIGINS_ENV]: 'https://api.example.test' })).toBeUndefined();
  });

  it('needs the id and a secret together', () => {
    expect(loadError({ [CLIENT_ID_ENV]: ID }).kind).toBe('id_without_secret');
    expect(loadError({ [CLIENT_SECRET_ENV]: SECRET }).kind).toBe('secret_without_id');
    expect(loadError({ [CLIENT_SECRET_FILE_ENV]: '/synthetic/secret' }).kind).toBe('secret_without_id');
    expect(loadError({ ...TOKEN, [CLIENT_SECRET_FILE_ENV]: '/synthetic/secret' }).kind).toBe(
      'secret_and_secret_file'
    );
  });

  it('reads the secret from a file, and refuses an unreadable or empty one', () => {
    const config = load(
      { [CLIENT_ID_ENV]: ID, [CLIENT_SECRET_FILE_ENV]: ' /synthetic/secret ' },
      'https://relay.example.test'
    )!;
    expect(config.headersFor('https://relay.example.test/v1')).toEqual([
      ['CF-Access-Client-Id', ID],
      ['CF-Access-Client-Secret', SECRET],
    ]);
    expect(loadError({ [CLIENT_ID_ENV]: ID, [CLIENT_SECRET_FILE_ENV]: '/synthetic/missing' }).kind).toBe(
      'secret_file_unreadable'
    );
    expect(loadError({ [CLIENT_ID_ENV]: ID, [CLIENT_SECRET_FILE_ENV]: '/synthetic/empty' }).kind).toBe(
      'secret_file_unreadable'
    );
  });

  it('refuses a value that is not a header value, naming the variable only', () => {
    const id = loadError(
      { [CLIENT_ID_ENV]: 'has space', [CLIENT_SECRET_ENV]: SECRET },
      'https://r.example.test'
    );
    expect(id.kind).toBe('invalid_value');
    expect(id.message).toContain(CLIENT_ID_ENV);
    expect(id.message).not.toContain('has space');
    const secret = loadError(
      { [CLIENT_ID_ENV]: ID, [CLIENT_SECRET_ENV]: 'sécret' },
      'https://r.example.test'
    );
    expect(secret.message).toContain(CLIENT_SECRET_ENV);
    expect(secret.message).not.toContain('sécret');
  });

  it('reports a bad origin entry by its position, never its value', () => {
    const error = loadError({
      ...TOKEN,
      [ORIGINS_ENV]: 'https://ok.example.test,,https://user:pw@x.example.test',
    });
    expect(error.kind).toBe('invalid_origin');
    expect(error.position).toBe(3);
    expect(error.message).toContain('entry 3');
    expect(error.message).not.toContain('pw');
    for (const bad of [
      'http://plain.example.test',
      'https://x.example.test/path',
      'https://x.example.test/?',
      'https://x.example.test#frag',
      'ftp://x.example.test',
      'wss://x.example.test',
      'not a url',
    ]) {
      expect(loadError({ ...TOKEN, [ORIGINS_ENV]: bad }).position).toBe(1);
    }
  });

  it('the standard build refuses a token with no origins', () => {
    const error = loadError(TOKEN);
    expect(error.kind).toBe('no_origins');
    expect(error.message).toContain(ORIGINS_ENV);
  });
});

describe('scoping', () => {
  it('a site build sends the token to the site and its api, cast and history hosts only', () => {
    const config = siteConfig();
    for (const url of [
      'https://relay.example.test/x',
      'https://api.relay.example.test/v1',
      'https://cast.relay.example.test',
      'wss://cast.relay.example.test/v1/ws?token=t',
      'https://history.relay.example.test:443/v1/turns',
      'https://RELAY.example.test',
    ]) {
      expect(config.admits(url), url).toBe(true);
    }
    for (const url of [
      'https://files.relay.example.test',
      'https://x.api.relay.example.test',
      'https://blog.relay.example.test',
      'https://relay.example.test.evil.test',
      'https://evilrelay.example.test',
      'https://relay.example.test:8443',
      'http://relay.example.test',
      'ws://relay.example.test',
      'https://agentrelay.com',
      'not a url',
    ]) {
      expect(config.admits(url), url).toBe(false);
      expect(config.headersFor(url)).toEqual([]);
    }
  });

  it('listed origins are exact, in every build', () => {
    const config = originsConfig(' https://api.example.test , https://cast.example.test:8443 ');
    expect(config.admits('https://api.example.test/v1')).toBe(true);
    expect(config.admits('wss://cast.example.test:8443/ws')).toBe(true);
    expect(config.admits('https://cast.example.test')).toBe(false);
    expect(config.admits('https://history.api.example.test')).toBe(false);
    expect(config.admits('https://example.test')).toBe(false);
  });

  it('a loopback site admits only itself, over http', () => {
    const config = load(TOKEN, 'http://127.0.0.1:4000')!;
    expect(config.admits('http://127.0.0.1:4000/v1')).toBe(true);
    expect(config.admits('ws://127.0.0.1:4000/ws')).toBe(true);
    expect(config.admits('http://127.0.0.1:4001')).toBe(false);
    expect(config.admits('http://api.localhost:4000')).toBe(false);
    expect(originsConfig('http://localhost:3000').admits('http://localhost:3000')).toBe(true);
  });
});

describe('redaction', () => {
  it('never prints either value', () => {
    const config = siteConfig();
    for (const text of [String(config), inspect(config), JSON.stringify({ config })]) {
      expect(text).not.toContain(ID);
      expect(text).not.toContain(SECRET);
    }
    expect(config.redact(`id=${ID} secret=${SECRET}`)).toBe('id=[redacted] secret=[redacted]');
    for (const error of [
      loadError({ [CLIENT_ID_ENV]: ID }),
      loadError({ [CLIENT_SECRET_ENV]: SECRET }),
      loadError(TOKEN),
    ]) {
      expect(error.message).not.toContain(ID);
      expect(error.message).not.toContain(SECRET);
    }
    expect(blockedMessage(config, 'https://relay.example.test/ws?token=t')).not.toContain('token=t');
  });
});

describe('Access-block detection', () => {
  it('recognizes the login redirect and the real Access page', () => {
    const url = 'https://relay.example.test/v1/x';
    expect(
      isAccessBlock(url, 302, 'https://team.cloudflareaccess.com/cdn-cgi/access/login/x', null, '')
    ).toBe(true);
    expect(isAccessBlock(url, 302, '/cdn-cgi/access/login/relay.example.test?x=1', null, '')).toBe(true);
    expect(isAccessBlock(url, 403, null, 'cloudflare', ACCESS_PAGE)).toBe(true);
    expect(hasAccessTitle(ACCESS_PAGE)).toBe(true);
  });

  it('does not mistake look-alikes for Access', () => {
    const url = 'https://relay.example.test/v1/x';
    expect(isAccessBlock(url, 302, 'https://cloudflareaccess.com.evil.test/login', null, '')).toBe(false);
    expect(isAccessBlock(url, 302, '/login', null, '')).toBe(false);
    expect(isAccessBlock(url, 302, null, null, '')).toBe(false);
    expect(isAccessBlock(url, 403, null, 'nginx', ACCESS_PAGE)).toBe(false);
    expect(isAccessBlock(url, 403, null, 'cloudflare', '<title>Attention Required</title>')).toBe(false);
    expect(isAccessBlock(url, 401, null, 'cloudflare', ACCESS_PAGE)).toBe(false);
    expect(isAccessBlock(url, 403, null, 'cloudflare', '<p>Cloudflare Access</p>')).toBe(false);
  });

  it('names the origin and what to check', () => {
    expect(blockedMessage(undefined, 'https://relay.example.test/a?b')).toBe(
      `blocked by Cloudflare Access at https://relay.example.test:443: set ${CLIENT_ID_ENV} and ${CLIENT_SECRET_ENV} to a service token the site's Access policy admits`
    );
    expect(blockedMessage(siteConfig(), 'https://other.example.test')).toContain(
      `the service token is not sent there; add the origin to ${ORIGINS_ENV}`
    );
    expect(blockedMessage(siteConfig(), 'wss://cast.relay.example.test/ws')).toBe(
      `blocked by Cloudflare Access at https://cast.relay.example.test:443: the site refused the service token in ${CLIENT_ID_ENV}; check that its Access application has a Service Auth policy for that token`
    );
  });
});

type Handler = (req: http.IncomingMessage, res: http.ServerResponse) => void;

const servers: http.Server[] = [];

async function serve(handler: Handler): Promise<{ origin: string; requests: http.IncomingMessage[] }> {
  const requests: http.IncomingMessage[] = [];
  const server = http.createServer((req, res) => {
    requests.push(req);
    handler(req, res);
  });
  servers.push(server);
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  return { origin: `http://127.0.0.1:${(server.address() as AddressInfo).port}`, requests };
}

afterEach(async () => {
  await Promise.all(
    servers.splice(0).map(
      (server) =>
        new Promise<void>((resolve) => {
          server.closeAllConnections();
          server.close(() => resolve());
        })
    )
  );
});

describe('createCfAccessFetch', () => {
  it('sends the token to the site only, and follows no redirect while carrying it', async () => {
    const other = await serve((_req, res) => res.end('elsewhere'));
    const site = await serve((req, res) => {
      if (req.url === '/redirect') {
        res.writeHead(302, { location: `${other.origin}/landing` }).end();
      } else {
        res.end('ok');
      }
    });
    const config = load(TOKEN, site.origin)!;
    const report = vi.fn();
    const cfFetch = createCfAccessFetch(globalThis.fetch, config, report);

    const ok = await cfFetch(`${site.origin}/v1`, { headers: { authorization: 'Bearer x' } });
    expect(await ok.text()).toBe('ok');
    expect(site.requests[0]!.headers['cf-access-client-id']).toBe(ID);
    expect(site.requests[0]!.headers['cf-access-client-secret']).toBe(SECRET);
    expect(site.requests[0]!.headers.authorization).toBe('Bearer x');

    const redirected = await cfFetch(new Request(`${site.origin}/redirect`));
    expect(redirected.status).toBe(302);
    expect(other.requests).toHaveLength(0);

    await expect(cfFetch(`${site.origin}/redirect`, { redirect: 'error' })).rejects.toThrow(TypeError);
    expect(other.requests).toHaveLength(0);

    const plain = await cfFetch(`${other.origin}/direct`);
    expect(await plain.text()).toBe('elsewhere');
    expect(other.requests[0]!.headers['cf-access-client-id']).toBeUndefined();
    expect(report).not.toHaveBeenCalled();
  });

  it('a request without the token follows redirects as before', async () => {
    const site = await serve((_req, res) => res.end('ok'));
    const other = await serve((_req, res) =>
      res.writeHead(302, { location: `${site.origin}/landing` }).end()
    );
    const config = load(TOKEN, site.origin)!;
    const response = await createCfAccessFetch(globalThis.fetch, config)(`${other.origin}/start`);
    expect(response.redirected).toBe(true);
    expect(await response.text()).toBe('ok');
  });

  it('turns the Access page into an actionable error, reported', async () => {
    const site = await serve((_req, res) => {
      res.writeHead(403, { server: 'cloudflare', 'content-type': 'text/html' }).end(ACCESS_PAGE);
    });
    const config = load(TOKEN, site.origin)!;
    const report = vi.fn();
    const error = await createCfAccessFetch(
      globalThis.fetch,
      config,
      report
    )(`${site.origin}/v1?token=t`).catch((err: unknown) => err);
    expect(error).toBeInstanceOf(CloudflareAccessBlockedError);
    expect((error as Error).message).toBe(blockedMessage(config, site.origin));
    expect((error as Error).message).not.toContain('token=t');
    expect(report).toHaveBeenCalledWith((error as Error).message);
  });

  it('turns the Access login redirect into an actionable error', async () => {
    const site = await serve((_req, res) => {
      res.writeHead(302, { location: '/cdn-cgi/access/login/relay?redirect_url=%2F' }).end();
    });
    const config = load(TOKEN, site.origin)!;
    await expect(createCfAccessFetch(globalThis.fetch, config)(`${site.origin}/v1`)).rejects.toThrow(
      /^blocked by Cloudflare Access at http:\/\/127\.0\.0\.1:\d+: the site refused the service token/
    );
  });

  it('a Cloudflare 403 with a body over 64 KiB does not hang, and stays readable', async () => {
    const chunk = 'x'.repeat(16 * 1024);
    const site = await serve((_req, res) => {
      res.writeHead(403, { server: 'cloudflare', 'content-type': 'text/html' });
      // Many chunks, 160 KiB in all, and no Access title.
      for (let i = 0; i < 10; i += 1) res.write(chunk);
      res.end();
    });
    const config = load(TOKEN, site.origin)!;
    const response = await createCfAccessFetch(globalThis.fetch, config)(`${site.origin}/v1`);
    expect(response.status).toBe(403);
    expect((await response.text()).length).toBe(10 * chunk.length);
  });

  it('a large Access page is still recognized', async () => {
    const site = await serve((_req, res) => {
      res.writeHead(403, { server: 'cloudflare', 'content-type': 'text/html' });
      res.write(ACCESS_PAGE);
      for (let i = 0; i < 10; i += 1) res.write('y'.repeat(16 * 1024));
      res.end();
    });
    const config = load(TOKEN, site.origin)!;
    await expect(createCfAccessFetch(globalThis.fetch, config)(`${site.origin}/v1`)).rejects.toBeInstanceOf(
      CloudflareAccessBlockedError
    );
  });

  it('gives up reading a short Cloudflare 403 page that never finishes', async () => {
    const site = await serve((_req, res) => {
      res.writeHead(403, { server: 'cloudflare', 'content-type': 'text/html' });
      res.write('<html><head>');
      // Never ends.
    });
    const config = load(TOKEN, site.origin)!;
    const started = Date.now();
    const response = await createCfAccessFetch(globalThis.fetch, config, undefined, 100)(`${site.origin}/v1`);
    expect(response.status).toBe(403);
    expect(Date.now() - started).toBeLessThan(2_000);
    void response.body?.cancel();
  });

  it("takes Request and URL inputs, keeping a Request's own headers", async () => {
    const site = await serve((_req, res) => res.end('ok'));
    const config = load(TOKEN, site.origin)!;
    const cfFetch = createCfAccessFetch(globalThis.fetch, config);
    await cfFetch(new URL('/from-url', site.origin));
    await cfFetch(new Request(`${site.origin}/from-request`, { headers: { 'x-own': 'kept' } }));
    expect(site.requests.map((req) => req.url)).toEqual(['/from-url', '/from-request']);
    for (const req of site.requests) expect(req.headers['cf-access-client-id']).toBe(ID);
    expect(site.requests[1]!.headers['x-own']).toBe('kept');
  });

  it('a 403 that is not Access passes through', async () => {
    const site = await serve((_req, res) =>
      res.writeHead(403, { server: 'cloudflare' }).end('{"error":"no"}')
    );
    const config = load(TOKEN, site.origin)!;
    const response = await createCfAccessFetch(globalThis.fetch, config)(`${site.origin}/v1`);
    expect(response.status).toBe(403);
    expect(await response.text()).toBe('{"error":"no"}');
  });
});

describe('createCfAccessWebSocket', () => {
  async function wsServer(): Promise<{ origin: string; upgrades: http.IncomingMessage[] }> {
    const upgrades: http.IncomingMessage[] = [];
    const { origin } = await serve((_req, res) => res.end());
    const server = servers[servers.length - 1]!;
    const wss = new WebSocketServer({ noServer: true });
    server.on('upgrade', (req, socket, head) => {
      upgrades.push(req);
      wss.handleUpgrade(req, socket, head, (ws) => ws.close());
    });
    return { origin: origin.replace('http:', 'ws:'), upgrades };
  }

  it('carries the token on the upgrade to the site only', async () => {
    const { origin, upgrades } = await wsServer();
    const config = load(TOKEN, origin.replace('ws:', 'http:'))!;
    const Original = vi.fn();
    const Ws = createCfAccessWebSocket(Original as never, config);
    const socket = new Ws(`${origin}/v1/ws?token=t`);
    await new Promise<void>((resolve, reject) => {
      socket.onopen = () => resolve();
      socket.onerror = () => reject(new Error('upgrade failed'));
    });
    socket.close();
    expect(upgrades[0]!.headers['cf-access-client-id']).toBe(ID);
    expect(upgrades[0]!.headers['cf-access-client-secret']).toBe(SECRET);
    expect(Original).not.toHaveBeenCalled();

    new Ws('wss://elsewhere.example.test/ws', ['p']);
    expect(Original).toHaveBeenCalledWith('wss://elsewhere.example.test/ws', ['p']);
  });

  it("keeps the caller's headers and protocols from an init object, as the observer passes", async () => {
    const { origin, upgrades } = await wsServer();
    const config = load(TOKEN, origin.replace('ws:', 'http:'))!;
    const Ws = createCfAccessWebSocket(vi.fn() as never, config);
    const socket = new Ws(`${origin}/v1/observer`, {
      protocols: ['relay'],
      headers: { authorization: 'Bearer observer', [CLIENT_ID_HEADER_LOWER]: 'spoofed' },
    });
    await new Promise<void>((resolve, reject) => {
      socket.onopen = () => resolve();
      socket.onerror = () => reject(new Error('upgrade failed'));
    });
    socket.close();
    expect(upgrades[0]!.headers.authorization).toBe('Bearer observer');
    expect(upgrades[0]!.headers['cf-access-client-id']).toBe(ID);
    expect(upgrades[0]!.headers['cf-access-client-secret']).toBe(SECRET);
    expect(upgrades[0]!.headers['sec-websocket-protocol']).toBe('relay');
  });

  it('gives up reading a refused upgrade body that never ends', async () => {
    const { origin } = await serve((_req, res) => {
      res.writeHead(403, { server: 'cloudflare', 'content-type': 'text/html' });
      res.write('<html><head>');
      // Never ends.
    });
    const response = await new Promise<http.IncomingMessage>((resolve) => http.get(`${origin}/ws`, resolve));
    const started = Date.now();
    await expect(classifyRefusedUpgrade(`${origin}/ws`, response, 100)).resolves.toBe(false);
    expect(Date.now() - started).toBeLessThan(2_000);
  });

  it('reports an Access block on the upgrade and fails the socket', async () => {
    const { origin } = await serve((_req, res) => {
      res.writeHead(403, { server: 'cloudflare', 'content-type': 'text/html' }).end(ACCESS_PAGE);
    });
    const config = load(TOKEN, origin)!;
    const report = vi.fn();
    const Ws = createCfAccessWebSocket(vi.fn() as never, config, report);
    const socket = new Ws(`${origin.replace('http:', 'ws:')}/v1/ws?token=t`);
    await new Promise<void>((resolve) => {
      socket.onclose = () => resolve();
    });
    expect(report).toHaveBeenCalledTimes(1);
    expect(report.mock.calls[0]![0]).toBe(blockedMessage(config, origin));
  });

  it('does not follow a redirect on the upgrade', async () => {
    const other = await wsServer();
    const { origin } = await serve((_req, res) =>
      res.writeHead(302, { location: `${other.origin}/ws` }).end()
    );
    const config = load(TOKEN, origin)!;
    const report = vi.fn();
    const socket = new (createCfAccessWebSocket(vi.fn() as never, config, report))(
      `${origin.replace('http:', 'ws:')}/ws`
    );
    await new Promise<void>((resolve) => {
      socket.onclose = () => resolve();
    });
    expect(other.upgrades).toHaveLength(0);
    expect(report).not.toHaveBeenCalled();
  });
});

describe('installCfAccess', () => {
  it('changes nothing when no token is set', () => {
    const fetchImpl = vi.fn() as unknown as typeof fetch;
    const WebSocketImpl = vi.fn();
    const target = { fetch: fetchImpl, WebSocket: WebSocketImpl };
    const writeErr = vi.fn();
    expect(installCfAccess({ env: {}, target, writeErr })).toBeUndefined();
    expect(target.fetch).toBe(fetchImpl);
    expect(target.WebSocket).toBe(WebSocketImpl);
    expect(writeErr).not.toHaveBeenCalled();
    expect(redactCfAccess(`x ${SECRET}`, target)).toBe(`x ${SECRET}`);
  });

  it('warns when origins are set without a token', () => {
    const target = { fetch: vi.fn() as unknown as typeof fetch };
    const writeErr = vi.fn();
    installCfAccess({ env: { [ORIGINS_ENV]: 'https://api.example.test' }, target, writeErr });
    expect(writeErr).toHaveBeenCalledWith(
      expect.stringContaining(`${ORIGINS_ENV} is set but no Cloudflare Access`)
    );
  });

  it('reports a block once per process', async () => {
    const site = await serve((_req, res) => {
      res.writeHead(403, { server: 'cloudflare', 'content-type': 'text/html' }).end(ACCESS_PAGE);
    });
    const target: { fetch?: typeof fetch } = { fetch: globalThis.fetch };
    const writeErr = vi.fn();
    installCfAccess({ env: { ...TOKEN, [ORIGINS_ENV]: site.origin }, target, writeErr });
    await expect(target.fetch!(`${site.origin}/a`)).rejects.toBeInstanceOf(CloudflareAccessBlockedError);
    await expect(target.fetch!(`${site.origin}/b`)).rejects.toBeInstanceOf(CloudflareAccessBlockedError);
    expect(writeErr).toHaveBeenCalledTimes(1);
    expect(writeErr.mock.calls[0]![0]).toContain('blocked by Cloudflare Access at');
  });

  it('throws on an unusable configuration', () => {
    expect(() => installCfAccess({ env: { [CLIENT_ID_ENV]: ID }, target: {} })).toThrow(CfAccessConfigError);
  });

  it('wraps fetch and WebSocket once when a token is set', () => {
    const fetchImpl = vi.fn() as unknown as typeof fetch;
    const target: { fetch?: typeof fetch; WebSocket?: unknown } = { fetch: fetchImpl, WebSocket: vi.fn() };
    const env = { ...TOKEN, [ORIGINS_ENV]: 'https://api.example.test' };
    const config = installCfAccess({ env, target });
    expect(config).toBeInstanceOf(CfAccessConfig);
    const wrapped = target.fetch;
    expect(wrapped).not.toBe(fetchImpl);
    expect(installCfAccess({ env, target })).toBe(config);
    expect(target.fetch).toBe(wrapped);
    expect(redactCfAccess(`x ${SECRET}`, target)).toBe('x [redacted]');
  });
});
