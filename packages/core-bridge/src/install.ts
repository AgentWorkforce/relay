// The published types use Node's. TypeScript 6 and later load those only when told to.
/// <reference types="node" preserve="true" />

/**
 * Finding and installing release binaries: the download the CLI uses for
 * `agent-relay-node` and `relaycast-engine`, and {@link ensureObserveBinary}
 * for `watchSessions`.
 */

import { execFile, execFileSync } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { promisify } from 'node:util';

import { PACKAGE_VERSION } from './version.js';

const RELEASE_BASE = 'https://github.com/AgentWorkforce/relay/releases/download';
/** The binary is tens of megabytes; bounded so a stalled download cannot hang its caller. */
export const BINARY_DOWNLOAD_TIMEOUT_MS = 300_000;
/** Short: the checksum is tiny, and a stalled GitHub should not hold up every restart for long. */
export const CHECKSUM_DOWNLOAD_TIMEOUT_MS = 15_000;

/** The platform facts that pick a release asset. */
export interface ReleasePlatform {
  platform: NodeJS.Platform;
  arch: string;
  /** Linux with musl libc (Alpine), which needs the `linux-musl-*` build. */
  musl: boolean;
}

/** Fetch a URL's body, rejecting on a non-2xx status, after `timeoutMs` or when `signal` aborts. */
export type DownloadFile = (
  url: string,
  options: { timeoutMs: number; signal?: AbortSignal }
) => Promise<Uint8Array>;

/** Thrown when a download answers with an HTTP error, e.g. 404 for an unpublished asset. */
export class DownloadHttpError extends Error {
  constructor(
    public readonly url: string,
    public readonly status: number
  ) {
    super(`HTTP ${status} for ${url}`);
  }
}

/**
 * Whether this Linux system uses musl libc. Reads the `ldd` script first (as
 * detect-libc does), then looks for the musl loader, then asks Node's report.
 * @returns true on musl-based Linux, false everywhere else
 */
export function detectMusl(): boolean {
  if (process.platform !== 'linux') return false;
  try {
    const ldd = fs.readFileSync('/usr/bin/ldd', 'utf8');
    if (ldd.includes('musl')) return true;
    if (ldd.includes('GNU C Library') || ldd.includes('GLIBC')) return false;
  } catch {
    // No ldd script; try the next signal.
  }
  try {
    if (fs.readdirSync('/lib').some((name) => name.startsWith('ld-musl-'))) return true;
  } catch {
    // Unreadable /lib.
  }
  try {
    const report = process.report?.getReport() as { header?: { glibcVersionRuntime?: string } } | undefined;
    if (report?.header) return !report.header.glibcVersionRuntime;
  } catch {
    // Reports unsupported in this runtime.
  }
  return false;
}

/** This machine's platform facts. */
export function currentReleasePlatform(): ReleasePlatform {
  return { platform: process.platform, arch: process.arch, musl: detectMusl() };
}

/** Default {@link DownloadFile}: global fetch with a bounded timeout. */
export const fetchDownload: DownloadFile = async (url, { timeoutMs, signal }) => {
  const timeout = AbortSignal.timeout(timeoutMs);
  const response = await fetch(url, {
    redirect: 'follow',
    signal: signal ? AbortSignal.any([timeout, signal]) : timeout,
  });
  if (!response.ok) throw new DownloadHttpError(url, response.status);
  return new Uint8Array(await response.arrayBuffer());
};

/** `a > b` comparing major.minor.patch numerically, ignoring prerelease tags (as install.sh). */
function versionGreater(a: string, b: string): boolean {
  const parse = (v: string) =>
    v
      .split('-')[0]
      .split('.')
      .map((part) => Number.parseInt(part, 10) || 0);
  const [x, y] = [parse(a), parse(b)];
  for (let i = 0; i < 3; i += 1) {
    if ((x[i] ?? 0) !== (y[i] ?? 0)) return (x[i] ?? 0) > (y[i] ?? 0);
  }
  return false;
}

/** A short, human reason for a failed download. */
function failureReason(error: unknown): string {
  if (error instanceof DownloadHttpError) {
    return error.status === 404
      ? `no release asset ${error.url.slice(error.url.lastIndexOf('/') + 1)}`
      : error.message;
  }
  if (!(error instanceof Error)) return String(error);
  if (error.name === 'TimeoutError') return 'the download timed out';
  return (error.cause as Error | undefined)?.message ?? error.message;
}

export type EnsureReleaseBinaryResult =
  | { status: 'present'; version: string }
  | { status: 'installed'; asset: string }
  | {
      status: 'failed';
      reason: string;
      /** The downloaded file itself is no good, so the same download fails again. */
      rejected?: true;
    };

