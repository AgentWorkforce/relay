import fs from 'node:fs';
import fsp from 'node:fs/promises';
import childProcess, { spawn } from 'node:child_process';
import { Duplex } from 'node:stream';
import path from 'node:path';
import { syncBuiltinESMExports } from 'node:module';
import { afterEach, expect, it, vi } from 'vitest';
import { fixture, disposeHostedFixtures } from '../../../../../tests/fixtures/hosted-worker.js';
import { validateHostedPayload } from './cloud-worker-hosted.js';
import {
  runHostedCommand,
  HostedStopUnconfirmedError,
  supportsHostedRuntime,
} from './cloud-worker-hosted-process.js';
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
      "const fs=require('node:fs');const net=require('node:net');const cleanup=new net.Socket({fd:3,readable:true,writable:false});const stop=()=>{fs.writeFileSync('fixture-stopped','yes');process.exit(0);};cleanup.on('data',stop);cleanup.on('end',stop);cleanup.on('close',stop);cleanup.on('error',stop);setTimeout(stop,5000).unref();fs.writeFileSync('ready','yes');setInterval(()=>{},1000);"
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
      try {
        channel?.end('stop');
        await command.catch(() => undefined);
        await vi.waitFor(
          async () => expect(await fsp.readFile(path.join(f.root, 'fixture-stopped'), 'utf8')).toBe('yes'),
          { timeout: 2000 }
        );
      } finally {
        channel?.destroy();
      }
    }
  },
  10000
);

it('refuses hosted v2 before private state or spawn on unsupported Windows while retaining legacy support', async () => {
  expect(supportsHostedRuntime('win32')).toBe(false);
  expect(supportsHostedRuntime('linux')).toBe(true);
  expect(supportsHostedRuntime('darwin')).toBe(true);
  const f = await fixture();
  const descriptor = Object.getOwnPropertyDescriptor(process, 'platform')!;
  const spawnMock = vi.fn();
  f.deps.spawnProcess = spawnMock as typeof spawn;
  try {
    Object.defineProperty(process, 'platform', { ...descriptor, value: 'win32' });
    await expect(f.runner(f.input)).rejects.toThrow('hosted_runtime_platform_unsupported');
  } finally {
    Object.defineProperty(process, 'platform', descriptor);
  }
  expect(spawnMock).not.toHaveBeenCalled();
  await expect(fsp.stat(f.stateRoot)).rejects.toMatchObject({ code: 'ENOENT' });
});

it('does not signal a reused process-group identity', async () => {
  const f = await fixture();
  let pid = 0;
  let changed = false;
  let probes = 0;
  const originalSpawn = f.deps.spawnProcess;
  f.deps.spawnProcess = ((...args: Parameters<typeof spawn>) => {
    const child = originalSpawn(...args);
    pid = child.pid!;
    return child;
  }) as typeof spawn;
  const probe = vi.spyOn(childProcess, 'execFileSync').mockImplementation((() => {
    probes++;
    return `${pid} 1 ${pid} S ${changed ? 'reused-birth' : 'original-birth'}\n`;
  }) as typeof childProcess.execFileSync);
  const signaled: number[] = [];
  const kill = vi.spyOn(process, 'kill').mockImplementation(((id) => {
    signaled.push(id);
    return true;
  }) as typeof process.kill);
  const abort = new AbortController();
  syncBuiltinESMExports();
  const command = runHostedCommand({
    command: process.execPath,
    args: ['-e', 'setInterval(()=>{},1000)'],
    cwd: f.root,
    env: f.deps.env,
    signal: abort.signal,
    deps: f.deps,
  });
  const rejection = expect(command).rejects.toBeInstanceOf(HostedStopUnconfirmedError);
  try {
    await vi.waitFor(() => expect(probes).toBeGreaterThan(0), { timeout: 2000 });
    changed = true;
    abort.abort();
    await rejection;
    expect(signaled).toEqual([]);
  } finally {
    probe.mockRestore();
    kill.mockRestore();
    syncBuiltinESMExports();
  }
});

