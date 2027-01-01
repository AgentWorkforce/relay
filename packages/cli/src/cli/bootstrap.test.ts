import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { Command } from 'commander';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { createProgram, propagateTelemetryContextToChildren, runCli } from './bootstrap.js';

const expectedLeafCommands = [
  // `node workflow run|logs|sync` run on relayflows v1 and are deprecated in
  // favour of `agent-relay flows`; they still work but no longer appear here.
  // The broker verbs (`node up|down|status|…`, `node agent …`, `node tail`)
  // were removed with the local broker and survive only as hidden notices.
  // top-level composite status + maintenance + telemetry + mcp
  'status',
  'version',
  'update',
  'uninstall',
  'telemetry',
  'mcp',
  // Mounted product surfaces. They are commander leaves on purpose: each
  // product's real command tree lives in its own SDK spec and is rendered by
  // the surface mounter, so commander only ever sees the group.
  'file',
  'flows',
  // `session` (singular) is the hidden alias of `sessions`, so it is absent here.
  'sessions',
  // fleet (serve/status are hidden removal stubs; config/enable/disable/inherit are hidden no-ops)
  'fleet agent list',
  'fleet nodes list',
  'fleet relayfile attach',
  'fleet release',
  'fleet spawn',
  'fleet spawn-status',
  // cloud
  'cloud login',
  'cloud logout',
  'cloud whoami',
  'cloud workspaces',
  'cloud connect',
  'cloud enroll',
  'cloud run',
  'cloud schedule',
  'cloud schedules',
  'cloud session',
  'cloud status',
  'cloud logs',
  'cloud sync',
  'cloud cancel',
  'cloud worker register',
  'cloud worker start',
  'cloud worker status',
  'cloud worker logs',
  // owner-named delegates
  'delegates list',
  'connect',
  'delegates add',
  'delegates revoke',
  'delegates revoke-all',
  'delegates claim',
  'auth lease',
  'cloud integration catalog',
  'cloud integration connections',
  'cloud integration connect',
  'cloud integration disconnect',
  // workspace
  'workspace create',
  'init',
  'workspace active',
  'workspace list',
  'workspace set_key',
  'workspace join',
  'workspace key',
  'workspace switch',
  'workspace restore',
  'workspace rebind',
  // observer (the bare `observer` mint action is asserted separately — it is a
  // group with a default action, so the leaf walk does not reach it)
  'observer list',
  'observer revoke',
  // workspace agents
  'agent register',
  'agent rotate',
  'agent list',
  'agent add',
  'agent remove',
  'agent me',
  'agent presence',
  // channel
  'channel create',
  'channel list',
  'channel join',
  'channel leave',
  'channel invite',
  'channel set_topic',
  'channel archive',
  // message
  'message post',
  'message list',
  'message reply',
  'message get_thread',
  'message search',
  'message dm send',
  'message dm list',
  'message dm send_group',
  'message reaction add',
  'message reaction remove',
  'message inbox check',
  'message inbox mark_read',
  'message inbox get_readers',
  'message file upload',
  'message file get',
  'message file download',
  // integration
  'integration subscribe',
  'integration unsubscribe',
  'integration webhook create',
  'integration webhook list',
  'integration webhook delete',
  'integration webhook trigger',
  'integration webhook create-inbound',
  'integration webhook list-inbound',
  'integration webhook delete-inbound',
  'integration subscription create',
  'integration subscription list',
  'integration subscription get',
  'integration subscription delete',
  // capabilities
  'capabilities register',
  'capabilities list',
  'capabilities delete',
  // skills
  'share',
  'skills add',
];

function isHidden(command: Command): boolean {
  if ((command as unknown as { _hidden?: boolean })._hidden === true) return true;
  // Deprecated commands are hidden through the parent's `visibleCommands` help
  // override rather than commander's private `_hidden` flag, so ask the parent
  // what it would actually print. Without this the inventory would claim a
  // command is on the visible surface while `--help` omits it.
  const parent = command.parent;
  if (!parent) return false;
  return !parent.createHelp().visibleCommands(parent).includes(command);
}

