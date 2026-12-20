import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  CLIENT_ENV_KEY,
  MANAGED_ENV_KEY,
  MANAGED_ENV_VALUE,
  TOOL_IDS,
  TOOL_TARGETS,
  codexProjectRoot,
  codexProjectTrust,
  codexTrustNote,
  detectTools,
  findToolTarget,
  npxPackageSpec,
  installTool,
  parseToolsFlag,
  resolveMcpLaunch,
  trustCodexProject,
  uninstallTool,
  type InstallScope,
  type McpLaunch,
  type RunTool,
  type ToolContext,
  type ToolId,
} from './agent-tools-mcp.js';

let root: string;
let ctx: ToolContext;

const launch: McpLaunch = { command: '/opt/relay/bin/agent-relay', args: ['mcp'], reason: 'test' };
const moved: McpLaunch = { command: '/usr/local/bin/agent-relay', args: ['mcp'], reason: 'test' };

beforeEach(() => {
  root = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-tools-'));
  const home = path.join(root, 'home');
  const projectRoot = path.join(root, 'my-project');
  fs.mkdirSync(home);
  fs.mkdirSync(projectRoot);
  // An empty PATH: no tool CLI is found, so the config files are written directly.
  ctx = { home, projectRoot, env: { PATH: '' } };
});

afterEach(() => {
  fs.rmSync(root, { recursive: true, force: true });
});

const target = (id: ToolId) => findToolTarget(id)!;
const read = (file: string) => fs.readFileSync(file, 'utf8');

/** Where each tool keeps its config, per scope, relative to the project or home. */
const EXPECTED_PATHS: Record<ToolId, Record<InstallScope, string>> = {
  claude: { project: 'my-project/.mcp.json', global: 'home/.claude.json' },
  codex: { project: 'my-project/.codex/config.toml', global: 'home/.codex/config.toml' },
  opencode: { project: 'my-project/opencode.json', global: 'home/.config/opencode/opencode.json' },
  grok: { project: 'my-project/.grok/config.toml', global: 'home/.grok/config.toml' },
  pi: { project: 'my-project/.pi/mcp.json', global: 'home/.pi/agent/mcp.json' },
  devin: { project: 'my-project/.devin/mcp_config.json', global: 'home/.config/devin/mcp_config.json' },
  cursor: { project: 'my-project/.cursor/mcp.json', global: 'home/.cursor/mcp.json' },
  // Global-only: both scopes name the user's own config.
  'command-code': { project: 'home/.commandcode/mcp.json', global: 'home/.commandcode/mcp.json' },
  zcode: { project: 'home/.zcode/cli/config.json', global: 'home/.zcode/cli/config.json' },
  deepseek: { project: 'home/.dsh/cordis.patch.yml', global: 'home/.dsh/cordis.patch.yml' },
};

/** The scopes a tool's config writer is exercised in: a global-only tool has no project config. */
const scopesOf = (id: ToolId): InstallScope[] =>
  findToolTarget(id)!.globalOnly ? ['global'] : ['project', 'global'];

const DSH_EXISTING =
  "# my patches\n- insert:\n    - id: mcp-github\n      name: '@deepseek-ai/dsh-mcp-client'\n" +
  '      config:\n        serverName: github\n        command: gh-mcp\n';

/** Unrelated content a person already has in each tool's config. */
function existingContent(id: ToolId): string {
  if (id === 'codex' || id === 'grok') {
    return '# my settings\nmodel = "o3"\n\n[mcp_servers.github]\ncommand = "gh-mcp"\nargs = []\n';
  }
  if (id === 'deepseek') return DSH_EXISTING;
  if (id === 'zcode') {
    return `${JSON.stringify({ theme: 'dark', mcp: { servers: { github: { command: 'gh-mcp' } } } }, null, 4)}\n`;
  }
  const container = id === 'opencode' ? 'mcp' : 'mcpServers';
  return `${JSON.stringify({ theme: 'dark', [container]: { github: { command: 'gh-mcp' } } }, null, 4)}\n`;
}

function expectUnrelatedContentKept(id: ToolId, text: string): void {
  if (id === 'codex' || id === 'grok') {
    expect(text).toContain('# my settings\nmodel = "o3"');
    expect(text).toContain('[mcp_servers.github]\ncommand = "gh-mcp"');
    return;
  }
  if (id === 'deepseek') {
    expect(text.startsWith(DSH_EXISTING)).toBe(true);
    return;
  }
  const doc = JSON.parse(text);
  expect(doc.theme).toBe('dark');
  if (id === 'zcode') {
    expect(doc.mcp.servers.github).toEqual({ command: 'gh-mcp' });
    return;
  }
  expect(doc[id === 'opencode' ? 'mcp' : 'mcpServers'].github).toEqual({ command: 'gh-mcp' });
}

describe('tool config locations', () => {
  it.each(TOOL_IDS.flatMap((id) => (['project', 'global'] as const).map((scope) => [id, scope] as const)))(
    '%s %s scope',
    (id, scope) => {
      expect(path.relative(root, target(id).configPath(scope, ctx))).toBe(EXPECTED_PATHS[id][scope]);
    }
  );

  it('honours CODEX_HOME, XDG_CONFIG_HOME, PI_CODING_AGENT_DIR and CLAUDE_CONFIG_DIR', () => {
    ctx.env = {
      PATH: '',
      CODEX_HOME: '/x/codex',
      XDG_CONFIG_HOME: '/x/config',
      PI_CODING_AGENT_DIR: '/x/pi',
      CLAUDE_CONFIG_DIR: '/x/claude',
    };
    expect(target('codex').configPath('global', ctx)).toBe('/x/codex/config.toml');
    expect(target('opencode').configPath('global', ctx)).toBe('/x/config/opencode/opencode.json');
    expect(target('devin').configPath('global', ctx)).toBe('/x/config/devin/mcp_config.json');
    expect(target('pi').configPath('global', ctx)).toBe('/x/pi/mcp.json');
    expect(target('claude').configPath('global', ctx)).toBe('/x/claude/.claude.json');
  });
});

