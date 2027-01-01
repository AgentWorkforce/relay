/**
 * Telemetry preference storage (~/.agentworkforce/relay/telemetry.json)
 */

import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { randomUUID } from 'node:crypto';
import { isCloudAnalyticsEnabled, isTelemetryPreferenceEnabled } from '@agent-relay/cloud/identity';

export interface TelemetryPrefs {
  /** Whether telemetry is enabled (default: true) */
  enabled: boolean;
  /** ISO timestamp when user was shown the first-run notice */
  notifiedAt?: string;
  /** Legacy identifier retained on disk for compatibility; never aliased. */
  distinctId: string;
  /** Random ID for one anonymous authentication generation, never a machine. */
  authGeneration?: string;
  authUserId?: string;
}

type StoredTelemetryPrefs = Partial<TelemetryPrefs> & { anonymousId?: string };

export function getPrefsPath(): string {
  const configDir =
    process.env.AGENT_RELAY_DATA_DIR?.trim() || path.join(os.homedir(), '.agentworkforce/relay');
  return path.join(configDir, 'telemetry.json');
}

// Only an explicit preference change writes telemetry.json. A delayed account
// or notice update must never restore a previous value of "enabled".
interface TelemetryState {
  authGeneration: string;
  authUserId?: string;
  notifiedAt?: string;
}

function statePath(): string {
  return path.join(path.dirname(getPrefsPath()), 'telemetry-state.json');
}

function readState(): TelemetryState {
  try {
    const state = JSON.parse(fs.readFileSync(statePath(), 'utf8')) as TelemetryState;
    if (typeof state.authGeneration === 'string' && state.authGeneration) return state;
  } catch {
    // A missing or damaged state file starts a new anonymous generation.
  }
  const state = { authGeneration: randomUUID() };
  writeSnapshot(statePath(), state);
  return state;
}

export function loadPrefs(): TelemetryPrefs {
  const state = readState();
  let prefs: StoredTelemetryPrefs;
  try {
    prefs = JSON.parse(fs.readFileSync(getPrefsPath(), 'utf8')) as StoredTelemetryPrefs;
  } catch (error) {
    prefs = { enabled: (error as NodeJS.ErrnoException).code === 'ENOENT' };
  }

  return {
    enabled: isTelemetryPreferenceEnabled(prefs),
    notifiedAt: state.notifiedAt ?? prefs?.notifiedAt,
    distinctId: prefs?.distinctId ?? prefs?.anonymousId ?? state.authGeneration,
    authGeneration: state.authGeneration,
    ...(state.authUserId ? { authUserId: state.authUserId } : {}),
  };
}

export function savePrefs(prefs: TelemetryPrefs): void {
  const { enabled, distinctId, notifiedAt } = prefs;
  writeSnapshot(getPrefsPath(), { enabled, distinctId, notifiedAt });
}

function writeSnapshot(prefsPath: string, prefs: object): void {
  const configDir = path.dirname(prefsPath);

  const temporaryPath = `${prefsPath}.${process.pid}.${randomUUID()}.tmp`;
  try {
    fs.mkdirSync(configDir, { recursive: true });
    fs.writeFileSync(temporaryPath, JSON.stringify(prefs, null, 2), { encoding: 'utf-8', mode: 0o600 });
    fs.renameSync(temporaryPath, prefsPath);
  } catch (err) {
    // Silently fail - telemetry shouldn't break the app
    console.error('[telemetry] Failed to save preferences:', err);
  } finally {
    try {
      fs.rmSync(temporaryPath, { force: true });
    } catch {
      /* Best effort. */
    }
  }
}

function isTruthyEnv(value: string | undefined): boolean {
  return value === '1' || value?.toLowerCase() === 'true';
}

export function isDisabledByEnv(): boolean {
  return isTruthyEnv(process.env.AGENT_RELAY_TELEMETRY_DISABLED) || isTruthyEnv(process.env.DO_NOT_TRACK);
}

/**
 * Check if telemetry is enabled.
 * Order of precedence:
 * 1. AGENT_RELAY_TELEMETRY_DISABLED=1 or DO_NOT_TRACK=1 -> disabled
 * 2. ~/.agentworkforce/relay/telemetry.json -> use stored pref
 * 3. Default -> enabled
 */
export function isTelemetryEnabled(): boolean {
  return isCloudAnalyticsEnabled();
}

export function enableTelemetry(): void {
  const prefs = loadPrefs();
  prefs.enabled = true;
  savePrefs(prefs);
}

export function disableTelemetry(): void {
  const prefs = loadPrefs();
  prefs.enabled = false;
  savePrefs(prefs);
  writeSnapshot(statePath(), { authGeneration: randomUUID(), notifiedAt: prefs.notifiedAt });
}

export function markNotified(): void {
  writeSnapshot(statePath(), { ...readState(), notifiedAt: new Date().toISOString() });
}

export function wasNotified(): boolean {
  return loadPrefs().notifiedAt !== undefined;
}

export function getDistinctId(): string {
  return readState().authGeneration;
}

/**
 * Rotate the anonymous generation before assigning it to a different account, including logout.
 * @param userId - Cloud user id for the selected local session, omitted on logout
 * @returns The auth generation that keys anonymous events for this session
 */
export function syncAuthGeneration(userId?: string): string {
  const state = readState();
  if (state.authUserId !== userId) {
    if (state.authUserId) state.authGeneration = randomUUID();
    state.authUserId = userId;
    writeSnapshot(statePath(), state);
  }
  return state.authGeneration;
}