function collectLeafCommandPaths(program: Command): string[] {
  const paths: string[] = [];

  const visit = (command: Command, parents: string[]): void => {
    for (const subcommand of command.commands) {
      // Hidden commands (deprecated `local` alias, `fleet serve` stub) are still
      // routable but excluded from the visible surface assertions.
      if (isHidden(subcommand)) {
        continue;
      }
      const currentPath = [...parents, subcommand.name()];
      if (subcommand.commands.length === 0) {
        paths.push(currentPath.join(' '));
      } else {
        visit(subcommand, currentPath);
      }
    }
  };

  visit(program, []);
  return paths;
}

describe('createProgram output redaction', () => {
  it('masks a credential echoed by an unknown-option parse error', async () => {
    const program = createProgram();
    program.exitOverride();
    const writes: string[] = [];
    const spy = vi.spyOn(process.stderr, 'write').mockImplementation(((chunk: unknown) => {
      writes.push(String(chunk));
      return true;
    }) as never);
    try {
      await expect(
        program.parseAsync(['node', 'agent-relay', 'status', '--workspce-key=rk_live_fixture_key_abcdef'])
      ).rejects.toThrow();
    } finally {
      spy.mockRestore();
    }
    const stderr = writes.join('');
    expect(stderr).toContain('rk_live_…cdef');
    expect(stderr).not.toContain('rk_live_fixture_key_abcdef');
  });
});

describe('runCli Cloudflare Access configuration', () => {
  afterEach(() => {
    vi.unstubAllEnvs();
    vi.restoreAllMocks();
  });

  it('stops with exit 1 before anything runs, naming the variable and never the value', async () => {
    vi.stubEnv('AGENT_RELAY_CF_ACCESS_CLIENT_ID', 'synthetic-id.access');
    vi.stubEnv('AGENT_RELAY_CF_ACCESS_CLIENT_SECRET', '');
    vi.stubEnv('AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE', '');
    const writes: string[] = [];
    vi.spyOn(process.stderr, 'write').mockImplementation(((chunk: unknown) => {
      writes.push(String(chunk));
      return true;
    }) as never);
    vi.spyOn(process, 'exit').mockImplementation(((code: number) => {
      throw new Error(`exit:${code}`);
    }) as never);

    await expect(runCli(['node', 'agent-relay', '--version'])).rejects.toThrow('exit:1');
    const stderr = writes.join('');
    expect(stderr).toContain(
      'Agent Relay cannot start: AGENT_RELAY_CF_ACCESS_CLIENT_ID is set without a secret'
    );
    expect(stderr).not.toContain('synthetic-id.access');
  });
});