it('keeps confirmed pipe shutdown successful when an observed helper holds stdout briefly', async () => {
  const f = await fixture();
  const script =
    "require('node:child_process').spawn(process.execPath,['-e','setInterval(()=>{},1000)'],{stdio:['ignore','inherit','inherit']});setTimeout(()=>process.exit(0),800);";
  const result = await runHostedCommand({
    command: process.execPath,
    args: ['-e', script],
    cwd: f.root,
    env: f.deps.env,
    signal: f.input.signal,
    deps: f.deps,
  });
  expect(result.code).toBe(0);
});

it('preserves uncertain running outcome when recovery removal fails and persists cleanup metadata', async () => {
  const f = await fixture();
  const receiptPath = path.join(f.stateRoot, 'receipt.json');
  await fsp.mkdir(f.stateRoot, { recursive: true });
  await fsp.writeFile(
    receiptPath,
    JSON.stringify({ identity: validateHostedPayload(f.payload), phase: 'running', runtimeStopped: true })
  );
  const original = fsp.rm.bind(fsp);
  const spy = vi
    .spyOn(fsp, 'rm')
    .mockImplementation(((file, opts) =>
      String(file) === path.join(f.stateRoot, 'gh')
        ? Promise.reject(new Error('fixture removal failed'))
        : original(file, opts)) as typeof fsp.rm);
  syncBuiltinESMExports();
  try {
    await expect(f.runner(f.input)).rejects.toThrow('hosted_execution_outcome_unconfirmed');
  } finally {
    spy.mockRestore();
    syncBuiltinESMExports();
  }
  expect(JSON.parse(await fsp.readFile(receiptPath, 'utf8'))).toMatchObject({
    cleanupPending: true,
    cleanupWarnings: ['worker_credential_cleanup_failed'],
  });
});

it('does not invent login failures when a fully cleaned settled receipt is redelivered without credentials', async () => {
  const f = await fixture();
  await fsp.mkdir(f.stateRoot, { recursive: true });
  await fsp.writeFile(
    path.join(f.stateRoot, 'receipt.json'),
    JSON.stringify({
      identity: validateHostedPayload(f.payload),
      phase: 'settled',
      runtimeStopped: true,
      cleanupPending: false,
      loginFiles: [{ credentialId: 'codex-fixture', cli: 'codex', name: '.codex/auth.json' }],
      report: { runId: 'engine-original', status: 'completed', ok: true, completionReason: 'success' },
    })
  );
  expect((await f.runner(f.input)).result?.cliLoginWriteBackFailed).toBeUndefined();
});

it('retains a pending rotated login when a continuation cannot authorize its recovery', async () => {
  const f = await fixture();
  const home = cliLoginHome(f.stateRoot);
  await fsp.mkdir(path.join(home, '.codex'), { recursive: true });
  await fsp.writeFile(path.join(home, '.codex/auth.json'), 'fixture-rotated');
  await fsp.mkdir(f.stateRoot, { recursive: true });
  await fsp.writeFile(
    path.join(f.stateRoot, 'receipt.json'),
    JSON.stringify({
      identity: validateHostedPayload(f.payload),
      phase: 'settled',
      runtimeStopped: true,
      cleanupPending: true,
      loginFiles: [{ credentialId: 'codex-fixture', cli: 'codex', name: '.codex/auth.json' }],
      report: {
        runId: 'engine-original',
        humanWait: { waitId: 'human-1', question: 'Approve?', to: 'slack:U0APPROVER' },
      },
    })
  );
  f.payload.hostedRuntime!.engineRunId = 'engine-original';
  f.payload.hostedRuntime!.answer = { waitId: 'human-1', answer: true, answeredBy: 'slack:U0APPROVER' };
  const spawnMock = vi.fn();
  f.deps.spawnProcess = spawnMock as typeof spawn;
  await expect(f.runner(f.input)).rejects.toThrow('hosted_login_recovery_unconfirmed');
  expect(await fsp.readFile(path.join(home, '.codex/auth.json'), 'utf8')).toBe('fixture-rotated');
  expect(spawnMock).not.toHaveBeenCalled();
  await expect(f.runner(f.input)).rejects.toThrow('hosted_execution_locked');
});

