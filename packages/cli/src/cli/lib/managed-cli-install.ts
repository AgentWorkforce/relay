import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

import { redactCredentialValues } from '@agent-relay/cloud/redact';

import {
  findOnPath,
  isEphemeralPath,
  projectPackagePath,
  type McpLaunch,
  type ToolContext,
} from './agent-tools-mcp.js';
import { withFileLock } from './locked-json-file.js';

const PACKAGE = 'agent-relay';
const ENTRY = path.join('node_modules', PACKAGE, 'dist', 'cli', 'index.js');
const READY = '.ready';
const INSTALL_WAIT_MS = 240_000;

/** An npm install failure is distinct from a Relay API connection failure. */
export class ManagedCliInstallError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'ManagedCliInstallError';
  }
}

/** npm must not inherit a project's package settings or executable folders. */
export function installEnvironment(env: NodeJS.ProcessEnv): NodeJS.ProcessEnv {
  const clean: NodeJS.ProcessEnv = {};
  for (const [key, value] of Object.entries(env)) {
    if (/^npm_config_/i.test(key) || /^(NODE_OPTIONS|BUN_OPTIONS)$/i.test(key)) continue;
    clean[key] = value;
  }
  const pathKey = Object.keys(clean).find((key) => key.toLowerCase() === 'path') ?? 'PATH';
  clean.PATH = (clean[pathKey] ?? '')
    .split(path.delimiter)
    .filter((dir) => {
      if (!dir || /(^|[\\/])node_modules[\\/]\.bin[\\/]?$/i.test(dir)) return false;
      try {
        return !/(^|[\\/])node_modules[\\/]\.bin[\\/]?$/i.test(fs.realpathSync(dir));
      } catch {
        return true;
      }
    })
    .join(path.delimiter);
  if (pathKey !== 'PATH') delete clean[pathKey];
  return clean;
}

function insideProject(file: string, projectRoot: string): boolean {
  const within = (root: string, target: string): boolean => {
    const relative = path.relative(root, target);
    return (
      relative === '' ||
      (relative !== '..' && !relative.startsWith(`..${path.sep}`) && !path.isAbsolute(relative))
    );
  };
  if (within(path.resolve(projectRoot), path.resolve(file))) return true;
  let project = path.resolve(projectRoot);
  try {
    project = fs.realpathSync(project);
  } catch {
    // A new project folder need not have been created yet.
  }
  return within(project, fs.realpathSync(file));
}

function usableNode(env: NodeJS.ProcessEnv, projectRoot: string): string {
  const executable = process.versions.bun ? undefined : process.execPath;
  for (const directory of (env.PATH ?? '').split(path.delimiter)) {
    if (!directory) continue;
    const installed = findOnPath('node', { ...env, PATH: directory });
    if (
      installed &&
      path.isAbsolute(installed) &&
      fs.existsSync(installed) &&
      (!executable || fs.realpathSync(installed) === fs.realpathSync(executable)) &&
      !insideProject(installed, projectRoot) &&
      !projectPackagePath(installed, projectRoot) &&
      !isEphemeralPath(installed) &&
      !isEphemeralPath(fs.realpathSync(installed))
    ) {
      return installed;
    }
  }
  if (
    executable &&
    path.isAbsolute(executable) &&
    fs.existsSync(executable) &&
    !isEphemeralPath(executable) &&
    !isEphemeralPath(fs.realpathSync(executable))
  )
    return executable;
  throw new Error('Node.js is needed to start Relay MCP. Install Node.js and run relay init again.');
}

function packageEntry(prefix: string, version: string): string | undefined {
  const entry = path.join(prefix, ENTRY);
  try {
    const manifest = JSON.parse(
      fs.readFileSync(path.join(prefix, 'node_modules', PACKAGE, 'package.json'), 'utf8')
    ) as {
      name?: string;
      version?: string;
    };
    return manifest.name === PACKAGE && manifest.version === version && fs.statSync(entry).isFile()
      ? entry
      : undefined;
  } catch {
    return undefined;
  }
}

function installedEntry(prefix: string, version: string): string | undefined {
  try {
    if (fs.readFileSync(path.join(prefix, READY), 'utf8') !== version) return undefined;
  } catch {
    return undefined;
  }
  return packageEntry(prefix, version);
}

function npmErrorTail(error: unknown): string {
  const stderr = String((error as { stderr?: unknown } | undefined)?.stderr ?? '');
  const lines = stderr
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) =>
      /^npm (?:error|ERR!) (?:code )?(?:E[A-Z0-9_]+|\d{3})(?: (?:Not Found|Unauthorized|Forbidden))?$/i.test(
        line
      )
    )
    .slice(-6)
    .map((line) => redactCredentialValues(line).slice(0, 120));
  return lines.length > 0 ? `\n${lines.join('\n')}` : '';
}

/** Install the exact CLI version outside a project and return a lasting MCP launch. */
export interface ManagedCliInstallOptions {
  run?: typeof execFileSync;
  verify?: typeof execFileSync;
  node?: string;
  npm?: string;
  stdio?: 'ignore' | 'pipe' | ['ignore', number, number];
}

/**
 * Run npm from an absolute install folder with project package settings removed.
 * @param prefix - Destination for the installed package.
 * @param spec - Exact package specification.
 * @param ctx - Home, project root, and launch environment.
 * @param options - Test and runtime overrides for npm and Node.
 */