describe('bootstrap CLI', () => {
  it('uses the expected program name', () => {
    const program = createProgram();
    expect(program.name()).toBe('agent-relay');
  });

  it('registers the expected command groups', () => {
    const program = createProgram();
    const topLevelCommands = program.commands.map((command) => command.name());

    expect(topLevelCommands).toEqual(
      expect.arrayContaining([
        'node',
        'local',
        'cloud',
        'workspace',
        'agent',
        'channel',
        'message',
        'integration',
        'capabilities',
        'fleet',
        'session',
        'status',
        'observer',
        'version',
        'update',
        'uninstall',
        'telemetry',
        'mcp',
      ])
    );
    // The legacy command surface is gone.
    expect(topLevelCommands).not.toEqual(
      expect.arrayContaining([
        'driver',
        'start',
        'view',
        'drive',
        'passthrough',
        'metrics',
        'health',
        'profile',
        'send',
        'read',
        'history',
        'replies',
        'spawn',
        'agents',
        'swarm',
        'on',
        'rm',
      ])
    );
  });

  it('offers a sessions-only MCP mode for plugin configuration', () => {
    const program = createProgram();
    const mcp = program.commands.find((command) => command.name() === 'mcp');

    expect(mcp?.options.map((option) => option.long)).toContain('--sessions-only');
  });

  it('registers `observer` as a runnable command, not just a group', () => {
    // `observer` carries both a default action (mint a link) and subcommands
    // (list/revoke), so the leaf-path walk in the inventory test below skips
    // it. Assert the action directly — otherwise the primary command could be
    // dropped and every other assertion would still pass.
    // The action's behaviour is covered in commands/observer.test.ts, which
    // parses a bare `observer` and asserts a token is minted.
    const program = createProgram();
    const observer = program.commands.find((command) => command.name() === 'observer');
    expect(observer).toBeDefined();
    expect(observer?.commands.map((command) => command.name()).sort()).toEqual(['list', 'revoke']);
    // The mint options live on the group itself, which is what makes a bare
    // `agent-relay observer` runnable.
    expect(observer?.options.map((option) => option.long)).toEqual(
      expect.arrayContaining(['--channels', '--include-dms', '--expires'])
    );
  });

  it('registers the expected executable commands', () => {
    const program = createProgram();
    const leafCommandPaths = collectLeafCommandPaths(program);

    expect([...leafCommandPaths].sort()).toEqual([...expectedLeafCommands].sort());
  });

  it('keeps `local` as a hidden, routable alias of `node`', () => {
    const program = createProgram();
    const local = program.commands.find((command) => command.name() === 'local');

    expect(local).toBeDefined();
    expect(isHidden(local as Command)).toBe(true);
    // Hidden from the rendered help output.
    expect(program.helpInformation()).not.toContain('Deprecated alias');
    // Still routable: the flat `local run|logs|sync`, plus removal notices for
    // the broker verbs it used to carry.
    expect(local?.commands.map((command) => command.name())).toEqual(
      expect.arrayContaining(['up', 'down', 'status', 'metrics', 'run', 'logs', 'sync', 'agent', 'tail'])
    );
  });

  it('keeps `fleet serve` as a hidden error stub', () => {
    const program = createProgram();
    const fleet = program.commands.find((command) => command.name() === 'fleet');
    const serve = fleet?.commands.find((command) => command.name() === 'serve');

    expect(serve).toBeDefined();
    expect(isHidden(serve as Command)).toBe(true);
  });

  it("warns once when the deprecated 'local' alias is used", () => {
    const program = createProgram();
    const local = program.commands.find((command) => command.name() === 'local')!;
    const hooks = (
      local as unknown as { _lifeCycleHooks?: { preAction?: Array<(...args: unknown[]) => void> } }
    )._lifeCycleHooks;
    const preAction = hooks?.preAction?.[0];
    expect(preAction).toBeTypeOf('function');

    const writes: string[] = [];
    const spy = vi.spyOn(process.stderr, 'write').mockImplementation(((chunk: string | Uint8Array) => {
      writes.push(String(chunk));
      return true;
    }) as typeof process.stderr.write);
    try {
      preAction!();
      preAction!();
    } finally {
      spy.mockRestore();
    }

    const warnings = writes.filter((line) => line.includes("'local' is deprecated"));
    expect(warnings).toHaveLength(1);
    expect(warnings[0]).toContain("use 'relay node ...' instead");

    // The hook is attached to the deprecated alias only — the `node` group
    // must never carry it.
    const nodeCommand = program.commands.find((command) => command.name() === 'node')!;
    const nodeHooks = (nodeCommand as unknown as { _lifeCycleHooks?: { preAction?: unknown[] } })
      ._lifeCycleHooks;
    expect(nodeHooks?.preAction ?? []).toHaveLength(0);
  });
});

