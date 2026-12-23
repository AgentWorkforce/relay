import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  desktopAppInstalled,
  findDesktopProbe,
  findSafeSystemctl,
  foreignCoreRunning,
  startDesktopCore,
} from './desktop-presence.js';
import { isUsableBinary } from './install-paths.js';
import type { CoreClient } from './relay-node.js';

let home: string;

beforeEach(() => {
  home = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-desktop-presence-'));
  vi.stubEnv('AGENT_RELAY_HOME', home);
});

afterEach(() => {
  vi.unstubAllEnvs();
  fs.rmSync(home, { recursive: true, force: true });
});

function clientOf(pid: number): CoreClient {
  return {
    call: vi.fn(async () => ({ daemon: { pid, version: '15.0.6', socket: '/core.sock' } })),
    close: vi.fn(),
  } as unknown as CoreClient;
}

describe('desktopAppInstalled', () => {
  // Only the temporary home counts, whatever this machine has installed.
  const inHome = (file: string) => file.startsWith(home) && fs.existsSync(file);

  it('finds an app in the home Applications folder on macOS', () => {
    fs.mkdirSync(path.join(home, 'Applications', 'Agent Relay.app'), { recursive: true });
    expect(desktopAppInstalled('darwin', home, {}, inHome)).toBe(true);
  });

  it('finds the headless service on Linux', () => {
    const unit = path.join(home, '.config', 'systemd', 'user');
    fs.mkdirSync(unit, { recursive: true });
    fs.writeFileSync(path.join(unit, 'agent-relay.service'), '');
    expect(desktopAppInstalled('linux', home, {}, inHome)).toBe(true);
  });

  it('finds a stopped per-user Linux install by its binaries, not a leftover folder', () => {
    const root = path.join(home, '.local', 'lib', 'agent-relay');
    fs.mkdirSync(path.join(root, 'current'), { recursive: true });
    fs.mkdirSync(path.join(root, '2026.10.66', 'tree', 'usr', 'bin'), { recursive: true });
    expect(desktopAppInstalled('linux', home, {}, inHome)).toBe(false);

    const app = path.join(root, '2026.10.66', 'tree', 'usr', 'bin', 'agent-relay-desktop');
    fs.writeFileSync(app, '');
    expect(desktopAppInstalled('linux', home, {}, inHome)).toBe(true);

    fs.rmSync(app);
    fs.writeFileSync(path.join(root, 'current', 'agent-relay-probe'), '');
    expect(desktopAppInstalled('linux', home, {}, inHome)).toBe(true);
  });

  it('honours the install prefix and config folder the Linux installer does', () => {
    const prefix = path.join(home, 'custom-prefix');
    fs.mkdirSync(path.join(prefix, 'current'), { recursive: true });
    fs.writeFileSync(path.join(prefix, 'current', 'agent-relay-probe'), '');
    expect(desktopAppInstalled('linux', home, { AGENT_RELAY_PREFIX: prefix }, inHome)).toBe(true);

    const config = path.join(home, 'custom-config');
    fs.mkdirSync(path.join(config, 'systemd', 'user'), { recursive: true });
    fs.writeFileSync(path.join(config, 'systemd', 'user', 'agent-relay.service'), '');
    expect(desktopAppInstalled('linux', home, { XDG_CONFIG_HOME: config }, inHome)).toBe(true);
  });

  it('finds the per-user install on Windows', () => {
    fs.mkdirSync(path.join(home, 'Programs', 'AgentRelay'), { recursive: true });
    expect(desktopAppInstalled('win32', home, { LOCALAPPDATA: home }, inHome)).toBe(true);
  });

  it('does not take the data directory a core creates for the app', () => {
    fs.mkdirSync(path.join(home, 'Library', 'Application Support', 'com.agentrelay.desktop'), {
      recursive: true,
    });
    expect(desktopAppInstalled('win32', home, {}, inHome)).toBe(false);
    expect(desktopAppInstalled('freebsd', home, {}, inHome)).toBe(false);
  });
});

