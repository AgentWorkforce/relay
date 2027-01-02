import { Command } from 'commander';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { bindOrigin, boundOrigin } from '../lib/relaycast-origin-binding.js';
import { loadLocalEnv, localEnvCredentials } from '../lib/local-env.js';

vi.mock('@agent-relay/cloud', () => ({
  ARMADILLO_RELAYCAST_ORIGIN: 'https://armadillo.agentrelay.com',
  CANONICAL_RELAYCAST_ORIGIN: 'https://cast.agentrelay.com',
  readWorkspaceStore: vi.fn(() => ({ workspaces: {} })),
  resolveActiveWorkspace: vi.fn(),
  setWorkspaceKey: vi.fn(),
  switchWorkspace: vi.fn(),
}));

vi.mock('../lib/workspace-session.js', async (importOriginal) => ({
  // Returns a result object describing what the write changed beyond the key.
  persistWorkspaceSession: vi.fn(() => ({})),
  pinProjectWorkspaceSession: vi.fn(),
  // The real formatter, not a copy: these tests assert on its wording, so a
  // stand-in here would let the command output drift past them.
  describeClearedEnrollment: (await importOriginal<typeof import('../lib/workspace-session.js')>())
    .describeClearedEnrollment,
  validateWorkspaceSessionName: vi.fn((name: string) => {
    const trimmed = name.trim();
    if (!trimmed) throw new Error('Workspace name is required.');
    return trimmed;
  }),
}));

import {
  readWorkspaceStore,
  resolveActiveWorkspace,
  setWorkspaceKey,
  switchWorkspace,
} from '@agent-relay/cloud';

import { registerWorkspaceCommands, type WorkspaceCommandDependencies } from './workspace.js';
import {
  persistWorkspaceSession,
  pinProjectWorkspaceSession,
  validateWorkspaceSessionName,
} from '../lib/workspace-session.js';

beforeEach(() => {
  vi.clearAllMocks();
});

function createHarness() {
  const exit = vi.fn((code: number) => {
    throw new Error(`exit:${code}`);
  }) as unknown as WorkspaceCommandDependencies['exit'];

  const deps: WorkspaceCommandDependencies = {
    createAgentRelay: vi.fn() as never,
    createWorkspaceRelay: vi.fn() as never,
    createWorkspace: vi.fn() as never,
    desktopPresent: vi.fn(async () => false),
    saveWorkspaceKey: vi.fn(),
    log: vi.fn(() => undefined),
    error: vi.fn(() => undefined),
    exit,
  };

  const program = new Command();
  program.exitOverride();
  registerWorkspaceCommands(program, deps);

  return { program, deps };
}