it('recovers the predecessor login before continuation credential materialization', async () => {
  const f = await fixture();
  f.payload.cliCredentials = {
    ref: 'sh_fixture',
    path: `/api/v1/workers/{workerId}/assignments/${f.payload.runId}/cli-credentials`,
    credentials: [{ credentialId: 'codex-fixture', provider: 'openai', cli: 'codex' }],
  };
  const home = cliLoginHome(f.stateRoot);
  await fsp.mkdir(path.join(home, '.codex'), { recursive: true });
  await fsp.mkdir(f.stateRoot, { recursive: true });
  await fsp.writeFile(path.join(home, '.codex/auth.json'), 'fixture-rotated');
  await fsp.writeFile(
    path.join(f.stateRoot, 'receipt.json'),
    JSON.stringify({
      identity: validateHostedPayload(f.payload),
      phase: 'settled',
      runtimeStopped: true,
      cleanupPending: true,
      loginFiles: [{ credentialId: 'codex-fixture', cli: 'codex', name: '.codex/auth.json' }],
      report: {
        runId: 'engine-original',
        humanWait: { waitId: 'human-1', question: 'Approve?', to: 'slack:U0APPROVER' },
      },
    })
  );
  f.payload.hostedRuntime!.engineRunId = 'engine-original';
  f.payload.hostedRuntime!.answer = { waitId: 'human-1', answer: true, answeredBy: 'slack:U0APPROVER' };
  const calls: Array<{ method: string; body: unknown }> = [];
  f.deps.fetchImpl = vi.fn(async (_url, init) => {
    calls.push({ method: init?.method ?? 'GET', body: init?.body });
    return Response.json(
      init?.method === 'PUT'
        ? { ok: true }
        : {
            files: [
              {
                credentialId: 'codex-fixture',
                provider: 'openai',
                cli: 'codex',
                homeEnv: 'CODEX_HOME',
                directory: '.codex',
                file: 'auth.json',
                content: 'fixture-fresh',
              },
            ],
          }
    );
  }) as typeof fetch;
  f.deps.env.RELAYFLOWD_BIN = path.join(f.root, 'unavailable-runtime');
  await expect(f.runner(f.input)).rejects.toThrow('hosted_journal_runtime_unavailable');
  expect(calls.slice(0, 2)).toEqual([
    { method: 'PUT', body: JSON.stringify({ content: 'fixture-rotated' }) },
    { method: 'GET', body: undefined },
  ]);
});

it('persists cleanup warnings when startup fails before a committed outcome', async () => {
  const f = await fixture();
  f.deps.env.RELAYFLOWD_BIN = path.join(f.root, 'unavailable-runtime');
  const original = fsp.rm.bind(fsp);
  const spy = vi
    .spyOn(fsp, 'rm')
    .mockImplementation(((file, opts) =>
      String(file) === path.join(f.stateRoot, 'gh')
        ? Promise.reject(new Error('fixture removal failed'))
        : original(file, opts)) as typeof fsp.rm);
  syncBuiltinESMExports();
  try {
    await expect(f.runner(f.input)).rejects.toThrow('hosted_journal_runtime_unavailable');
  } finally {
    spy.mockRestore();
    syncBuiltinESMExports();
  }
  expect(JSON.parse(await fsp.readFile(path.join(f.stateRoot, 'receipt.json'), 'utf8'))).toMatchObject({
    phase: 'prepared',
    cleanupPending: true,
    cleanupWarnings: ['worker_credential_cleanup_failed'],
  });
});

