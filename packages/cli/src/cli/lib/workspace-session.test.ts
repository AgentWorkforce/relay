import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { promoteWorkspaceKeyEnvAlias } from './workspace-env.js';
import {
  persistWorkspaceSession,
  pinProjectWorkspaceSession,
  resolveWorkspaceSessionKey,
  saveWorkspaceKey,
} from './workspace-session.js';
import {
  readProjectWorkspaceKey,
  readProjectWorkspaceSession,
  writeProjectWorkspaceKey,
} from './project-workspace-key.js';
import {
  readWorkspaceStore,
  setWorkspaceKey,
  switchWorkspace,
  workspaceStorePath,
  writeWorkspaceStore,
} from './workspace-store.js';

const tempRoots: string[] = [];

function tempRoot(): string {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-workspace-session-'));
  tempRoots.push(root);
  return root;
}

function isolatedEnv(root: string): NodeJS.ProcessEnv {
  const env = { ...process.env, AGENT_RELAY_HOME: path.join(root, 'home') };
  delete env.RELAY_WORKSPACE_KEY;
  delete env.AGENT_RELAY_WORKSPACE_KEY;
  delete env.RELAY_API_KEY;
  return env;
}

afterEach(() => {
  for (const root of tempRoots.splice(0)) {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

describe('workspace session persistence', () => {
  it('normalizes the first non-blank workspace-key environment alias', () => {
    const env = {
      RELAY_WORKSPACE_KEY: '   ',
      AGENT_RELAY_WORKSPACE_KEY: ' rk_live_alias ',
      RELAY_API_KEY: 'rk_live_legacy',
    };

    expect(promoteWorkspaceKeyEnvAlias(env)).toBe('rk_live_alias');
    expect(env.RELAY_WORKSPACE_KEY).toBe('rk_live_alias');
  });

  it('skips an unresolved workspace-key template before promoting a valid alias', () => {
    const env = {
      RELAY_WORKSPACE_KEY: '${RELAY_WORKSPACE_KEY}',
      AGENT_RELAY_WORKSPACE_KEY: ' rk_live_alias ',
    };
    expect(promoteWorkspaceKeyEnvAlias(env)).toBe('rk_live_alias');
    expect(env.RELAY_WORKSPACE_KEY).toBe('rk_live_alias');
  });

  it('preserves the canonical workspace-key environment precedence', () => {
    const env = {
      RELAY_WORKSPACE_KEY: ' rk_live_canonical ',
      AGENT_RELAY_WORKSPACE_KEY: 'rk_live_alias',
      RELAY_API_KEY: 'rk_live_legacy',
    };

    expect(promoteWorkspaceKeyEnvAlias(env)).toBe('rk_live_canonical');
    expect(env.RELAY_WORKSPACE_KEY).toBe(' rk_live_canonical ');
  });

  it('pins a named workspace to the project and makes it globally active', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);

    persistWorkspaceSession({
      workspaceKey: 'rk_live_session_two',
      name: 'session-two',
      projectDataDir,
      env,
    });

    expect(readProjectWorkspaceKey(projectDataDir)).toBe('rk_live_session_two');
    expect(readWorkspaceStore(env)).toEqual({
      active: 'session-two',
      workspaces: {
        'session-two': { key: 'rk_live_session_two' },
      },
    });
  });

  it('outside a project (the relay home) switches a named workspace machine-wide and pins nothing', () => {
    const root = tempRoot();
    const env = isolatedEnv(root);
    const relayHome = env.AGENT_RELAY_HOME!;

    const result = persistWorkspaceSession({
      workspaceKey: 'rk_live_home',
      name: 'home-ws',
      projectDataDir: relayHome,
      env,
    });

    expect(result).toEqual({ projectPinSkipped: true });
    expect(fs.existsSync(path.join(relayHome, 'workspace-key.json'))).toBe(false);
    expect(readWorkspaceStore(env).active).toBe('home-ws');
    // A bare key only ever pins a project, so there it is refused.
    expect(() =>
      persistWorkspaceSession({ workspaceKey: 'rk_live_bare', projectDataDir: relayHome, env })
    ).toThrow(/inside a project folder/);
    expect(() =>
      pinProjectWorkspaceSession({ workspaceKey: 'rk_live_bare', projectDataDir: relayHome, env })
    ).toThrow(/Relay home/);
    expect(fs.existsSync(path.join(relayHome, 'workspace-key.json'))).toBe(false);
  });

  it('ignores a pin an older version left in the relay home, so a switch from ~ takes effect', () => {
    const root = tempRoot();
    const env = isolatedEnv(root);
    const relayHome = env.AGENT_RELAY_HOME!;
    fs.mkdirSync(relayHome, { recursive: true });
    fs.writeFileSync(
      path.join(relayHome, 'workspace-key.json'),
      JSON.stringify({ workspaceKey: 'rk_live_stale' })
    );

    persistWorkspaceSession({ workspaceKey: 'rk_live_new', name: 'new-ws', projectDataDir: relayHome, env });

    expect(resolveWorkspaceSessionKey({ projectDataDir: relayHome, env })).toBe('rk_live_new');
  });

  it('records the previous global workspace when a named session changes it', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);
    setWorkspaceKey('default', 'rk_live_default', env);

    persistWorkspaceSession({
      workspaceKey: 'rk_live_session_two',
      name: 'session-two',
      projectDataDir,
      env,
    });

    expect(readWorkspaceStore(env)).toMatchObject({ active: 'session-two', previous: 'default' });
  });

  describe("activate: 'if-none'", () => {
    it('makes the workspace active on a machine with none', () => {
      const root = tempRoot();
      const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
      const env = isolatedEnv(root);

      const result = persistWorkspaceSession({
        workspaceKey: 'rk_live_local',
        name: 'local',
        activate: 'if-none',
        projectDataDir,
        env,
      });

      expect(result).toEqual({});
      expect(readWorkspaceStore(env)).toEqual({
        active: 'local',
        workspaces: { local: { key: 'rk_live_local' } },
      });
    });

    it('saves and pins the workspace but keeps a different active workspace', () => {
      const root = tempRoot();
      const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
      const env = isolatedEnv(root);
      setWorkspaceKey('ghsub-live', 'rk_live_hosted', env);

      const result = persistWorkspaceSession({
        workspaceKey: 'rk_live_local',
        name: 'local',
        activate: 'if-none',
        projectDataDir,
        env,
      });

      expect(result).toEqual({ keptActiveWorkspace: 'ghsub-live' });
      expect(readWorkspaceStore(env)).toEqual({
        active: 'ghsub-live',
        workspaces: { 'ghsub-live': { key: 'rk_live_hosted' }, local: { key: 'rk_live_local' } },
      });
      expect(readProjectWorkspaceKey(projectDataDir)).toBe('rk_live_local');
      expect(resolveWorkspaceSessionKey({ projectDataDir, env })).toBe('rk_live_local');
    });

    it.each(['project', 'home'])(
      'keeps a workspace activated while the %s save waited for the lock',
      (location) => {
        const root = tempRoot();
        const env = isolatedEnv(root);
        const projectDataDir =
          location === 'home'
            ? env.AGENT_RELAY_HOME!
            : path.join(root, 'project', '.agentworkforce', 'relay');
        const file = workspaceStorePath(env);
        const lock = `${file}.lock`;
        fs.mkdirSync(lock, { recursive: true, mode: 0o700 });
        const wait = vi.spyOn(Atomics, 'wait').mockImplementationOnce(() => {
          fs.writeFileSync(
            file,
            JSON.stringify({ active: 'team', workspaces: { team: { key: 'rk_live_team' } } })
          );
          fs.rmdirSync(lock);
          return 'ok';
        });
        try {
          const result = persistWorkspaceSession({
            workspaceKey: 'rk_live_local',
            name: 'local',
            activate: 'if-none',
            projectDataDir,
            env,
          });
          expect(wait).toHaveBeenCalledOnce();
          expect(result.keptActiveWorkspace).toBe('team');
          expect(readWorkspaceStore(env)).toEqual({
            active: 'team',
            workspaces: { team: { key: 'rk_live_team' }, local: { key: 'rk_live_local' } },
          });
        } finally {
          wait.mockRestore();
        }
      }
    );

    it('re-selects the workspace that is already active', () => {
      const root = tempRoot();
      const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
      const env = isolatedEnv(root);
      setWorkspaceKey('local', 'rk_live_old', env);
      setWorkspaceKey('other', 'rk_live_other', env);

      const result = persistWorkspaceSession({
        workspaceKey: 'rk_live_local',
        name: 'local',
        activate: 'if-none',
        projectDataDir,
        env,
      });

      expect(result).toEqual({});
      expect(readWorkspaceStore(env)).toMatchObject({
        active: 'local',
        workspaces: { local: { key: 'rk_live_local' } },
      });
    });

    it('takes over an active name that has no saved workspace', () => {
      const root = tempRoot();
      const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
      const env = isolatedEnv(root);
      writeWorkspaceStore({ active: 'gone', workspaces: {} }, env);

      const result = persistWorkspaceSession({
        workspaceKey: 'rk_live_local',
        name: 'local',
        activate: 'if-none',
        projectDataDir,
        env,
      });

      expect(result).toEqual({});
      expect(readWorkspaceStore(env).active).toBe('local');
    });
  });

  it('pins an explicitly supplied key without changing the named global workspace', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);
    setWorkspaceKey('default', 'rk_live_default', env);

    persistWorkspaceSession({
      workspaceKey: 'rk_live_shared',
      projectDataDir,
      env,
    });

    expect(readProjectWorkspaceKey(projectDataDir)).toBe('rk_live_shared');
    expect(readWorkspaceStore(env).active).toBe('default');
  });

  it('saveWorkspaceKey stores a named key without switching active workspace or writing a project pin', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);
    setWorkspaceKey('default', 'rk_live_default', env);
    persistWorkspaceSession({ workspaceKey: 'rk_live_pinned', projectDataDir, env });

    saveWorkspaceKey('throwaway', 'rk_live_throwaway', { projectDataDir, env });

    expect(readWorkspaceStore(env)).toEqual({
      active: 'default',
      workspaces: {
        default: { key: 'rk_live_default' },
        throwaway: { key: 'rk_live_throwaway' },
      },
    });
    expect(readProjectWorkspaceKey(projectDataDir)).toBe('rk_live_pinned');
  });

  it('saveWorkspaceKey does not activate a workspace when no active workspace exists', () => {
    const root = tempRoot();
    const env = isolatedEnv(root);

    saveWorkspaceKey('throwaway', 'rk_live_throwaway', { env });

    expect(readWorkspaceStore(env)).toEqual({
      workspaces: {
        throwaway: { key: 'rk_live_throwaway' },
      },
    });
  });

  it('rechecks a no-switch alias after a concurrent join releases the store lock', () => {
    const env = isolatedEnv(tempRoot());
    setWorkspaceKey('original', 'rk_live_original', env);
    const file = workspaceStorePath(env);
    const lock = `${file}.lock`;
    fs.mkdirSync(lock, { mode: 0o700 });
    // Finish the other writer precisely when the save contends, without
    // relying on child-process timing or sleeping in the test.
    const joined = {
      active: 'team',
      previous: 'original',
      workspaces: { original: { key: 'rk_live_original' }, team: { key: 'rk_live_joined' } },
    };
    const wait = vi.spyOn(Atomics, 'wait').mockImplementationOnce(() => {
      fs.writeFileSync(file, JSON.stringify(joined));
      fs.rmdirSync(lock);
      return 'ok';
    });
    try {
      expect(() => saveWorkspaceKey('team', 'rk_live_new', { env })).toThrow(/already exists/);
      expect(wait).toHaveBeenCalledOnce();
      expect(readWorkspaceStore(env)).toEqual(joined);
      expect(fs.existsSync(lock)).toBe(false);
    } finally {
      wait.mockRestore();
    }
  });

  it('saveWorkspaceKey refuses to overwrite an existing active or previous workspace entry', () => {
    const root = tempRoot();
    const env = isolatedEnv(root);
    setWorkspaceKey('prev', 'rk_live_prev', env);
    setWorkspaceKey('default', 'rk_live_default', env);
    switchWorkspace('default', env);

    expect(() => saveWorkspaceKey('default', 'rk_live_new', { env })).toThrow(
      'Workspace "default" already exists in the local store'
    );
    expect(() => saveWorkspaceKey('prev', 'rk_live_new', { env })).toThrow(
      'Workspace "prev" already exists in the local store'
    );
    expect(readWorkspaceStore(env)).toMatchObject({
      active: 'default',
      workspaces: {
        prev: { key: 'rk_live_prev' },
        default: { key: 'rk_live_default' },
      },
    });
  });

  it("records a credential issuer's canonical workspace id in the project pin", () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);

    persistWorkspaceSession({
      workspaceKey: 'rk_live_redeemed',
      workspaceId: 'rw_redeemed',
      projectDataDir,
      env,
    });

    expect(readProjectWorkspaceSession(projectDataDir)).toEqual({
      workspaceKey: 'rk_live_redeemed',
      workspaceId: 'rw_redeemed',
    });
  });

  it('rejects a whitespace-only workspace name before persisting the project session', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);

    expect(() =>
      persistWorkspaceSession({
        workspaceKey: 'rk_live_shared',
        name: '   ',
        projectDataDir,
        env,
      })
    ).toThrow('Workspace name is required.');

    expect(readProjectWorkspaceKey(projectDataDir)).toBeUndefined();
    expect(readWorkspaceStore(env).workspaces).toEqual({});
  });

  it('preserves the enrolled Fleet node id when re-selecting the same workspace', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);
    writeProjectWorkspaceKey(projectDataDir, 'rk_live_enrolled', {
      enrolledNodeId: 'node_abc',
      workspaceId: 'rw_agent37',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
    });

    const result = persistWorkspaceSession({
      workspaceKey: 'rk_live_enrolled',
      name: 'enrolled',
      projectDataDir,
      env,
    });

    // Dropping the node id here is what manufactures the pin that makes
    // `node up` silently ignore the fleet enrollment store.
    expect(readProjectWorkspaceSession(projectDataDir)).toEqual({
      workspaceKey: 'rk_live_enrolled',
      enrolledNodeId: 'node_abc',
      workspaceId: 'rw_agent37',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
    });
    expect(result.clearedEnrolledNodeId).toBeUndefined();
  });

  it('persists a validated Relaycast route for later workspace selection', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);

    persistWorkspaceSession({
      workspaceKey: 'rk_live_agent37',
      workspaceId: 'rw_agent37',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      projectDataDir,
      env,
    });

    expect(readProjectWorkspaceSession(projectDataDir)).toEqual({
      workspaceKey: 'rk_live_agent37',
      workspaceId: 'rw_agent37',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
    });
  });

  it('uses the injected default credential home when AGENT_RELAY_HOME is omitted', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const defaultHome = path.join(root, 'default-home');
    const ambientHome = path.join(root, 'ambient-home');
    const originalHome = process.env.AGENT_RELAY_HOME;
    process.env.AGENT_RELAY_HOME = ambientHome;
    const homeSpy = vi.spyOn(os, 'homedir').mockReturnValue(defaultHome);
    const env = { ...process.env };
    delete env.AGENT_RELAY_HOME;

    try {
      persistWorkspaceSession({
        workspaceKey: 'rk_live_default_home',
        workspaceId: 'rw_default_home',
        relaycastRoute: 'agent37-isolated',
        relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
        relaycastApiKey: 'rk_live_default_home_route',
        projectDataDir,
        env,
      });

      expect(readProjectWorkspaceSession(projectDataDir, undefined, env)).toMatchObject({
        relaycastApiKey: 'rk_live_default_home_route',
      });
      expect(
        readProjectWorkspaceSession(projectDataDir, undefined, { AGENT_RELAY_HOME: ambientHome })
      ).toMatchObject({
        workspaceKey: 'rk_live_default_home',
      });
      expect(
        readProjectWorkspaceSession(projectDataDir, undefined, { AGENT_RELAY_HOME: ambientHome })
          ?.relaycastApiKey
      ).toBeUndefined();
      expect(process.env.AGENT_RELAY_HOME).toBe(ambientHome);
    } finally {
      homeSpy.mockRestore();
      if (originalHome === undefined) delete process.env.AGENT_RELAY_HOME;
      else process.env.AGENT_RELAY_HOME = originalHome;
    }
  });

  it('replaces a stale route credential when re-persisting an explicit route', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);
    writeProjectWorkspaceKey(projectDataDir, 'rk_live_redeemed', {
      workspaceId: 'rw_redeemed',
      relaycastRoute: 'canonical',
      relaycastBaseUrl: 'https://cast.agentrelay.com',
      relaycastApiKey: 'rk_live_stale_canonical',
      env,
    });

    persistWorkspaceSession({
      workspaceKey: 'rk_live_redeemed',
      workspaceId: 'rw_redeemed',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_redeemed',
      projectDataDir,
      env,
    });

    expect(readProjectWorkspaceSession(projectDataDir, undefined, env)).toMatchObject({
      workspaceKey: 'rk_live_redeemed',
      workspaceId: 'rw_redeemed',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
      relaycastApiKey: 'rk_live_redeemed',
      relaycastApiKeyRef: expect.any(String),
    });
  });

  it('clears the enrolled Fleet node id when moving to a different workspace', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);
    writeProjectWorkspaceKey(projectDataDir, 'rk_live_enrolled', { enrolledNodeId: 'node_abc' });

    const result = persistWorkspaceSession({
      workspaceKey: 'rk_live_other',
      name: 'other',
      projectDataDir,
      env,
    });

    // Carrying the id across would run the broker in the old workspace while
    // every other command in this project reads the new key — the split this
    // change exists to remove.
    expect(readProjectWorkspaceSession(projectDataDir)).toEqual({ workspaceKey: 'rk_live_other' });
    expect(result.clearedEnrolledNodeId).toBe('node_abc');
  });

  it('does not invent an enrolled node id for a project that never had one', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);

    persistWorkspaceSession({ workspaceKey: 'rk_live_fresh', projectDataDir, env });

    expect(readProjectWorkspaceSession(projectDataDir)).toEqual({ workspaceKey: 'rk_live_fresh' });
  });

  it('resumes the project workspace ahead of the machine-global active workspace', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);
    setWorkspaceKey('default', 'rk_live_default', env);
    persistWorkspaceSession({
      workspaceKey: 'rk_live_project',
      projectDataDir,
      env,
    });

    expect(resolveWorkspaceSessionKey({ projectDataDir, env })).toBe('rk_live_project');
  });

  it('rebinds the project without changing the machine-global active workspace and clears the old enrollment', () => {
    const root = tempRoot();
    const projectDataDir = path.join(root, 'project', '.agentworkforce', 'relay');
    const env = isolatedEnv(root);
    setWorkspaceKey('default', 'rk_live_default', env);
    setWorkspaceKey('scratch', 'rk_live_scratch', env);
    switchWorkspace('scratch', env);
    writeProjectWorkspaceKey(projectDataDir, 'rk_live_old', {
      enrolledNodeId: 'node_old',
      workspaceId: 'rw_old',
      relaycastRoute: 'agent37-isolated',
      relaycastBaseUrl: 'https://agent37-cast.agentrelay.com',
    });

    pinProjectWorkspaceSession({ workspaceKey: 'rk_live_default', projectDataDir, env });

    expect(readProjectWorkspaceKey(projectDataDir)).toBe('rk_live_default');
    expect(readWorkspaceStore(env).active).toBe('scratch');
    expect(resolveWorkspaceSessionKey({ projectDataDir, env })).toBe('rk_live_default');
    expect(readProjectWorkspaceSession(projectDataDir)).toEqual({ workspaceKey: 'rk_live_default' });
  });
});
