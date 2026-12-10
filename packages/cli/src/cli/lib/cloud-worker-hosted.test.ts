import { spawn, spawnSync, execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import fsp from 'node:fs/promises';
import { mkdtemp, readFile, writeFile, mkdir, rm, chmod, stat } from 'node:fs/promises';
import { createServer } from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  cloudWorkerStateDir,
  type WorkerWorkflowPayload,
  type ExecuteWorkerAssignment,
} from '@agent-relay/cloud';
import { createDefaultAssignmentRunner, type CloudWorkerDependencies } from '../commands/cloud-worker.js';
import { validateHostedPayload } from './cloud-worker-hosted.js';
import { runHostedCommand } from './cloud-worker-hosted-process.js';
import { cliLoginHome } from './cloud-worker-cli-credentials.js';

const roots: Array<{ root: string; journal: string }> = [];
afterEach(async () => {
  for (const { root, journal } of roots.splice(0)) {
    const connection = await readFile(path.join(journal, 'connection.json'), 'utf8').catch(() => '{}');
    const { pid } = JSON.parse(connection) as { pid?: number };
    if (pid) {
      try {
        process.kill(pid, 'SIGTERM');
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== 'ESRCH') throw error;
      }
    }
    await rm(root, { recursive: true, force: true });
  }
});

async function fixture() {
  const root = await mkdtemp(path.join(os.tmpdir(), 'relay-hosted-proof-'));
  const runId = randomUUID();
  const workspaceId = randomUUID();
  const payload: WorkerWorkflowPayload = {
    runId,
    workspaceId,
    relayWorkspaceId: 'rw_fixture',
    relaycastApiKey: 'fixture-relaycast',
    relayfileUrl: '',
    workflow: 'export default null;',
    workflowFileName: 'workflow.flow.ts',
    fileType: 'ts',
    sourceFileType: 'ts',
    inputs: {},
    hostedRuntime: { version: 1, stateRunId: runId },
    metadata: { controlPlane: 'relaycontrol' },
  };
  const wrapper = path.join(root, 'cli.mjs');
  await writeFile(
    wrapper,
    `import { createRelayCliSurface } from ${JSON.stringify(import.meta.resolve('@relayflows/sdk/relay-cli'))};
const code = await createRelayCliSurface().run(process.argv.slice(3), { stdout: s => process.stdout.write(s), stderr: s => process.stderr.write(s) });
process.exitCode = code;\n`
  );
  const daemonPids: number[] = [];
  const deps: CloudWorkerDependencies = {
    env: { ...process.env, AGENT_RELAY_HOME: path.join(root, 'home') },
    spawnProcess: ((
      command,
      ...args: Parameters<typeof spawn> extends [unknown, ...infer Rest] ? Rest : never
    ) => {
      const child = spawn(command, ...args);
      if (command.endsWith('relayflowd') && child.pid) daemonPids.push(child.pid);
      return child;
    }) as typeof spawn,
    cwd: () => root,
    now: () => new Date(),
    log: vi.fn(),
    error: vi.fn(),
    exit: (code) => {
      throw new Error(`exit:${code}`);
    },
    fetchImpl: fetch,
    resolveAgentRelayCliEntrypoint: () => wrapper,
  };
  const stateRoot = path.join(cloudWorkerStateDir(deps.env), 'hosted-v2', runId);
  roots.push({ root, journal: path.join(stateRoot, 'journal') });
  const input: Parameters<ExecuteWorkerAssignment>[0] = {
    payload,
    signal: new AbortController().signal,
    assignment: {
      id: randomUUID(),
      workspaceId,
      workerId: randomUUID(),
      runId,
      workflowRef: { type: 'inline', value: '' },
      status: 'running',
      queuedAt: new Date().toISOString(),
      assignedAt: null,
      startedAt: null,
      completedAt: null,
      queueDeadline: new Date().toISOString(),
    },
    worker: {
      baseUrl: 'https://fixture.test',
      workerId: randomUUID(),
      workerToken: 'fixture-worker-token',
      name: 'fixture',
      heartbeatIntervalMs: 1000,
      registeredAt: new Date().toISOString(),
      updatedAt: new Date().toISOString(),
    },
  };
  return { root, stateRoot, payload, deps, input, daemonPids, runner: createDefaultAssignmentRunner(deps) };
}