it.skipIf(!process.env.RELAYFLOWD_BIN)(
  'retains state when daemon startup fails and owned stop cannot be confirmed',
  async () => {
    const f = await fixture();
    await fsp.mkdir(path.join(f.stateRoot, 'gh'), { recursive: true });
    await fsp.writeFile(path.join(f.stateRoot, 'gh/hosts.yml'), 'fixture-private');
    const read = fsp.readFile.bind(fsp);
    const readSpy = vi
      .spyOn(fsp, 'readFile')
      .mockImplementation(((file, ...args: unknown[]) =>
        String(file).endsWith('connection.json')
          ? Promise.reject(new Error('fixture publication failed'))
          : Reflect.apply(read, fsp, [file, ...args])) as typeof fsp.readFile);
    const kill = process.kill.bind(process);
    const killSpy = vi
      .spyOn(process, 'kill')
      .mockImplementation(((pid, signal) =>
        pid < 0 && [...f.daemons].some((c) => c.pid === -pid)
          ? true
          : kill(pid, signal)) as typeof process.kill);
    syncBuiltinESMExports();
    try {
      await expect(f.runner(f.input)).rejects.toBeInstanceOf(HostedStopUnconfirmedError);
    } finally {
      readSpy.mockRestore();
      killSpy.mockRestore();
      syncBuiltinESMExports();
    }
    expect(await fsp.readFile(path.join(f.stateRoot, 'gh/hosts.yml'), 'utf8')).toBe('fixture-private');
    await expect(f.runner(f.input)).rejects.toThrow('hosted_execution_locked');
  },
  10000
);

it.each([false, true])(
  'retains the uncertain running quarantine lock and refuses redelivery before work (cleanup pending: %s)',
  async (cleanupPending) => {
    const f = await fixture();
    f.payload.workflow =
      "import {flow} from '@relayflows/surface';export default flow('must-not-run',async f=>{await f.run(\"printf unexpected >> effects\");return f.done('success');});";
    await fsp.mkdir(f.stateRoot, { recursive: true });
    const receiptPath = path.join(f.stateRoot, 'receipt.json');
    await fsp.writeFile(
      receiptPath,
      JSON.stringify({
        identity: validateHostedPayload(f.payload),
        phase: 'running',
        runtimeStopped: true,
        cleanupPending,
        ...(!cleanupPending
          ? { loginFiles: [{ credentialId: 'codex-fixture', cli: 'codex', name: '.codex/auth.json' }] }
          : {}),
      })
    );
    const fetchMock = vi.fn();
    const spawnMock = vi.fn();
    f.deps.fetchImpl = fetchMock;
    f.deps.spawnProcess = spawnMock as typeof spawn;
    await expect(f.runner(f.input)).rejects.toThrow('hosted_execution_outcome_unconfirmed');
    const lockState = await fsp.stat(path.join(f.stateRoot, 'execution.lock')).catch(() => undefined);
    // Invoke the real runner again before assertions: the retained lock must
    // refuse delivery before even the running-receipt recovery is entered.
    const redelivery = await f.runner(f.input).then(
      () => 'unexpected success',
      (error: Error) => error.message
    );
    expect(lockState?.isFile()).toBe(true);
    expect(redelivery).toBe('hosted_execution_locked');
    expect(fetchMock).not.toHaveBeenCalled();
    expect(spawnMock).not.toHaveBeenCalled();
    await expect(fsp.stat(path.join(f.stateRoot, 'workflow.flow.ts'))).rejects.toMatchObject({
      code: 'ENOENT',
    });
    await expect(fsp.stat(path.join(f.stateRoot, 'effects'))).rejects.toMatchObject({ code: 'ENOENT' });
    const receipt = JSON.parse(await fsp.readFile(receiptPath, 'utf8'));
    expect(receipt.cleanupPending).toBe(false);
    expect(receipt.loginWriteBackFailed).toBeUndefined();
  }
);

it('best-effort kills its live direct child when process probes fail but still refuses confirmation', async () => {
  const f = await fixture();
  const probe = vi.spyOn(childProcess, 'execFileSync').mockImplementation((() => {
    throw new Error('fixture ps failed');
  }) as typeof childProcess.execFileSync);
  syncBuiltinESMExports();
  const abort = new AbortController();
  const running = runHostedCommand({
    command: process.execPath,
    args: ['-e', "require('node:fs').writeFileSync('ready','yes');setInterval(()=>{},1000);"],
    cwd: f.root,
    env: f.deps.env,
    signal: abort.signal,
    deps: f.deps,
  });
  const rejection = expect(running).rejects.toBeInstanceOf(HostedStopUnconfirmedError);
  try {
    await vi.waitFor(async () => expect(await fsp.readFile(path.join(f.root, 'ready'), 'utf8')).toBe('yes'));
    abort.abort();
    await rejection;
    const child = [...f.children][0]!;
    expect(child.signalCode).toBe('SIGKILL');
  } finally {
    probe.mockRestore();
    syncBuiltinESMExports();
  }
});

