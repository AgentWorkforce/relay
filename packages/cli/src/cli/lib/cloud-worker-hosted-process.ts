import { execFileSync, type ChildProcess } from 'node:child_process';
import { constants } from 'node:fs';
import { access, readFile, realpath, stat } from 'node:fs/promises';
import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import type { CloudWorkerDependencies } from '../commands/cloud-worker.js';

const delay = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/**
 * Capture groups descended from this worker-owned child before they can be
 * reparented. SDK agents may create groups of their own, outside the CLI group.
 */
function descendantGroups(pid: number): number[] {
  if (process.platform === 'win32') return [];
  const listing = execFileSync('ps', ['-axo', 'pid=,ppid=,pgid='], { encoding: 'utf8', timeout: 1000 });
  const rows = listing
    .trim()
    .split('\n')
    .map((line) => line.trim().split(/\s+/).map(Number));
  const descendants = new Set([pid]);
  for (let added = true; added;) {
    added = false;
    for (const [child, parent] of rows) {
      if (descendants.has(parent!) && !descendants.has(child!)) {
        descendants.add(child!);
        added = true;
      }
    }
  }
  return [
    ...new Set(
      rows
        .filter(([child, , group]) => descendants.has(child!) && descendants.has(group!))
        .map(([, , group]) => group!)
    ),
  ];
}

/** Stop only the process/group handles created by this worker, never a PID from disk. */
function stopper(child: ChildProcess, preserveTree = false) {
  const pid = child.pid;
  let stopping: Promise<void> | undefined;
  return () => {
    if (stopping) return stopping;
    stopping = (async () => {
      if (!pid || (!preserveTree && (child.exitCode !== null || child.signalCode !== null))) return;
      if (process.platform === 'win32') {
        execFileSync('taskkill', ['/pid', String(pid), '/T', '/F'], { stdio: 'ignore', timeout: 5000 });
        return;
      }
      // Collect descendants while the known child is still their ancestor.
      // If enumeration fails, stop its own group and retain the fixed refusal.
      let groups = [pid];
      let enumerationFailed = false;
      try {
        groups = [...new Set([pid, ...descendantGroups(pid)])];
      } catch {
        enumerationFailed = true;
      }
      const signal = (name: NodeJS.Signals) => {
        for (const group of groups) {
          try {
            process.kill(-group, name);
          } catch (error) {
            if ((error as NodeJS.ErrnoException).code !== 'ESRCH') throw error;
          }
        }
      };
      signal('SIGTERM');
      await delay(1000);
      // Do not cancel escalation merely because the direct child closed.
      signal('SIGKILL');
      if (enumerationFailed) throw new Error('hosted_execution_stop_unconfirmed');
    })();
    return stopping;
  };
}

/**
 * Run an isolated command and retain bounded UTF-8 machine output privately.
 * @param input - Command, environment, cancellation and worker spawn seam.
 * @returns The exit code and decoded stdout, after cancellation has stopped the tree.
 */
export async function runHostedCommand(input: {
  command: string;
  args: string[];
  cwd: string;
  env: NodeJS.ProcessEnv;
  signal: AbortSignal;
  deps: CloudWorkerDependencies;
}): Promise<{ code: number; stdout: string }> {
  if (input.signal.aborted) throw new Error('hosted_execution_cancelled');
  return new Promise((resolve, reject) => {
    const child = input.deps.spawnProcess(input.command, input.args, {
      cwd: input.cwd,
      env: input.env,
      stdio: ['ignore', 'pipe', 'pipe'],
      detached: process.platform !== 'win32',
    });
    const stop = stopper(child, true);
    let stopping: Promise<void> | undefined;
    let error: Error | undefined;
    const abort = () => {
      stopping ??= stop();
      stopping.catch(() => undefined);
    };
    input.signal.addEventListener('abort', abort, { once: true });
    const chunks: Buffer[] = [];
    let bytes = 0;
    child.stdout?.on('data', (chunk: Buffer) => {
      bytes += chunk.length;
      if (bytes > 8 * 1024 * 1024) {
        error = new Error('hosted_report_too_large');
        abort();
      } else chunks.push(Buffer.from(chunk));
    });
    child.stderr?.on('data', () => undefined);
    child.once('error', () => {
      error = new Error('hosted_command_unavailable');
    });
    child.once('close', (code) => {
      input.signal.removeEventListener('abort', abort);
      void (async () => {
        await stopping;
        if (error || input.signal.aborted) throw error ?? new Error('hosted_execution_cancelled');
        return { code: code ?? 1, stdout: Buffer.concat(chunks).toString('utf8') };
      })().then(resolve, reject);
    });
    if (input.signal.aborted) abort();
  });
}