describe('self-hosted v2 assignment consumer', () => {
  it('refuses tenant, provider URL and arbitrary journal selectors before spawning', async () => {
    const f = await fixture();
    const spawnMock = vi.fn();
    f.deps.spawnProcess = spawnMock as typeof spawn;
    expect(() => validateHostedPayload({ ...f.payload, previousRunId: 'another-journal' })).toThrow(
      'hosted_assignment_binding_invalid'
    );
    expect(() => validateHostedPayload({ ...f.payload, metadata: { controlPlane: 'cloud' } })).toThrow(
      'hosted_assignment_binding_invalid'
    );
    const repository = {
      workspaceId: f.payload.workspaceId,
      organizationId: randomUUID(),
      userId: randomUUID(),
      runId: f.payload.runId,
      repositoryId: 7,
      connectionId: randomUUID(),
      authorizationRevision: '0',
      repository: {
        host: 'github' as const,
        owner: 'example',
        repo: 'project',
        baseSha: 'a'.repeat(40),
        baseBranch: 'main',
        branch: 'relayflow/test',
      },
    };
    const providerCredential = {
      token: 'sh_fp_fixture',
      credentialPath: `/api/v1/workflows/runs/${f.payload.runId}/repository/credential`,
      gitlabPath: `/api/v1/workflows/runs/${f.payload.runId}/gitlab`,
    };
    expect(() => validateHostedPayload({ ...f.payload, repository, providerCredential })).not.toThrow();
    for (const selector of ['credentialPath', 'gitlabPath'])
      expect(() =>
        validateHostedPayload({
          ...f.payload,
          repository,
          providerCredential: { ...providerCredential, [selector]: 'https://other.test/' },
        })
      ).toThrow('hosted_repository_binding_invalid');
    await mkdir(f.stateRoot, { recursive: true });
    await writeFile(
      path.join(f.stateRoot, 'receipt.json'),
      JSON.stringify({ identity: validateHostedPayload(f.payload), phase: 'running' })
    );
    await expect(f.runner(f.input)).rejects.toThrow('hosted_execution_outcome_unconfirmed');
    expect(spawnMock).not.toHaveBeenCalled();
  });

  it('refuses a missing journal or overlapping worker execution', async () => {
    const f = await fixture();
    await expect(
      f.runner({
        ...f.input,
        payload: {
          ...f.payload,
          hostedRuntime: { version: 1, stateRunId: f.payload.runId, engineRunId: 'lost-engine' },
        },
      })
    ).rejects.toThrow('hosted_journal_unavailable');
    await writeFile(path.join(f.stateRoot, 'execution.lock'), 'fixture');
    await expect(f.runner(f.input)).rejects.toThrow('hosted_execution_locked');
  });

  it.skipIf(!process.env.RELAYFLOWD_BIN)(
    'parks, records the Slack answer and resumes the actual journal without replaying effects',
    async () => {
      const f = await fixture();
      f.payload.workflow = `import { flow } from '@relayflows/surface';
export default flow('approval-proof', async (f) => {
  await f.run("printf 'before\\n' >> effects");
  const approved = await f.human('Ship this?', { to: 'slack:@U0APPROVER' });
  if (!approved) return f.done('declined');
  await f.run("printf 'after\\n' >> effects");
  return f.done('success');
});`;
      const parked = await f.runner(f.input);
      expect(parked.exitCode).toBe(3);
      for (const pid of f.daemonPids) expect(() => process.kill(pid, 0)).toThrow();
      expect(parked.result).toMatchObject({
        completionReason: 'needs_human',
        humanWait: { question: 'Ship this?', to: 'slack:@U0APPROVER' },
      });
      const first = parked.result as { engineRunId: string; humanWait: { waitId: string } };
      expect(await readFile(path.join(f.stateRoot, 'effects'), 'utf8')).toBe('before\n');
      await writeFile(path.join(f.stateRoot, 'repository-token'), 'fixture-crash-leftover');
      expect((await f.runner(f.input)).result).toEqual(parked.result); // Lost callback, no execution.
      await expect(readFile(path.join(f.stateRoot, 'repository-token'))).rejects.toMatchObject({
        code: 'ENOENT',
      });
      const resumed = {
        ...f.input,
        payload: {
          ...f.payload,
          runId: randomUUID(),
          hostedRuntime: {
            version: 1 as const,
            stateRunId: f.payload.runId,
            engineRunId: first.engineRunId,
            answer: { waitId: first.humanWait.waitId, answer: true, answeredBy: 'slack:U0APPROVER' },
          },
        },
      };
      // The process can die after the answer commits but before resume starts.
      // Recovery must use that answer and journal, rather than opening a new run.
      execFileSync(
        process.execPath,
        [
          f.deps.resolveAgentRelayCliEntrypoint(),
          'flows',
          'answer',
          first.engineRunId,
          first.humanWait.waitId,
          'yes',
          '--data-dir',
          path.join(f.stateRoot, 'journal'),
          '--by',
          'slack:U0APPROVER',
          '--json',
        ],
        { env: f.deps.env, cwd: f.stateRoot, stdio: 'pipe' }
      );
      const manualConnection = JSON.parse(
        await readFile(path.join(f.stateRoot, 'journal/connection.json'), 'utf8')
      ) as { pid: number };
      process.kill(manualConnection.pid, 'SIGTERM');
      await new Promise((resolve) => setTimeout(resolve, 250));
      const completed = await f.runner(resumed);
      expect(completed.result).toEqual({ engineRunId: first.engineRunId, completionReason: 'success' });
      expect(await readFile(path.join(f.stateRoot, 'effects'), 'utf8')).toBe('before\nafter\n');
      await f.runner(resumed);
      expect(await readFile(path.join(f.stateRoot, 'effects'), 'utf8')).toBe('before\nafter\n');
      expect(completed.summary).not.toMatch(/flows answer|flows resume|--data-dir/);
    },
    120_000
  );

  it.skipIf(!process.env.RELAYFLOWD_BIN)(
    'retains a declared step failure and its completion reason across repeated callbacks',
    async () => {
      const f = await fixture();
      f.payload.workflow = `import { flow } from '@relayflows/surface'; export default flow('failure-proof', async f => { await f.run("printf 'once\\n' >> effects"); return f.done('step_failed'); });`;
      const failed = await f.runner(f.input);
      expect(failed.exitCode).toBe(1);
      expect(failed.result).toMatchObject({ completionReason: 'step_failed' });
      expect((await f.runner(f.input)).result).toEqual(failed.result);
      expect(await readFile(path.join(f.stateRoot, 'effects'), 'utf8')).toBe('once\n');
    },
    120_000
  );

  it.skipIf(!process.env.RELAYFLOWD_BIN)(
    'checks out the pinned commit through the real GitLab smart-HTTP proxy contract',
    async () => {
      const f = await fixture();
      const bare = path.join(f.root, 'bare.git');
      const seed = path.join(f.root, 'seed');
      await mkdir(seed);
      execFileSync('git', ['init', '-q'], { cwd: seed });
      await writeFile(path.join(seed, 'README.md'), 'fixture\n');
      execFileSync('git', ['add', '.'], { cwd: seed });
      execFileSync(
        'git',
        ['-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.test', 'commit', '-qm', 'fixture'],
        { cwd: seed }
      );
      const sha = execFileSync('git', ['rev-parse', 'HEAD'], { cwd: seed, encoding: 'utf8' }).trim();
      execFileSync('git', ['clone', '--bare', seed, bare], { stdio: 'ignore' });
      const apiPath = `/api/v1/workflows/runs/${f.payload.runId}`;
      let prefix = `/cloud${apiPath}`;
      let proxyToken = 'sh_fp_fixture';
      const requests: string[] = [];
      const server = createServer(async (req, res) => {
        const url = req.url!;
        requests.push(url);
        if (url === `${prefix}/repository/credential`) {
          expect(req.headers.authorization).toBe(`Bearer ${proxyToken}`);
          res.setHeader('content-type', 'application/json');
          res.end(JSON.stringify({ host: 'gitlab', repositoryId: 7, proxy: true }));
          return;
        }
        if (req.headers.authorization !== `Basic ${Buffer.from(`oauth2:${proxyToken}`).toString('base64')}`) {
          res.writeHead(401, { 'www-authenticate': 'Basic realm="fixture"' });
          res.end();
          return;
        }
        if (url === `${prefix}/gitlab/info/refs?service=git-upload-pack`) {
          res.setHeader('content-type', 'application/x-git-upload-pack-advertisement');
          res.end(
            Buffer.concat([
              Buffer.from('001e# service=git-upload-pack\n0000'),
              execFileSync('git', ['upload-pack', '--stateless-rpc', '--advertise-refs', bare]),
            ])
          );
          return;
        }
        if (url === `${prefix}/gitlab/git-upload-pack` && req.method === 'POST') {
          const chunks: Buffer[] = [];
          for await (const chunk of req) chunks.push(Buffer.from(chunk));
          res.setHeader('content-type', 'application/x-git-upload-pack-result');
          res.end(
            execFileSync('git', ['upload-pack', '--stateless-rpc', bare], { input: Buffer.concat(chunks) })
          );
          return;
        }
        res.writeHead(404);
        res.end();
      });
      await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
      const address = server.address();
      if (!address || typeof address === 'string') throw new Error('fixture_listen_failed');
      f.input.worker.baseUrl = `http://127.0.0.1:${address.port}/cloud`;
      f.payload.repository = {
        workspaceId: f.payload.workspaceId,
        organizationId: randomUUID(),
        userId: randomUUID(),
        runId: f.payload.runId,
        repositoryId: 7,
        connectionId: randomUUID(),
        authorizationRevision: '0',
        repository: {
          host: 'gitlab',
          owner: 'example',
          repo: 'project',
          baseBranch: 'main',
          baseSha: sha,
          branch: 'relayflow/proof',
        },
      };
      f.payload.providerCredential = {
        token: proxyToken,
        credentialPath: `${apiPath}/repository/credential`,
        gitlabPath: `${apiPath}/gitlab`,
      };
      f.payload.workflow = `import { flow } from '@relayflows/surface'; export default flow('checkout-proof', async f => { await f.run('git rev-parse HEAD > checkout-head'); if (!(await f.human('Continue checkout?', { to: 'slack:@U0APPROVER' }))) return f.done('declined'); await f.run('git ls-remote origin HEAD > remote-head'); return f.done('success'); });`;
      try {
        const parked = await f.runner(f.input);
        expect(parked.exitCode).toBe(3);
        const first = parked.result as { engineRunId: string; humanWait: { waitId: string } };
        expect((await readFile(path.join(f.stateRoot, 'repository/checkout-head'), 'utf8')).trim()).toBe(sha);
        expect(requests).toContain(`${prefix}/gitlab/git-upload-pack`);
        const originalPrefix = prefix;
        const nextId = randomUUID();
        const nextPath = `/api/v1/workflows/runs/${nextId}`;
        prefix = `/cloud${nextPath}`;
        proxyToken = 'sh_fp_resume_fixture';
        const resumed = {
          ...f.input,
          payload: {
            ...f.payload,
            runId: nextId,
            repository: { ...f.payload.repository!, runId: nextId },
            providerCredential: {
              token: proxyToken,
              credentialPath: `${nextPath}/repository/credential`,
              gitlabPath: `${nextPath}/gitlab`,
            },
            hostedRuntime: {
              version: 1 as const,
              stateRunId: f.payload.runId,
              engineRunId: first.engineRunId,
              answer: { waitId: first.humanWait.waitId, answer: true, answeredBy: 'slack:U0APPROVER' },
            },
          },
        };
        const realSpawn = f.deps.spawnProcess;
        let failAnswer = true;
        f.deps.spawnProcess = ((command: string, args: string[], options: Parameters<typeof spawn>[2]) => {
          if (failAnswer && args.includes('answer')) {
            failAnswer = false;
            return spawn(
              process.execPath,
              [
                '-e',
                `console.log(JSON.stringify({runId:${JSON.stringify(first.engineRunId)},diagnostics:[{kind:'fixture_failure'}]}));process.exitCode=1`,
              ],
              options
            );
          }
          return realSpawn(command, args, options);
        }) as typeof spawn;
        await expect(f.runner(resumed)).rejects.toThrow('hosted_answer_not_recorded');
        expect(
          execFileSync('git', ['remote', 'get-url', 'origin'], {
            cwd: path.join(f.stateRoot, 'repository'),
            encoding: 'utf8',
          }).trim()
        ).toContain(prefix);
        const failedPrefix = prefix;
        const finalId = randomUUID();
        const finalPath = `/api/v1/workflows/runs/${finalId}`;
        prefix = `/cloud${finalPath}`;
        proxyToken = 'sh_fp_after_failure';
        const recovered = {
          ...resumed,
          payload: {
            ...resumed.payload,
            runId: finalId,
            repository: { ...resumed.payload.repository, runId: finalId },
            providerCredential: {
              token: proxyToken,
              credentialPath: `${finalPath}/repository/credential`,
              gitlabPath: `${finalPath}/gitlab`,
            },
          },
        };
        expect((await f.runner(recovered)).exitCode).toBe(0);
        expect(await readFile(path.join(f.stateRoot, 'repository/remote-head'), 'utf8')).toContain(sha);
        const config = await readFile(path.join(f.stateRoot, 'repository/.git/config'), 'utf8');
        expect(config).toContain(prefix);
        expect(config).not.toContain(originalPrefix);
        expect(config).not.toContain(failedPrefix);
        await expect(readFile(path.join(f.stateRoot, 'repository-token'))).rejects.toMatchObject({
          code: 'ENOENT',
        });
        expect(await readFile(path.join(f.stateRoot, 'repository/.git/config'), 'utf8')).not.toContain(
          proxyToken
        );
      } finally {
        server.closeAllConnections();
        await new Promise<void>((resolve, reject) =>
          server.close((error) => (error ? reject(error) : resolve()))
        );
      }
    },
    120_000
  );
});