describe('detectTools', () => {
  it('finds a tool by its executable on PATH or its config directory', () => {
    const bin = path.join(root, 'bin');
    fs.mkdirSync(bin);
    fs.writeFileSync(path.join(bin, 'codex'), '#!/bin/sh\n', { mode: 0o755 });
    fs.writeFileSync(path.join(bin, 'grok'), 'not executable', { mode: 0o644 });
    fs.mkdirSync(path.join(ctx.home, '.claude'));
    fs.mkdirSync(path.join(ctx.home, '.config', 'devin'), { recursive: true });
    ctx.env = { PATH: bin };

    const found = detectTools(ctx);
    expect(found.map((tool) => tool.id)).toEqual(['claude', 'codex', 'devin']);
    expect(found.find((tool) => tool.id === 'codex')?.binaryPath).toBe(path.join(bin, 'codex'));
    expect(found.find((tool) => tool.id === 'claude')?.configDir).toBe(path.join(ctx.home, '.claude'));
  });

  it('finds nothing on a clean machine', () => {
    expect(detectTools(ctx)).toEqual([]);
  });
});

describe('parseToolsFlag', () => {
  it('accepts tool names, all, and none', () => {
    expect(parseToolsFlag('claude, Codex,claude')).toEqual(['claude', 'codex']);
    expect(parseToolsFlag('all')).toEqual([...TOOL_IDS]);
    expect(parseToolsFlag('none')).toEqual([]);
  });

  it('rejects unknown and unsupported tools', () => {
    expect(() => parseToolsFlag('claude,windsurf')).toThrow(/Unknown tool for --tools: windsurf/);
    expect(() => parseToolsFlag('gemini,vscode')).toThrow(/Unknown tools/);
    expect(() => parseToolsFlag('all,claude')).toThrow(/cannot be combined/);
    expect(() => parseToolsFlag(' , ')).toThrow(/needs a value/);
  });
});

describe.each(TOOL_IDS)('%s config writer', (id) => {
  describe.each(scopesOf(id))('%s scope', (scope) => {
    const op = () => ({ ctx, scope, useToolCli: false });
    const file = () => target(id).configPath(scope, ctx);

    it('creates the config with a marked entry', () => {
      expect(installTool(target(id), launch, op())).toMatchObject({ status: 'installed', method: 'file' });
      const text = read(file());
      expect(text).toContain(launch.command);
      expect(text).toContain(MANAGED_ENV_KEY);
      expect(text).toContain(`${CLIENT_ENV_KEY}`);
      expect(text).not.toMatch(/rk_live|at_live|RELAY_API_KEY|RELAY_WORKSPACE_KEY/);
    });

    it('merges into an existing config, keeps its mode, and is idempotent', () => {
      fs.mkdirSync(path.dirname(file()), { recursive: true });
      fs.writeFileSync(file(), existingContent(id), { mode: 0o640 });
      fs.chmodSync(file(), 0o640);

      expect(installTool(target(id), launch, op()).status).toBe('installed');
      const first = read(file());
      expectUnrelatedContentKept(id, first);
      expect(fs.statSync(file()).mode & 0o777).toBe(0o640);

      expect(installTool(target(id), launch, op()).status).toBe('unchanged');
      expect(read(file())).toBe(first);

      expect(installTool(target(id), moved, op()).status).toBe('updated');
      const updated = read(file());
      expect(updated).toContain(moved.command);
      expect(updated).not.toContain(launch.command);
      expect(updated.split('agent-relay"').length).toBeLessThanOrEqual(first.split('agent-relay"').length);
      expectUnrelatedContentKept(id, updated);
    });

    it('leaves an agent-relay entry it did not add, on install and uninstall', () => {
      const own =
        id === 'codex' || id === 'grok'
          ? '[mcp_servers.agent-relay]\ncommand = "npx"\nargs = ["agent-relay", "mcp"]\n'
          : id === 'deepseek'
            ? '- insert:\n    - id: mine\n      config:\n        serverName: agent-relay\n        command: npx\n'
            : id === 'zcode'
              ? `${JSON.stringify({ mcp: { servers: { 'agent-relay': { command: 'npx' } } } }, null, 2)}\n`
              : `${JSON.stringify({ [id === 'opencode' ? 'mcp' : 'mcpServers']: { 'agent-relay': { command: id === 'opencode' ? ['npx', 'agent-relay', 'mcp'] : 'npx' } } }, null, 2)}\n`;
      fs.mkdirSync(path.dirname(file()), { recursive: true });
      fs.writeFileSync(file(), own);

      expect(installTool(target(id), launch, op())).toMatchObject({
        status: 'kept',
        message: expect.stringContaining('saved temporary package command'),
      });
      expect(uninstallTool(target(id), op())).toMatchObject({
        status: 'kept',
        message: expect.stringContaining('saved temporary package command'),
      });
      expect(read(file())).toBe(own);
    });

    it('replaces a saved npx entry that init owns with a warning', () => {
      installTool(
        target(id),
        { command: 'npx', args: ['-y', 'agent-relay@18.23.0', 'mcp'], reason: 'old' },
        op()
      );
      expect(installTool(target(id), launch, op())).toMatchObject({
        status: 'updated',
        message: expect.stringContaining('older saved temporary package'),
      });
      expect(read(file())).not.toMatch(/"npx"|'npx'/);
    });

    it('uninstall removes only its entry', () => {
      fs.mkdirSync(path.dirname(file()), { recursive: true });
      fs.writeFileSync(file(), existingContent(id));
      installTool(target(id), launch, op());

      expect(uninstallTool(target(id), op()).status).toBe('removed');
      const text = read(file());
      expect(text).not.toContain(MANAGED_ENV_KEY);
      expect(text).not.toContain('agent-relay');
      expectUnrelatedContentKept(id, text);
      expect(uninstallTool(target(id), op()).status).toBe('absent');
    });

    it('uninstall deletes a config it created and that is now empty', () => {
      installTool(target(id), launch, op());
      expect(uninstallTool(target(id), op()).status).toBe('removed');
      expect(fs.existsSync(file())).toBe(false);
    });
  });
});

