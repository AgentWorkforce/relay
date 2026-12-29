import fs from 'node:fs/promises';
import path from 'node:path';
import { afterEach, expect, it, vi } from 'vitest';
import { fixture, disposeHostedFixtures } from '../../../../../tests/fixtures/hosted-worker.js';
import { validateHostedPayload } from './cloud-worker-hosted.js';
import {
  cliLoginHome,
  materializeCliCredentials,
  writeBackCliCredentials,
} from './cloud-worker-cli-credentials.js';

afterEach(disposeHostedFixtures);
const attacks = ['ancestor', 'home', 'parent', 'leaf', 'hardlink', 'traversal'] as const;
const cases = (['codex', 'grok'] as const).flatMap((cli) =>
  attacks.flatMap((attack) => (['live', 'recovery'] as const).map((mode) => ({ cli, attack, mode })))
);
it.skipIf(process.platform === 'win32').each(cases)(
  'confines $mode $cli login writeback against $attack paths',
  async ({ cli, attack, mode }) => {
    const f = await fixture();
    const credentialId = `${cli}-fixture`;
    f.payload.cliCredentials = {
      ref: 'sh_fixture',
      path: `/api/v1/workers/{workerId}/assignments/${f.payload.runId}/cli-credentials`,
      credentials: [{ credentialId, provider: 'fixture', cli }],
    };
    const uploads: string[] = [];
    f.deps.fetchImpl = vi.fn(async (_url, init) => {
      if (init?.method === 'PUT') {
        uploads.push(String(init.body));
        return Response.json({ ok: true });
      }
      return Response.json({
        files: [
          {
            credentialId,
            provider: 'fixture',
            cli,
            homeEnv: cli === 'codex' ? 'CODEX_HOME' : 'GROK_HOME',
            directory: `.${cli}`,
            file: 'auth.json',
            content: 'fixture-original',
          },
        ],
      });
    }) as typeof fetch;
    const materialized = await materializeCliCredentials({
      worker: f.input.worker,
      credentials: f.payload.cliCredentials,
      runDir: f.stateRoot,
      fetchImpl: f.deps.fetchImpl,
    });
    const home = cliLoginHome(f.stateRoot);
    const outside = path.join(f.root, 'outside');
    const sentinel = 'harmless-own-temp-sentinel';
    await fs.mkdir(outside, { recursive: true });
    await fs.writeFile(path.join(outside, 'auth.json'), sentinel);
    let name = `.${cli}/auth.json`;
    let target = path.join(outside, 'auth.json');
    if (attack === 'ancestor') {
      await fs.rm(path.join(home, `.${cli}`), { recursive: true });
      await fs.symlink(outside, path.join(home, `.${cli}`));
    }
    if (attack === 'leaf') {
      await fs.rm(materialized.files[0]!.filePath);
      await fs.symlink(path.join(outside, 'auth.json'), materialized.files[0]!.filePath);
    }
    if (attack === 'hardlink') {
      await fs.rm(materialized.files[0]!.filePath);
      await fs.link(path.join(outside, 'auth.json'), materialized.files[0]!.filePath);
    }
    if (attack === 'home') {
      await fs.mkdir(path.join(outside, `.${cli}`));
      target = path.join(outside, `.${cli}/auth.json`);
      await fs.writeFile(target, sentinel);
      await fs.rm(home, { recursive: true });
      await fs.symlink(outside, home);
    }
    if (attack === 'parent') {
      await fs.mkdir(path.join(outside, path.basename(home), `.${cli}`), { recursive: true });
      target = path.join(outside, path.basename(home), `.${cli}/auth.json`);
      await fs.writeFile(target, sentinel);
      await fs.rm(path.dirname(home), { recursive: true });
      await fs.symlink(outside, path.dirname(home));
    }
    if (attack === 'traversal') {
      materialized.files[0]!.filePath = path.join(outside, 'auth.json');
      name = path.relative(home, materialized.files[0]!.filePath);
    }
    if (mode === 'live') {
      const result = await writeBackCliCredentials({
        worker: f.input.worker,
        credentials: f.payload.cliCredentials,
        materialized,
        fetchImpl: f.deps.fetchImpl,
      });
      expect(result.written).toBe(0);
      expect(result.failed).toEqual([{ credentialId, cli }]);
    } else {
      await fs.mkdir(f.stateRoot, { recursive: true });
      await fs.writeFile(
        path.join(f.stateRoot, 'receipt.json'),
        JSON.stringify({
          identity: validateHostedPayload(f.payload),
          phase: 'settled',
          runtimeStopped: true,
          cleanupPending: true,
          loginFiles: [{ credentialId, cli, name }],
          report: { runId: 'engine-original', status: 'completed', ok: true, completionReason: 'success' },
        })
      );
      const result = await f.runner(f.input).catch(() => undefined);
      if (attack !== 'traversal') expect(result?.result?.cliLoginWriteBackFailed).toEqual([cli]);
    }
    expect(uploads).toEqual([]);
    expect(await fs.readFile(path.join(outside, 'auth.json'), 'utf8')).toBe(sentinel);
    expect(await fs.readFile(target, 'utf8')).toBe(sentinel);
  }
);

