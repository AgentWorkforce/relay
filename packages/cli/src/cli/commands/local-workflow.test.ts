import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { Command } from 'commander';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { registerLocalWorkflowCommands, type LocalWorkflowDependencies } from './local-workflow.js';

vi.mock('../telemetry/index.js', () => ({
  track: vi.fn(),
}));

class ExitSignal extends Error {
  constructor(public readonly code: number) {
    super(`exit:${code}`);
  }
}

const tmpRoots: string[] = [];

function createHarness(overrides: Partial<LocalWorkflowDependencies> = {}) {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'local-workflow-cli-'));
  tmpRoots.push(tmpRoot);

  const logs: string[] = [];
  const errors: string[] = [];
  let stdout = '';

  const exit = vi.fn((code: number) => {
    throw new ExitSignal(code);
  }) as unknown as LocalWorkflowDependencies['exit'];

  const deps: Partial<LocalWorkflowDependencies> = {
    cwd: () => tmpRoot,
    env: { ...process.env },
    randomRunId: () => 'local_test123',
    sleep: async () => undefined,
    writeStdout: (text: string) => {
      stdout += text;
    },
    log: (...args: unknown[]) => {
      logs.push(args.join(' '));
    },
    error: (...args: unknown[]) => {
      errors.push(args.join(' '));
    },
    exit,
    resolveAgentRelayCliEntrypoint: () => path.join(tmpRoot, 'agent-relay-cli.js'),
    ...overrides,
  };

  const program = new Command();
  program.exitOverride();
  registerLocalWorkflowCommands(program, deps);

  return {
    program,
    tmpRoot,
    logs,
    errors,
    getStdout: () => stdout,
  };
}

