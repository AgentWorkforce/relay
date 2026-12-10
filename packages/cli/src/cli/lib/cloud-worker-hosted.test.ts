import { spawn, execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdtemp, readFile, writeFile, mkdir, rm } from 'node:fs/promises';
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
  const deps: CloudWorkerDependencies = {
    env: { ...process.env, AGENT_RELAY_HOME: path.join(root, 'home') },
    spawnProcess: spawn,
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
  return { root, stateRoot, payload, deps, input, runner: createDefaultAssignmentRunner(deps) };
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
    expect(() =>
      validateHostedPayload({
        ...f.payload,
        providerCredential: { token: 'sh_fp_fixture', credentialPath: 'https://other.test', gitlabPath: '/' },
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
        expect((await f.runner(resumed)).exitCode).toBe(0);
        expect(await readFile(path.join(f.stateRoot, 'repository/remote-head'), 'utf8')).toContain(sha);
        const config = await readFile(path.join(f.stateRoot, 'repository/.git/config'), 'utf8');
        expect(config).toContain(prefix);
        expect(config).not.toContain(originalPrefix);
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