describe('temporary package launchers', () => {
  it.each([
    ['bunx', ['agent-relay', 'mcp']],
    ['npm', ['exec', 'agent-relay', '--', 'mcp']],
    ['pnpm', ['dlx', 'agent-relay', 'mcp']],
    ['yarn', ['dlx', 'agent-relay', 'mcp']],
    ['cmd.exe', ['/c', 'bunx', 'agent-relay', 'mcp']],
    ['cmd.exe', ['/c', 'npm', 'exec', 'agent-relay', '--', 'mcp']],
  ])('warns about a hand-made %s MCP entry', (command, args) => {
    const file = target('claude').configPath('project', ctx);
    fs.mkdirSync(path.dirname(file), { recursive: true });
    const own = JSON.stringify({ mcpServers: { 'agent-relay': { command, args } } });
    fs.writeFileSync(file, own);
    expect(installTool(target('claude'), launch, { ctx, scope: 'project', useToolCli: false })).toMatchObject(
      {
        status: 'kept',
        message: expect.stringContaining('saved temporary package command'),
      }
    );
    expect(read(file)).toBe(own);
  });
});

describe('formats', () => {
  const op = (scope: InstallScope) => ({ ctx, scope, useToolCli: false });

  it('writes Claude Code .mcp.json in the shape claude mcp add uses', () => {
    installTool(target('claude'), launch, op('project'));
    expect(JSON.parse(read(path.join(ctx.projectRoot, '.mcp.json')))).toEqual({
      mcpServers: {
        'agent-relay': {
          type: 'stdio',
          command: launch.command,
          args: ['mcp'],
          env: { [MANAGED_ENV_KEY]: MANAGED_ENV_VALUE, [CLIENT_ENV_KEY]: 'claude' },
        },
      },
    });
  });

  it('writes OpenCode local servers as a command array with environment', () => {
    installTool(target('opencode'), launch, op('project'));
    expect(JSON.parse(read(path.join(ctx.projectRoot, 'opencode.json')))).toEqual({
      $schema: 'https://opencode.ai/config.json',
      mcp: {
        'agent-relay': {
          type: 'local',
          command: [launch.command, 'mcp'],
          enabled: true,
          environment: { [MANAGED_ENV_KEY]: MANAGED_ENV_VALUE, [CLIENT_ENV_KEY]: 'opencode' },
        },
      },
    });
  });

  it('writes Devin stdio servers with a transport', () => {
    installTool(target('cursor'), launch, op('global'));
    expect(fs.statSync(path.join(ctx.home, '.cursor', 'mcp.json')).mode & 0o777).toBe(0o600);
    installTool(target('devin'), launch, op('global'));
    const doc = JSON.parse(read(path.join(ctx.home, '.config', 'devin', 'mcp_config.json')));
    expect(doc.mcpServers['agent-relay']).toMatchObject({ transport: 'stdio', command: launch.command });
    expect(fs.statSync(path.join(ctx.home, '.config', 'devin', 'mcp_config.json')).mode & 0o777).toBe(0o600);
  });

  it('writes Codex and Grok TOML tables, Grok with enabled = true', () => {
    installTool(target('codex'), launch, op('global'));
    installTool(target('grok'), launch, op('project'));
    expect(read(path.join(ctx.home, '.codex', 'config.toml'))).toBe(
      '[mcp_servers.agent-relay]\n' +
        `command = "${launch.command}"\n` +
        'args = ["mcp"]\n\n' +
        '[mcp_servers.agent-relay.env]\n' +
        `${MANAGED_ENV_KEY} = "${MANAGED_ENV_VALUE}"\n` +
        `${CLIENT_ENV_KEY} = "codex"\n`
    );
    expect(read(path.join(ctx.projectRoot, '.grok', 'config.toml'))).toContain('enabled = true');
  });

  it('keeps TOML comments and the tables after ours when removing it', () => {
    const file = path.join(ctx.home, '.codex', 'config.toml');
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, 'model = "o3"\n');
    installTool(target('codex'), launch, op('global'));
    fs.appendFileSync(file, '\n# my github server\n[mcp_servers.github]\ncommand = "gh-mcp"\n');
    uninstallTool(target('codex'), op('global'));
    expect(read(file)).toBe('model = "o3"\n\n# my github server\n[mcp_servers.github]\ncommand = "gh-mcp"\n');
  });

  it('leaves no trailing blank lines when its table was last', () => {
    const file = path.join(ctx.home, '.codex', 'config.toml');
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, '[projects."/w"]\ntrust_level = "trusted"\n');
    installTool(target('codex'), launch, op('global'));
    uninstallTool(target('codex'), op('global'));
    expect(read(file)).toBe('[projects."/w"]\ntrust_level = "trusted"\n');
  });

  it('treats an inline TOML agent-relay definition as the person’s own', () => {
    const file = path.join(ctx.home, '.codex', 'config.toml');
    fs.mkdirSync(path.dirname(file), { recursive: true });
    const own = '[mcp_servers]\nagent-relay = { command = "npx", args = ["agent-relay", "mcp"] }\n';
    fs.writeFileSync(file, own);
    expect(installTool(target('codex'), launch, op('global')).status).toBe('kept');
    expect(read(file)).toBe(own);
  });

  it('refuses to rewrite a config that is not plain JSON', () => {
    const file = path.join(ctx.projectRoot, '.mcp.json');
    fs.writeFileSync(file, '{ // a comment\n}');
    const result = installTool(target('claude'), launch, op('project'));
    expect(result.status).toBe('failed');
    expect(result.message).toContain('left unchanged');
    expect(read(file)).toBe('{ // a comment\n}');
  });
});

