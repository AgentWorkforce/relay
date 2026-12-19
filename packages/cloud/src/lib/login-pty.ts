import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);

export interface LoginPtyExit {
  exitCode: number | null;
  signal: string | null;
}

/**
 * A local pseudoterminal with ssh on the slave side.
 * OpenSSH reads the window size from its stdin terminal, so the slave has to
 * be a PTY. `resize` updates that terminal; ssh then sends a window-change.
 */
export interface LoginPtyProcess {
  write(data: string): void;
  resize(columns: number, rows: number): void;
  onData(listener: (data: string) => void): void;
  onExit(listener: (status: LoginPtyExit) => void): void;
  kill(signal?: NodeJS.Signals): void;
}

export interface LoginPtyOptions {
  cwd?: string;
  env?: NodeJS.ProcessEnv;
  columns: number;
  rows: number;
}

interface NodePty {
  spawn(
    file: string,
    args: string[],
    options: {
      name?: string;
      cols?: number;
      rows?: number;
      cwd?: string;
      env?: Record<string, string | undefined>;
    }
  ): {
    write(data: string): void;
    resize(columns: number, rows: number): void;
    onData(listener: (data: string) => void): void;
    onExit(listener: (event: { exitCode: number; signal?: number }) => void): void;
    kill(signal?: string): void;
  };
}

function moduleNotFound(err: unknown): boolean {
  return (
    typeof err === 'object' &&
    err !== null &&
    'code' in err &&
    (err as { code?: unknown }).code === 'MODULE_NOT_FOUND'
  );
}

/**
 * Load `node-pty` from the CLI bundle's location, then from the installed
 * cloud package. A non-hoisted install keeps the module beside
 * `@agent-relay/cloud`, which the bundle's own lookup does not search.
 * A missing module throws so the session can use the pipe path.
 *
 * @param requireHere - `require` resolved from this file or the CLI bundle
 * @param requireFromCloud - `require` resolved from `@agent-relay/cloud`, called only when the first lookup cannot find the module
 * @returns The loaded `node-pty` module
 */
export function selectInstalledNodePty(
  requireHere: (request: string) => unknown,
  requireFromCloud: (request: string) => unknown
): unknown {
  try {
    return requireHere('node-pty');
  } catch (err) {
    if (!moduleNotFound(err)) throw err;
    return requireFromCloud('node-pty');
  }
}

function requireFromCloudPackage(request: string): unknown {
  const cloudPackage = require.resolve('@agent-relay/cloud/package.json');
  return createRequire(cloudPackage)(request);
}

function loadNodePty(): NodePty {
  try {
    return selectInstalledNodePty(require, requireFromCloudPackage) as NodePty;
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    throw new Error(`Could not open a local terminal for ssh (${message}).`);
  }
}

/**
 * Run `file` on a new PTY sized to the local terminal.
 *
 * @param file - Executable, typically the OpenSSH binary that passed the probe
 * @param args - Arguments, without a remote command
 * @param options - Size and environment for the terminal
 * @returns A handle for writing the login shell, resizing, and reading output
 */
export function spawnLoginPty(file: string, args: string[], options: LoginPtyOptions): LoginPtyProcess {
  const pty = loadNodePty();

  const env: Record<string, string | undefined> = {};
  for (const [key, value] of Object.entries(options.env ?? process.env)) {
    env[key] = value;
  }
  const term = pty.spawn(file, args, {
    name: env.TERM || 'xterm-256color',
    cols: options.columns,
    rows: options.rows,
    cwd: options.cwd || process.cwd(),
    env,
  });

  return {
    write(data: string): void {
      term.write(data);
    },
    resize(columns: number, rows: number): void {
      term.resize(columns, rows);
    },
    onData(listener: (data: string) => void): void {
      term.onData(listener);
    },
    onExit(listener: (status: LoginPtyExit) => void): void {
      term.onExit((event) => {
        listener({
          exitCode: typeof event.exitCode === 'number' ? event.exitCode : null,
          signal: event.signal ? String(event.signal) : null,
        });
      });
    },
    kill(signal: NodeJS.Signals = 'SIGTERM'): void {
      try {
        // node-pty rejects a signal argument on Windows.
        if (process.platform === 'win32') term.kill();
        else term.kill(signal);
      } catch {
        // The terminal is already gone.
      }
    },
  };
}