it.skipIf(process.platform === 'win32').each(['codex', 'grok'])(
  'allows valid bound $0 files through a configured canonical root alias',
  async (cli) => {
    const f = await fixture();
    const credentialId = `${cli}-fixture`;
    const credentials = {
      ref: 'sh_fixture',
      path: `/api/v1/workers/{workerId}/assignments/${f.payload.runId}/cli-credentials`,
      credentials: [{ credentialId, provider: 'fixture', cli }],
    };
    const uploads: string[] = [];
    const fetchImpl = vi.fn(async (_url, init) => {
      if (init?.method === 'PUT') {
        uploads.push(String(init.body));
        return Response.json({ ok: true });
      }
      return Response.json({
        files: [
          {
            credentialId,
            provider: 'fixture',
            cli,
            homeEnv: cli === 'codex' ? 'CODEX_HOME' : 'GROK_HOME',
            directory: `.${cli}`,
            file: 'auth.json',
            content: 'fixture-original',
          },
        ],
      });
    }) as typeof fetch;
    const materialized = await materializeCliCredentials({
      worker: f.input.worker,
      credentials,
      runDir: f.stateRoot,
      fetchImpl,
    });
    await fs.writeFile(materialized.files[0]!.filePath, 'fixture-valid-rotated');
    const alias = path.join(f.root, 'configured-alias');
    await fs.symlink(path.dirname(path.dirname(materialized.home)), alias);
    materialized.home = path.join(alias, 'cli-logins', path.basename(materialized.home));
    materialized.files[0]!.filePath = path.join(materialized.home, `.${cli}/auth.json`);
    expect(
      await writeBackCliCredentials({ worker: f.input.worker, credentials, materialized, fetchImpl })
    ).toEqual({ written: 1, failed: [] });
    expect(uploads).toEqual([JSON.stringify({ content: 'fixture-valid-rotated' })]);
  }
);

it.each(['credentialId', 'cli', 'layout'])(
  'refuses altered %s binding before any live upload',
  async (binding) => {
    const f = await fixture();
    const credentials = {
      ref: 'sh_fixture',
      path: `/api/v1/workers/{workerId}/assignments/${f.payload.runId}/cli-credentials`,
      credentials: [{ credentialId: 'codex-fixture', provider: 'fixture', cli: 'codex' }],
    };
    const uploads: string[] = [];
    const fetchImpl = vi.fn(async (_url, init) => {
      if (init?.method === 'PUT') {
        uploads.push(String(init.body));
        return Response.json({ ok: true });
      }
      return Response.json({
        files: [
          {
            credentialId: 'codex-fixture',
            provider: 'fixture',
            cli: 'codex',
            homeEnv: 'CODEX_HOME',
            directory: '.codex',
            file: 'auth.json',
            content: 'fixture-original',
          },
        ],
      });
    }) as typeof fetch;
    const materialized = await materializeCliCredentials({
      worker: f.input.worker,
      credentials,
      runDir: f.stateRoot,
      fetchImpl,
    });
    const file = materialized.files[0]!;
    await fs.writeFile(file.filePath, 'fixture-rotated');
    if (binding === 'credentialId') file.credentialId = 'not-offered';
    if (binding === 'cli') file.cli = 'grok';
    if (binding === 'layout')
      file.filePath =
        materialized.home +
        path.sep +
        '.codex' +
        path.sep +
        '..' +
        path.sep +
        '.codex' +
        path.sep +
        'auth.json';
    const outcome = await writeBackCliCredentials({
      worker: f.input.worker,
      credentials,
      materialized,
      fetchImpl,
    });
    expect(uploads).toEqual([]);
    expect(outcome.written).toBe(0);
    expect(outcome.failed).toHaveLength(1);
  }
);
