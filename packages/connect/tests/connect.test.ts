import http from 'node:http';
import { spawn } from 'node:child_process';
import { EventEmitter } from 'node:events';
import {
  chmod,
  mkdir,
  mkdtemp,
  readFile,
  readlink,
  rename,
  rm,
  symlink,
  utimes,
  writeFile,
} from 'node:fs/promises';
import os from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, describe, expect, it } from 'vitest';
import {
  acquireInstallLock,
  downloadCommands,
  ensureProbe,
  finishSwap,
  findLiveSocket,
  findRecoveringProbe,
  getMacAppAsset,
  getPlatformAsset,
  hasStandaloneMacProbe,
  installMac,
  installMacProbe,
  installLinux,
  linuxProbeSessionUpdateHint,
  macStageCommands,
  probeVersionSupported,
  quitRelayDesktop,
  requireExistingProbe,
  requireVerifiedProbe,
  startDetachedProbe,
  swapMacApp,
  verifyChecksum,
  verifyMacSignature,
  waitForLiveSocket,
} from '../src/install.js';
import { requestJson } from '../src/http.js';

const cli = fileURLToPath(new URL('../src/cli.js', import.meta.url));
const cleanups: Array<() => Promise<void>> = [];

afterEach(async () => {
  while (cleanups.length) await cleanups.pop()?.();
});

async function listen(
  handler: (request: http.IncomingMessage, response: http.ServerResponse, body: string) => void
) {
  const root = await mkdtemp(join(os.tmpdir(), 'connect-cli-test-'));
  const home = join(root, 'home');
  const socketPath = join(root, 'relay.sock');
  await mkdir(join(home, '.agentworkforce/desktop'), { recursive: true });
  await writeFile(join(home, '.agentworkforce/desktop/relay-socket'), `${socketPath}\n`);

  const server = http.createServer((request, response) => {
    const chunks: Buffer[] = [];
    request.on('data', (chunk) => chunks.push(chunk));
    request.on('end', () => handler(request, response, Buffer.concat(chunks).toString('utf8')));
  });
  await new Promise<void>((resolveListen, reject) => {
    server.once('error', reject);
    server.listen(socketPath, resolveListen);
  });
  cleanups.push(async () => {
    await new Promise<void>((resolveClose) => server.close(() => resolveClose()));
    await rm(root, { recursive: true, force: true });
  });
  return { home, socketPath };
}

function json(response: http.ServerResponse, value: unknown, status = 200) {
  response.writeHead(status, { 'content-type': 'application/json' });
  response.end(JSON.stringify(value));
}

