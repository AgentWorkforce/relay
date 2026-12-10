import fs from 'node:fs';
import fsp from 'node:fs/promises';
import { spawn } from 'node:child_process';
import { Duplex } from 'node:stream';
import path from 'node:path';
import { afterEach, expect, it, vi } from 'vitest';
import { fixture, disposeHostedFixtures } from '../../../../../tests/fixtures/hosted-worker.js';
import { validateHostedPayload } from './cloud-worker-hosted.js';
import { runHostedCommand, HostedStopUnconfirmedError } from './cloud-worker-hosted-process.js';
import { cliLoginHome } from './cloud-worker-cli-credentials.js';

afterEach(disposeHostedFixtures);

it('refuses array-valued receipt phases before any recovery or execution', async () => {
  const f = await fixture();
  const spawnMock = vi.fn();
  f.deps.spawnProcess = spawnMock as typeof spawn;
  await fsp.mkdir(f.stateRoot, { recursive: true });
  for (const phase of [['running'], ['prepared'], ['settled'], null, 42]) {
    await fsp.writeFile(
      path.join(f.stateRoot, 'receipt.json'),
      JSON.stringify({ identity: validateHostedPayload(f.payload), phase })
    );
    await expect(f.runner(f.input)).rejects.toThrow('hosted_receipt_invalid');
  }
  expect(spawnMock).not.toHaveBeenCalled();
});

it.skipIf(!process.env.RELAYFLOWD_BIN)(
  'restores the prior receipt when cancellation proves the workflow never spawned',
  async () => {
    const f = await fixture();
    const abort = new AbortController();
    const originalResolve = f.deps.resolveAgentRelayCliEntrypoint;
    f.payload.workflow =
      "import {flow} from '@relayflows/surface';export default flow('prespawn-proof',async f=>{await f.run(\"printf 'once\\n' >> effects\");return f.done('success');});";
    f.deps.resolveAgentRelayCliEntrypoint = () => {
      const receipt = JSON.parse(fs.readFileSync(path.join(f.stateRoot, 'receipt.json'), 'utf8')) as {
        phase: string;
      };
      if (receipt.phase === 'running') abort.abort();
      return originalResolve();
    };
    await expect(f.runner({ ...f.input, signal: abort.signal })).rejects.toThrow(
      'hosted_command_not_started'
    );
    expect(JSON.parse(await fsp.readFile(path.join(f.stateRoot, 'receipt.json'), 'utf8')).phase).toBe(
      'prepared'
    );
    await expect(fsp.stat(path.join(f.stateRoot, 'effects'))).rejects.toMatchObject({ code: 'ENOENT' });
    f.deps.resolveAgentRelayCliEntrypoint = originalResolve;
    const recovered = await f.runner(f.input);
    expect(recovered.exitCode).toBe(0);
    expect(await fsp.readFile(path.join(f.stateRoot, 'effects'), 'utf8')).toBe('once\n');
  },
  20000
);