export function safeNpmInstall(
  prefix: string,
  spec: string,
  ctx: ToolContext,
  options: ManagedCliInstallOptions = {}
): void {
  const absolutePrefix = path.resolve(prefix);
  const clean = installEnvironment(ctx.env);
  const npm = options.npm ?? findOnPath(process.platform === 'win32' ? 'npm.cmd' : 'npm', clean);
  if (!npm || !path.isAbsolute(npm) || projectPackagePath(fs.realpathSync(npm), ctx.projectRoot)) {
    throw new Error(
      'npm is needed to install Relay. Install npm outside this project and run relay init again.'
    );
  }
  const npmScript =
    process.platform === 'win32'
      ? path.join(path.dirname(npm), 'node_modules', 'npm', 'bin', 'npm-cli.js')
      : undefined;
  if (npmScript && !fs.existsSync(npmScript) && !options.run) {
    throw new Error('npm is needed to install Relay. Install npm and run relay init again.');
  }
  fs.mkdirSync(absolutePrefix, { recursive: true, mode: 0o700 });
  fs.chmodSync(absolutePrefix, 0o700);
  try {
    (options.run ?? execFileSync)(
      npmScript ? (options.node ?? usableNode(clean, ctx.projectRoot)) : npm,
      [
        ...(npmScript ? [npmScript] : []),
        'install',
        '--prefix',
        absolutePrefix,
        '--no-audit',
        '--no-fund',
        '--omit=dev',
        spec,
      ],
      {
        cwd: absolutePrefix,
        env: clean,
        stdio: options.stdio ?? 'pipe',
        timeout: 180_000,
      }
    );
  } catch (error) {
    const target = spec.startsWith(`${PACKAGE}@`) ? 'Relay for MCP' : spec;
    throw new ManagedCliInstallError(
      `Installing ${target} failed.${npmErrorTail(error)} Check npm and run relay init again.`
    );
  }
}

/**
 * Install and verify one exact CLI version in Relay's private folder.
 * @param ctx - Home, project root, and launch environment.
 * @param version - Published CLI version to install.
 * @param options - Test and runtime overrides for npm and Node.
 * @returns A lasting MCP launcher using the selected Node executable.
 */
export function ensureManagedCli(
  ctx: ToolContext,
  version: string,
  options: ManagedCliInstallOptions = {}
): McpLaunch {
  if (!/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version)) {
    throw new Error(
      'This Relay version cannot be installed for MCP. Install a released version and run relay init again.'
    );
  }
  const clean = installEnvironment(ctx.env);
  const node = options.node ?? usableNode(clean, ctx.projectRoot);
  if (
    isEphemeralPath(node) ||
    (fs.existsSync(node) && isEphemeralPath(fs.realpathSync(node))) ||
    projectPackagePath(node, ctx.projectRoot) ||
    (fs.existsSync(node) && insideProject(node, ctx.projectRoot))
  ) {
    throw new Error(
      'Node.js from a temporary or project folder cannot be saved for Relay MCP. Install Node.js outside it and run relay init again.'
    );
  }
  const prefix = path.resolve(
    ctx.env.AGENT_RELAY_HOME ?? path.join(ctx.home, '.agentworkforce', 'relay'),
    'cli',
    version
  );
  const entry = withFileLock(
    prefix,
    () => {
      const parent = path.dirname(prefix);
      for (const name of fs.readdirSync(parent)) {
        const stagingPrefix = `.${version}-`;
        if (!name.startsWith(stagingPrefix) || name.length !== stagingPrefix.length + 6) continue;
        try {
          fs.rmSync(path.join(parent, name), { recursive: true, force: true });
        } catch {
          // A prior npm process may still hold this folder. A later init retries cleanup.
        }
      }
      const ready = installedEntry(prefix, version);
      if (ready) return ready;
      const staging = fs.mkdtempSync(path.join(parent, `.${version}-`));
      try {
        fs.chmodSync(staging, 0o700);
        process.stderr.write('Installing Relay for MCP...\n');
        safeNpmInstall(staging, `${PACKAGE}@${version}`, ctx, { ...options, node });
        const stagedEntry = packageEntry(staging, version);
        if (!stagedEntry)
          throw new Error('Relay MCP install did not produce the expected package. Run relay init again.');
        try {
          (options.verify ?? execFileSync)(node, [stagedEntry, '--version'], {
            cwd: staging,
            env: clean,
            stdio: 'pipe',
            timeout: 20_000,
          });
        } catch {
          throw new Error(
            'The installed Relay MCP command could not start. Check npm and run relay init again.'
          );
        }
        fs.writeFileSync(path.join(staging, READY), version, { mode: 0o600, flag: 'wx' });
        fs.rmSync(prefix, { recursive: true, force: true });
        fs.renameSync(staging, prefix);
        const installed = installedEntry(prefix, version);
        if (!installed) throw new Error('Relay MCP install was not completed. Run relay init again.');
        return installed;
      } finally {
        try {
          fs.rmSync(staging, { recursive: true, force: true });
        } catch {
          // A child may still hold it; the next init retries under the install lock.
        }
      }
    },
    INSTALL_WAIT_MS
  );
  return {
    command: node,
    args: [entry, 'mcp'],
    reason: `an exact Relay version installed privately for this machine`,
    warning: `The MCP entry uses this machine's installed Relay copy. Run relay init on each machine that uses this project.`,
  };
}