async function runCli(home: string, args: string[], input = '') {
  const launcher = join(home, 'connect');
  await symlink(cli, launcher).catch((error: NodeJS.ErrnoException) => {
    if (error.code !== 'EEXIST') throw error;
  });
  return await new Promise<{ code: number | null; stdout: string; stderr: string }>((resolveRun) => {
    const child = spawn(process.execPath, [launcher, ...args], {
      env: { ...process.env, HOME: home },
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    const stdout: Buffer[] = [];
    const stderr: Buffer[] = [];
    child.stdout.on('data', (chunk) => stdout.push(chunk));
    child.stderr.on('data', (chunk) => stderr.push(chunk));
    child.on('close', (code) =>
      resolveRun({
        code,
        stdout: Buffer.concat(stdout).toString('utf8'),
        stderr: Buffer.concat(stderr).toString('utf8'),
      })
    );
    child.stdin.end(input);
  });
}

describe('@agent-relay/connect CLI', () => {
  it('joins through a fake socket, keeps the host claim private, and is repeatable without a duplicate hello', async () => {
    const joins: Array<Record<string, string>> = [];
    const hellos: string[] = [];
    const { home } = await listen((request, response, body) => {
      if (request.url === '/setup/status') {
        json(response, { ok: true, data: { version: '2026.10.5' } });
      } else if (request.url === '/connect/join') {
        expect(request.headers['content-type']).toBe('application/json');
        joins.push(JSON.parse(body));
        json(response, {
          ok: true,
          data: {
            connect_id: 'connect-1',
            agent_name: 'guest-one',
            role: 'guest',
            task: 'Review the patch',
            expires_at: '2026-10-02T08:00:00Z',
            host: { person: 'Host Person', agent_name: 'host-agent' },
            participants: [],
          },
        });
      } else if (request.url === '/connect/send?to=host-agent') {
        hellos.push(body);
        json(response, { ok: true, data: { sent: [{ to: 'host-agent', message_id: 'message-1' }] } });
      } else {
        json(response, { ok: false, error: { code: 'unexpected', message: request.url } }, 404);
      }
    });

    const claim = 'single-use-private-claim';
    const first = await runCli(
      home,
      ['join', 'connect-1', '--name', 'guest-one', '--host-claim-stdin'],
      claim
    );
    expect(first.code).toBe(0);
    expect(first.stderr).toBe('');
    expect(first.stdout).toContain('Joined Relay Connect as guest-one (guest).');
    expect(first.stdout).toContain('Replies arrive injected into this session.');
    expect(first.stdout).not.toContain(claim);

    const second = await runCli(home, ['join', 'connect-1', '--json']);
    expect(second.code).toBe(0);
    expect(JSON.parse(second.stdout).data.connect_id).toBe('connect-1');
    expect(joins).toEqual([
      { link: 'connect-1', name: 'guest-one', host_claim: claim },
      { link: 'connect-1' },
    ]);
    expect(hellos).toEqual([]);
  });

  it('wraps send, status, and leave routes', async () => {
    const sent: Array<{ url: string; body: string }> = [];
    const { home } = await listen((request, response, body) => {
      if (request.url === '/setup/status') {
        json(response, { ok: true, data: { version: '2026.10.5' } });
      } else if (request.url?.startsWith('/connect/send')) {
        sent.push({ url: request.url, body });
        json(response, { ok: true, data: { sent: [{ to: 'host agent', message_id: 'm1' }] } });
      } else if (request.url === '/connect/status') {
        json(response, {
          ok: true,
          data: {
            connect_id: 'connect-2',
            agent_name: 'guest-two',
            role: 'guest',
            task: 'Test wrappers',
            expires_at: 'later',
            participants: [{ agent_name: 'host agent', role: 'host', online: true }],
          },
        });
      } else if (request.url === '/connect/leave') {
        json(response, { ok: true, data: { left: true, connect_id: 'connect-2' } });
      }
    });

    const send = await runCli(home, ['send', '--to', 'host agent'], 'line one\nline two\n');
    const status = await runCli(home, ['status']);
    const leave = await runCli(home, ['leave', '--json']);
    expect(send).toMatchObject({ code: 0, stdout: 'Sent to host agent.\n', stderr: '' });
    expect(sent).toEqual([{ url: '/connect/send?to=host%20agent', body: 'line one\nline two\n' }]);
    expect(status.code).toBe(0);
    expect(status.stdout).toContain('host agent (host, online)');
    expect(JSON.parse(leave.stdout).data.left).toBe(true);
  });

  it('does not send a hello when the joining session is the host', async () => {
    let sendRequests = 0;
    const { home } = await listen((request, response) => {
      if (request.url === '/setup/status') {
        json(response, { ok: true, data: { version: '2026.10.5' } });
      } else if (request.url === '/connect/join') {
        json(response, {
          ok: true,
          data: {
            connect_id: 'connect-host',
            agent_name: 'host-agent',
            role: 'host',
            task: 'Host a Connect',
            expires_at: 'later',
            host: { agent_name: 'host-agent' },
          },
        });
      } else if (request.url?.startsWith('/connect/send')) {
        sendRequests += 1;
        json(response, { ok: true, data: { sent: [] } });
      }
    });

    const joined = await runCli(home, ['join', 'connect-host']);
    expect(joined.code).toBe(0);
    expect(joined.stdout).toContain('(host)');
    expect(sendRequests).toBe(0);
  });

  it('shows a self-hosted seat its private keep link once, and again on request', async () => {
    let joins = 0;
    const keep = 'https://relay.example/connect/room-1/keep#rc_claim_private';
    const { home } = await listen((request, response) => {
      if (request.url === '/setup/status') {
        json(response, { ok: true, data: { version: '2026.10.5' } });
      } else if (request.url === '/connect/join') {
        joins += 1;
        const claim =
          joins === 1
            ? {
                claim_secret: 'rc_claim_private',
                claim_expires_at: '2099-01-01T00:00:00Z',
                keep_link: keep,
                note: 'Private to this seat.',
              }
            : {
                claim_expires_at: '2099-01-01T00:00:00Z',
                note: 'The claim was shown when this seat first joined. Run connect claim to see it again.',
              };
        json(response, {
          ok: true,
          data: {
            connect_id: 'room-1',
            agent_name: 'guest',
            role: 'guest',
            task: 'Review',
            expires_at: 'later',
            host: { agent_name: 'host' },
            protocol: 'control-room-v1',
            claim,
          },
        });
      } else if (request.url === '/connect/claim') {
        json(response, {
          ok: true,
          data: {
            connect_id: 'room-1',
            claim_secret: 'rc_claim_private',
            claim_expires_at: '2099-01-01T00:00:00Z',
            keep_link: keep,
          },
        });
      } else if (request.url === '/connect/status') {
        json(response, { ok: true, data: { connect_id: 'room-1', agent_name: 'guest', role: 'guest' } });
      }
    });

    const first = await runCli(home, ['join', 'room-1']);
    expect(first.code).toBe(0);
    expect(first.stdout).toContain(`Keep this chat (private; give it only to your own person): ${keep}`);
    const again = await runCli(home, ['join', 'room-1']);
    expect(again.stdout).not.toContain('rc_claim_private');
    expect(again.stdout).toContain('Run connect claim to see it again.');
    const claim = await runCli(home, ['claim']);
    expect(claim).toMatchObject({ code: 0, stderr: '' });
    expect(claim.stdout).toContain(keep);
    const status = await runCli(home, ['status']);
    expect(status.stdout).not.toContain('rc_claim_private');
  });

  it('warns that a send with an unknown outcome may already have arrived', async () => {
    const { home } = await listen((request, response) => {
      if (request.url === '/setup/status') {
        json(response, { ok: true, data: { version: '2026.10.5' } });
      } else {
        json(
          response,
          { ok: false, error: { code: 'connect_outcome_unknown', message: 'unconfirmed' } },
          502
        );
      }
    });

    const sent = await runCli(home, ['send', '--to', 'host'], 'hello\n');
    expect(sent.code).toBe(9);
    expect(sent.stdout).toBe('');
    expect(sent.stderr).toBe(
      'The message may have arrived: Relay Connect did not confirm the send. Check with the recipient before sending it again; this command sends without a reusable key, so any resend can deliver it twice.\n'
    );
  });

  it('maps socket errors and preserves their code in JSON mode', async () => {
    const { home } = await listen((request, response) => {
      if (request.url === '/setup/status') {
        json(response, { ok: true, data: { version: '2026.10.5' } });
      } else {
        json(response, { ok: false, error: { code: 'connect_expired', message: 'expired upstream' } }, 410);
      }
    });

    const plain = await runCli(home, ['status']);
    expect(plain).toEqual({
      code: 3,
      stdout: '',
      stderr: 'Relay Connect has expired; ask the host for a new link.\n',
    });
    const structured = await runCli(home, ['status', '--json']);
    expect(structured.code).toBe(3);
    expect(JSON.parse(structured.stdout).error.code).toBe('connect_expired');
    expect(structured.stderr).toBe('');
  });
});

describe('probe installer', () => {
  it('selects release assets for every supported platform and architecture', () => {
    expect(getPlatformAsset('linux', 'x64')).toBe('AgentRelay-Linux-x64.tar.gz');
    expect(getPlatformAsset('linux', 'arm64')).toBe('AgentRelay-Linux-arm64.tar.gz');
    expect(getPlatformAsset('darwin', 'x64')).toBe('AgentRelay-macOS-x64-probe.tar.gz');
    expect(getPlatformAsset('darwin', 'arm64')).toBe('AgentRelay-macOS-arm64-probe.tar.gz');
    expect(getMacAppAsset('arm64')).toBe('AgentRelay-macOS-arm64.dmg');
    expect(() => getPlatformAsset('linux', 'riscv64')).toThrow('Unsupported Linux architecture');
    expect(() => getPlatformAsset('win32', 'x64')).toThrow('Unsupported platform');
  });

  it('requires probe version 2026.10.4 or newer', () => {
    expect(probeVersionSupported('2026.10.3')).toBe(false);
    expect(probeVersionSupported('2026.10.4')).toBe(true);
    expect(probeVersionSupported('v2026.10.5')).toBe(true);
    expect(probeVersionSupported('2027.1.0-beta.1')).toBe(true);
    expect(probeVersionSupported('unknown')).toBe(false);
  });

  it('reports a responsive probe older than 2026.10.4 distinctly', async () => {
    const { home } = await listen((request, response) => {
      if (request.url === '/setup/status') {
        json(response, { ok: true, data: { version: '2026.10.3' } });
      }
    });
    await expect(findLiveSocket(home)).resolves.toMatchObject({
      version: '2026.10.3',
      supported: false,
    });
  });

  it('fails on an old Linux probe without starting a second probe', async () => {
    let installs = 0;
    await expect(
      ensureProbe({
        home: '/tmp/old-linux-probe',
        platform: 'linux',
        find: async () => ({
          socketPath: '/tmp/old.sock',
          status: { ok: true, data: { version: '2026.10.3' } },
          version: '2026.10.3',
          supported: false,
        }),
        installLinuxFn: async () => {
          installs += 1;
          throw new Error('must not install');
        },
      })
    ).rejects.toMatchObject({
      code: 'probe_too_old',
      exitCode: 9,
      message:
        'Agent Relay 2026.10.3 is too old for Relay Connect (needs 2026.10.4 or newer); update it and retry.',
    });
    expect(installs).toBe(0);
  });

  it('updates an old macOS probe rather than reusing it', async () => {
    let installs = 0;
    const result = await ensureProbe({
      home: '/tmp/old-mac-probe',
      platform: 'darwin',
      installedMacApp: async () => '/Applications/Agent Relay.app',
      find: async () => ({
        socketPath: '/tmp/old.sock',
        status: { ok: true, data: { version: '2026.10.4' } },
        version: '2026.10.4',
        supported: true,
      }),
      installMacFn: async () => {
        installs += 1;
        return {
          socketPath: '/tmp/new.sock',
          status: { ok: true, data: { version: '2026.10.5' } },
        };
      },
      acquire: async () => ({ release: async () => {} }),
    });
    expect(installs).toBe(1);
    expect(result).toMatchObject({ socketPath: '/tmp/new.sock', installed: true });
  });

  it('chooses a standalone probe for a clean Mac and the app updater for an installed app', async () => {
    for (const app of [null, '/Applications/Agent Relay.app']) {
      const calls: string[] = [];
      const result = await ensureProbe({
        home: '/tmp/clean-mac',
        platform: 'darwin',
        find: async () => null,
        active: async () => false,
        installedMacApp: async () => app,
        acquire: async () => ({ release: async () => {} }),
        installMacProbeFn: async () => {
          calls.push('probe');
          return { socketPath: '/tmp/probe.sock', status: { ok: true } };
        },
        installMacFn: async () => {
          calls.push('app');
          return { socketPath: '/tmp/app.sock', status: { ok: true } };
        },
      });
      expect(calls).toEqual([app ? 'app' : 'probe']);
      expect(result.installed).toBe(true);
    }
  });

  it('refuses to start a second standalone core beside an old live Mac probe', async () => {
    await expect(
      ensureProbe({
        home: '/tmp/old-standalone-mac',
        platform: 'darwin',
        find: async () => ({ version: '2026.10.3', supported: false }),
        installedMacApp: async () => null,
        installMacProbeFn: async () => {
          throw new Error('must not install');
        },
      })
    ).rejects.toMatchObject({ code: 'probe_too_old' });
  });

  it('refuses an old standalone core even when the GUI app is installed', async () => {
    let appLookups = 0;
    await expect(
      ensureProbe({
        home: '/tmp/old-standalone-with-app',
        platform: 'darwin',
        find: async () => ({ version: '2026.10.3', supported: false }),
        installedMacApp: async () => {
          appLookups += 1;
          return '/Applications/Agent Relay.app';
        },
        standaloneMacProbe: async () => true,
        acquire: async () => ({ release: async () => {} }),
        installMacFn: async () => {
          throw new Error('must not install');
        },
      })
    ).rejects.toMatchObject({ code: 'probe_too_old' });
    expect(appLookups).toBe(1);
  });

  it('retains an unsupported probe observed before a short post-lock miss', async () => {
    let looks = 0;
    await expect(
      ensureProbe({
        home: '/tmp/old-standalone-short-miss',
        platform: 'darwin',
        find: async () => (++looks === 1 ? { version: '2026.10.3', supported: false } : null),
        installedMacApp: async () => null,
        acquire: async () => ({ release: async () => {} }),
        installMacProbeFn: async () => {
          throw new Error('must not install');
        },
      })
    ).rejects.toMatchObject({ code: 'probe_too_old' });
    expect(looks).toBe(2);
  });

  it('recognizes the standalone symlink made by this installer', async () => {
    const home = await mkdtemp(join(os.tmpdir(), 'connect-standalone-link-test-'));
    cleanups.push(async () => rm(home, { recursive: true, force: true }));
    expect(await hasStandaloneMacProbe(home)).toBe(false);
    await mkdir(join(home, '.local/bin'), { recursive: true });
    await symlink(
      join(home, '.local/lib/agent-relay/current/agent_relay/helpers/agent-relay-probe'),
      join(home, '.local/bin/agent-relay-probe')
    );
    expect(await hasStandaloneMacProbe(home)).toBe(true);
    await rm(join(home, '.local/bin/agent-relay-probe'));
    await writeFile(join(home, '.local/bin/agent-relay-probe'), 'copied binary');
    await expect(hasStandaloneMacProbe(home)).rejects.toThrow(
      'Could not inspect the standalone Agent Relay probe'
    );
  });

  it('explains when the installed system app cannot be replaced', async () => {
    await expect(
      installMac({
        home: '/tmp/non-admin-mac',
        arch: 'arm64',
        appPath: '/Applications/Agent Relay.app',
        accessPath: async () => {
          throw new Error('permission denied');
        },
        require: async () => {
          throw new Error('must not download');
        },
        run: async () => {
          throw new Error('must not run');
        },
        warn: () => {},
      })
    ).rejects.toThrow('ask an administrator to update it or move the app to ~/Applications');
  });

  it('accepts a live Linux 2026.10.4 probe without starting another one', async () => {
    let installs = 0;
    const result = await ensureProbe({
      home: '/tmp/current-linux-probe',
      platform: 'linux',
      find: async () => ({
        socketPath: '/tmp/current.sock',
        status: { ok: true, data: { version: '2026.10.4' } },
        version: '2026.10.4',
        supported: true,
      }),
      installLinuxFn: async () => {
        installs += 1;
        throw new Error('must not install');
      },
    });
    expect(result).toMatchObject({ socketPath: '/tmp/current.sock', installed: false });
    expect(installs).toBe(0);
  });

  it('names the install command for existing macOS 2026.10.4 status calls', async () => {
    await expect(
      requireExistingProbe({
        home: '/tmp/old-mac-status',
        platform: 'darwin',
        find: async () => ({
          socketPath: '/tmp/old.sock',
          status: { ok: true, data: { version: '2026.10.4' } },
          version: '2026.10.4',
          supported: true,
        }),
      })
    ).rejects.toThrow('run `npx -y @agent-relay/connect install` and retry.');
  });

  it('advises an update when a Linux 2026.10.4 probe cannot identify the session', () => {
    const probe = { version: '2026.10.4' };
    const rejection = { error: { code: 'not_a_relay_session' } };
    expect(linuxProbeSessionUpdateHint(probe, rejection, 'linux')).toBe(
      'Agent Relay 2026.10.4 could not identify this session. If this is a live Claude Code or Codex session, update the running Agent Relay probe to 2026.10.5 or newer; otherwise run this from a live session.'
    );
    expect(linuxProbeSessionUpdateHint(probe, rejection, 'darwin')).toBeNull();
    expect(linuxProbeSessionUpdateHint({ version: '2026.10.5' }, rejection, 'linux')).toBeNull();
    expect(linuxProbeSessionUpdateHint(probe, { error: { code: 'connect_not_joined' } }, 'linux')).toBeNull();
  });

  it('prints the Linux update advice for session route rejections', async () => {
    if (process.platform !== 'linux') return;
    const { home } = await listen((request, response) => {
      if (request.url === '/setup/status') {
        json(response, { ok: true, data: { version: '2026.10.4' } });
      } else {
        json(response, { ok: false, error: { code: 'not_a_relay_session' } }, 403);
      }
    });
    for (const [args, input] of [
      [['join', 'connect-test'], ''],
      [['send'], 'hello'],
      [['status'], ''],
      [['leave'], ''],
    ] as Array<[string[], string]>) {
      expect(await runCli(home, args, input)).toEqual({
        code: 6,
        stdout: '',
        stderr:
          'Agent Relay 2026.10.4 could not identify this session. If this is a live Claude Code or Codex session, update the running Agent Relay probe to 2026.10.5 or newer; otherwise run this from a live session.\n',
      });
      const structured = await runCli(home, [...args, '--json'], input);
      expect(structured.code).toBe(6);
      expect(structured.stderr).toBe('');
      expect(JSON.parse(structured.stdout)).toMatchObject({
        ok: false,
        error: {
          code: 'not_a_relay_session',
          message:
            'Agent Relay 2026.10.4 could not identify this session. If this is a live Claude Code or Codex session, update the running Agent Relay probe to 2026.10.5 or newer; otherwise run this from a live session.',
        },
      });
    }
  });

  it('gives status, send, and leave the same distinct old-probe error', async () => {
    const { home } = await listen((request, response) => {
      if (request.url === '/setup/status') {
        json(response, { ok: true, data: { version: '2026.10.3' } });
      }
    });
    for (const [args, input] of [
      [['status'], ''],
      [['send'], 'hello'],
      [['leave'], ''],
    ] as Array<[string[], string]>) {
      const result = await runCli(home, args, input);
      expect(result).toEqual({
        code: 9,
        stdout: '',
        stderr:
          process.platform === 'darwin'
            ? 'Agent Relay 2026.10.3 is too old for Relay Connect (needs 2026.10.5 or newer); run `npx -y @agent-relay/connect install` and retry.\n'
            : 'Agent Relay 2026.10.3 is too old for Relay Connect (needs 2026.10.4 or newer); update it and retry.\n',
      });
    }
  });

  it('constructs the verified checksum and macOS staging commands', () => {
    expect(downloadCommands('darwin', '/private/tmp/connect', 'AgentRelay-macOS-arm64.dmg')).toEqual([
      [
        'curl',
        [
          '-fsSL',
          '--retry',
          '3',
          '-o',
          '/private/tmp/connect/AgentRelay-macOS-arm64.dmg',
          'https://github.com/AgentWorkforce/relay-desktop-releases/releases/latest/download/AgentRelay-macOS-arm64.dmg',
        ],
      ],
      [
        'curl',
        [
          '-fsSL',
          '--retry',
          '3',
          '-o',
          '/private/tmp/connect/AgentRelay-macOS-arm64.dmg.sha256',
          'https://github.com/AgentWorkforce/relay-desktop-releases/releases/latest/download/AgentRelay-macOS-arm64.dmg.sha256',
        ],
      ],
      ['shasum', ['-a', '256', '--check', 'AgentRelay-macOS-arm64.dmg.sha256']],
    ]);
    expect(
      macStageCommands({
        volume: '/Volumes/Agent Relay',
        staged: '/Applications/Agent Relay.app.new',
        app: '/Applications/Agent Relay.app',
      })
    ).toEqual([
      ['ditto', ['/Volumes/Agent Relay/Agent Relay.app', '/Applications/Agent Relay.app.new']],
      [
        'codesign',
        [
          '--verify',
          '--deep',
          '--strict',
          '-R=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "QUJ7SA6X8X"',
          '/Applications/Agent Relay.app.new',
        ],
      ],
      ['open', ['/Applications/Agent Relay.app']],
    ]);
  });

  it('fails closed with a clear error when the macOS signer does not match', async () => {
    await expect(
      verifyMacSignature('/Applications/Agent Relay.app.new', async () => {
        throw new Error('requirement failed');
      })
    ).rejects.toThrow('Agent Relay download is not signed by Agent Workforce; refusing installation.');
  });

  it('verifies the extracted Mac helper against the pinned Developer ID before it can start', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-mac-probe-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    const commands: Array<[string, string[]]> = [];
    let minimumVersion: string | undefined;
    const run = async (file: string, args: string[]) => {
      commands.push([file, args]);
      if (file === 'tar') {
        const destination = args[args.indexOf('-C') + 1];
        const probe = join(destination, 'agent_relay/helpers/agent-relay-probe');
        await mkdir(join(probe, '..'), { recursive: true });
        await writeFile(probe, '#!/bin/sh\n');
        await chmod(probe, 0o755);
      }
      return { code: 0, stdout: '', stderr: '' };
    };
    const result = await installMacProbe({
      home,
      arch: 'arm64',
      run,
      require: async () => {},
      start: async () => ({ pid: undefined, unref() {} }),
      wait: async (options: { minimumVersion?: string }) => {
        minimumVersion = options.minimumVersion;
        return { socketPath: '/tmp/mac-probe.sock', status: { ok: true } };
      },
    });
    expect(result.socketPath).toBe('/tmp/mac-probe.sock');
    expect(minimumVersion).toBe('2026.10.5');
    expect(commands.map(([file]) => file)).toEqual(['curl', 'curl', 'shasum', 'tar', 'codesign']);
    expect(commands[0][1].at(-1)).toContain('AgentRelay-macOS-arm64-probe.tar.gz');
    expect(commands[3][1].at(-1)).toBe('agent_relay/helpers/agent-relay-probe');
    expect(commands[4][1].slice(0, 3)).toEqual([
      '--verify',
      '--strict',
      '-R=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "QUJ7SA6X8X"',
    ]);
    await expect(
      readFile(join(home, '.local/lib/agent-relay/current/agent_relay/helpers/agent-relay-probe'), 'utf8')
    ).resolves.toBe('#!/bin/sh\n');
  });

  it('rejects an unsigned extracted Mac helper before swapping or starting it', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-unsigned-mac-probe-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    let started = false;
    const run = async (file: string, args: string[]) => {
      if (file === 'tar') {
        const destination = args[args.indexOf('-C') + 1];
        const probe = join(destination, 'agent_relay/helpers/agent-relay-probe');
        await mkdir(join(probe, '..'), { recursive: true });
        await writeFile(probe, '#!/bin/sh\n');
        await chmod(probe, 0o755);
      }
      if (file === 'codesign') throw new Error('signature mismatch');
      return { code: 0, stdout: '', stderr: '' };
    };
    await expect(
      installMacProbe({
        home,
        arch: 'arm64',
        run,
        require: async () => {},
        start: async () => {
          started = true;
          throw new Error('must not start');
        },
        wait: async () => {
          throw new Error('must not wait');
        },
      })
    ).rejects.toThrow('Agent Relay probe is not signed by Agent Workforce');
    expect(started).toBe(false);
    await expect(
      readFile(join(home, '.local/lib/agent-relay/current/agent_relay/helpers/agent-relay-probe'))
    ).rejects.toMatchObject({ code: 'ENOENT' });
  });

  it('restores the previous macOS app when the verified replacement cannot be installed', async () => {
    const app = '/Applications/Agent Relay.app';
    const staged = `${app}.new`;
    const backup = `${app}.old`;
    const paths = new Set([app, staged]);
    const move = async (source: string, destination: string) => {
      if (!paths.has(source)) {
        const error = Object.assign(new Error('missing'), { code: 'ENOENT' });
        throw error;
      }
      if (source === staged) throw new Error('simulated replacement failure');
      paths.delete(source);
      paths.add(destination);
    };
    const remove = async (path: string) => {
      paths.delete(path);
    };

    await expect(swapMacApp(app, staged, { move, remove })).rejects.toThrow(
      'Could not install the replacement'
    );
    expect(paths.has(app)).toBe(true);
    expect(paths.has(backup)).toBe(false);
    expect(paths.has(staged)).toBe(true);
  });

  it('keeps the previous macOS app until readiness and can commit or restore the swap', async () => {
    const exercise = async (ready: boolean) => {
      const app = '/Applications/Agent Relay.app';
      const staged = `${app}.new`;
      const backup = `${app}.old`;
      const paths = new Set([app, staged]);
      const move = async (source: string, destination: string) => {
        paths.delete(source);
        paths.add(destination);
      };
      const remove = async (path: string) => {
        paths.delete(path);
      };
      const swap = await swapMacApp(app, staged, { move, remove });
      expect(paths.has(app)).toBe(true);
      expect(paths.has(backup)).toBe(true);
      await finishSwap(app, swap, ready, { move, remove });
      expect(paths.has(app)).toBe(true);
      expect(paths.has(backup)).toBe(false);
      return paths;
    };

    await expect(exercise(true)).resolves.toBeInstanceOf(Set);
    await expect(exercise(false)).resolves.toBeInstanceOf(Set);
  });

  it('quits the launched macOS app before restoring the previous app after readiness failure', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-mac-rollback-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    const app = join(home, 'Applications/Agent Relay.app');
    await mkdir(app, { recursive: true });
    await writeFile(join(app, 'marker'), 'previous');
    let opened = false;
    let quit = false;
    const run = async (file: string, args: string[]) => {
      if (file === 'hdiutil' && args[0] === 'attach') {
        return { code: 0, stdout: '/dev/disk9\tApple_HFS\t/Volumes/Agent Relay Test\n', stderr: '' };
      }
      if (file === 'ditto') {
        await mkdir(args[1], { recursive: true });
        await writeFile(join(args[1], 'marker'), 'replacement');
      } else if (file === 'open') {
        opened = true;
      } else if (file === 'pgrep') {
        return { code: opened && !quit ? 0 : 1, stdout: '', stderr: '' };
      } else if (file === 'osascript') {
        quit = true;
      }
      return { code: 0, stdout: '', stderr: '' };
    };

    await expect(
      installMac({
        home,
        arch: 'arm64',
        run,
        warn: () => {},
        appPath: app,
        accessPath: async () => {},
        require: async () => {},
        wait: async () => {
          throw new Error('replacement never became ready');
        },
      })
    ).rejects.toThrow('replacement never became ready');
    expect({ opened, quit }).toEqual({ opened: true, quit: true });
    expect(await readFile(join(app, 'marker'), 'utf8')).toBe('previous');
    await expect(readFile(`${app}.old`)).rejects.toMatchObject({ code: 'ENOENT' });
  });

  it('reports both macOS app paths and preserves them when rollback cannot stop the app', async () => {
    const app = '/Applications/Agent Relay.app';
    const backup = `${app}.old`;
    let pgrepCalls = 0;
    await expect(
      quitRelayDesktop(
        async (file: string) => {
          if (file === 'pgrep') {
            pgrepCalls += 1;
            return { code: 0, stdout: '', stderr: '' };
          }
          throw new Error('quit refused');
        },
        {
          closeMessage: `Could not stop the replacement Agent Relay app; leaving ${app} in place and preserving ${backup}. Quit RelayDesktop and retry.`,
        }
      )
    ).rejects.toThrow(`leaving ${app} in place and preserving ${backup}`);
    expect(pgrepCalls).toBe(1);
  });

  it('surfaces a detached probe launch error as an InstallError', async () => {
    const child = new EventEmitter();
    const starting = startDetachedProbe('/missing/agent-relay-probe', 2, () => {
      queueMicrotask(() => child.emit('error', new Error('ENOENT')));
      return child as ReturnType<typeof spawn>;
    });
    await expect(starting).rejects.toThrow('Could not start agent-relay-probe: ENOENT');
  });

  it('retries liveness before choosing installation', async () => {
    let attempts = 0;
    let sleeps = 0;
    const result = await ensureProbe({
      home: '/tmp/retry-home',
      find: async () => {
        attempts += 1;
        return attempts === 3
          ? {
              socketPath: '/tmp/relay.sock',
              status: { ok: true, data: { version: '2026.10.5' } },
            }
          : null;
      },
      active: async () => true,
      sleep: async () => {
        sleeps += 1;
      },
    });
    expect(result).toMatchObject({ socketPath: '/tmp/relay.sock', installed: false });
    expect({ attempts, sleeps }).toEqual({ attempts: 3, sleeps: 2 });
  });

  it('waits the full 15-second recovery window when a probe may be restarting', async () => {
    let clock = 0;
    let attempts = 0;
    const result = await findRecoveringProbe({
      home: '/tmp/restarting-probe',
      find: async () => {
        attempts += 1;
        return null;
      },
      active: async () => true,
      now: () => clock,
      sleep: async (milliseconds) => {
        clock += milliseconds;
      },
    });
    expect(result).toBeNull();
    expect(clock).toBe(15_000);
    expect(attempts).toBeGreaterThan(3);
  });

  it('does not wait when the pointer names nothing and no probe process is running', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-absent-probe-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    await mkdir(home);
    let sleeps = 0;
    const pgrepCalls: string[][] = [];
    const result = await findRecoveringProbe({
      home,
      find: async () => null,
      run: async (file: string, args: string[]) => {
        expect(file).toBe('pgrep');
        pgrepCalls.push(args);
        return { code: 1, stdout: '', stderr: '' };
      },
      sleep: async () => {
        sleeps += 1;
      },
    });
    expect(result).toBeNull();
    expect(sleeps).toBe(0);
    expect(pgrepCalls).toEqual([
      ['-x', 'RelayDesktop'],
      ['-f', 'agent-relay-probe.*relay[[:space:]]+serve'],
    ]);
  });

  it('serializes installers and rechecks for a live probe after acquiring the lock', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-install-lock-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    await mkdir(home);
    const held = await acquireInstallLock({ home, platform: 'linux' });
    let clock = Date.now();
    let findCalls = 0;
    let installCalls = 0;
    let released = false;
    const result = await ensureProbe({
      home,
      platform: 'linux',
      find: async () => {
        findCalls += 1;
        return findCalls >= 2
          ? {
              socketPath: '/tmp/ready-after-lock.sock',
              status: { ok: true, data: { version: '2026.10.5' } },
              version: '2026.10.5',
              supported: true,
            }
          : null;
      },
      active: async () => false,
      now: () => clock,
      sleep: async (milliseconds) => {
        clock += milliseconds;
        if (!released) {
          released = true;
          await held.release();
        }
      },
      installLinuxFn: async () => {
        installCalls += 1;
        throw new Error('must not install after another installer became ready');
      },
    });
    expect(result).toMatchObject({
      socketPath: '/tmp/ready-after-lock.sock',
      installed: false,
    });
    expect(installCalls).toBe(0);
  });

  it('reclaims an install lock older than fifteen minutes', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-stale-lock-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    const lockPath = join(home, '.local/lib/agent-relay/connect-install.lock');
    await mkdir(lockPath, { recursive: true });
    const old = new Date(Date.now() - 16 * 60_000);
    await utimes(lockPath, old, old);

    const lock = await acquireInstallLock({ home, platform: 'linux' });
    expect(lock.path).toBe(lockPath);
    await lock.release();
  });

  it('releases only the install lock owned by that holder', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-owned-lock-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    const first = await acquireInstallLock({ home, platform: 'linux' });
    const displaced = `${first.path}.displaced`;
    await rename(first.path, displaced);
    const second = await acquireInstallLock({ home, platform: 'linux' });

    await first.release();
    expect(await readFile(join(second.path, 'owner'), 'utf8')).not.toBe('');
    await second.release();
  });

  it('times out after 90 seconds when another installer keeps a fresh lock', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-busy-lock-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    const held = await acquireInstallLock({ home, platform: 'darwin' });
    let clock = Date.now();
    await expect(
      acquireInstallLock({
        home,
        platform: 'darwin',
        now: () => clock,
        sleep: async (milliseconds) => {
          clock += milliseconds;
        },
      })
    ).rejects.toThrow('after 90000 ms');
    await held.release();
  });

  it('applies the recovery window when an existing probe is required', async () => {
    let clock = 0;
    let attempts = 0;
    const existing = await requireExistingProbe({
      home: '/tmp/recovering-required-probe',
      find: async () => {
        attempts += 1;
        return attempts === 5
          ? {
              socketPath: '/tmp/recovered.sock',
              status: { ok: true, data: { version: '2026.10.5' } },
              version: '2026.10.5',
              supported: true,
            }
          : null;
      },
      active: async () => true,
      now: () => clock,
      sleep: async (milliseconds) => {
        clock += milliseconds;
      },
    });
    expect(existing?.socketPath).toBe('/tmp/recovered.sock');
    expect(clock).toBe(1_000);
  });

  it('extracts Linux into a fresh sibling and swaps only the verified tree into current', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-linux-swap-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    const installRoot = join(home, '.local/lib/agent-relay');
    const current = join(installRoot, 'current');
    await mkdir(current, { recursive: true });
    await writeFile(join(current, 'stale-file'), 'old');

    const run = async (file: string, args: string[]) => {
      if (file === 'tar') {
        const destination = args[args.indexOf('-C') + 1];
        const probe = join(destination, 'release/agent_relay/helpers/agent-relay-probe');
        await mkdir(join(probe, '..'), { recursive: true });
        await writeFile(probe, '#!/bin/sh\n');
        await chmod(probe, 0o755);
      }
      return { code: 0, stdout: '', stderr: '' };
    };
    const child = { pid: undefined, unref() {} };
    const result = await installLinux({
      home,
      arch: 'x64',
      run,
      start: async (link: string) => {
        expect(await readFile(link, 'utf8')).toBe('#!/bin/sh\n');
        return child;
      },
      wait: async () => ({
        socketPath: '/tmp/relay.sock',
        status: { ok: true, data: { version: '2026.10.5' } },
      }),
    });

    expect(result.socketPath).toBe('/tmp/relay.sock');
    await expect(readFile(join(current, 'stale-file'))).rejects.toMatchObject({ code: 'ENOENT' });
    expect(await readFile(join(current, 'release/agent_relay/helpers/agent-relay-probe'), 'utf8')).toBe(
      '#!/bin/sh\n'
    );
    await expect(readFile(`${current}.old`)).rejects.toMatchObject({ code: 'ENOENT' });
    await expect(readFile(`${current}.new`)).rejects.toMatchObject({ code: 'ENOENT' });
  });

  it('preserves a pre-existing Linux pointer when failure happens before replacement', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-linux-pointer-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    const pointer = join(home, '.agentworkforce/desktop/relay-socket');
    await mkdir(join(pointer, '..'), { recursive: true });
    await writeFile(pointer, '/tmp/existing-relay.sock\n');

    await expect(
      installLinux({
        home,
        arch: 'x64',
        run: async (file: string) => {
          if (file === 'sha256sum') throw new Error('checksum mismatch');
          return { code: 0, stdout: '', stderr: '' };
        },
      })
    ).rejects.toThrow('checksum verification failed');
    expect(await readFile(pointer, 'utf8')).toBe('/tmp/existing-relay.sock\n');
  });

  it('removes a half-applied fresh Linux install when probe startup never becomes ready', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-linux-failed-fresh-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    const current = join(home, '.local/lib/agent-relay/current');
    const link = join(home, '.local/bin/agent-relay-probe');
    const run = async (file: string, args: string[]) => {
      if (file === 'tar') {
        const destination = args[args.indexOf('-C') + 1];
        const probe = join(destination, 'release/agent_relay/helpers/agent-relay-probe');
        await mkdir(join(probe, '..'), { recursive: true });
        await writeFile(probe, '#!/bin/sh\n');
        await chmod(probe, 0o755);
      }
      return { code: 0, stdout: '', stderr: '' };
    };

    await expect(
      installLinux({
        home,
        arch: 'x64',
        run,
        start: async () => ({ pid: undefined, unref() {} }),
        wait: async () => {
          throw new Error('probe never became ready');
        },
      })
    ).rejects.toThrow('probe never became ready');
    await expect(readFile(current)).rejects.toMatchObject({ code: 'ENOENT' });
    await expect(readFile(link)).rejects.toMatchObject({ code: 'ENOENT' });
  });

  it('restores the previous Linux probe symlink when an upgrade rolls back', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-linux-link-rollback-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    const current = join(home, '.local/lib/agent-relay/current');
    const previousProbe = join(current, 'old-layout/agent_relay/helpers/agent-relay-probe');
    const link = join(home, '.local/bin/agent-relay-probe');
    await mkdir(join(previousProbe, '..'), { recursive: true });
    await mkdir(join(link, '..'), { recursive: true });
    await writeFile(previousProbe, '#!/bin/sh\n');
    await chmod(previousProbe, 0o755);
    await symlink(previousProbe, link);
    const run = async (file: string, args: string[]) => {
      if (file === 'tar') {
        const destination = args[args.indexOf('-C') + 1];
        const probe = join(destination, 'new-layout/agent_relay/helpers/agent-relay-probe');
        await mkdir(join(probe, '..'), { recursive: true });
        await writeFile(probe, '#!/bin/sh\n');
        await chmod(probe, 0o755);
      }
      return { code: 0, stdout: '', stderr: '' };
    };

    await expect(
      installLinux({
        home,
        arch: 'x64',
        run,
        start: async () => ({ pid: undefined, unref() {} }),
        wait: async () => {
          throw new Error('new probe did not become ready');
        },
      })
    ).rejects.toThrow('new probe did not become ready');
    expect(await readlink(link)).toBe(previousProbe);
    expect(await readFile(previousProbe, 'utf8')).toBe('#!/bin/sh\n');
  });

  it('keeps the startup failure primary when restoring the previous Linux install also fails', async () => {
    const root = await mkdtemp(join(os.tmpdir(), 'connect-linux-restore-error-test-'));
    cleanups.push(async () => rm(root, { recursive: true, force: true }));
    const home = join(root, 'home');
    const current = join(home, '.local/lib/agent-relay/current');
    await mkdir(current, { recursive: true });
    await writeFile(join(current, 'previous'), 'old');
    const run = async (file: string, args: string[]) => {
      if (file === 'tar') {
        const destination = args[args.indexOf('-C') + 1];
        const probe = join(destination, 'release/agent_relay/helpers/agent-relay-probe');
        await mkdir(join(probe, '..'), { recursive: true });
        await writeFile(probe, '#!/bin/sh\n');
        await chmod(probe, 0o755);
      }
      return { code: 0, stdout: '', stderr: '' };
    };

    let failure: Error | undefined;
    try {
      await installLinux({
        home,
        arch: 'x64',
        run,
        start: async () => ({ pid: undefined, unref() {} }),
        wait: async () => {
          await rm(`${current}.old`, { recursive: true, force: true });
          throw new Error('primary readiness failure');
        },
      });
    } catch (error) {
      failure = error as Error;
    }
    expect(failure?.message).toBe('primary readiness failure');
    expect((failure?.cause as Error)?.message).toContain('Could not restore the previous installation');
  });

  it('rejects an unsafe socket pointer before sending a request', async () => {
    const { home } = await listen((request, response) => {
      if (request.url === '/setup/status') {
        json(response, { ok: true, data: { version: '2026.10.5' } });
      }
    });
    await chmod(join(home, '.agentworkforce/desktop/relay-socket'), 0o666);
    await expect(findLiveSocket(home)).rejects.toThrow('group- or world-writable');
  });

  it('rejects a non-regular socket pointer before reading it', async () => {
    const { home } = await listen((request, response) => {
      if (request.url === '/setup/status') {
        json(response, { ok: true, data: { version: '2026.10.5' } });
      }
    });
    const pointer = join(home, '.agentworkforce/desktop/relay-socket');
    await rm(pointer);
    await mkdir(pointer);
    await expect(findLiveSocket(home)).rejects.toThrow('non-regular');
  });

  it('fails closed when checksum verification fails', async () => {
    await expect(
      verifyChecksum('linux', '/tmp/connect', 'AgentRelay-Linux-x64.tar.gz', async () => {
        throw new Error('mismatch');
      })
    ).rejects.toThrow('checksum verification failed');
  });

  it('times out when no pointer ever names a responsive socket', async () => {
    let clock = 0;
    await expect(
      waitForLiveSocket({
        timeoutMs: 3_000,
        now: () => clock,
        sleep: async (milliseconds) => {
          clock += milliseconds;
        },
        pointer: async () => '',
        check: async () => null,
      })
    ).rejects.toThrow('Timed out waiting');
    expect(clock).toBe(3_000);
  });

  it('waits for the macOS 2026.10.5 core after an app update', async () => {
    let checks = 0;
    const result = await waitForLiveSocket({
      home: '/tmp/mac-update-home',
      minimumVersion: '2026.10.5',
      timeoutMs: 3_000,
      now: () => checks * 1_000,
      sleep: async () => {},
      pointer: async () => '/tmp/relay.sock',
      check: async () => ({ ok: true, data: { version: ++checks === 1 ? '2026.10.4' : '2026.10.5' } }),
    });
    expect(result.status.data.version).toBe('2026.10.5');
    expect(checks).toBe(2);
  });

  it('treats a probe that cannot identify the caller as live at once', async () => {
    let clock = 0;
    let checks = 0;
    const result = await waitForLiveSocket({
      timeoutMs: 60_000,
      now: () => clock,
      sleep: async (milliseconds) => {
        clock += milliseconds;
      },
      pointer: async () => '/tmp/relay.sock',
      check: async () => {
        checks += 1;
        return { ok: false, error: { code: 'not_a_relay_session' } };
      },
    });
    expect(result).toMatchObject({ socketPath: '/tmp/relay.sock', sessionRejected: true });
    expect(checks).toBe(1);
    expect(clock).toBe(0);
  });

  it("names the probe's last answer when readiness times out", async () => {
    let clock = 0;
    await expect(
      waitForLiveSocket({
        timeoutMs: 2_000,
        now: () => clock,
        sleep: async (milliseconds) => {
          clock += milliseconds;
        },
        pointer: async () => '/tmp/relay.sock',
        check: async () => ({ ok: false, error: { code: 'relay_stopping' } }),
      })
    ).rejects.toThrow('after 2000 ms (its last answer was relay_stopping).');
    clock = 0;
    await expect(
      waitForLiveSocket({
        timeoutMs: 1_000,
        now: () => clock,
        sleep: async (milliseconds) => {
          clock += milliseconds;
        },
        pointer: async () => '',
        check: async () => null,
      })
    ).rejects.toThrow('(it never answered; see ~/.agentworkforce/desktop/headless.log).');
  });

  it('does not report an unverifiable probe as installed', () => {
    // An old macOS probe that rejects the caller hides its version, so an
    // explicit install must not call it ready (it may be below the minimum).
    expect(() => requireVerifiedProbe({ socketPath: '/tmp/relay.sock', sessionRejected: true })).toThrow(
      'cannot be checked from outside a Claude Code or Codex session'
    );
    const verified = { socketPath: '/tmp/relay.sock', version: '2026.10.31', installed: false };
    expect(requireVerifiedProbe(verified)).toBe(verified);
  });

  it('finds a live probe that rejects the caller instead of installing another', async () => {
    const { home, socketPath } = await listen((_request, response) => {
      json(response, { ok: false, error: { code: 'not_a_relay_session' } }, 403);
    });
    await expect(findLiveSocket(home)).resolves.toMatchObject({
      socketPath,
      sessionRejected: true,
      version: undefined,
    });
  });

  it.each([
    'codex_rollouts_conflict',
    'codex_recorded_rollout_unavailable',
    'codex_store_uninspectable',
    'codex_held_chats_changed',
    'codex_rollout_unavailable',
    'codex_transcript_unreadable',
    'codex_command_not_seen',
    'codex_command_ambiguous',
    'codex_command_already_bound',
  ])('keeps witness reason %s compatible without starting an install', async (reason) => {
    const rejection = {
      ok: false,
      error: {
        code: 'not_a_relay_session',
        message: `Agent Relay cannot verify this Codex caller (${reason}).`,
      },
    };
    const { home, socketPath } = await listen((_request, response) => {
      json(response, rejection, 403);
    });
    await expect(findLiveSocket(home)).resolves.toMatchObject({ socketPath, sessionRejected: true });
    await expect(
      ensureProbe({
        home,
        platform: 'darwin',
        acquire: async () => {
          throw new Error('must not acquire an install lock');
        },
        installMacProbeFn: async () => {
          throw new Error('must not install');
        },
      })
    ).resolves.toMatchObject({ socketPath, installed: false, sessionRejected: true });
    const result = await runCli(home, ['status']);
    expect(result.code).toBe(6);
    expect(result.stdout).toBe('');
    expect(result.stderr).toContain("Run it from the agent's own shell tool");
  });

  it('reports an unidentified session inline, as a fresh-HOME probe answers it', async () => {
    // A just-started probe that cannot tie the caller to a live session (as on
    // a fresh HOME) answers every route, /setup/status included, this way.
    const seen: string[] = [];
    const { home } = await listen((request, response) => {
      seen.push(`${request.method} ${request.url}`);
      json(
        response,
        {
          ok: false,
          error: {
            code: 'not_a_relay_session',
            message: 'This command is not running inside a supported live Agent Relay session.',
          },
        },
        403
      );
    });
    const started = Date.now();
    const result = await runCli(home, ['join', 'connect-test']);
    expect(Date.now() - started).toBeLessThan(5_000);
    expect(result).toEqual({
      code: 6,
      stdout: '',
      stderr:
        "Agent Relay is running but could not match this command to a live Claude Code or Codex session. Run it from the agent's own shell tool, not a separate terminal; if it already is, update Claude Code or Codex and retry.\n",
    });
    expect(seen).toEqual(['GET /setup/status', 'POST /connect/join']);
  });

  it("passes the probe's explanation through for an unreadable session file", async () => {
    const { home } = await listen((_request, response) => {
      json(
        response,
        {
          ok: false,
          error: {
            code: 'session_file_unreadable',
            message: 'This Claude Code session is running, but its session file cannot be read.',
          },
        },
        409
      );
    });
    expect(await runCli(home, ['status'])).toEqual({
      code: 6,
      stdout: '',
      stderr: 'This Claude Code session is running, but its session file cannot be read.\n',
    });
  });

  it('keeps a missing-history probe live and preserves recovery for every command', async () => {
    const message = 'Codex history is unavailable. Fully quit and reopen ChatGPT, then retry.';
    const seen: string[] = [];
    const rejection = { ok: false, error: { code: 'codex_history_unavailable', message } };
    const { home, socketPath } = await listen((request, response) => {
      seen.push(`${request.method} ${request.url}`);
      json(response, rejection, 409);
    });
    await expect(findLiveSocket(home)).resolves.toMatchObject({ socketPath, sessionRejected: true });
    await expect(
      ensureProbe({
        home,
        platform: 'darwin',
        acquire: async () => {
          throw new Error('must not install');
        },
        installMacProbeFn: async () => {
          throw new Error('must not install');
        },
      })
    ).resolves.toMatchObject({ socketPath, installed: false, sessionRejected: true });

    for (const [args, input] of [
      [['join', 'connect-test'], ''],
      [['status'], ''],
      [['send'], 'hello'],
      [['leave'], ''],
      [['install'], ''],
    ] as Array<[string[], string]>) {
      expect(await runCli(home, args, input)).toEqual({ code: 6, stdout: '', stderr: `${message}\n` });
      const structured = await runCli(home, [...args, '--json'], input);
      expect(structured.code).toBe(6);
      expect(structured.stderr).toBe('');
      expect(JSON.parse(structured.stdout)).toEqual(rejection);
    }
    expect(seen.filter((path) => path.startsWith('POST '))).toEqual([
      'POST /connect/join',
      'POST /connect/join',
      'POST /connect/send',
      'POST /connect/send',
      'POST /connect/leave',
      'POST /connect/leave',
    ]);
  });

  it.each(['not_a_relay_session', 'session_file_unreadable', 'codex_history_unavailable'])(
    'keeps a fresh Linux install whose probe answers %s',
    async (rejectionCode) => {
      const root = await mkdtemp(join(os.tmpdir(), 'connect-linux-unidentified-test-'));
      cleanups.push(async () => rm(root, { recursive: true, force: true }));
      const home = join(root, 'home');
      const run = async (file: string, args: string[]) => {
        if (file === 'tar') {
          const destination = args[args.indexOf('-C') + 1];
          const probe = join(destination, 'release/agent_relay/helpers/agent-relay-probe');
          await mkdir(join(probe, '..'), { recursive: true });
          await writeFile(probe, '#!/bin/sh\n');
          await chmod(probe, 0o755);
        }
        return { code: 0, stdout: '', stderr: '' };
      };
      const result = await installLinux({
        home,
        arch: 'x64',
        run,
        start: async () => ({ pid: undefined, unref() {} }),
        wait: (options: Record<string, unknown>) =>
          waitForLiveSocket({
            ...options,
            sleep: async () => {},
            pointer: async () => '/tmp/relay.sock',
            check: async () => ({ ok: false, error: { code: rejectionCode } }),
          }),
      });
      expect(result).toMatchObject({ sessionRejected: true });
      await expect(readlink(join(home, '.local/bin/agent-relay-probe'))).resolves.toContain(
        join(home, '.local/lib/agent-relay/current')
      );
    }
  );

  it('enforces a timeout on each Unix-socket request', async () => {
    const { socketPath } = await listen(() => {
      // Deliberately leave the response open until the client destroys it.
    });
    await expect(requestJson(socketPath, { path: '/hang', timeoutMs: 20 })).rejects.toMatchObject({
      code: 'SOCKET_TIMEOUT',
    });
  });
});