async function waitForRunStatus(
  tmpRoot: string,
  runId: string,
  status: string
): Promise<Record<string, unknown>> {
  const metadataPath = path.join(tmpRoot, '.agentworkforce', 'relay', 'local-runs', runId, 'run.json');
  for (let attempt = 0; attempt < 100; attempt += 1) {
    if (fs.existsSync(metadataPath)) {
      const record = JSON.parse(fs.readFileSync(metadataPath, 'utf-8')) as Record<string, unknown>;
      if (record.status === status) {
        return record;
      }
    }
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw new Error(`Timed out waiting for ${runId} to become ${status}`);
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  for (const tmpRoot of tmpRoots.splice(0)) {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

describe('registerLocalWorkflowCommands', () => {
  it('registers local run, logs, and sync commands', () => {
    const { program } = createHarness();

    expect(program.commands.map((command) => command.name())).toEqual(['run', 'logs', 'sync']);
  });

  it.each([
    ['--offset', '0x100'],
    ['--poll-interval', '1.5'],
    ['--poll-interval', '0'],
  ])('rejects invalid log arguments %s %s', async (flag, value) => {
    const { program } = createHarness();

    await expect(
      program.parseAsync(['logs', 'local_test123', flag, value], { from: 'user' })
    ).rejects.toMatchObject({ code: 'commander.invalidArgument' });
  });

  it('prints follow-up hints for the nested `node workflow` group', async () => {
    const { tmpRoot, logs } = createHarness();
    // Register onto a nested `node workflow` subgroup on a fresh root so the
    // hint prefix walks the real parent chain (node -> workflow).
    const root = new Command();
    root.exitOverride();
    const workflowGroup = root.command('node').command('workflow');
    registerLocalWorkflowCommands(workflowGroup, {
      cwd: () => tmpRoot,
      env: { ...process.env },
      randomRunId: () => 'local_test123',
      sleep: async () => undefined,
      log: (...args: unknown[]) => {
        logs.push(args.join(' '));
      },
    });

    fs.writeFileSync(path.join(tmpRoot, 'workflow.js'), 'console.log("hi");\n', 'utf-8');
    await root.parseAsync(['node', 'workflow', 'run', 'workflow.js'], { from: 'user' });

    expect(logs).toContain('\nView logs:  agent-relay node workflow logs local_test123 --follow');
    expect(logs).toContain('Sync code:  agent-relay node workflow sync local_test123');
    await waitForRunStatus(tmpRoot, 'local_test123', 'completed');
  });

  it('runs a JavaScript workflow in the background and exposes logs and sync state', async () => {
    const { program, tmpRoot, logs, getStdout } = createHarness();
    const workflowPath = path.join(tmpRoot, 'workflow.js');
    fs.writeFileSync(
      workflowPath,
      [
        'console.log("workflow started", process.env.AGENT_RELAY_LOCAL_RUN_ID);',
        'await new Promise((resolve) => setTimeout(resolve, 25));',
        'console.error("workflow finished");',
      ].join('\n'),
      'utf-8'
    );

    await program.parseAsync(['run', 'workflow.js'], { from: 'user' });

    expect(logs).toContain('Run created: local_test123');
    await waitForRunStatus(tmpRoot, 'local_test123', 'completed');

    await program.parseAsync(['logs', 'local_test123', '--offset', '0', '--follow', '--poll-interval', '1'], {
      from: 'user',
    });
    expect(getStdout()).toContain('workflow started local_test123');
    expect(getStdout()).toContain('workflow finished');

    await program.parseAsync(['sync', 'local_test123'], { from: 'user' });
    expect(logs).toContain('Local workflow ran in this checkout; no patch sync is required.');
  });

  it('uses Node for JavaScript workflow and monitor scripts in the compiled Bun executable', async () => {
    const spawnProcess = vi.fn(() => ({
      pid: 4242,
      unref: vi.fn(),
    })) as unknown as LocalWorkflowDependencies['spawnProcess'];
    const { program, tmpRoot } = createHarness({
      spawnProcess,
      resolveAgentRelayCliEntrypoint: () => '/$bunfs/root/packages/cli/dist/cli/index.js',
    });
    const workflowPath = path.join(tmpRoot, 'workflow.js');
    fs.writeFileSync(workflowPath, 'console.log("workflow");\n', 'utf-8');

    await program.parseAsync(['run', 'workflow.js'], { from: 'user' });

    const runDir = path.join(tmpRoot, '.agentworkforce', 'relay', 'local-runs', 'local_test123');
    const record = JSON.parse(fs.readFileSync(path.join(runDir, 'run.json'), 'utf-8')) as Record<
      string,
      unknown
    >;
    expect(record.command).toBe('node');
    expect(record.args).toEqual([workflowPath]);
    expect(spawnProcess).toHaveBeenCalledWith(
      'node',
      [path.join(runDir, 'monitor.mjs')],
      expect.objectContaining({ cwd: tmpRoot, detached: true })
    );
  });

  it('passes the Cloudflare Access token on to the workflow monitor, which may run this CLI again', async () => {
    const spawnProcess = vi.fn(() => ({
      pid: 4242,
      unref: vi.fn(),
    })) as unknown as LocalWorkflowDependencies['spawnProcess'];
    const { program, tmpRoot } = createHarness({
      spawnProcess,
      env: {
        PATH: process.env.PATH,
        AGENT_RELAY_CF_ACCESS_CLIENT_ID: 'synthetic-id.access',
        AGENT_RELAY_CF_ACCESS_CLIENT_SECRET: 'synthetic-secret',
        AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE: '/synthetic/secret',
        AGENT_RELAY_CF_ACCESS_ORIGINS: 'https://api.example.test',
      },
    });
    fs.writeFileSync(path.join(tmpRoot, 'workflow.js'), 'console.log("workflow");\n', 'utf-8');

    await program.parseAsync(['run', 'workflow.js'], { from: 'user' });

    const env = (spawnProcess as unknown as ReturnType<typeof vi.fn>).mock.calls[0]![2]
      .env as NodeJS.ProcessEnv;
    expect(env.PATH).toBe(process.env.PATH);
    expect(env.AGENT_RELAY_CF_ACCESS_ORIGINS).toBe('https://api.example.test');
    expect(env.AGENT_RELAY_CF_ACCESS_CLIENT_ID).toBe('synthetic-id.access');
    expect(env.AGENT_RELAY_CF_ACCESS_CLIENT_SECRET).toBe('synthetic-secret');
    expect(env.AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE).toBe('/synthetic/secret');
  });

  it.each([
    ['YAML', 'workflow.yaml', 'version: "0.1.0"\nname: local-test\nsteps: []\n', false],
    ['YML', 'workflow.yml', 'version: "0.1.0"\nname: local-test\nsteps: []\n', false],
    ['TypeScript', 'workflow.ts', 'console.log("workflow");\n', true],
    ['TSX', 'workflow.tsx', 'console.log("workflow");\n', true],
  ])('delegates %s workflow runs to the relayflows CLI', async (_label, fileName, contents, needsInput) => {
    const spawnProcess = vi.fn(() => ({
      pid: 4242,
      unref: vi.fn(),
    })) as unknown as LocalWorkflowDependencies['spawnProcess'];
    const { program, tmpRoot } = createHarness({ spawnProcess });
    const workflowPath = path.join(tmpRoot, fileName);
    const agentRelayCliPath = path.join(tmpRoot, 'agent-relay-cli.js');
    fs.writeFileSync(workflowPath, contents, 'utf-8');

    await program.parseAsync(['run', fileName], { from: 'user' });

    const metadataPath = path.join(
      tmpRoot,
      '.agentworkforce',
      'relay',
      'local-runs',
      'local_test123',
      'run.json'
    );
    const record = JSON.parse(fs.readFileSync(metadataPath, 'utf-8')) as Record<string, unknown>;
    expect(record.command).toBe(process.execPath);
    expect(record.args).toEqual([
      agentRelayCliPath,
      'flows',
      'run',
      workflowPath,
      ...(needsInput ? ['--input', '{}'] : []),
    ]);
    expect(record.status).toBe('running');
  });
});