it('quarantines a known live group whose observed ownership anchors have disappeared', async () => {
  const f = await fixture();
  let pid = 0;
  let probes = 0;
  const originalSpawn = f.deps.spawnProcess;
  f.deps.spawnProcess = ((...args: Parameters<typeof spawn>) => {
    const child = originalSpawn(...args);
    pid = child.pid!;
    return child;
  }) as typeof spawn;
  const probe = vi.spyOn(childProcess, 'execFileSync').mockImplementation((() => {
    probes++;
    const child = [...f.children][0];
    return child?.exitCode !== null
      ? `${pid + 200} 1 ${pid} S new-member\n`
      : `${pid} 1 ${pid} S original-root\n${pid + 100} ${pid} ${pid} S old-member\n`;
  }) as typeof childProcess.execFileSync);
  const signals: number[] = [];
  const kill = vi.spyOn(process, 'kill').mockImplementation(((id) => {
    signals.push(id);
    return true;
  }) as typeof process.kill);
  syncBuiltinESMExports();
  const running = runHostedCommand({
    command: process.execPath,
    args: [
      '-e',
      "const fs=require('node:fs');const t=setInterval(()=>{if(fs.existsSync('finish')){clearInterval(t);process.exit(0);}},25);",
    ],
    cwd: f.root,
    env: f.deps.env,
    signal: f.input.signal,
    deps: f.deps,
  });
  const refusal = expect(running).rejects.toBeInstanceOf(HostedStopUnconfirmedError);
  try {
    await vi.waitFor(() => expect(probes).toBeGreaterThan(0), { timeout: 2000 });
    await fsp.writeFile(path.join(f.root, 'finish'), 'exit');
    await refusal;
    expect(signals).toEqual([]);
  } finally {
    probe.mockRestore();
    kill.mockRestore();
    syncBuiltinESMExports();
  }
});

it('finishes provider cleanup without login authority when bound login files were already removed', async () => {
  const f = await fixture();
  await fsp.mkdir(path.join(f.stateRoot, 'gh'), { recursive: true });
  await fsp.writeFile(path.join(f.stateRoot, 'gh/hosts.yml'), 'fixture-stale-provider');
  await fsp.writeFile(
    path.join(f.stateRoot, 'receipt.json'),
    JSON.stringify({
      identity: validateHostedPayload(f.payload),
      phase: 'settled',
      runtimeStopped: true,
      cleanupPending: true,
      loginFiles: [{ credentialId: 'codex-fixture', cli: 'codex', name: '.codex/auth.json' }],
      report: {
        runId: 'engine-original',
        humanWait: { waitId: 'human-1', question: 'Approve?', to: 'slack:U0APPROVER' },
      },
    })
  );
  f.payload.hostedRuntime!.engineRunId = 'engine-original';
  f.payload.hostedRuntime!.answer = { waitId: 'human-1', answer: true, answeredBy: 'slack:U0APPROVER' };
  f.deps.env.RELAYFLOWD_BIN = path.join(f.root, 'unavailable-runtime');
  const fetchMock = vi.fn();
  f.deps.fetchImpl = fetchMock;
  await expect(f.runner(f.input)).rejects.toThrow('hosted_journal_runtime_unavailable');
  expect(fetchMock).not.toHaveBeenCalled();
  await expect(fsp.stat(path.join(f.stateRoot, 'gh'))).rejects.toMatchObject({ code: 'ENOENT' });
  expect(
    JSON.parse(await fsp.readFile(path.join(f.stateRoot, 'receipt.json'), 'utf8')).loginWriteBackFailed
  ).toBeUndefined();
});