describe('installing through the tool CLI', () => {
  function withBinary(name: string): void {
    const bin = path.join(root, 'bin');
    fs.mkdirSync(bin, { recursive: true });
    fs.writeFileSync(path.join(bin, name), '#!/bin/sh\n', { mode: 0o755 });
    ctx.env = { PATH: bin };
  }

  it('runs claude mcp add with the scope, the marker env and the command', () => {
    withBinary('claude');
    const runTool = vi.fn<RunTool>((_binary, _args, options) => {
      // Simulate what claude mcp add --scope project writes.
      fs.writeFileSync(
        path.join(options.cwd, '.mcp.json'),
        JSON.stringify({
          mcpServers: {
            'agent-relay': {
              type: 'stdio',
              command: launch.command,
              args: ['mcp'],
              env: { [MANAGED_ENV_KEY]: MANAGED_ENV_VALUE, [CLIENT_ENV_KEY]: 'claude' },
            },
          },
        })
      );
      return { status: 0, output: '' };
    });
    const result = installTool(target('claude'), launch, { ctx, scope: 'project', runTool });
    expect(result).toMatchObject({ status: 'installed', method: 'cli' });
    expect(runTool).toHaveBeenCalledWith(
      path.join(root, 'bin', 'claude'),
      [
        'mcp',
        'add',
        '--scope',
        'project',
        'agent-relay',
        '-e',
        `${MANAGED_ENV_KEY}=${MANAGED_ENV_VALUE}`,
        '-e',
        `${CLIENT_ENV_KEY}=claude`,
        '--',
        launch.command,
        'mcp',
      ],
      expect.objectContaining({ cwd: ctx.projectRoot })
    );
  });

  it.each([
    [
      'codex',
      'global',
      ['mcp', 'add', '--env', expect.any(String), '--env', expect.any(String), 'agent-relay', '--'],
    ],
    ['grok', 'project', ['mcp', 'add', 'agent-relay', '--scope', 'project', '-e']],
    ['pi', 'project', ['mcp', 'add', 'agent-relay', '-l', '--env']],
    ['pi', 'global', ['mcp', 'add', 'agent-relay', '--env']],
    ['devin', 'global', ['mcp', 'add', 'agent-relay', '--scope', 'user', '-e']],
  ] as const)('builds %s mcp add for %s scope', (id, scope, prefix) => {
    const args = target(id).cliAdd!(scope, launch, { A: '1', B: '2' })!;
    expect(args.slice(0, prefix.length)).toEqual(prefix);
    expect(args.slice(-2)).toEqual(id === 'grok' ? ['--', 'mcp'] : [launch.command, 'mcp']);
  });

  it('has no CLI path for Codex project scope or OpenCode', () => {
    expect(target('codex').cliAdd!('project', launch, {})).toBeUndefined();
    expect(target('opencode').cliAdd).toBeUndefined();
  });

  it('falls back to writing the file when the CLI fails', () => {
    withBinary('devin');
    const runTool = vi.fn<RunTool>(() => ({ status: 2, output: 'unknown flag' }));
    const result = installTool(target('devin'), launch, { ctx, scope: 'project', runTool });
    expect(runTool).toHaveBeenCalled();
    expect(result).toMatchObject({ status: 'installed', method: 'file' });
    expect(read(path.join(ctx.projectRoot, '.devin', 'mcp_config.json'))).toContain(MANAGED_ENV_KEY);
  });

  it('removes its own old entry first so claude mcp add does not refuse a duplicate', () => {
    installTool(target('claude'), launch, { ctx, scope: 'project', useToolCli: false });
    withBinary('claude');
    const seen: string[] = [];
    const runTool = vi.fn<RunTool>((_binary, _args, options) => {
      seen.push(read(path.join(options.cwd, '.mcp.json')));
      return { status: 1, output: 'boom' };
    });
    expect(installTool(target('claude'), moved, { ctx, scope: 'project', runTool }).status).toBe('updated');
    expect(seen[0]).not.toContain('agent-relay');
    expect(read(path.join(ctx.projectRoot, '.mcp.json'))).toContain(moved.command);
  });
});

