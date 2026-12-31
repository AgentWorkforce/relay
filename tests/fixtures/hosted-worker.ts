import { spawn, type ChildProcess } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { vi } from 'vitest';
import {
  cloudWorkerStateDir,
  type WorkerWorkflowPayload,
  type ExecuteWorkerAssignment,
} from '../../packages/cloud/src/worker.js';
import { createDefaultAssignmentRunner } from '../../packages/cli/src/cli/commands/cloud-worker.js';
import type { CloudWorkerDependencies } from '../../packages/cli/src/cli/lib/cloud-worker-runtime-env.js';
const roots: Array<{ root: string; stateRoot: string; children: Set<ChildProcess> }> = [];
/** Stop fixture-owned handles after each case; never trust a persisted PID.
 * @returns Resolves after bounded child-handle teardown and private-path cleanup.
 */
export async function disposeHostedFixtures() {
  for (const { root, stateRoot, children } of roots.splice(0)) {
    await writeFile(path.join(stateRoot, 'fixture-stop'), 'stop').catch(() => undefined);
    for (const child of children) {
      if (child.exitCode === null && child.signalCode === null) {
        // Only live child handles created by this fixture may be terminated.
        child.kill('SIGKILL');
        await Promise.race([
          new Promise<void>((resolve) => child.once('exit', () => resolve())),
          new Promise<void>((resolve) => setTimeout(resolve, 1000)),
        ]);
      }
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
    await rm(root, { recursive: true, force: true });
  }
}

/** Create an isolated self-hosted assignment and record all spawned child handles.
 * @returns The private test root, bound assignment, runner and mutable DI seams.
 */
export async function fixture() {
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
  const children = new Set<ChildProcess>();
  const daemons = new Set<ChildProcess>();
  const deps: CloudWorkerDependencies = {
    env: { ...process.env, AGENT_RELAY_HOME: path.join(root, 'home') },
    spawnProcess: ((
      command,
      ...args: Parameters<typeof spawn> extends [unknown, ...infer Rest] ? Rest : never
    ) => {
      const child = spawn(command, ...args);
      children.add(child);
      if (command.endsWith('relayflowd')) daemons.add(child);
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
  roots.push({ root, stateRoot, children });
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
  return {
    root,
    stateRoot,
    payload,
    deps,
    input,
    daemons,
    children,
    runner: createDefaultAssignmentRunner(deps),
  };
}