describe('findDesktopProbe', () => {
  it('uses the captured home when the live HOME changes later', () => {
    const originalHome = os.homedir();
    const snapshot = { ...process.env };
    delete snapshot.HOME;
    const expected = path.join(originalHome, '.agentworkforce', 'desktop', 'bin', 'agent-relay-probe');
    vi.stubEnv('HOME', home);
    expect(findDesktopProbe('darwin', undefined, snapshot, (candidate) => candidate === expected)).toBe(
      expected
    );
  });

  it('finds Linux package, linked, and versioned helpers without PATH', () => {
    const prefix = path.join(home, '.local', 'lib', 'agent-relay');
    const version = path.join(prefix, 'versions', '2026.12.1');
    fs.mkdirSync(version, { recursive: true });
    for (const expected of [
      path.join(prefix, 'current', 'agent_relay', 'helpers', 'agent-relay-probe'),
      path.join(version, 'agent-relay-probe'),
      '/usr/lib/agent-relay/agent_relay/helpers/agent-relay-probe',
      path.join(home, '.local', 'bin', 'agent-relay-probe'),
    ]) {
      expect(findDesktopProbe('linux', home, {}, (candidate) => candidate === expected)).toBe(expected);
    }
  });

  it('finds the standalone macOS helper without searching PATH', () => {
    const prefix = path.join(home, '.local', 'lib', 'agent-relay');
    for (const expected of [
      path.join(prefix, 'current', 'agent_relay', 'helpers', 'agent-relay-probe'),
      path.join(home, '.local', 'bin', 'agent-relay-probe'),
      '/Applications/Agent Relay.app/Contents/Helpers/agent-relay-probe',
    ]) {
      // Only the expected test candidate is usable; a real /Applications app cannot win.
      expect(findDesktopProbe('darwin', home, {}, (candidate) => candidate === expected)).toBe(expected);
    }
  });

  it('finds a versioned Windows app helper and mixed-case settings', () => {
    const root = path.join(home, 'Programs', 'AgentRelay');
    const tree = path.join(root, '2026.12.1', 'AgentRelay-Windows-x64');
    fs.mkdirSync(tree, { recursive: true });
    const expected = path.join(tree, 'bin', 'agent-relay-probe.exe');
    expect(
      findDesktopProbe('win32', home, { LocalAppData: home }, (candidate) => candidate === expected)
    ).toBe(expected);
    expect(
      findDesktopProbe(
        'win32',
        home,
        { Agent_Relay_Probe: 'C:\\Tools\\agent-relay-probe.exe' },
        (candidate) => candidate === 'C:\\Tools\\agent-relay-probe.exe'
      )
    ).toBe('C:\\Tools\\agent-relay-probe.exe');
    const linked = path.join(home, '.local', 'bin', 'agent-relay-probe.exe');
    expect(findDesktopProbe('win32', home, {}, (candidate) => candidate === linked)).toBe(linked);
    expect(() => findDesktopProbe('win32', home, { LocalAppData: 'relative-folder' })).toThrow(
      'LOCALAPPDATA'
    );
  });

  it.skipIf(process.platform === 'win32')(
    'rejects known helper links into package and npx cache folders',
    () => {
      const packageDir = path.join(home, 'project', 'node_modules', '.bin');
      const cacheDir = path.join(home, '.npm', '_npx', 'example');
      const linkedDir = path.join(home, '.local', 'bin');
      fs.mkdirSync(packageDir, { recursive: true });
      fs.mkdirSync(cacheDir, { recursive: true });
      fs.mkdirSync(linkedDir, { recursive: true });
      const packageHelper = path.join(packageDir, 'agent-relay-probe');
      const cacheHelper = path.join(cacheDir, 'agent-relay-probe');
      const linkedHelper = path.join(linkedDir, 'agent-relay-probe');
      fs.writeFileSync(packageHelper, '#!/bin/sh\nexit 0\n', { mode: 0o700 });
      fs.writeFileSync(cacheHelper, '#!/bin/sh\nexit 0\n', { mode: 0o700 });
      for (const target of [packageHelper, cacheHelper]) {
        fs.symlinkSync(target, linkedHelper);
        expect(
          findDesktopProbe(
            process.platform,
            home,
            {},
            (candidate) => candidate === linkedHelper && isUsableBinary(candidate)
          )
        ).toBeNull();
        fs.unlinkSync(linkedHelper);
      }
    }
  );
  it('finds the installed macOS helper', () => {
    const installed = path.join(home, '.agentworkforce', 'desktop', 'bin', 'agent-relay-probe');
    expect(findDesktopProbe('darwin', home, {}, (candidate) => candidate === installed)).toBe(installed);
  });
  it('uses the macOS app bundle helper in both Applications folders', () => {
    const system = '/Applications/Agent Relay.app/Contents/Helpers/Agent Relay Helper';
    const user = path.join(
      home,
      'Applications',
      'Agent Relay.app',
      'Contents',
      'Helpers',
      'Agent Relay Helper'
    );
    expect(findDesktopProbe('darwin', home, {}, (candidate) => candidate === system)).toBe(system);
    expect(findDesktopProbe('darwin', home, {}, (candidate) => candidate === user)).toBe(user);
  });
  it('refuses an explicit helper that is relative or unusable', () => {
    expect(() => findDesktopProbe('darwin', home, { AGENT_RELAY_PROBE: './probe' })).toThrow(
      'AGENT_RELAY_PROBE'
    );
    expect(() => findDesktopProbe('darwin', home, { AGENT_RELAY_PROBE: '/missing/probe' })).toThrow(
      'AGENT_RELAY_PROBE'
    );
  });
  it('ignores PATH entries and the Windows current directory', () => {
    const good = path.join(home, 'bin', 'agent-relay-probe');
    expect(
      findDesktopProbe(
        'linux',
        home,
        { PATH: `.:${path.join(home, 'bin')}` },
        (candidate) => candidate === './agent-relay-probe' || candidate === good
      )
    ).toBeNull();
    expect(
      findDesktopProbe(
        'win32',
        home,
        { PATH: '.;C:\\Tools' },
        (candidate) => candidate === 'agent-relay-probe.exe'
      )
    ).toBeNull();
  });
  it('ignores a Windows Path key regardless of casing', () => {
    expect(
      findDesktopProbe(
        'win32',
        home,
        { Path: 'C:\\Tools' },
        (candidate) => candidate === 'C:\\Tools\\agent-relay-probe.exe'
      )
    ).toBeNull();
  });
  it('requires an explicit override for an arbitrary PATH helper', () => {
    expect(
      findDesktopProbe(
        'linux',
        home,
        { PATH: '/path' },
        (candidate) => candidate === '/path/agent-relay-probe'
      )
    ).toBeNull();
  });
});