async function executable(file: string): Promise<boolean> {
  try {
    await access(file, constants.X_OK);
    return (await stat(file)).isFile();
  } catch {
    return false;
  }
}

async function kernelBinary(deps: CloudWorkerDependencies): Promise<string> {
  if (deps.env.RELAYFLOWD_BIN) {
    if (await executable(deps.env.RELAYFLOWD_BIN)) return path.resolve(deps.env.RELAYFLOWD_BIN);
    throw new Error('hosted_journal_runtime_unavailable');
  }
  const candidates: string[] = [];
  const entry = deps.resolveAgentRelayCliEntrypoint();
  candidates.push(path.join(path.dirname(await realpath(entry).catch(() => entry)), 'relayflowd'));
  const anchors = [entry, path.join(deps.cwd(), 'package.json')];
  try {
    anchors.push(fileURLToPath(import.meta.resolve('@relayflows/sdk/relay-cli')));
  } catch {
    /* Refuse below if no installed runtime resolves. */
  }
  for (const anchor of anchors) {
    try {
      const manifest = createRequire(anchor).resolve(
        `@relayflows/runtime-${process.platform}-${process.arch}/package.json`
      );
      candidates.push(path.join(path.dirname(manifest), 'bin', 'relayflowd'));
    } catch {
      /* Try the next installation anchor. */
    }
  }
  candidates.push(
    ...(deps.env.PATH ?? '')
      .split(path.delimiter)
      .filter(Boolean)
      .map((directory) => path.join(directory, 'relayflowd'))
  );
  for (const candidate of candidates) if (await executable(candidate)) return path.resolve(candidate);
  throw new Error('hosted_journal_runtime_unavailable');
}

/**
 * Own a journal daemon for one assignment; the SDK attaches with --no-spawn.
 * @param input - Private journal directory and worker spawn dependencies.
 * @returns A stop operation bound to the actual child handle, not connection.json's PID.
 */
export async function startHostedJournalDaemon(input: {
  dataDir: string;
  cwd: string;
  env: NodeJS.ProcessEnv;
  signal: AbortSignal;
  deps: CloudWorkerDependencies;
}): Promise<() => Promise<void>> {
  input.signal.throwIfAborted();
  const binary = await kernelBinary(input.deps);
  const child = input.deps.spawnProcess(binary, ['--data-dir', input.dataDir, 'serve'], {
    cwd: input.cwd,
    env: input.env,
    stdio: 'ignore',
    detached: process.platform !== 'win32',
  });
  const stop = stopper(child, true);
  let exited = false;
  child.once('exit', () => {
    exited = true;
  });
  child.once('error', () => {
    exited = true;
  });
  const abort = () => {
    void stop().catch(() => undefined);
  };
  input.signal.addEventListener('abort', abort, { once: true });
  const close = async () => {
    input.signal.removeEventListener('abort', abort);
    await stop();
  };
  try {
    for (let attempt = 0; attempt < 200; attempt++) {
      input.signal.throwIfAborted();
      if (exited) throw new Error('hosted_journal_daemon_unavailable');
      const connection = await readFile(path.join(input.dataDir, 'connection.json'), 'utf8').catch(
        (error: NodeJS.ErrnoException) => {
          if (error.code !== 'ENOENT') throw error;
          return '{}';
        }
      );
      try {
        const value = JSON.parse(connection) as { pid?: unknown };
        // Kernel publishes this index after binding its socket. A different
        // live daemon is never adopted or terminated by this worker.
        if (child.pid !== undefined && value.pid === child.pid) return close;
      } catch {
        /* Publication is retried within the bounded startup deadline. */
      }
      await delay(50);
    }
    throw new Error('hosted_journal_daemon_unavailable');
  } catch (error) {
    await close();
    throw error;
  }
}
