import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { promisify } from 'node:util';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { CoreClosedError } from './errors.js';
import {
  DownloadHttpError,
  ensureObserveBinary,
  ensureReleaseBinary,
  type ReleasePlatform,
} from './install.js';
import {
  Watcher,
  isActive,
  watchSessions,
  type CoreState,
  type Session,
  type SessionWatcher,
  type SessionWorkStatus,
} from './observe.js';

const launched = vi.hoisted((): string[] => []);
// Records what `promisify(execFile)` starts, and starts it.
vi.mock('node:child_process', async (importOriginal) => {
  const original = await importOriginal<typeof import('node:child_process')>();
  const run = promisify(original.execFile);
  const execFile = Object.assign(
    (...args: Parameters<typeof original.execFile>) => original.execFile(...args),
    {
      [promisify.custom]: (...args: Parameters<typeof run>) => {
        launched.push(args[0]);
        return run(...args);
      },
    }
  );
  return { ...original, execFile };
});

/** An executable that stands in for `agent-relay-node`. */
function script(file: string, body: string): string {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, `#!${process.execPath}\n${body}`, { mode: 0o755 });
  return file;
}

describe('isActive', () => {
  const session = (fields: Partial<Session>, work?: Partial<SessionWorkStatus>): Session => ({
    target: { kind: 'codex', id: 'a' },
    title: 'One',
    project: null,
    directory: null,
    live: false,
    running: true,
    updated_at_ms: null,
    ...fields,
    work_status: work && {
      state: 'unknown',
      source: 'unknown',
      observed_at_ms: null,
      stale: false,
      revision: 1,
      ...work,
    },
  });

  it.each<[string, boolean, Session]>([
    ['can take a message', true, session({ live: true })],
    ['can take a message, from a core that omits running', true, session({ live: true, running: undefined })],
    ['reports a state', true, session({}, { state: 'working' })],
    ['reports a state added later', true, session({}, { state: 'dreaming' })],
    ['has a question open', true, session({}, { has_pending_question: true })],
    ['is only listed, like old history', false, session({}, { state: 'unknown' })],
    ['has no work status', false, session({})],
    ['has only old evidence', false, session({}, { state: 'working', stale: true })],
    ['has ended', false, session({ running: false })],
    ['is known from a status report', true, session({ running: false }, { state: 'in_progress' })],
  ])('a session that %s: %s', (_, expected, given) => {
    expect(isActive(given)).toBe(expected);
  });
});