describe('foreignCoreRunning', () => {
  it('is false with no core, and for the core init recorded', async () => {
    expect(await foreignCoreRunning(async () => undefined)).toBe(false);
    fs.mkdirSync(path.join(home, 'local'));
    fs.writeFileSync(
      path.join(home, 'local', 'core.json'),
      JSON.stringify({ pid: 42, socket: '/core.sock', binary: '/core', version: '15.0.6' })
    );
    expect(await foreignCoreRunning(async () => clientOf(42))).toBe(false);
  });

  it('is true for another pid and for a core that cannot be read', async () => {
    expect(await foreignCoreRunning(async () => clientOf(7))).toBe(true);
    expect(
      await foreignCoreRunning(async () => {
        throw new Error('unreadable');
      })
    ).toBe(true);
  });
});

describe('startDesktopCore', () => {
  /** Records every command instead of running it: nothing here reaches the real app or systemd. */
  function effects(statuses: Record<string, number | null> = {}, files: string[] = []) {
    const ran: string[] = [];
    const launched: string[] = [];
    return {
      ran,
      launched,
      effects: {
        run: (command: string, args: string[]) => {
          const line = [command, ...args].join(' ');
          ran.push(line);
          return line in statuses ? statuses[line] : 0;
        },
        launch: (command: string, args: string[]) => {
          launched.push([command, ...args].join(' '));
        },
        executable: (file: string) => files.includes(file),
        systemctl: () => 'systemctl',
      },
    };
  }
  const IS_ENABLED = 'systemctl --user is-enabled --quiet agent-relay.service';

  it('runs only an installed systemctl outside package folders and symlink targets', () => {
    const project = path.join(home, 'project');
    const packageBin = path.join(project, 'node_modules', '.bin');
    const aliasBin = path.join(home, 'alias-bin');
    const safeBin = path.join(home, 'safe-bin');
    for (const dir of [packageBin, aliasBin, safeBin]) fs.mkdirSync(dir, { recursive: true });
    const planted = path.join(packageBin, 'systemctl');
    const safe = path.join(safeBin, 'systemctl');
    fs.writeFileSync(planted, '#!/bin/sh\nexit 0\n', { mode: 0o700 });
    fs.writeFileSync(safe, '#!/bin/sh\nexit 0\n', { mode: 0o700 });
    fs.symlinkSync(planted, path.join(aliasBin, 'systemctl'));
    const env = { PATH: [packageBin, aliasBin].join(path.delimiter) };
    expect(findSafeSystemctl(env, project)).toBeUndefined();
    env.PATH += `${path.delimiter}${safeBin}`;
    expect(findSafeSystemctl(env, project)).toBe(fs.realpathSync(safe));
    expect(findSafeSystemctl({ PATH: safeBin }, '/')).toBeUndefined();
    const fake = effects({
      [`${fs.realpathSync(safe)} --user is-enabled --quiet agent-relay.service`]: 0,
      [`${fs.realpathSync(safe)} --user start agent-relay.service`]: 0,
    });
    const guarded = {
      ...fake.effects,
      systemctl: (settings: NodeJS.ProcessEnv) => findSafeSystemctl(settings, project),
    };
    expect(startDesktopCore('linux', home, env, guarded)).toBe('systemctl --user start agent-relay.service');
    expect(fake.ran).toEqual([
      `${fs.realpathSync(safe)} --user is-enabled --quiet agent-relay.service`,
      `${fs.realpathSync(safe)} --user start agent-relay.service`,
    ]);
  });

  it('opens the macOS app in the background, hidden', () => {
    const fake = effects();
    expect(startDesktopCore('darwin', home, {}, fake.effects)).toBe('open -g -j -b com.agentrelay.desktop');
    expect(fake.ran).toEqual(['/usr/bin/open -g -j -b com.agentrelay.desktop']);
  });

  it('throws when macOS cannot open the app, as after an uninstall', () => {
    const fake = effects({ '/usr/bin/open -g -j -b com.agentrelay.desktop': 1 });
    expect(() => startDesktopCore('darwin', home, {}, fake.effects)).toThrow('exited with 1');
  });

  it('starts the enabled Linux user unit', () => {
    const fake = effects();
    expect(startDesktopCore('linux', home, {}, fake.effects)).toBe(
      'systemctl --user start agent-relay.service'
    );
    expect(fake.ran).toEqual([IS_ENABLED, 'systemctl --user start agent-relay.service']);
    expect(fake.launched).toEqual([]);
  });

  it('runs the Linux launcher in the tray when the unit is not enabled and there is a display', () => {
    const launcher = '/usr/bin/agent-relay-desktop';
    const tray = effects({ [IS_ENABLED]: 1 }, [launcher]);
    expect(startDesktopCore('linux', home, { DISPLAY: ':0' }, tray.effects)).toBe(`${launcher} --background`);
    expect(tray.launched).toEqual([`${launcher} --background`]);
    expect(tray.ran).not.toContain('systemctl --user start agent-relay.service');

    const wayland = effects({ [IS_ENABLED]: null }, [launcher]);
    expect(startDesktopCore('linux', home, { WAYLAND_DISPLAY: 'wayland-0' }, wayland.effects)).toBe(
      `${launcher} --background`
    );
  });

  it('never starts the Linux launcher headless: no enabled unit and no display throws, launching nothing', () => {
    const launcher = '/usr/bin/agent-relay-desktop';
    const ssh = effects({ [IS_ENABLED]: 1 }, [launcher]);
    expect(() => startDesktopCore('linux', home, {}, ssh.effects)).toThrow(
      "the desktop app's core needs agent-relay.service enabled, or a desktop session (DISPLAY or WAYLAND_DISPLAY)"
    );
    expect(ssh.launched).toEqual([]);
    expect(ssh.ran).toEqual([IS_ENABLED]);
  });

  it('prefers the newest per-user Linux tree when there is no package launcher', () => {
    const root = path.join(home, '.local', 'lib', 'agent-relay');
    const tree = (version: string) => path.join(root, version, 'tree', 'usr', 'bin', 'agent-relay-desktop');
    for (const version of ['2026.9.70', '2026.10.66']) {
      fs.mkdirSync(path.dirname(tree(version)), { recursive: true });
      fs.writeFileSync(tree(version), '');
    }
    const fake = effects({ [IS_ENABLED]: 1 }, [tree('2026.9.70'), tree('2026.10.66')]);
    expect(startDesktopCore('linux', home, { DISPLAY: ':0' }, fake.effects)).toBe(
      `${tree('2026.10.66')} --background`
    );
  });

  it('throws on Linux when neither the unit nor a launcher is there', () => {
    const fake = effects({ [IS_ENABLED]: 1 });
    expect(() => startDesktopCore('linux', home, { DISPLAY: ':0' }, fake.effects)).toThrow(
      'no runnable agent-relay-desktop was found'
    );
    expect(fake.launched).toEqual([]);
  });

  it('has no start on Windows, and runs nothing', () => {
    const fake = effects();
    expect(startDesktopCore('win32', home, {}, fake.effects)).toBeUndefined();
    expect(fake.ran).toEqual([]);
  });
});