describe('resolveMcpLaunch', () => {
  function executable(file: string): string {
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, '#!/bin/sh\n', { mode: 0o755 });
    return file;
  }

  it('honours AGENT_RELAY_MCP_COMMAND', () => {
    ctx.env = { PATH: '', AGENT_RELAY_MCP_COMMAND: '/custom/relay --flag mcp' };
    expect(resolveMcpLaunch({ ctx })).toMatchObject({ command: '/custom/relay', args: ['--flag', 'mcp'] });
  });

  it('uses the agent-relay on PATH when it is the running CLI', () => {
    const real = executable(path.join(root, 'lib', 'node_modules', 'agent-relay', 'dist', 'cli', 'index.js'));
    const bin = path.join(root, 'bin');
    fs.mkdirSync(bin);
    fs.symlinkSync(real, path.join(bin, 'agent-relay'));
    fs.symlinkSync(real, path.join(bin, 'relay'));
    ctx.env = { PATH: bin };
    const result = resolveMcpLaunch({ ctx, execPath: '/usr/bin/node', script: path.join(bin, 'relay') });
    expect(result).toMatchObject({ command: path.join(bin, 'agent-relay'), args: ['mcp'] });
    expect(result.warning).toBeUndefined();
  });

  /** An npx run: the CLI unpacked in npm's cache, with that cache's bin first on PATH, as npx sets it up. */
  function npxRun() {
    const pkg = executable(
      path.join(
        ctx.home,
        '.npm',
        '_npx',
        '88f578dfe12e5edc',
        'node_modules',
        'agent-relay',
        'dist',
        'index.js'
      )
    );
    const bin = path.join(ctx.home, '.npm', '_npx', '88f578dfe12e5edc', 'node_modules', '.bin');
    fs.mkdirSync(bin, { recursive: true });
    fs.symlinkSync(pkg, path.join(bin, 'agent-relay'));
    return { script: path.join(bin, 'agent-relay'), bin };
  }

  it.each(['project', 'global'] as const)(
    'never writes the npx cache copy at %s scope, even though npx puts it first on PATH',
    (scope) => {
      const { script, bin } = npxRun();
      ctx.env = { PATH: bin };
      const result = resolveMcpLaunch({
        ctx,
        scope,
        version: '15.0.0-next.2',
        execPath: '/usr/bin/node',
        script,
      });
      expect(result).toMatchObject({ command: 'npx', args: ['-y', 'agent-relay@15.0.0-next.2', 'mcp'] });
      expect(JSON.stringify(result)).not.toContain('_npx');
      expect(result.warning).toBeUndefined();
    }
  );

  it.each(['project', 'global'] as const)(
    'skips a project node_modules/.bin launcher at %s scope',
    (scope) => {
      const { script, bin } = npxRun();
      const projectBin = path.join(ctx.projectRoot, 'node_modules', '.bin');
      executable(path.join(projectBin, 'agent-relay'));
      ctx.env = { PATH: [projectBin, bin].join(path.delimiter) };
      expect(
        resolveMcpLaunch({ ctx, scope, version: '15.0.0', execPath: '/usr/bin/node', script })
      ).toMatchObject({
        command: 'npx',
        args: ['-y', 'agent-relay@15.0.0', 'mcp'],
      });
    }
  );

  it.each(['project', 'global'] as const)(
    'skips a PATH symlink whose target is in the project at %s scope',
    (scope) => {
      const { script, bin } = npxRun();
      const target = executable(
        path.join(ctx.projectRoot, 'node_modules', 'agent-relay', 'dist', 'index.js')
      );
      const otherBin = path.join(root, 'other-bin');
      fs.mkdirSync(otherBin);
      fs.symlinkSync(target, path.join(otherBin, 'agent-relay'));
      ctx.env = { PATH: [otherBin, bin].join(path.delimiter) };
      expect(
        resolveMcpLaunch({ ctx, scope, version: '15.0.0', execPath: '/usr/bin/node', script })
      ).toMatchObject({
        command: 'npx',
        args: ['-y', 'agent-relay@15.0.0', 'mcp'],
      });
    }
  );

  it('does not fall back to an installed launcher that is not on PATH from npx', () => {
    // It may be an old, unrelated install; npx pins the version that ran init.
    executable(path.join(ctx.home, '.agentworkforce', 'relay', 'bin', 'agent-relay'));
    const { script, bin } = npxRun();
    ctx.env = { PATH: bin };
    expect(resolveMcpLaunch({ ctx, version: '15.0.0', execPath: '/usr/bin/node', script })).toMatchObject({
      command: 'npx',
      args: ['-y', 'agent-relay@15.0.0', 'mcp'],
    });
  });

  it('names the npx package spec to warm, and nothing for other launches', () => {
    expect(npxPackageSpec({ command: 'npx', args: ['-y', 'agent-relay@15.0.0', 'mcp'], reason: '' })).toBe(
      'agent-relay@15.0.0'
    );
    expect(
      npxPackageSpec({ command: 'cmd', args: ['/c', 'npx', '-y', 'agent-relay@15.0.0', 'mcp'], reason: '' })
    ).toBe('agent-relay@15.0.0');
    expect(npxPackageSpec(launch)).toBeUndefined();
  });

  it('leaves the npx version unpinned when this build has no published version', () => {
    const { script } = npxRun();
    expect(
      resolveMcpLaunch({ ctx, scope: 'project', version: 'unknown', execPath: '/usr/bin/node', script })
    ).toMatchObject({ command: 'npx', args: ['-y', 'agent-relay', 'mcp'] });
  });

  it('from npx, uses a lasting agent-relay on PATH: by name for a project, by path globally', () => {
    const installed = executable(path.join(root, 'usr', 'bin', 'agent-relay'));
    const { script, bin } = npxRun();
    ctx.env = { PATH: [bin, path.dirname(installed)].join(path.delimiter) };
    const inputs = { ctx, version: '15.0.0', execPath: '/usr/bin/node', script };
    expect(resolveMcpLaunch({ ...inputs, scope: 'project' })).toMatchObject({
      command: 'agent-relay',
      args: ['mcp'],
    });
    expect(resolveMcpLaunch({ ...inputs, scope: 'global' })).toMatchObject({
      command: installed,
      args: ['mcp'],
    });
  });

  it('writes the install.sh launcher by name for a project and by path globally', () => {
    const launcher = executable(path.join(ctx.home, '.agentworkforce', 'relay', 'bin', 'agent-relay'));
    const onPath = path.join(ctx.home, '.local', 'bin');
    fs.mkdirSync(onPath, { recursive: true });
    fs.symlinkSync(launcher, path.join(onPath, 'agent-relay'));
    ctx.env = { PATH: onPath };
    const inputs = { ctx, execPath: '/usr/bin/node', script: path.join(onPath, 'agent-relay') };
    expect(resolveMcpLaunch({ ...inputs, scope: 'project' })).toMatchObject({ command: 'agent-relay' });
    expect(resolveMcpLaunch({ ...inputs, scope: 'global' })).toMatchObject({ command: launcher });
  });

  it('uses npx for a project when the running launcher is not on PATH', () => {
    const launcher = executable(path.join(ctx.home, '.agentworkforce', 'relay', 'bin', 'agent-relay'));
    expect(
      resolveMcpLaunch({
        ctx,
        scope: 'project',
        version: '15.0.0',
        execPath: '/usr/bin/node',
        script: launcher,
      })
    ).toMatchObject({ command: 'npx', args: ['-y', 'agent-relay@15.0.0', 'mcp'] });
  });

  it('warns before writing a checkout path into project files', () => {
    const result = resolveMcpLaunch({
      ctx,
      scope: 'project',
      execPath: '/usr/bin/node',
      script: '/src/relay/dist/cli/index.js',
    });
    expect(result).toMatchObject({ command: '/usr/bin/node', args: ['/src/relay/dist/cli/index.js', 'mcp'] });
    expect(result.warning).toMatch(/absolute path/);
  });

  it('re-enters a Bun standalone binary directly', () => {
    expect(
      resolveMcpLaunch({ ctx, execPath: '/opt/agent-relay', script: '/$bunfs/root/agent-relay', isBun: true })
    ).toMatchObject({ command: '/opt/agent-relay', args: ['mcp'] });
  });

  it('falls back to the running script by absolute path', () => {
    expect(
      resolveMcpLaunch({ ctx, execPath: '/usr/bin/node', script: '/src/relay/dist/cli/index.js' })
    ).toMatchObject({ command: '/usr/bin/node', args: ['/src/relay/dist/cli/index.js', 'mcp'] });
  });
});