describe('telemetry context propagation', () => {
  const IDENTITY_KEYS = [
    'AGENT_RELAY_USER_ID',
    'AGENT_RELAY_USER_EMAIL',
    'AGENT_RELAY_ORG_ID',
    'AGENT_RELAY_ORG_SLUG',
    'AGENT_RELAY_CLOUD_WORKSPACE_ID',
    'AGENT_RELAY_MACHINE_ID',
    'AGENT_RELAY_DISTINCT_ID',
  ] as const;

  function setup(): string {
    const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-bootstrap-'));
    fs.writeFileSync(
      path.join(dataDir, 'cloud-identity.json'),
      JSON.stringify({
        userId: 'usr_abc123',
        email: 'will@agentrelay.com',
        organizationId: 'org_xyz789',
        organizationSlug: 'agentworkforce',
        apiUrl: 'https://api.agentrelay.com',
        updatedAt: '2026-07-25T00:00:00.000Z',
      })
    );

    vi.stubEnv('AGENT_RELAY_DATA_DIR', dataDir);
    // Short-circuit the process-tree walk; irrelevant here and slow.
    vi.stubEnv('AGENT_RELAY_ORCHESTRATOR_HARNESS', 'codex');
    // Establish the telemetry-enabled premise rather than inheriting it. CI
    // sets AGENT_RELAY_TELEMETRY_DISABLED=1 workflow-wide, which silently
    // flipped these cases onto the opted-out path. Opt-out cases re-stub these
    // after calling setup().
    vi.stubEnv('AGENT_RELAY_TELEMETRY_DISABLED', '');
    vi.stubEnv('DO_NOT_TRACK', '');
    vi.stubEnv('CLOUD_API_ACCESS_TOKEN', '');
    for (const key of IDENTITY_KEYS) vi.stubEnv(key, '');
    return dataDir;
  }

  afterEach(() => {
    vi.unstubAllEnvs();
  });

  it('publishes cloud identity to children when telemetry is enabled', () => {
    const dataDir = setup();
    try {
      propagateTelemetryContextToChildren();

      expect(process.env.AGENT_RELAY_USER_ID).toBe('usr_abc123');
      expect(process.env.AGENT_RELAY_ORG_ID).toBe('org_xyz789');
      // A signed-in user id is the person key children inherit.
      expect(process.env.AGENT_RELAY_DISTINCT_ID).toBe('usr_abc123');
    } finally {
      fs.rmSync(dataDir, { recursive: true, force: true });
    }
  });

  it.each(['AGENT_RELAY_TELEMETRY_DISABLED', 'DO_NOT_TRACK'])(
    'publishes no identity to children when opted out via %s',
    (optOut) => {
      const dataDir = setup();
      vi.stubEnv(optOut, '1');
      try {
        propagateTelemetryContextToChildren();

        // These are inherited by every spawned child, including third-party
        // harness CLIs, and one carries the operator's email. Opting out must
        // keep them out of the environment entirely, not merely unsent.
        for (const key of IDENTITY_KEYS) {
          expect(process.env[key], `${key} leaked while opted out`).toBeFalsy();
        }
      } finally {
        fs.rmSync(dataDir, { recursive: true, force: true });
      }
    }
  );

  it.each(['AGENT_RELAY_TELEMETRY_DISABLED', 'DO_NOT_TRACK'])(
    'removes identity inherited from an ancestor when opted out via %s',
    (optOut) => {
      const dataDir = setup();
      // An ancestor process, a wrapper CLI, or the user's shell exported these.
      // Declining to publish is not enough — they are inherited, so without an
      // explicit delete they still reach every child we spawn.
      vi.stubEnv('AGENT_RELAY_USER_ID', 'usr_inherited');
      vi.stubEnv('AGENT_RELAY_USER_EMAIL', 'will@agentrelay.com');
      vi.stubEnv('AGENT_RELAY_ORG_ID', 'org_inherited');
      vi.stubEnv('AGENT_RELAY_ORG_SLUG', 'inherited-org');
      vi.stubEnv('AGENT_RELAY_CLOUD_WORKSPACE_ID', 'ws_inherited');
      vi.stubEnv('AGENT_RELAY_DISTINCT_ID', 'usr_inherited');
      vi.stubEnv('AGENT_RELAY_MACHINE_ID', 'abc123def4567890');
      vi.stubEnv(optOut, '1');

      try {
        propagateTelemetryContextToChildren();

        for (const key of IDENTITY_KEYS) {
          expect(process.env[key], `${key} survived while opted out`).toBeUndefined();
        }
      } finally {
        fs.rmSync(dataDir, { recursive: true, force: true });
      }
    }
  );

  it('replaces stale inherited identity with the current local session', () => {
    const dataDir = setup();
    vi.stubEnv('AGENT_RELAY_USER_ID', 'usr_inherited');
    vi.stubEnv('AGENT_RELAY_ORG_ID', 'org_inherited');

    try {
      propagateTelemetryContextToChildren();

      // Parent hints cannot override the account authenticated on this machine.
      expect(process.env.AGENT_RELAY_USER_ID).toBe('usr_abc123');
      expect(process.env.AGENT_RELAY_ORG_ID).toBe('org_xyz789');
      expect(process.env.AGENT_RELAY_USER_EMAIL).toBeUndefined();
    } finally {
      fs.rmSync(dataDir, { recursive: true, force: true });
    }
  });

  it('drops child hints if another CLI disables telemetry during startup', () => {
    const dataDir = setup();
    const rename = fs.renameSync;
    const race = vi.spyOn(fs, 'renameSync').mockImplementationOnce((from, to) => {
      fs.writeFileSync(path.join(dataDir, 'telemetry.json'), '{"enabled":false}');
      rename(from, to);
    });
    try {
      propagateTelemetryContextToChildren();
      expect(race).toHaveBeenCalled();
      for (const key of IDENTITY_KEYS) expect(process.env[key]).toBeUndefined();
    } finally {
      race.mockRestore();
      fs.rmSync(dataDir, { recursive: true, force: true });
    }
  });

  it('rotates the anonymous child ID after logout even without a local PostHog client', () => {
    const dataDir = setup();
    try {
      propagateTelemetryContextToChildren();
      const before = JSON.parse(fs.readFileSync(path.join(dataDir, 'telemetry-state.json'), 'utf8'));
      fs.unlinkSync(path.join(dataDir, 'cloud-identity.json'));
      propagateTelemetryContextToChildren();
      expect(process.env.AGENT_RELAY_DISTINCT_ID).toBeTruthy();
      expect(process.env.AGENT_RELAY_DISTINCT_ID).not.toBe(before.authGeneration);
      expect(process.env.AGENT_RELAY_DISTINCT_ID).not.toBe(process.env.AGENT_RELAY_MACHINE_ID);
      expect(process.env.AGENT_RELAY_USER_ID).toBeUndefined();
    } finally {
      fs.rmSync(dataDir, { recursive: true, force: true });
    }
  });

  it('still propagates non-identity context when opted out', () => {
    const dataDir = setup();
    vi.stubEnv('DO_NOT_TRACK', '1');
    try {
      propagateTelemetryContextToChildren();

      // Versions and harness are not identity and stay unconditional.
      expect(process.env.AGENT_RELAY_CLI_VERSION).toBeTruthy();
      expect(process.env.AGENT_RELAY_TELEMETRY_CLIENT).toBe('agent-relay');
    } finally {
      fs.rmSync(dataDir, { recursive: true, force: true });
    }
  });
});

