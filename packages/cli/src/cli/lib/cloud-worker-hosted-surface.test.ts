import { randomUUID } from 'node:crypto';
import { mkdir, readFile, realpath, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { afterEach, expect, it, vi } from 'vitest';
import { fixture, disposeHostedFixtures } from '../../../../../tests/fixtures/hosted-worker.js';
import { runHostedCommand } from './cloud-worker-hosted-process.js';
import { provisionSurfacePackage } from './product-surface-store.js';

// Keep the real runner, receipts and package links. Only replace npm and the
// journal processes so the resume path runs even without RELAYFLOWD_BIN.
vi.mock('./product-surface-store.js', { spy: true });
vi.mock('./cloud-worker-hosted-process.js', async (original) => ({
  ...(await original<typeof import('./cloud-worker-hosted-process.js')>()),
  startHostedJournalDaemon: async () => async () => {},
  runHostedCommand: vi.fn(),
}));

afterEach(async () => {
  vi.resetAllMocks();
  await disposeHostedFixtures();
});

async function park() {
  const f = await fixture();
  const file = path.join(f.stateRoot, 'receipt.json');
  const receipt = async () => JSON.parse(await readFile(file, 'utf8'));
  const link = path.join(f.stateRoot, 'node_modules', '@relayflows', 'surface');
  const humanWait = { waitId: 'human-1', question: 'Continue?', to: 'reviewer' };
  const runId = 'engine-1';
  vi.mocked(runHostedCommand).mockResolvedValueOnce({
    code: 3,
    stdout: JSON.stringify({ runId, humanWait }),
  });
  expect((await f.runner(f.input)).exitCode).toBe(3);
  const parked = await receipt();
  const installed = JSON.parse(await readFile(path.join(link, 'package.json'), 'utf8'));
  expect(parked.surfaceVersion).toBe(installed.version);
  const resume = () =>
    f.runner({
      ...f.input,
      payload: {
        ...f.payload,
        runId: randomUUID(),
        hostedRuntime: {
          version: 1,
          stateRunId: f.payload.runId,
          engineRunId: runId,
          answer: { waitId: humanWait.waitId, answer: true, answeredBy: 'slack:U0APPROVER' },
        },
      },
    });
  const setVersion = (surfaceVersion?: string) =>
    writeFile(file, JSON.stringify({ ...parked, surfaceVersion }));
  const store = path.join(f.root, 'store');
  const older = path.join(store, 'node_modules', '@relayflows', 'surface');
  await mkdir(older, { recursive: true });
  await writeFile(path.join(older, 'runtime.js'), '');
  const install = (version: string) =>
    writeFile(
      path.join(older, 'package.json'),
      JSON.stringify({
        name: '@relayflows/surface',
        version,
        exports: { './runtime': './runtime.js' },
      })
    );
  return { receipt, link, store, older, resume, setVersion, install, runId };
}

it.each([undefined, '2.0.65'])('restores a paused workflow with recorded version %s', async (recorded) => {
  const f = await park();
  const version = recorded ?? '2.0.66';
  await f.setVersion(recorded);
  await f.install(version);
  vi.mocked(provisionSurfacePackage).mockImplementationOnce(async (pkg) => {
    expect(pkg).toEqual({ name: '@relayflows/surface', range: version });
    expect((await f.receipt()).surfaceVersion).toBe(version);
    return f.store;
  });
  vi.mocked(runHostedCommand)
    .mockResolvedValueOnce({ code: 0, stdout: '' })
    .mockImplementationOnce(async ({ args }) => {
      expect(args).toContain('resume');
      expect(await f.receipt()).toMatchObject({ phase: 'running', surfaceVersion: version });
      expect(await realpath(f.link)).toBe(await realpath(f.older));
      return {
        code: 0,
        stdout: JSON.stringify({
          runId: f.runId,
          status: 'completed',
          ok: true,
          completionReason: 'success',
        }),
      };
    });
  expect((await f.resume()).exitCode).toBe(0);
  expect(provisionSurfacePackage).toHaveBeenCalledOnce();
  expect(await f.receipt()).toMatchObject({ phase: 'settled', surfaceVersion: version });
});

it('rejects a non-version before provisioning or answering the parked run', async () => {
  const f = await park();
  await f.setVersion('latest');
  await expect(f.resume()).rejects.toThrow('hosted_receipt_invalid');
  expect(provisionSurfacePackage).not.toHaveBeenCalled();
  expect(runHostedCommand).toHaveBeenCalledOnce();
});

it('keeps the original link and receipt if the store returns the wrong version', async () => {
  const f = await park();
  const original = await realpath(f.link);
  await f.setVersion('2.0.66');
  await f.install('2.0.65');
  vi.mocked(provisionSurfacePackage).mockResolvedValueOnce(f.store);
  await expect(f.resume()).rejects.toThrow('Expected @relayflows/surface@2.0.66');
  expect(await realpath(f.link)).toBe(original);
  expect(await f.receipt()).toMatchObject({ phase: 'settled', surfaceVersion: '2.0.66' });
  expect(runHostedCommand).toHaveBeenCalledOnce();
});