describe('registerWorkspaceCommands', () => {
  it('rejects a refresh timeout with a unit suffix before refreshing', async () => {
    const { program } = createHarness();

    await expect(
      program.parseAsync(['workspace', 'active', '--refresh-timeout', '30s'], { from: 'user' })
    ).rejects.toMatchObject({ code: 'commander.invalidArgument' });
    expect(resolveActiveWorkspace).not.toHaveBeenCalled();
  });

  it('rejects an unusable --api-url before looking up the active workspace', async () => {
    const { program } = createHarness();
    await expect(
      program.parseAsync(['node', 'agent-relay', 'workspace', 'active', '--api-url', ''])
    ).rejects.toThrow();
    expect(resolveActiveWorkspace).not.toHaveBeenCalled();
  });

  it('prints the active canonical workspace as JSON', async () => {
    const { program, deps } = createHarness();
    vi.mocked(resolveActiveWorkspace).mockResolvedValueOnce({
      name: 'Ops',
      key: 'rk_live_ops',
      cloudWorkspaceId: 'rw_ops',
      relaycastWorkspaceId: 'rc_ops',
      relayfileWorkspaceId: 'rw_ops',
      relayauthWorkspaceId: 'rw_ops',
      organizationId: 'org_1',
      slug: 'ops',
      urls: {},
      apiUrl: 'https://cloud.test',
    });

    await program.parseAsync([
      'node',
      'agent-relay',
      'workspace',
      'active',
      '--json',
      '--api-url',
      'https://cloud.test',
      '--refresh-timeout',
      '25',
    ]);

    expect(resolveActiveWorkspace).toHaveBeenCalledWith({
      apiUrl: 'https://cloud.test',
      interactive: false,
      refreshTimeoutMs: 25,
    });
    expect(JSON.parse(String(vi.mocked(deps.log).mock.calls[0][0]))).toEqual({
      name: 'Ops',
      key: 'rk_live_…',
      cloudWorkspaceId: 'rw_ops',
      relaycastWorkspaceId: 'rc_ops',
      relayfileWorkspaceId: 'rw_ops',
      relayauthWorkspaceId: 'rw_ops',
      organizationId: 'org_1',
      slug: 'ops',
      urls: {},
      apiUrl: 'https://cloud.test',
    });
  });

  it('workspace active --json includes raw keys only with --reveal-secrets', async () => {
    const { program, deps } = createHarness();
    vi.mocked(resolveActiveWorkspace).mockResolvedValueOnce({
      name: 'Ops',
      key: 'rk_live_ops',
      cloudWorkspaceId: 'rw_ops',
      relaycastWorkspaceId: 'rc_ops',
      relaycastApiKey: 'rk_live_castkey01',
      relayfileWorkspaceId: 'rw_ops',
      relayauthWorkspaceId: 'rw_ops',
      urls: {},
      apiUrl: 'https://cloud.test',
    });

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'active', '--json', '--reveal-secrets']);

    const printed = JSON.parse(String(vi.mocked(deps.log).mock.calls[0][0]));
    expect(printed.key).toBe('rk_live_ops');
    expect(printed.relaycastApiKey).toBe('rk_live_castkey01');
  });

  it('workspace active --json masks relaycastApiKey by default', async () => {
    const { program, deps } = createHarness();
    vi.mocked(resolveActiveWorkspace).mockResolvedValueOnce({
      name: 'Ops',
      key: 'rk_live_ops',
      cloudWorkspaceId: 'rw_ops',
      relaycastWorkspaceId: 'rc_ops',
      relaycastApiKey: 'rk_live_castkey01',
      relayfileWorkspaceId: 'rw_ops',
      relayauthWorkspaceId: 'rw_ops',
      urls: {},
      apiUrl: 'https://cloud.test',
    });

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'active', '--json']);

    const printed = JSON.parse(String(vi.mocked(deps.log).mock.calls[0][0]));
    expect(printed.key).toBe('rk_live_…');
    expect(printed.relaycastApiKey).toBe('rk_live_…ey01');
  });

  it('workspace create starts and persists a new workspace session', async () => {
    const { program, deps } = createHarness();
    vi.mocked(deps.createWorkspace).mockResolvedValueOnce({
      workspaceKey: 'rk_live_session_two',
    } as never);

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'session-two']);

    expect(persistWorkspaceSession).toHaveBeenCalledWith({
      name: 'session-two',
      workspaceKey: 'rk_live_session_two',
    });
    // The raw key lands in the store; the printed output only carries the mask.
    expect(JSON.parse(String(vi.mocked(deps.log).mock.calls[0][0]))).toEqual({
      name: 'session-two',
      workspaceKey: 'rk_live_…_two',
    });
  });

  it('workspace create uses cast with the desktop app here, armadillo without it', async () => {
    const { program, deps } = createHarness();
    vi.mocked(deps.createWorkspace)
      .mockResolvedValueOnce({ workspaceKey: 'rk_live_arm' } as never)
      .mockResolvedValueOnce({ workspaceKey: 'rk_live_cast' } as never)
      .mockResolvedValueOnce({ workspaceKey: 'rk_live_own' } as never);

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'plain']);
    expect(deps.createWorkspace).toHaveBeenLastCalledWith('plain', 'https://armadillo.agentrelay.com');
    expect(deps.error).not.toHaveBeenCalledWith(expect.stringContaining('desktop app'));

    vi.mocked(deps.desktopPresent!).mockResolvedValue(true);
    await program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'with-desktop']);
    expect(deps.createWorkspace).toHaveBeenLastCalledWith('with-desktop', 'https://cast.agentrelay.com');
    expect(deps.error).toHaveBeenCalledWith(
      'Creating on cast.agentrelay.com, the only server the desktop app here works with.'
    );

    await program.parseAsync([
      'node',
      'agent-relay',
      'workspace',
      'create',
      'own',
      '--base-url',
      'https://relay.example.com',
    ]);
    expect(deps.createWorkspace).toHaveBeenLastCalledWith('own', 'https://relay.example.com');
  });

  it('workspace create records and visibly warns about the previous active workspace on stderr', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValueOnce({
      active: 'default',
      workspaces: { default: { key: 'rk_live_default' } },
    });
    const { program, deps } = createHarness();
    vi.mocked(deps.createWorkspace).mockResolvedValueOnce({
      workspaceKey: 'rk_live_session_two',
    } as never);

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'session-two']);

    expect(persistWorkspaceSession).toHaveBeenCalledWith({
      name: 'session-two',
      workspaceKey: 'rk_live_session_two',
    });
    expect(deps.error).toHaveBeenNthCalledWith(1, '⚠  Active workspace changed: default → session-two');
    expect(deps.error).toHaveBeenNthCalledWith(2, '   Restore with: agent-relay workspace restore');
    expect(() => JSON.parse(String(vi.mocked(deps.log).mock.calls[0][0]))).not.toThrow();
  });

  it('workspace create suppresses the active-workspace warning when re-creating the already-active workspace', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValueOnce({
      active: 'session-two',
      workspaces: { 'session-two': { key: 'rk_live_old' } },
    });
    const { program, deps } = createHarness();
    vi.mocked(deps.createWorkspace).mockResolvedValueOnce({
      workspaceKey: 'rk_live_session_two',
    } as never);

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'session-two']);

    expect(persistWorkspaceSession).toHaveBeenCalledWith({
      name: 'session-two',
      workspaceKey: 'rk_live_session_two',
    });
    expect(deps.error).not.toHaveBeenCalled();
  });

  it('workspace create keeps stdout parseable and routes the warning away from it', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValueOnce({
      active: 'default',
      workspaces: { default: { key: 'rk_live_default' } },
    });
    const { program, deps } = createHarness();
    vi.mocked(deps.createWorkspace).mockResolvedValueOnce({
      workspaceKey: 'rk_live_json_workspace',
    } as never);

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'json-workspace']);

    expect(vi.mocked(deps.log).mock.calls).toHaveLength(1);
    expect(JSON.parse(String(vi.mocked(deps.log).mock.calls[0][0]))).toMatchObject({
      name: 'json-workspace',
    });
    expect(deps.error).toHaveBeenCalledWith('⚠  Active workspace changed: default → json-workspace');
  });

  it('workspace create --no-switch stores the key without switching active workspace or pinning the project', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValueOnce({
      active: 'default',
      workspaces: { default: { key: 'rk_live_default' } },
    });
    const { program, deps } = createHarness();
    vi.mocked(deps.createWorkspace).mockResolvedValueOnce({
      workspaceKey: 'rk_live_throwaway',
    } as never);

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'throwaway', '--no-switch']);

    expect(deps.saveWorkspaceKey).toHaveBeenCalledWith('throwaway', 'rk_live_throwaway');
    expect(persistWorkspaceSession).not.toHaveBeenCalled();
    expect(deps.error).not.toHaveBeenCalled();
    expect(JSON.parse(String(vi.mocked(deps.log).mock.calls[0][0]))).toEqual({
      name: 'throwaway',
      workspaceKey: 'rk_live_…away',
    });
  });

  it.each(['default', 'prev'])(
    'workspace create --no-switch rejects existing local workspace "%s" before provisioning remotely',
    async (existingName) => {
      vi.mocked(readWorkspaceStore).mockReturnValueOnce({
        active: 'default',
        previous: 'prev',
        workspaces: {
          default: { key: 'rk_live_default' },
          prev: { key: 'rk_live_prev' },
        },
      });
      const { program, deps } = createHarness();

      await expect(
        program.parseAsync(['node', 'agent-relay', 'workspace', 'create', existingName, '--no-switch'])
      ).rejects.toThrow('exit:1');

      expect(deps.createWorkspace).not.toHaveBeenCalled();
      expect(deps.saveWorkspaceKey).not.toHaveBeenCalled();
      expect(deps.error).toHaveBeenCalledWith(
        expect.stringContaining(`Workspace "${existingName}" already exists in the local store`)
      );
    }
  );

  it('workspace create rejects a blank name before provisioning a remote workspace', async () => {
    const { program, deps } = createHarness();

    await expect(program.parseAsync(['node', 'agent-relay', 'workspace', 'create', '   '])).rejects.toThrow(
      'exit:1'
    );

    expect(validateWorkspaceSessionName).toHaveBeenCalledWith('   ');
    expect(deps.error).toHaveBeenCalledWith('Workspace name is required.');
    expect(deps.createWorkspace).not.toHaveBeenCalled();
    expect(persistWorkspaceSession).not.toHaveBeenCalled();
  });

  it('workspace join persists the joined workspace as the current session', async () => {
    const { program } = createHarness();

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'join', 'shared', 'rk_live_shared']);

    expect(persistWorkspaceSession).toHaveBeenCalledWith({
      name: 'shared',
      workspaceKey: 'rk_live_shared',
    });
    expect(setWorkspaceKey).not.toHaveBeenCalled();
    expect(switchWorkspace).not.toHaveBeenCalled();
  });

  it('refuses a join before changing the pin when a project key still selects another workspace', async () => {
    const project = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-join-project-'));
    vi.stubEnv('RELAY_BASE_URL', undefined);
    vi.stubEnv('RELAY_WORKSPACE_KEY', undefined);
    vi.stubEnv('AGENT_RELAY_WORKSPACE_KEY', undefined);
    vi.stubEnv('RELAY_API_KEY', undefined);
    vi.stubEnv('RELAY_AGENT_TOKEN', undefined);
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://project.example\nRELAY_WORKSPACE_KEY=rk_live_old\n'
    );
    try {
      loadLocalEnv(project);
      expect(localEnvCredentials('RELAY_BASE_URL').RELAY_WORKSPACE_KEY).toBe('rk_live_old');
      const { program, deps } = createHarness();
      await expect(
        program.parseAsync(['node', 'agent-relay', 'workspace', 'join', 'new', 'rk_live_new'])
      ).rejects.toThrow('exit:1');
      expect(deps.error).toHaveBeenCalledWith(expect.stringContaining('RELAY_WORKSPACE_KEY'));
      expect(persistWorkspaceSession).not.toHaveBeenCalled();
    } finally {
      fs.writeFileSync(path.join(project, '.env'), '');
      loadLocalEnv(project);
      vi.unstubAllEnvs();
      fs.rmSync(project, { recursive: true, force: true });
    }
  });

  it('workspace join points at relay init for injection without echoing the key', async () => {
    vi.stubEnv('RELAY_BASE_URL', '');
    const { program, deps } = createHarness();

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'join', 'shared', 'rk_live_shared']);

    const output = vi.mocked(deps.log).mock.calls.flat().join('\n');
    expect(output).toContain('relay init --key <key> --name shared');
    expect(output).not.toContain('rk_live_shared');
    vi.unstubAllEnvs();
  });

  // Review on #2028: a key already bound to a self-hosted server is never
  // pointed at the hosted service, and a name zsh would expand is quoted.
  it('workspace join names the server the key is bound to', async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-join-home-'));
    vi.stubEnv('AGENT_RELAY_HOME', home);
    try {
      bindOrigin('rk_live_corp', 'https://relay.corp.test:8443');
      vi.stubEnv('RELAY_BASE_URL', '');
      const { program, deps } = createHarness();

      await program.parseAsync(['node', 'agent-relay', 'workspace', 'join', '=corp', 'rk_live_corp']);

      const output = vi.mocked(deps.log).mock.calls.flat().join('\n');
      expect(output).toContain("relay init --url https://relay.corp.test:8443 --key <key> --name '=corp'");
      expect(output).not.toContain('cast.agentrelay.com');
    } finally {
      vi.unstubAllEnvs();
      fs.rmSync(home, { recursive: true, force: true });
    }
  });

  it('workspace create defaults to armadillo and binds the new key there', async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-create-home-'));
    vi.stubEnv('AGENT_RELAY_HOME', home);
    vi.stubEnv('RELAY_BASE_URL', '');
    try {
      const { program, deps } = createHarness();
      vi.mocked(deps.createWorkspace).mockResolvedValueOnce({ workspaceKey: 'rk_live_fresh' } as never);

      await program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'fresh']);

      expect(deps.createWorkspace).toHaveBeenCalledWith('fresh', 'https://armadillo.agentrelay.com');
      expect(boundOrigin('rk_live_fresh')).toBe('https://armadillo.agentrelay.com');
    } finally {
      vi.unstubAllEnvs();
      fs.rmSync(home, { recursive: true, force: true });
    }
  });

  it.each(['', '   ', '${RELAY_BASE_URL}'])(
    'workspace create refuses an empty or unresolved --base-url %j before minting',
    async (baseUrl) => {
      const { program, deps } = createHarness();
      await expect(
        program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'fresh', '--base-url', baseUrl])
      ).rejects.toThrow('exit:1');
      expect(deps.createWorkspace).not.toHaveBeenCalled();
      expect(vi.mocked(deps.error).mock.calls.flat().join('\n')).toContain('--base-url needs a server URL');
    }
  );

  it('workspace create binds a new key to an explicit server even when a different project key names it', async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-create-home-'));
    const project = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-create-project-'));
    vi.stubEnv('AGENT_RELAY_HOME', home);
    fs.writeFileSync(
      path.join(project, '.env'),
      'RELAY_BASE_URL=https://chosen.example/\nRELAY_WORKSPACE_KEY=project-only-key\n'
    );
    loadLocalEnv(project);
    try {
      const { program, deps } = createHarness();
      vi.mocked(deps.createWorkspace).mockResolvedValueOnce({
        workspaceKey: 'rk_live_new_on_chosen',
      } as never);
      await program.parseAsync([
        'node',
        'agent-relay',
        'workspace',
        'create',
        'fresh',
        '--base-url',
        'https://chosen.example',
      ]);
      expect(boundOrigin('rk_live_new_on_chosen')).toBe('https://chosen.example');
    } finally {
      fs.rmSync(path.join(project, '.env'));
      loadLocalEnv(project);
      vi.unstubAllEnvs();
      fs.rmSync(home, { recursive: true, force: true });
      fs.rmSync(project, { recursive: true, force: true });
    }
  });

  it('workspace create accepts an explicit legacy hosted URL', async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-create-home-'));
    vi.stubEnv('AGENT_RELAY_HOME', home);
    try {
      const { program, deps } = createHarness();
      vi.mocked(deps.createWorkspace).mockResolvedValueOnce({ workspaceKey: 'rk_live_legacy_new' } as never);
      await program.parseAsync([
        'node',
        'agent-relay',
        'workspace',
        'create',
        'fresh',
        '--base-url',
        'https://cast.agentrelay.com',
      ]);
      expect(deps.createWorkspace).toHaveBeenCalledWith('fresh', 'https://cast.agentrelay.com');
      expect(vi.mocked(deps.error)).not.toHaveBeenCalled();
    } finally {
      vi.unstubAllEnvs();
      fs.rmSync(home, { recursive: true, force: true });
    }
  });

  it('keeps a newly created key in a private recovery file when persistence fails', async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay create home-'));
    vi.stubEnv('AGENT_RELAY_HOME', home);
    try {
      const { program, deps } = createHarness();
      vi.mocked(deps.createWorkspace).mockResolvedValueOnce({ workspaceKey: 'rk_live_recover_me' } as never);
      vi.mocked(persistWorkspaceSession).mockImplementationOnce(() => {
        throw new Error('store is unavailable for rk_live_recover_me');
      });
      await expect(
        program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'fresh'])
      ).rejects.toThrow('exit:1');
      const message = vi.mocked(deps.error).mock.calls.flat().join('\n');
      expect(message).not.toContain('rk_live_recover_me');
      expect(message).toContain('store is unavailable');
      const file = /saved to (.+\.json) \(owner-only permissions\)/.exec(message)?.[1];
      expect(file).toBeDefined();
      expect(JSON.parse(fs.readFileSync(file!, 'utf8'))).toMatchObject({
        workspaceKey: 'rk_live_recover_me',
      });
      if (process.platform !== 'win32') expect(fs.statSync(file!).mode & 0o777).toBe(0o600);
      fs.rmSync(file!);
    } finally {
      vi.unstubAllEnvs();
      fs.rmSync(home, { recursive: true, force: true });
    }
  });

  it('workspace join names armadillo for a key bound there, and nothing for an unbound one', async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-join-home-'));
    vi.stubEnv('AGENT_RELAY_HOME', home);
    vi.stubEnv('RELAY_BASE_URL', '');
    try {
      bindOrigin('rk_live_armadillo', 'https://armadillo.agentrelay.com');
      const { program, deps } = createHarness();

      await program.parseAsync(['node', 'agent-relay', 'workspace', 'join', 'one', 'rk_live_armadillo']);
      await program.parseAsync(['node', 'agent-relay', 'workspace', 'join', 'two', 'rk_live_before']);

      const output = vi.mocked(deps.log).mock.calls.flat().join('\n');
      expect(output).toContain('relay init --url https://armadillo.agentrelay.com --key <key> --name one');
      expect(output).toContain('relay init --key <key> --name two');
    } finally {
      vi.unstubAllEnvs();
      fs.rmSync(home, { recursive: true, force: true });
    }
  });

  it('workspace switch reports an enrolled fleet node dropped by the move', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValue({
      active: 'default',
      workspaces: { other: { key: 'rk_live_other' } },
    });
    vi.mocked(persistWorkspaceSession).mockReturnValueOnce({ clearedEnrolledNodeId: 'node_abc' });
    const { program, deps } = createHarness();

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'switch', 'other']);

    const output = vi.mocked(deps.log).mock.calls.flat().join('\n');
    expect(output).toContain('node_abc');
    expect(output).toContain('relay cloud enroll');
  });

  it('workspace create reports a dropped enrolled node inside its JSON output', async () => {
    vi.mocked(persistWorkspaceSession).mockReturnValueOnce({ clearedEnrolledNodeId: 'node_abc' });
    const { program, deps } = createHarness();
    vi.mocked(deps.createWorkspace).mockResolvedValueOnce({ workspaceKey: 'rk_live_fresh' } as never);

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'fresh']);

    // A new workspace key never matches the existing pin, so create is a
    // clearing path too — and its output must stay parseable JSON.
    const printed = JSON.parse(String(vi.mocked(deps.log).mock.calls[0][0]));
    expect(printed.clearedEnrolledNodeId).toBe('node_abc');
    expect(printed.warning).toContain('relay cloud enroll');
  });

  it('workspace create emits no warning key when nothing was dropped', async () => {
    const { program, deps } = createHarness();
    vi.mocked(deps.createWorkspace).mockResolvedValueOnce({ workspaceKey: 'rk_live_fresh' } as never);

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'create', 'fresh']);

    const printed = JSON.parse(String(vi.mocked(deps.log).mock.calls[0][0]));
    expect(printed).not.toHaveProperty('clearedEnrolledNodeId');
    expect(printed).not.toHaveProperty('warning');
  });

  it('workspace switch stays quiet when no enrolled node was dropped', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValue({
      active: 'default',
      workspaces: { other: { key: 'rk_live_other' } },
    });
    const { program, deps } = createHarness();

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'switch', 'other']);

    expect(vi.mocked(deps.log).mock.calls.flat().join('\n')).not.toContain('Cleared');
  });

  it('workspace key prints the stored key masked by default and raw with --reveal-secrets', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValue({
      active: 'default',
      workspaces: {
        default: { key: 'rk_live_default_key01' },
        shared: { key: 'rk_live_shared_key02' },
      },
    });
    const first = createHarness();
    await first.program.parseAsync(['node', 'agent-relay', 'workspace', 'key']);
    expect(first.deps.log).toHaveBeenCalledWith('rk_live_…ey01');

    const second = createHarness();
    await second.program.parseAsync([
      'node',
      'agent-relay',
      'workspace',
      'key',
      'shared',
      '--reveal-secrets',
    ]);
    expect(second.deps.log).toHaveBeenCalledWith('rk_live_shared_key02');
  });

  it('workspace switch pins the selected workspace to the current project', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValueOnce({
      active: 'default',
      workspaces: {
        default: { key: 'rk_live_default' },
        shared: { key: 'rk_live_shared' },
      },
    });
    const { program } = createHarness();

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'switch', 'shared']);

    expect(persistWorkspaceSession).toHaveBeenCalledWith({
      name: 'shared',
      workspaceKey: 'rk_live_shared',
    });
  });

  it('workspace restore switches back to the recorded previous workspace', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValueOnce({
      active: 'scratch',
      previous: 'default',
      workspaces: {
        default: { key: 'rk_live_default' },
        scratch: { key: 'rk_live_scratch' },
      },
    });
    const { program, deps } = createHarness();

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'restore']);

    expect(persistWorkspaceSession).toHaveBeenCalledWith({
      name: 'default',
      workspaceKey: 'rk_live_default',
    });
    expect(deps.log).toHaveBeenCalledWith('Switched to workspace "default" (was scratch).');
  });

  it('workspace restore reports when nothing was recorded', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValueOnce({ active: 'default', workspaces: {} });
    const { program, deps } = createHarness();

    await expect(program.parseAsync(['node', 'agent-relay', 'workspace', 'restore'])).rejects.toThrow(
      'exit:1'
    );

    expect(deps.error).toHaveBeenCalledWith('No previous workspace is recorded.');
  });

  it('workspace restore reports when the recorded workspace no longer exists', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValueOnce({
      active: 'scratch',
      previous: 'deleted',
      workspaces: { scratch: { key: 'rk_live_scratch' } },
    });
    const { program, deps } = createHarness();

    await expect(program.parseAsync(['node', 'agent-relay', 'workspace', 'restore'])).rejects.toThrow(
      'exit:1'
    );

    expect(deps.error).toHaveBeenCalledWith('The recorded previous workspace "deleted" no longer exists.');
  });

  it('workspace restore reports when the recorded workspace is already active', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValueOnce({
      active: 'default',
      previous: 'default',
      workspaces: { default: { key: 'rk_live_default' } },
    });
    const { program, deps } = createHarness();

    await expect(program.parseAsync(['node', 'agent-relay', 'workspace', 'restore'])).rejects.toThrow(
      'exit:1'
    );

    expect(deps.error).toHaveBeenCalledWith('The recorded previous workspace "default" is already active.');
  });

  it('workspace rebind pins the selected workspace to this project without changing global state', async () => {
    vi.mocked(readWorkspaceStore).mockReturnValueOnce({
      active: 'scratch',
      workspaces: { default: { key: 'rk_live_default' } },
    });
    const { program, deps } = createHarness();

    await program.parseAsync(['node', 'agent-relay', 'workspace', 'rebind', 'default']);

    expect(pinProjectWorkspaceSession).toHaveBeenCalledWith({ workspaceKey: 'rk_live_default' });
    expect(persistWorkspaceSession).not.toHaveBeenCalled();
    expect(deps.log).toHaveBeenCalledWith(`Rebound this project to workspace "default".`);
  });
});