describe('hosted receipt and credential recovery', () => {
  it('rejects corrupt receipt phases and an orphaned journal without spawning', async () => {
    const f = await fixture();
    const spawnMock = vi.fn();
    f.deps.spawnProcess = spawnMock as typeof spawn;
    await mkdir(f.stateRoot, { recursive: true, mode: 0o777 });
    await chmod(f.stateRoot, 0o777);
    await writeFile(
      path.join(f.stateRoot, 'receipt.json'),
      JSON.stringify({ identity: validateHostedPayload(f.payload), phase: 'unknown' })
    );
    await expect(f.runner(f.input)).rejects.toThrow('hosted_receipt_invalid');
    expect((await stat(f.stateRoot)).mode & 0o777).toBe(0o700);
    await rm(path.join(f.stateRoot, 'receipt.json'));
    await mkdir(path.join(f.stateRoot, 'journal'));
    await writeFile(path.join(f.stateRoot, 'journal/fixture.sqlite3'), 'fixture');
    await expect(f.runner(f.input)).rejects.toThrow('hosted_journal_receipt_missing');
    expect(spawnMock).not.toHaveBeenCalled();
  });

  it('refuses a different engine on settled receipt reuse and retains the original receipt', async () => {
    const f = await fixture();
    f.deps.spawnProcess = vi.fn() as typeof spawn;
    const receipt = {
      identity: validateHostedPayload(f.payload),
      phase: 'settled',
      report: { runId: 'engine-original', status: 'completed', ok: true, completionReason: 'success' },
    };
    await mkdir(f.stateRoot, { recursive: true });
    await writeFile(path.join(f.stateRoot, 'receipt.json'), JSON.stringify(receipt));
    await expect(
      f.runner({
        ...f.input,
        payload: {
          ...f.payload,
          hostedRuntime: { version: 1, stateRunId: f.payload.runId, engineRunId: 'engine-other' },
        },
      })
    ).rejects.toThrow('hosted_engine_run_changed');
    expect(JSON.parse(await readFile(path.join(f.stateRoot, 'receipt.json'), 'utf8'))).toEqual(receipt);
  });

  it('removes a partially mounted CLI login when later materialization fails', async () => {
    const f = await fixture();
    f.payload.cliCredentials = {
      ref: 'sh_fixture',
      path: `/api/v1/workers/{workerId}/assignments/${f.payload.runId}/cli-credentials`,
      credentials: [{ credentialId: 'codex-fixture', provider: 'openai', cli: 'codex' }],
    };
    f.deps.fetchImpl = vi.fn(async () =>
      Response.json({
        files: [
          {
            credentialId: 'codex-fixture',
            provider: 'openai',
            cli: 'codex',
            homeEnv: 'CODEX_HOME',
            directory: '.codex',
            file: 'auth.json',
            content: 'fixture-login',
          },
        ],
      })
    ) as typeof fetch;
    const mkdirOriginal = fsp.mkdir.bind(fsp);
    const spy = vi.spyOn(fsp, 'mkdir').mockImplementation(((directory, options) => {
      if (String(directory).endsWith('/.grok'))
        return Promise.reject(Object.assign(new Error('fixture disk failure'), { code: 'ENOSPC' }));
      return mkdirOriginal(directory, options);
    }) as typeof fsp.mkdir);
    try {
      await expect(f.runner(f.input)).rejects.toThrow('fixture disk failure');
    } finally {
      spy.mockRestore();
    }
    await expect(stat(cliLoginHome(f.stateRoot))).rejects.toMatchObject({ code: 'ENOENT' });
  });

  it('writes back a crash-leftover login before cleanup and preserves failed CLI names for callback retries', async () => {
    const f = await fixture();
    f.payload.cliCredentials = {
      ref: 'sh_fixture',
      path: `/api/v1/workers/{workerId}/assignments/${f.payload.runId}/cli-credentials`,
      credentials: [{ credentialId: 'codex-fixture', provider: 'openai', cli: 'codex' }],
    };
    const puts: string[] = [];
    f.deps.fetchImpl = vi.fn(async (_url, init) => {
      puts.push(String(init?.body));
      return Response.json({ error: 'refused' }, { status: 403 });
    }) as typeof fetch;
    await mkdir(path.join(cliLoginHome(f.stateRoot), '.codex'), { recursive: true });
    await writeFile(path.join(cliLoginHome(f.stateRoot), '.codex/auth.json'), 'fixture-rotated-login');
    await mkdir(f.stateRoot, { recursive: true });
    await writeFile(
      path.join(f.stateRoot, 'receipt.json'),
      JSON.stringify({
        identity: validateHostedPayload(f.payload),
        phase: 'settled',
        report: { runId: 'engine-original', status: 'completed', ok: true, completionReason: 'success' },
        loginFiles: [{ credentialId: 'codex-fixture', cli: 'codex', name: '.codex/auth.json' }],
      })
    );
    const outcome = await f.runner(f.input);
    expect(puts).toEqual([JSON.stringify({ content: 'fixture-rotated-login' })]);
    expect(outcome.result).toMatchObject({ cliLoginWriteBackFailed: ['codex'] });
    expect(outcome.summary).toContain('sign in again');
    await expect(stat(cliLoginHome(f.stateRoot))).rejects.toMatchObject({ code: 'ENOENT' });
    expect((await f.runner(f.input)).result).toMatchObject({ cliLoginWriteBackFailed: ['codex'] });
  });
});