describe('Codex project trust', () => {
  const codexConfig = () => path.join(ctx.home, '.codex', 'config.toml');
  const writeCodexConfig = (text: string) => {
    fs.mkdirSync(path.dirname(codexConfig()), { recursive: true });
    fs.writeFileSync(codexConfig(), text);
  };
  const realProject = () => fs.realpathSync(ctx.projectRoot);

  it('trusts the git root, which Codex keys trust by', () => {
    fs.mkdirSync(path.join(ctx.projectRoot, '.git'));
    const sub = path.join(ctx.projectRoot, 'packages', 'app');
    fs.mkdirSync(sub, { recursive: true });
    expect(codexProjectRoot({ ...ctx, projectRoot: sub })).toBe(realProject());
  });

  it('does not count a trusted parent folder, as Codex does not', () => {
    writeCodexConfig(`[projects.${JSON.stringify(path.dirname(realProject()))}]\ntrust_level = "trusted"\n`);
    expect(codexProjectTrust(ctx)).toBe('unset');
    expect(codexTrustNote(ctx)).toMatch(
      /not trusted yet.*trusted parent folder does not count.*codex exec never asks/s
    );
  });

  it('reads trusted and untrusted entries for the project itself', () => {
    writeCodexConfig(
      `model = "o3"\n\n[projects.${JSON.stringify(realProject())}]\ntrust_level = "trusted"\n`
    );
    expect(codexProjectTrust(ctx)).toBe('trusted');
    expect(codexTrustNote(ctx)).toBeUndefined();
    writeCodexConfig(`[projects.'${realProject()}']\ntrust_level = "untrusted"\n`);
    expect(codexProjectTrust(ctx)).toBe('untrusted');
    expect(codexTrustNote(ctx)).toMatch(/marked untrusted/);
  });

  it('records trust the way Codex does, keeping the rest of the config', () => {
    const existing = '# mine\nmodel = "o3"\n\n[mcp_servers.github]\ncommand = "gh-mcp"\n';
    writeCodexConfig(existing);
    fs.chmodSync(codexConfig(), 0o600);
    trustCodexProject(ctx);
    const text = read(codexConfig());
    expect(text.startsWith(existing.trimEnd())).toBe(true);
    expect(text).toContain(`[projects.${JSON.stringify(realProject())}]\ntrust_level = "trusted"\n`);
    expect(fs.statSync(codexConfig()).mode & 0o777).toBe(0o600);
    expect(codexProjectTrust(ctx)).toBe('trusted');
    trustCodexProject(ctx);
    expect(read(codexConfig())).toBe(text);
  });

  it('finds an existing entry for a path with brackets instead of adding a duplicate table', () => {
    const bracketed = path.join(root, 'client[old]');
    fs.mkdirSync(bracketed);
    const bctx = { ...ctx, projectRoot: bracketed };
    const header = `[projects.${JSON.stringify(fs.realpathSync(bracketed))}]`;
    writeCodexConfig(`${header}\ntrust_level = "trusted"\n\n[mcp_servers.x]\ncommand = "x"\n`);
    expect(codexProjectTrust(bctx)).toBe('trusted');
    trustCodexProject(bctx);
    expect(read(codexConfig()).split(header)).toHaveLength(2);
    writeCodexConfig(`${header}\nmodel = "o3"\n`);
    expect(codexProjectTrust(bctx)).toBe('unset');
    trustCodexProject(bctx);
    expect(read(codexConfig())).toBe(`${header}\ntrust_level = "trusted"\nmodel = "o3"\n`);
    expect(codexProjectTrust(bctx)).toBe('trusted');
  });

  it('creates the Codex config when there is none', () => {
    trustCodexProject(ctx);
    expect(codexProjectTrust(ctx)).toBe('trusted');
  });

  it('recognises the project table however its key is quoted', () => {
    writeCodexConfig(`["projects".${JSON.stringify(realProject())}]\ntrust_level = "trusted"\n`);
    expect(codexProjectTrust(ctx)).toBe('trusted');
    writeCodexConfig(`[ "projects" . '${realProject()}' ]\nmodel = "o3"\n`);
    trustCodexProject(ctx);
    expect(read(codexConfig())).toBe(
      `[ "projects" . '${realProject()}' ]\ntrust_level = "trusted"\nmodel = "o3"\n`
    );
  });

  it('prints a trust snippet that is valid TOML on two lines', () => {
    expect(codexTrustNote(ctx)).toContain(
      `[projects.${JSON.stringify(realProject())}]\n    trust_level = "trusted"`
    );
  });

  it.each([
    ['a [projects] table', '[projects]\n"/somewhere" = { trust_level = "trusted" }\n'],
    ['an inline table', 'projects = { "/somewhere" = { trust_level = "trusted" } }\n'],
    ['dotted keys', '"projects"."/somewhere".trust_level = "trusted"\n'],
    ['an array of tables', '[[projects]]\npath = "/somewhere"\n'],
  ])('refuses %s it would have to restructure', (_name, text) => {
    writeCodexConfig(text);
    expect(() => trustCodexProject(ctx)).toThrow(/does not edit/);
    expect(read(codexConfig())).toBe(text);
  });
});

