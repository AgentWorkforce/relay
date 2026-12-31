/**
 * Download the standalone Relaycast server (`relaycast-engine`) from the
 * relaycast GitHub release into the canonical bin slot, the same way
 * install.sh does: a per-platform asset plus its `.sha256` sidecar, verified
 * before it is ever moved into place.
 *
 * The standalone binary embeds its own runtime and SQLite, so it runs no
 * matter which Node version the CLI is on and needs no npm install scripts.
 */

import { execFileSync } from 'node:child_process';

import {
  ensureReleaseBinary,
  type DownloadFile,
  type EnsureReleaseBinaryResult,
  type ReleasePlatform,
} from '@agent-relay/core-bridge/install';

export {
  DownloadHttpError,
  currentReleasePlatform as currentEnginePlatform,
  detectMusl,
  ensureReleaseBinary,
  fetchDownload,
  type DownloadFile,
} from '@agent-relay/core-bridge/install';

const RELEASE_BASE = 'https://github.com/AgentWorkforce/relaycast/releases/download';

/** The platform facts that pick a release asset. */
export type EnginePlatform = ReleasePlatform;
/** What {@link ensureStandaloneEngine} did. */
export type EnsureEngineResult = EnsureReleaseBinaryResult;

/**
 * The release asset name for a platform, or undefined when relaycast publishes none for it.
 * @param version - Pinned engine version, e.g. `11.1.0`
 * @param target - Platform, architecture and libc
 * @returns e.g. `relaycast-engine-11.1.0-linux-musl-x64`
 */
export function engineAssetName(version: string, target: EnginePlatform): string | undefined {
  const arch = target.arch === 'x64' || target.arch === 'arm64' ? target.arch : undefined;
  if (!arch) return undefined;
  switch (target.platform) {
    case 'darwin':
      return `relaycast-engine-${version}-darwin-${arch}`;
    case 'linux':
      return `relaycast-engine-${version}-linux-${target.musl ? 'musl-' : ''}${arch}`;
    case 'win32':
      return arch === 'x64' ? `relaycast-engine-${version}-windows-x64.exe` : undefined;
    default:
      return undefined;
  }
}

/**
 * The version a `relaycast-engine` binary reports for `--version`, if any.
 * @param binary - Path to the binary
 * @returns The first semver in its output, or undefined
 */
export function readEngineVersion(binary: string): string | undefined {
  try {
    const out = execFileSync(binary, ['--version'], {
      encoding: 'utf8',
      timeout: 10_000,
      stdio: ['ignore', 'pipe', 'ignore'],
    });
    return out.match(/\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?/)?.[0];
  } catch {
    return undefined;
  }
}

export interface EnsureEngineInput {
  version: string;
  /** Final path, `<bin>/relaycast-engine[.exe]`. */
  target: string;
  platform: EnginePlatform;
  download: DownloadFile;
  readVersion: (binary: string) => string | undefined;
  /** One-line progress, shown only when a download actually starts. */
  progress: (line: string) => void;
}

/**
 * Make sure the pinned standalone engine is at `target`, downloading it when
 * it is missing or older. Never throws; a failure leaves `target` untouched.
 * @param input - Version, destination and injected effects
 * @returns What happened, with a reason on failure
 */
export async function ensureStandaloneEngine(input: EnsureEngineInput): Promise<EnsureEngineResult> {
  const asset = engineAssetName(input.version, input.platform);
  return ensureReleaseBinary({
    ...input,
    asset,
    url: asset ? `${RELEASE_BASE}/v${input.version}/${asset}` : undefined,
    unsupported: `relaycast publishes no standalone server for ${input.platform.platform}-${input.platform.arch}`,
    description: `the local Relaycast server (relaycast-engine v${input.version}, ${asset})`,
  });
}