describe('hosted command lifecycle', () => {
  it('decodes a multi-byte report split across stdout chunks', async () => {
    const f = await fixture();
    const result = await runHostedCommand({
      command: process.execPath,
      args: [
        '-e',
        "const b=Buffer.from('✅');process.stdout.write(b.subarray(0,1));setTimeout(()=>process.stdout.write(b.subarray(1)),30)",
      ],
      cwd: f.root,
      env: f.deps.env,
      signal: f.input.signal,
      deps: f.deps,
    });
    expect(result.stdout).toBe('✅');
  });

  it.skipIf(process.platform === 'win32')(
    'stops a descendant in its own group before cancellation settles',
    async () => {
      const f = await fixture();
      const abort = new AbortController();
      const ready = path.join(f.root, 'ready');
      const effect = path.join(f.root, 'effect');
      await writeFile(
        path.join(f.root, 'worker-child.cjs'),
        "const fs=require('node:fs'); process.on('SIGTERM',()=>{});fs.writeFileSync('ready',String(process.pid));setTimeout(()=>fs.writeFileSync('effect','unexpected'),5000);setInterval(()=>{},1000);"
      );
      const parent =
        "const {spawn}=require('node:child_process');spawn(process.execPath,['worker-child.cjs'],{detached:true,stdio:'ignore'});setInterval(()=>{},1000);";
      const running = runHostedCommand({
        command: process.execPath,
        args: ['-e', parent],
        cwd: f.root,
        env: f.deps.env,
        signal: abort.signal,
        deps: f.deps,
      });
      const refusal = expect(running).rejects.toThrow('hosted_execution_cancelled');
      await vi.waitFor(async () => expect(await readFile(ready, 'utf8')).toMatch(/^\d+$/), { timeout: 3000 });
      const pid = Number(await readFile(ready, 'utf8'));
      const effectDeadline = Date.now() + 5250;
      abort.abort();
      await refusal;
      await vi.waitFor(
        () => {
          const processState = spawnSync('ps', ['-p', String(pid), '-o', 'stat='], {
            encoding: 'utf8',
            timeout: 1000,
            killSignal: 'SIGKILL',
          });
          expect(processState.error).toBeUndefined();
          if (
            processState.status === 1 &&
            processState.stdout.trim() === '' &&
            processState.stderr.trim() === ''
          )
            return;
          expect(processState.status).toBe(0);
          // Container PID1 may not reap an orphan. Z cannot execute again;
          // stopped/sleeping/runnable processes are deliberately rejected.
          expect(processState.stdout.trim()).toMatch(/^Z/);
        },
        { timeout: 3000 }
      );
      await new Promise((resolve) => setTimeout(resolve, Math.max(0, effectDeadline - Date.now())));
      await expect(stat(effect)).rejects.toMatchObject({ code: 'ENOENT' });
    },
    10000
  );
});