it.skipIf(!process.env.RELAYFLOWD_BIN)(
  'preserves a committed human wait and private state when daemon shutdown cannot be confirmed',
  async () => {
    const f = await fixture();
    const credentialId = 'codex-fixture';
    const puts: string[] = [];
    f.payload.cliCredentials = {
      ref: 'sh_fixture',
      path: `/api/v1/workers/{workerId}/assignments/${f.payload.runId}/cli-credentials`,
      credentials: [{ credentialId, provider: 'openai', cli: 'codex' }],
    };
    f.deps.fetchImpl = vi.fn(async (_url, init) => {
      if (init?.method === 'PUT') {
        puts.push(String(init.body));
        return Response.json({ ok: true });
      }
      return Response.json({
        files: [
          {
            credentialId,
            provider: 'openai',
            cli: 'codex',
            homeEnv: 'CODEX_HOME',
            directory: '.codex',
            file: 'auth.json',
            content: 'fixture-original-login',
          },
        ],
      });
    }) as typeof fetch;
    f.payload.workflow =
      "import {flow} from '@relayflows/surface';export default flow('quarantine-proof',async f=>{await f.run('printf fixture-rotated-login > \"$CODEX_HOME/auth.json\"');await f.human('Approve?',{to:'slack:@U0APPROVER'});return f.done('success');});";
    await fsp.mkdir(path.join(f.stateRoot, 'gh'), { recursive: true });
    await fsp.writeFile(path.join(f.stateRoot, 'gh/hosts.yml'), 'fixture-private-token');
    const kill = process.kill.bind(process);
    const spy = vi.spyOn(process, 'kill').mockImplementation(((pid, signal) => {
      if (
        pid < 0 &&
        (signal === 'SIGTERM' || signal === 'SIGKILL') &&
        [...f.daemons].some((child) => child.pid === -pid)
      )
        return true;
      return kill(pid, signal);
    }) as typeof process.kill);
    try {
      const result = await f.runner(f.input);
      expect(result.exitCode).toBe(3);
      expect(result.result).toMatchObject({
        completionReason: 'needs_human',
        workerCleanupWarnings: ['worker_runtime_stop_unconfirmed'],
      });
      expect(result.summary).toContain('operator review');
      expect(result.summary).not.toMatch(/fixture-private-token|flows resume|--data-dir/);
      expect(puts).toEqual([]);
      expect(await fsp.readFile(path.join(cliLoginHome(f.stateRoot), '.codex/auth.json'), 'utf8')).toBe(
        'fixture-rotated-login'
      );
      expect(await fsp.readFile(path.join(f.stateRoot, 'gh/hosts.yml'), 'utf8')).toBe(
        'fixture-private-token'
      );
      expect(
        JSON.parse(await fsp.readFile(path.join(f.stateRoot, 'receipt.json'), 'utf8')).runtimeStopped
      ).toBe(false);
      await expect(f.runner(f.input)).rejects.toThrow('hosted_execution_locked');
    } finally {
      spy.mockRestore();
      // The fixture owns these actual handles; teardown remains independent of
      // the stop path whose inability to signal was deliberately injected.
      for (const child of f.daemons)
        if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
    }
  },
  20000
);

it.skipIf(process.platform === 'win32')(
  'bounds an orphaned stdout wait and leaves fallback cleanup to the fixture',
  async () => {
    const f = await fixture();
    let channel: Duplex | undefined;
    const original = f.deps.spawnProcess;
    f.deps.spawnProcess = ((
      command: string,
      args: readonly string[],
      options: Parameters<typeof spawn>[2]
    ) => {
      const child = original(command, args, { ...options, stdio: ['ignore', 'pipe', 'pipe', 'pipe'] });
      channel = child.stdio[3] as Duplex;
      channel.on('error', () => undefined);
      return child;
    }) as typeof spawn;
    await fsp.writeFile(
      path.join(f.root, 'orphan.cjs'),
      "const fs=require('node:fs');const net=require('node:net');const cleanup=new net.Socket({fd:3,readable:true,writable:false});const stop=()=>{fs.writeFileSync('fixture-stopped','yes');process.exit(0);};cleanup.on('data',stop);cleanup.on('end',stop);fs.writeFileSync('ready','yes');setInterval(()=>{},1000);"
    );
    const parent =
      "require('node:child_process').spawn(process.execPath,['orphan.cjs'],{detached:true,stdio:['ignore','inherit','inherit',3]}).unref();process.exit(0);";
    const started = Date.now();
    const command = runHostedCommand({
      command: process.execPath,
      args: ['-e', parent],
      cwd: f.root,
      env: f.deps.env,
      signal: f.input.signal,
      deps: f.deps,
    });
    try {
      await expect(command).rejects.toBeInstanceOf(HostedStopUnconfirmedError);
      expect(Date.now() - started).toBeLessThan(4000);
    } finally {
      channel?.end('stop');
      await command.catch(() => undefined);
      await vi.waitFor(
        async () => expect(await fsp.readFile(path.join(f.root, 'fixture-stopped'), 'utf8')).toBe('yes'),
        { timeout: 2000 }
      );
      channel?.destroy();
    }
  },
  10000
);