/** One release binary to put in place: where it comes from and what it is called. */
export interface EnsureReleaseBinaryInput {
  version: string;
  /** Final path in the bin slot. */
  target: string;
  /** The release asset name, or undefined when none is published for this platform. */
  asset: string | undefined;
  /** The asset's download URL; its checksum is at `${url}.sha256`. */
  url: string | undefined;
  /** Why there is no asset, when `asset` is undefined. */
  unsupported: string;
  /** What is being downloaded, for the progress line. */
  description: string;
  download: DownloadFile;
  readVersion: (binary: string) => string | undefined | Promise<string | undefined>;
  progress: (line: string) => void;
  /** Stops the work; nothing is put in place once it aborts. */
  signal?: AbortSignal;
}

/**
 * Make sure a GitHub release binary of at least `version` is at `target`:
 * download the asset and its `.sha256` sidecar, verify the digest, check the
 * downloaded file runs and reports `version`, then rename it into place
 * atomically. Never throws; a failure leaves `target` untouched.
 * @param input - Version, asset, destination and injected effects
 * @returns What happened, with a reason on failure
 */
export async function ensureReleaseBinary(
  input: EnsureReleaseBinaryInput
): Promise<EnsureReleaseBinaryResult> {
  const { version, target, asset, url, signal } = input;
  let temp: string | undefined;
  try {
    if (fs.existsSync(target)) {
      const installed = await input.readVersion(target);
      if (installed === version || (installed && versionGreater(installed, version))) {
        return { status: 'present', version: installed };
      }
    }
    if (!asset || !url) return { status: 'failed', reason: input.unsupported };

    signal?.throwIfAborted();
    input.progress(`Downloading ${input.description}…`);
    // The small checksum first: an unpublished asset fails fast, before the large download.
    const sums = await input.download(`${url}.sha256`, { timeoutMs: CHECKSUM_DOWNLOAD_TIMEOUT_MS, signal });
    const expected = Buffer.from(sums).toString('utf8').trim().split(/\s+/)[0]?.toLowerCase() ?? '';
    if (!/^[0-9a-f]{64}$/.test(expected)) {
      return { status: 'failed', reason: `${asset}.sha256 is not a SHA-256 digest` };
    }
    const binary = await input.download(url, { timeoutMs: BINARY_DOWNLOAD_TIMEOUT_MS, signal });
    signal?.throwIfAborted();
    const actual = createHash('sha256').update(binary).digest('hex');
    if (actual !== expected) {
      return {
        status: 'failed',
        rejected: true,
        reason: `SHA-256 mismatch for ${asset} (expected ${expected}, got ${actual})`,
      };
    }

    // Same directory as the target, so the rename is atomic and never crosses filesystems.
    const dir = path.dirname(target);
    fs.mkdirSync(dir, { recursive: true, mode: 0o755 });
    temp = path.join(dir, `.${path.basename(target)}.${process.pid}.${randomBytes(4).toString('hex')}.tmp`);
    fs.writeFileSync(temp, binary, { mode: 0o755, flag: 'wx' });
    fs.chmodSync(temp, 0o755);
    // A verified file can still fail to run here (too old an OS, missing libraries);
    // never let it replace a working binary.
    const runs = await input.readVersion(temp);
    signal?.throwIfAborted();
    if (runs !== version) {
      return {
        status: 'failed',
        rejected: true,
        reason: `the downloaded ${asset} does not run on this machine`,
      };
    }
    fs.renameSync(temp, target);
    temp = undefined;
    return { status: 'installed', asset };
  } catch (error) {
    return { status: 'failed', reason: failureReason(error) };
  } finally {
    if (temp) fs.rmSync(temp, { force: true });
  }
}

/**
 * The release asset of the core for a platform, or undefined when none is published.
 * @param version - Core version, e.g. `15.0.0`
 * @param target - Platform, architecture and libc
 * @returns e.g. `agent-relay-node-15.0.0-linux-x64`
 */
export function relayNodeAssetName(version: string, target: ReleasePlatform): string | undefined {
  const arch = target.arch === 'x64' || target.arch === 'arm64' ? target.arch : undefined;
  if (!arch) return undefined;
  switch (target.platform) {
    case 'darwin':
      return `agent-relay-node-${version}-darwin-${arch}`;
    case 'linux':
      // Built against glibc; there is no musl build.
      return target.musl ? undefined : `agent-relay-node-${version}-linux-${arch}`;
    case 'win32':
      return arch === 'x64' ? `agent-relay-node-${version}-windows-x64.exe` : undefined;
    default:
      return undefined;
  }
}

/**
 * Where a release asset of the core downloads from.
 * @param version - Core version
 * @param asset - Asset name from {@link relayNodeAssetName}
 * @returns The GitHub release download URL; the checksum is at `<url>.sha256`
 */
export function relayNodeAssetUrl(version: string, asset: string): string {
  return `${RELEASE_BASE}/v${version}/${asset}`;
}

/** `agent-relay-node --version` prints exactly this: clap's `<name> <version>`. */
const RELAY_NODE_VERSION_LINE = /^agent-relay-node (\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)$/;

/**
 * The version an `agent-relay-node` binary reports for `--version`. Only
 * the core's own one-line answer counts, so another program that happens to
 * print a version is not taken for the core.
 * @param binary - Path to the binary
 * @returns e.g. `15.0.0`, or undefined when it is not the core or does not run
 */