it.skipIf(!process.env.RELAYFLOWD_BIN)(
  'cancels an active journal command and stops its owned runtime before cleanup',
  async () => {
    const f = await fixture();
    const ready = path.join(f.stateRoot, 'effect-ready');
    const effect = path.join(f.stateRoot, 'unexpected-effect');
    await mkdir(f.stateRoot, { recursive: true });
    await writeFile(
      path.join(f.stateRoot, 'cancel-effect.cjs'),
      "require('fs').writeFileSync('effect-ready','ready');process.on('SIGTERM',()=>{});setTimeout(()=>require('fs').writeFileSync('unexpected-effect','unexpected'),10000);setInterval(()=>{},1000);"
    );
    f.payload.workflow =
      "import { flow } from '@relayflows/surface';export default flow('cancel-proof',async f=>{await f.run('node cancel-effect.cjs');return f.done('success');});";
    const controller = new AbortController();
    const running = f.runner({ ...f.input, signal: controller.signal });
    const refusal = expect(running).rejects.toThrow();
    await vi.waitFor(async () => expect(await readFile(ready, 'utf8')).toBe('ready'), { timeout: 10000 });
    controller.abort();
    await refusal;
    for (const pid of f.daemonPids) expect(() => process.kill(pid, 0)).toThrow();
    await expect(stat(effect)).rejects.toMatchObject({ code: 'ENOENT' });
    await expect(f.runner(f.input)).rejects.toThrow('hosted_execution_outcome_unconfirmed');
  },
  20000
);