describe('install.sh quick start', () => {
  const installScript = fs.readFileSync(new URL('../../../../install.sh', import.meta.url), 'utf-8');
  const usageFunction = installScript.match(/^print_usage\(\)\s*\{\n[\s\S]*?^\}/m)?.[0] ?? '';

  function quickStartCommands(version: string): string[] {
    // Run the real function so version-dependent command forms are what we check.
    const output = execFileSync('bash', ['-c', `${usageFunction}\nprint_usage`], {
      encoding: 'utf-8',
      env: { ...process.env, VERSION: version, BOLD: '', NC: '' },
    });
    return [...output.matchAll(/^\s*agent-relay (.+)$/gm)].map((match) => match[1].trim());
  }

  it('prints only commands this CLI actually has', () => {
    // The installer once printed `agent-relay up --background` after `up` moved
    // under `node`, so a first run failed with "unknown command 'up'".
    expect(usageFunction).not.toBe('');
    const commands = quickStartCommands('latest');
    expect(commands).toContain('init');
    expect(commands.some((command) => /\bnode (up|down)\b/.test(command))).toBe(false);
    const program = createProgram();
    for (const command of commands) {
      let current: Command = program;
      // Flags, <placeholders>, and anything after a leaf command are arguments, not command words.
      for (const word of command
        .split(/\s+/)
        .filter((part) => !part.startsWith('-') && !/^<[^>]+>$/.test(part))) {
        if (current !== program && current.commands.length === 0) break;
        const next = current.commands.find((sub) => sub.name() === word || sub.aliases().includes(word));
        expect(next, `agent-relay ${command}: no "${word}" command`).toBeDefined();
        current = next as Command;
      }
    }
  });

  it('prints the same broker-free quick start for every pinned version', () => {
    for (const version of ['9.2.1', '13.1.5', 'latest']) {
      expect(quickStartCommands(version)).toEqual(['init', 'status', '--help']);
    }
  });
});