describe.skipIf(process.platform === 'win32')('observe', () => {
  let dir: string;
  const watchers: SessionWatcher[] = [];
  const keep = <T extends SessionWatcher>(watcher: T): T => {
    watchers.push(watcher);
    return watcher;
  };

  beforeEach(() => {
    dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ob-'));
  });

  afterEach(() => {
    for (const watcher of watchers.splice(0)) watcher.close();
    fs.rmSync(dir, { recursive: true, force: true });
  });

  const streaming = `
    const fs = require('node:fs');
    const say = (value) => console.log(JSON.stringify(value));
    fs.writeFileSync(process.env.ARGS_FILE, JSON.stringify(process.argv.slice(2)));
    say({ event: 'core', state: 'connected', source: 'observer', version: '1.0.0', pid: process.pid });
    say({ event: 'later', anything: true });
    say({ event: 'sessions', sessions: [{ target: { kind: 'codex', id: 'a' }, title: 'One' }] });
    require('node:readline').createInterface({ input: process.stdin })
      .on('line', (line) => {
        const { id, method, target, include } = JSON.parse(line);
        if (target.id === 'crash') process.exit(3);
        if (target.id === 'gone') say({ id, error: { kind: 'not_found', message: 'No such session.' } });
        else if (include) say({ id, result: { tasks: [{ title: method + ':' + include, status: 'pending' }] } });
        else say({ id, result: { action: 'open_link', url: method + ':' + target.kind + ':' + target.id } });
      })
      .on('close', () => { fs.writeFileSync(process.env.ARGS_FILE + '.closed', ''); process.exit(0); });
  `;

  const watchStreaming = (core?: 'existing') => {
    const argsFile = path.join(dir, 'args');
    const binary = script(path.join(dir, 'node'), streaming);
    const env = { ...process.env, ARGS_FILE: argsFile };
    return { argsFile, watcher: keep(watchSessions({ binary, env, core, socket: '/s' })) };
  };

  it('reports the core and sessions, answers requests and stops on close', async () => {
    const { watcher, argsFile } = watchStreaming('existing');
    expect(watcher.sessions).toBeUndefined();
    const titles: string[][] = [];
    watcher.onSessions(() => {
      throw new Error('a broken listener');
    });
    watcher.onSessions((sessions) => titles.push(sessions.map((session) => session.title)));
    await vi.waitFor(() => expect(titles).toEqual([['One']]));
    expect(watcher.core).toMatchObject({ state: 'connected', source: 'observer' });
    expect(JSON.parse(fs.readFileSync(argsFile, 'utf8'))).toEqual([
      'observe',
      '--core',
      'existing',
      '--socket',
      '/s',
    ]);

    const late: number[] = [];
    watcher.onSessions((sessions) => late.push(sessions.length));
    expect(late).toEqual([1]);

    await expect(watcher.navigation({ kind: 'codex', id: 'a' })).resolves.toMatchObject({
      url: 'navigation:codex:a',
    });
    await expect(watcher.surfaces({ kind: 'codex', id: 'a' })).resolves.toMatchObject({
      url: 'surfaces:codex:a',
    });
    await expect(watcher.details({ kind: 'codex', id: 'a' }, ['tasks', 'usage'])).resolves.toEqual({
      tasks: [{ title: 'details:tasks,usage', status: 'pending' }],
    });
    await expect(watcher.surfaces({ kind: 'codex', id: 'gone' })).rejects.toMatchObject({
      code: 'not_found',
    });

    watcher.close();
    await vi.waitFor(() => expect(fs.existsSync(`${argsFile}.closed`)).toBe(true));
    await expect(watcher.surfaces({ kind: 'codex', id: 'a' })).rejects.toBeInstanceOf(CoreClosedError);
  });

  it('keeps the last sessions and restarts when the command dies', async () => {
    const { watcher } = watchStreaming();
    const states: string[] = [];
    watcher.onCore((core) => states.push(core.state));
    await vi.waitFor(() => expect(watcher.sessions).toHaveLength(1));
    await expect(watcher.surfaces({ kind: 'codex', id: 'crash' })).rejects.toBeInstanceOf(CoreClosedError);
    await vi.waitFor(() => expect(watcher.core.state).toBe('unavailable'));
    expect(watcher.sessions).toHaveLength(1);
    await vi.waitFor(() => expect(watcher.core.state).toBe('connected'), { timeout: 5_000 });
    expect(states).toEqual(['starting', 'connected', 'unavailable', 'connected']);
  });

  it('reports why there is no binary instead of throwing', async () => {
    const watcher = keep(new Watcher({}, async () => ({ reason: 'offline' })));
    await vi.waitFor(() =>
      expect(watcher.core).toEqual<CoreState>({
        state: 'unavailable',
        reason: 'not_installed',
        message: 'offline',
      })
    );
    const missing = keep(watchSessions({ binary: path.join(dir, 'missing') }));
    await vi.waitFor(() => expect(missing.core).toMatchObject({ reason: 'not_started' }));
    const invalid = keep(watchSessions({ binary: 'bad\0path' }));
    await vi.waitFor(() => expect(invalid.core).toMatchObject({ reason: 'not_started' }));
  });

  it('reports a version check that fails instead of throwing', async () => {
    const result = await ensureReleaseBinary({
      version: '2.0.0',
      target: script(path.join(dir, 'node'), ''),
      asset: 'a',
      url: 'https://example.invalid/a',
      unsupported: '',
      description: 'a',
      download: async () => new Uint8Array(),
      readVersion: async () => {
        throw new Error('no answer');
      },
      progress: () => {},
    });
    expect(result).toEqual({ status: 'failed', reason: 'no answer' });
  });

  it('stops looking for a binary when closed', async () => {
    let signal: AbortSignal | undefined;
    const watcher = new Watcher({}, async (input) => {
      signal = input.signal;
      return new Promise(() => {});
    });
    expect(signal?.aborted).toBe(false);
    watcher.close();
    expect(signal?.aborted).toBe(true);
  });

  describe('ensureObserveBinary', () => {
    const platform: ReleasePlatform = { platform: 'linux', arch: 'x64', musl: false };
    const node = (file: string, version: string) =>
      script(file, `console.log('agent-relay-node ${version}')`);
    const offline = async (url: string): Promise<Uint8Array> => {
      throw new DownloadHttpError(url, 404);
    };
    const find = (extra: object = {}) =>
      ensureObserveBinary({
        env: { AGENT_RELAY_HOME: dir },
        version: '2.0.0',
        platform,
        download: offline,
        ...extra,
      });

    it('uses AGENT_RELAY_NODE_PATH, then an installed binary that is new enough', async () => {
      await expect(find({ env: { AGENT_RELAY_NODE_PATH: '/x' } })).resolves.toEqual({ binary: '/x' });
      const binary = node(path.join(dir, 'bin', 'agent-relay-node'), '2.1.0');
      await expect(find()).resolves.toEqual({ binary });
    });

    it('downloads beside an older installed binary and leaves that one alone', async () => {
      const older = node(path.join(dir, 'bin', 'agent-relay-node'), '1.9.0');
      const release = fs.readFileSync(node(path.join(dir, 'release'), '2.0.0'));
      const { createHash } = await import('node:crypto');
      const urls: string[] = [];
      const download = async (url: string) => {
        urls.push(url);
        return url.endsWith('.sha256')
          ? Buffer.from(createHash('sha256').update(release).digest('hex'))
          : release;
      };
      const onDownload = vi.fn();
      const binary = path.join(dir, 'observe', 'agent-relay-node');
      await expect(find({ download, onDownload })).resolves.toEqual({ binary });
      expect(onDownload).toHaveBeenCalledOnce();
      expect(urls[1]).toBe(
        'https://github.com/AgentWorkforce/relay/releases/download/v2.0.0/agent-relay-node-2.0.0-linux-x64'
      );
      expect(fs.readFileSync(older, 'utf8')).toContain('1.9.0');
      await expect(find()).resolves.toEqual({ binary });
    });

    it('checks versions with the environment it is given', async () => {
      const file = path.join(dir, 'bin', 'agent-relay-node');
      script(file, `if (process.env.NEEDED) console.log('agent-relay-node 2.0.0')`);
      await expect(find()).resolves.toHaveProperty('reason');
      const env = { AGENT_RELAY_HOME: dir, NEEDED: '1' };
      await expect(find({ env })).resolves.toEqual({ binary: file });
    });

    it('stops a version check and a download when aborted, and installs nothing', async () => {
      const wait = 'setTimeout(() => {}, 60_000)';
      const slow = script(path.join(dir, 'bin', 'agent-relay-node'), wait);
      const own = script(path.join(dir, 'observe', 'agent-relay-node'), wait);
      launched.length = 0;
      const checking = new AbortController();
      const checked = find({ install: false, signal: checking.signal });
      checking.abort();
      await expect(checked).resolves.toHaveProperty('reason');
      expect(launched).toEqual([slow]);
      fs.rmSync(slow);
      fs.rmSync(path.dirname(own), { recursive: true });

      const downloading = new AbortController();
      const download = vi.fn(async () => {
        downloading.abort();
        return Buffer.from('0'.repeat(64));
      });
      await expect(find({ download, signal: downloading.signal })).resolves.toHaveProperty('reason');
      expect(fs.existsSync(path.join(dir, 'observe'))).toBe(false);
    });

    it.each([
      ['whose checksum differs', '0'.repeat(64), 'SHA-256 mismatch'],
      ['that does not run', undefined, 'does not run on this machine'],
    ])('does not download a binary %s again', async (_, sum, reason) => {
      const { createHash } = await import('node:crypto');
      const body = Buffer.from(`#!${process.execPath}\nprocess.exit(1)`);
      const digest = sum ?? createHash('sha256').update(body).digest('hex');
      const download = vi.fn(async (url: string) => (url.endsWith('.sha256') ? Buffer.from(digest) : body));
      const failed = { reason: expect.stringContaining(reason) };
      await expect(find({ download })).resolves.toEqual(failed);
      await expect(find({ download })).resolves.toEqual(failed);
      expect(download).toHaveBeenCalledTimes(2);
      // Neither the binary nor a partial download is left behind.
      const left = fs.readdirSync(dir, { recursive: true }).map(String);
      expect(left.filter((name) => name.includes('agent-relay-node'))).toEqual([]);
      // One that is installed meanwhile is still found.
      const binary = node(path.join(dir, 'bin', 'agent-relay-node'), '2.0.0');
      await expect(find({ download })).resolves.toEqual({ binary });
    });

    it('downloads again, but not at once, when the file could not be saved', async () => {
      const { createHash } = await import('node:crypto');
      const body = Buffer.from(`#!${process.execPath}\nconsole.log('agent-relay-node 2.0.0')`);
      const digest = createHash('sha256').update(body).digest('hex');
      const download = vi.fn(async (url: string) => (url.endsWith('.sha256') ? Buffer.from(digest) : body));
      const blocked = path.join(dir, 'observe');
      fs.writeFileSync(blocked, '');
      await expect(find({ download })).resolves.toEqual({ reason: expect.any(String) });
      fs.rmSync(blocked);
      await expect(find({ download })).resolves.toEqual({ reason: expect.any(String) });
      expect(download).toHaveBeenCalledTimes(2);
      const later = Date.now() + 11 * 60_000;
      const clock = vi.spyOn(Date, 'now').mockReturnValue(later);
      try {
        await expect(find({ download })).resolves.toEqual({ binary: path.join(blocked, 'agent-relay-node') });
      } finally {
        clock.mockRestore();
      }
    });

    it('says why it has none, and downloads nothing with install: false', async () => {
      await expect(find()).resolves.toEqual({
        reason: 'no release asset agent-relay-node-2.0.0-linux-x64.sha256',
      });
      const download = vi.fn(offline);
      await expect(find({ install: false, download })).resolves.toMatchObject({
        reason: expect.stringContaining('not installed'),
      });
      expect(download).not.toHaveBeenCalled();
    });
  });
});