it('leaves input setup failures prepared without starting a runtime', async () => {
  const f = await fixture();
  const spawnMock = vi.fn();
  f.deps.spawnProcess = spawnMock as typeof spawn;
  await mkdir(path.join(f.stateRoot, 'input.json'), { recursive: true });
  await expect(f.runner(f.input)).rejects.toMatchObject({ code: 'EISDIR' });
  expect(JSON.parse(await readFile(path.join(f.stateRoot, 'receipt.json'), 'utf8')).phase).toBe('prepared');
  await expect(stat(path.join(f.stateRoot, 'journal'))).rejects.toMatchObject({ code: 'ENOENT' });
  expect(spawnMock).not.toHaveBeenCalled();
});

it('removes its temporary file when atomic workflow publication fails', async () => {
  const f = await fixture();
  await mkdir(path.join(f.stateRoot, 'workflow.flow.ts'), { recursive: true });
  await expect(f.runner(f.input)).rejects.toMatchObject({ code: 'EISDIR' });
  expect((await fsp.readdir(f.stateRoot)).filter((name) => name.endsWith('.tmp'))).toEqual([]);
});

it('attempts both provider cleanups even when login cleanup fails', async () => {
  const f = await fixture();
  await mkdir(f.stateRoot, { recursive: true });
  await writeFile(
    path.join(f.stateRoot, 'receipt.json'),
    JSON.stringify({
      identity: validateHostedPayload(f.payload),
      phase: 'settled',
      report: { runId: 'engine-original', status: 'completed', ok: true, completionReason: 'success' },
    })
  );
  await writeFile(path.join(f.stateRoot, 'repository-token'), 'fixture-token');
  await mkdir(path.join(f.stateRoot, 'gh'));
  await writeFile(path.join(f.stateRoot, 'gh/hosts.yml'), 'fixture-token');
  const remove = fsp.rm.bind(fsp);
  const spy = vi
    .spyOn(fsp, 'rm')
    .mockImplementation(((file, options) =>
      String(file) === cliLoginHome(f.stateRoot)
        ? Promise.reject(new Error('fixture cleanup failure'))
        : remove(file, options)) as typeof fsp.rm);
  try {
    await expect(f.runner(f.input)).rejects.toThrow('hosted_secret_cleanup_failed');
  } finally {
    spy.mockRestore();
  }
  await expect(stat(path.join(f.stateRoot, 'repository-token'))).rejects.toMatchObject({ code: 'ENOENT' });
  await expect(stat(path.join(f.stateRoot, 'gh'))).rejects.toMatchObject({ code: 'ENOENT' });
});
