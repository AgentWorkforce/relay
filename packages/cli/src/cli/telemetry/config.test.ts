import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  disableTelemetry,
  enableTelemetry,
  getDistinctId,
  getPrefsPath,
  isDisabledByEnv,
  isTelemetryEnabled,
  loadPrefs,
  markNotified,
  savePrefs,
  syncAuthGeneration,
  wasNotified,
} from './config.js';

describe('telemetry preferences', () => {
  let dataDir: string;

  beforeEach(() => {
    dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-telemetry-prefs-'));
    vi.stubEnv('AGENT_RELAY_DATA_DIR', dataDir);
    vi.stubEnv('AGENT_RELAY_TELEMETRY_DISABLED', '');
    vi.stubEnv('DO_NOT_TRACK', '');
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllEnvs();
    fs.rmSync(dataDir, { recursive: true, force: true });
  });

  it('creates default enabled preferences with a stable distinct id', () => {
    const prefs = loadPrefs();

    expect(prefs.enabled).toBe(true);
    expect(prefs.notifiedAt).toBeUndefined();
    expect(prefs.authGeneration).toMatch(/^[a-f0-9-]{36}$/);
    expect(getDistinctId()).toBe(prefs.authGeneration);
  });

  it('reads legacy anonymous ids without rewriting consent', () => {
    fs.mkdirSync(path.dirname(getPrefsPath()), { recursive: true });
    fs.writeFileSync(
      getPrefsPath(),
      JSON.stringify({
        enabled: false,
        notifiedAt: '2026-06-03T00:00:00.000Z',
        anonymousId: 'legacy-id',
      }),
      'utf-8'
    );

    expect(loadPrefs()).toEqual({
      enabled: false,
      notifiedAt: '2026-06-03T00:00:00.000Z',
      distinctId: 'legacy-id',
      authGeneration: expect.any(String),
    });
    expect(JSON.parse(fs.readFileSync(getPrefsPath(), 'utf-8'))).toEqual({
      enabled: false,
      notifiedAt: '2026-06-03T00:00:00.000Z',
      anonymousId: 'legacy-id',
    });
  });

  it.each(['account switch', 'first-run notice'])(
    'keeps a concurrent opt-out during a delayed %s write',
    (update) => {
      enableTelemetry();
      syncAuthGeneration('usr_A');
      const rename = fs.renameSync;
      const race = vi.spyOn(fs, 'renameSync').mockImplementationOnce((from, to) => {
        // Another process commits an opt-out after we read the previous state.
        fs.writeFileSync(getPrefsPath(), '{"enabled":false}');
        rename(from, to);
      });
      if (update === 'account switch') syncAuthGeneration('usr_B');
      else markNotified();
      expect(race).toHaveBeenCalledOnce();
      expect(isTelemetryEnabled()).toBe(false);
      expect(loadPrefs().enabled).toBe(false);
    }
  );

  it('honors environment opt-out before stored preferences', () => {
    savePrefs({ enabled: true, distinctId: 'stored-id' });

    vi.stubEnv('AGENT_RELAY_TELEMETRY_DISABLED', 'true');
    expect(isDisabledByEnv()).toBe(true);
    expect(isTelemetryEnabled()).toBe(false);

    vi.stubEnv('AGENT_RELAY_TELEMETRY_DISABLED', '0');
    vi.stubEnv('DO_NOT_TRACK', '1');
    expect(isDisabledByEnv()).toBe(true);
    expect(isTelemetryEnabled()).toBe(false);
  });

  it('persists enable, disable, and first-run notification state', () => {
    disableTelemetry();
    expect(loadPrefs().enabled).toBe(false);
    expect(isTelemetryEnabled()).toBe(false);

    enableTelemetry();
    expect(loadPrefs().enabled).toBe(true);
    expect(isTelemetryEnabled()).toBe(true);
    expect(wasNotified()).toBe(false);

    markNotified();
    expect(wasNotified()).toBe(true);
    expect(loadPrefs().notifiedAt).toEqual(expect.any(String));
  });
  it('never overwrites unreadable existing preferences with enabled defaults', () => {
    fs.writeFileSync(getPrefsPath(), '{"enabled":false');
    expect(loadPrefs().enabled).toBe(false);
    expect(fs.readFileSync(getPrefsPath(), 'utf8')).toBe('{"enabled":false');
    expect(isTelemetryEnabled()).toBe(false);
  });

  it.each(['{"enabled":"false"}', '{"enabled":null}', '[]', 'true'])(
    'treats invalid stored consent as disabled (%s)',
    (contents) => {
      fs.writeFileSync(getPrefsPath(), contents);
      expect(isTelemetryEnabled()).toBe(false);
    }
  );

  it('keeps a stable anonymous generation when state cannot be written', () => {
    vi.spyOn(fs, 'renameSync').mockImplementation(() => {
      throw Object.assign(new Error('read only'), { code: 'EROFS' });
    });
    const id = getDistinctId();
    expect(getDistinctId()).toBe(id);
    syncAuthGeneration('usr_A');
    const afterLogout = syncAuthGeneration();
    expect(afterLogout).not.toBe(id);
    expect(getDistinctId()).toBe(afterLogout);
  });

  it('retries a transient sharing violation without removing live consent', () => {
    enableTelemetry();
    vi.spyOn(fs, 'renameSync').mockImplementationOnce(() => {
      throw Object.assign(new Error('sharing violation'), { code: 'EPERM' });
    });
    disableTelemetry();
    expect(isTelemetryEnabled()).toBe(false);
  });

  it('reports a failed opt-out instead of claiming it was saved', () => {
    enableTelemetry();
    vi.spyOn(fs, 'renameSync').mockImplementation(() => {
      throw Object.assign(new Error('read only'), { code: 'EROFS' });
    });
    expect(() => disableTelemetry()).toThrow('read only');
  });

  it('replaces preferences atomically so readers observe the complete previous snapshot', () => {
    savePrefs({ enabled: false, distinctId: 'generation' });
    const write = fs.writeFileSync;
    let observed: unknown;
    vi.spyOn(fs, 'writeFileSync').mockImplementation(((file, data, options) => {
      observed = JSON.parse(fs.readFileSync(getPrefsPath(), 'utf8'));
      expect(String(file)).not.toBe(getPrefsPath());
      return write(file, data, options);
    }) as typeof fs.writeFileSync);
    savePrefs({ enabled: true, distinctId: 'generation' });
    expect(observed).toMatchObject({ enabled: false });
    expect(JSON.parse(fs.readFileSync(getPrefsPath(), 'utf8'))).toMatchObject({ enabled: true });
    expect(fs.readdirSync(dataDir)).toEqual(['telemetry.json']);
  });
});