export function readRelayNodeVersion(binary: string): string | undefined {
  try {
    const out = execFileSync(binary, ['--version'], {
      encoding: 'utf8',
      timeout: 10_000,
      stdio: ['ignore', 'pipe', 'ignore'],
    });
    return RELAY_NODE_VERSION_LINE.exec(out.trim())?.[1];
  } catch {
    return undefined;
  }
}

type Env = Record<string, string | undefined>;

/** Explicit path to an `agent-relay-node` binary, used instead of any other. */
const RELAY_NODE_PATH_ENV = 'AGENT_RELAY_NODE_PATH';

/** {@link readRelayNodeVersion} without blocking the program this package is loaded into. */
async function relayNodeVersion(
  binary: string,
  options: { env: Env; signal?: AbortSignal }
): Promise<string | undefined> {
  // `execFile` starts the program even when its signal has already aborted.
  if (options.signal?.aborted) return undefined;
  try {
    const { stdout } = await promisify(execFile)(binary, ['--version'], {
      ...options,
      encoding: 'utf8',
      timeout: 10_000,
      windowsHide: true,
    });
    return RELAY_NODE_VERSION_LINE.exec(stdout.trim())?.[1];
  } catch {
    return undefined;
  }
}

/** Where {@link ensureObserveBinary} looks and what it may do. */
export interface ObserveBinaryInput {
  env?: Env;
  home?: string;
  /** Download the binary when none is installed (default true). */
  install?: boolean;
  /** The oldest version to accept (default: this package's, whose `observe` is as described here). */
  version?: string;
  platform?: ReleasePlatform;
  download?: DownloadFile;
  /** Called once, when a download starts. */
  onDownload?: () => void;
  /** Stops looking and downloading. */
  signal?: AbortSignal;
}

/** How soon a large download is repeated after its file could not be saved, as on a full disk. */
const SAVE_AGAIN_MS = 10 * 60_000;

/**
 * Why a binary that did download could not be used, by where it came from and
 * goes, and until when it is not fetched again. It is large, so callers that
 * retry often must not download it each time.
 */
const unusable = new Map<string, { reason: string; until: number }>();

/**
 * An `agent-relay-node` at least as new as this package: `AGENT_RELAY_NODE_PATH`,
 * else the one `relay init` installed, else this package's own copy, downloaded
 * and checksum-verified when missing or older. The copy has its own folder
 * (`<install root>/observe`), so the binary that delivers messages is never replaced.
 * @param input - Environment, version and injected effects
 * @returns The binary's path, or why there is none
 */
export async function ensureObserveBinary(
  input: ObserveBinaryInput = {}
): Promise<{ binary: string } | { reason: string }> {
  const env = input.env ?? process.env;
  const explicit = env[RELAY_NODE_PATH_ENV]?.trim();
  if (explicit) return { binary: explicit };
  // The same install root as the CLI's install-paths.ts and install.sh.
  const configured = env.AGENT_RELAY_INSTALL_DIR?.trim() || env.AGENT_RELAY_HOME?.trim();
  const root = configured
    ? path.resolve(configured)
    : path.join(input.home ?? os.homedir(), '.agentworkforce', 'relay');
  const platform = input.platform ?? currentReleasePlatform();
  const name = platform.platform === 'win32' ? 'agent-relay-node.exe' : 'agent-relay-node';
  const version = input.version ?? PACKAGE_VERSION;
  const own = path.join(root, 'observe', name);
  const { signal } = input;
  const readVersion = (binary: string) => relayNodeVersion(binary, { env, signal });
  for (const binary of [path.join(root, 'bin', name), own]) {
    const installed = fs.existsSync(binary) ? await readVersion(binary) : undefined;
    if (installed && !versionGreater(version, installed)) return { binary };
  }
  if (input.install === false) return { reason: `agent-relay-node ${version} or newer is not installed` };
  const asset = relayNodeAssetName(version, platform);
  const url = asset ? relayNodeAssetUrl(version, asset) : undefined;
  const attempt = `${url} ${own}`;
  const before = unusable.get(attempt);
  if (before && Date.now() < before.until) return { reason: before.reason };
  const download = input.download ?? fetchDownload;
  let fetched = false;
  const result = await ensureReleaseBinary({
    version,
    target: own,
    asset,
    url,
    unsupported: `no agent-relay-node is published for ${platform.platform}-${platform.arch}${
      platform.musl ? ' (musl)' : ''
    }`,
    description: `agent-relay-node v${version}`,
    download: async (from, options) => {
      const body = await download(from, options);
      fetched ||= from === url;
      return body;
    },
    readVersion,
    progress: () => input.onDownload?.(),
    signal,
  });
  if (result.status !== 'failed') return { binary: own };
  if (fetched && !signal?.aborted) {
    const until = result.rejected ? Infinity : Date.now() + SAVE_AGAIN_MS;
    unusable.set(attempt, { reason: result.reason, until });
  }
  return { reason: result.reason };
}