it('offers exactly the supported tools', () => {
  expect(TOOL_TARGETS.map((t) => t.id)).toEqual([
    'claude',
    'codex',
    'opencode',
    'grok',
    'pi',
    'devin',
    'cursor',
    'command-code',
    'zcode',
    'deepseek',
  ]);
});

describe('MCP-only tools', () => {
  const op = (scope: InstallScope) => ({ ctx, scope, useToolCli: false });
  const marked = (id: ToolId) => ({ [MANAGED_ENV_KEY]: MANAGED_ENV_VALUE, [CLIENT_ENV_KEY]: id });

  it('writes Command Code stdio servers with a transport, privately', () => {
    installTool(target('command-code'), launch, op('global'));
    const file = path.join(ctx.home, '.commandcode', 'mcp.json');
    expect(JSON.parse(read(file))).toEqual({
      mcpServers: {
        'agent-relay': {
          transport: 'stdio',
          command: launch.command,
          args: ['mcp'],
          env: marked('command-code'),
        },
      },
    });
    expect(fs.statSync(file).mode & 0o777).toBe(0o600);
  });

  it('puts a global-only tool in the user config for project scope, and leaves it on project uninstall', () => {
    const file = path.join(ctx.home, '.commandcode', 'mcp.json');
    expect(installTool(target('command-code'), launch, op('project'))).toMatchObject({
      status: 'installed',
      scope: 'global',
      path: file,
      message: expect.stringContaining('no project config'),
    });
    expect(fs.existsSync(path.join(ctx.projectRoot, '.mcp.json'))).toBe(false);
    expect(uninstallTool(target('command-code'), op('project')).status).toBe('absent');
    expect(read(file)).toContain(MANAGED_ENV_KEY);
    expect(uninstallTool(target('command-code'), op('global')).status).toBe('removed');
  });

  describe('ZCode Desktop', () => {
    const own = () => path.join(ctx.home, '.zcode', 'cli', 'config.json');
    const shared = () => path.join(ctx.home, '.agents', 'mcp.json');
    const write = (file: string, doc: unknown) => {
      fs.mkdirSync(path.dirname(file), { recursive: true });
      fs.writeFileSync(file, `${JSON.stringify(doc, null, 2)}\n`);
    };

    it('writes its own config under mcp.servers', () => {
      installTool(target('zcode'), launch, op('global'));
      expect(JSON.parse(read(own()))).toEqual({
        mcp: {
          servers: {
            'agent-relay': { type: 'stdio', command: launch.command, args: ['mcp'], env: marked('zcode') },
          },
        },
      });
      expect(fs.existsSync(shared())).toBe(false);
    });

    it('uses ~/.agents/mcp.json while its own config has no server, so it does not hide those', () => {
      write(own(), { mcp: { servers: {} } });
      write(shared(), { mcpServers: { memory: { command: 'npx' } } });
      expect(installTool(target('zcode'), launch, op('global'))).toMatchObject({
        status: 'installed',
        path: shared(),
      });
      expect(JSON.parse(read(own()))).toEqual({ mcp: { servers: {} } });
      expect(JSON.parse(read(shared())).mcpServers).toMatchObject({
        memory: { command: 'npx' },
        'agent-relay': { command: launch.command },
      });
      expect(uninstallTool(target('zcode'), op('global'))).toMatchObject({
        status: 'removed',
        path: shared(),
      });
      expect(JSON.parse(read(shared()))).toEqual({ mcpServers: { memory: { command: 'npx' } } });
    });

    it('moves its entry to ~/.agents/mcp.json once that has servers and its own config has only ours', () => {
      installTool(target('zcode'), launch, op('global'));
      write(shared(), { mcpServers: { memory: { command: 'npx' } } });
      expect(installTool(target('zcode'), launch, op('global'))).toMatchObject({ path: shared() });
      expect(JSON.parse(read(own()))).toEqual({ mcp: { servers: {} } });
      expect(JSON.parse(read(shared())).mcpServers['agent-relay']).toMatchObject({ command: launch.command });
    });

    it('stays in its own config while that has other servers', () => {
      write(own(), { mcp: { servers: { github: { command: 'gh-mcp' } } } });
      write(shared(), { mcpServers: { memory: { command: 'npx' } } });
      expect(installTool(target('zcode'), launch, op('global'))).toMatchObject({ path: own() });
      expect(JSON.parse(read(shared()))).toEqual({ mcpServers: { memory: { command: 'npx' } } });
    });
  });

  describe('DeepSeek Harness', () => {
    const patch = () => path.join(ctx.home, '.dsh', 'cordis.patch.yml');
    const write = (text: string) => {
      fs.mkdirSync(path.dirname(patch()), { recursive: true });
      fs.writeFileSync(patch(), text);
    };

    it('adds one marked MCP client entry', () => {
      installTool(target('deepseek'), launch, op('global'));
      expect(read(patch())).toBe(
        [
          '# >>> agent-relay (relay init) >>>',
          '- insert:',
          '    - id: mcp-agent-relay',
          "      name: '@deepseek-ai/dsh-mcp-client'",
          '      config:',
          '        serverName: agent-relay',
          '        transport: stdio',
          `        command: '${launch.command}'`,
          '        args:',
          "          - 'mcp'",
          '        env:',
          `          ${MANAGED_ENV_KEY}: '${MANAGED_ENV_VALUE}'`,
          `          ${CLIENT_ENV_KEY}: 'deepseek'`,
          '# <<< agent-relay (relay init) <<<',
          '',
        ].join('\n')
      );
    });

    it('honours DSH_HOME, ignoring a blank one', () => {
      ctx.env = { PATH: '', DSH_HOME: '/x/dsh' };
      expect(target('deepseek').configPath('global', ctx)).toBe('/x/dsh/cordis.patch.yml');
      ctx.env = { PATH: '', DSH_HOME: '  ' };
      expect(target('deepseek').configPath('global', ctx)).toBe(patch());
    });

    it('round-trips quotes in paths without rewriting the file', () => {
      const quoted: McpLaunch = { command: "/Users/o'neil/bin/agent-relay", args: ['mcp'], reason: 'test' };
      installTool(target('deepseek'), quoted, op('global'));
      expect(read(patch())).toContain("command: '/Users/o''neil/bin/agent-relay'");
      expect(installTool(target('deepseek'), quoted, op('global')).status).toBe('unchanged');
    });

    it('fills an empty list, and leaves an empty list behind', () => {
      write('# patches\n[]\n');
      installTool(target('deepseek'), launch, op('global'));
      const text = read(patch());
      expect(text.startsWith('# patches\n\n# >>> agent-relay')).toBe(true);
      expect(text).not.toContain('[]');
      expect(uninstallTool(target('deepseek'), op('global')).status).toBe('removed');
      expect(read(patch())).toBe('# patches\n[]\n');
    });

    it('keeps CRLF line endings', () => {
      write(DSH_EXISTING.replace(/\n/g, '\r\n'));
      installTool(target('deepseek'), launch, op('global'));
      expect(read(patch()).replace(/\r\n/g, '')).not.toContain('\n');
    });

    it('refuses a file that is not a top-level list', () => {
      write('profiles:\n  web: {}\n');
      expect(installTool(target('deepseek'), launch, op('global'))).toMatchObject({
        status: 'failed',
        message: expect.stringContaining('not a top-level list'),
      });
      expect(read(patch())).toBe('profiles:\n  web: {}\n');
    });

    it('is detected by its config folder, not by a dsh on PATH', () => {
      const bin = path.join(root, 'bin');
      fs.mkdirSync(bin);
      fs.writeFileSync(path.join(bin, 'dsh'), '#!/bin/sh\n', { mode: 0o755 });
      ctx.env = { PATH: bin };
      expect(detectTools(ctx).map((tool) => tool.id)).not.toContain('deepseek');
      fs.mkdirSync(path.join(ctx.home, '.dsh'));
      expect(detectTools(ctx).map((tool) => tool.id)).toContain('deepseek');
    });
  });
});
