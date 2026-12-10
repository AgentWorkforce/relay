import { execFileSync, type ChildProcess } from 'node:child_process';
import { constants } from 'node:fs';
import { access, readFile, realpath, stat } from 'node:fs/promises';
import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import type { CloudWorkerDependencies } from '../commands/cloud-worker.js';

const delay = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** A command was provably refused before an OS child could execute. */
export class HostedCommandNotStartedError extends Error {
  constructor() {
    super('hosted_command_not_started');
  }
}

/** The runtime cannot be proven quiescent; retain its lock and private state. */
export class HostedStopUnconfirmedError extends Error {
  constructor() {
    super('hosted_execution_stop_unconfirmed');
  }
}

type ProcessRow = { pid: number; parent: number; group: number; state: string; birth: string };
function processRows(): ProcessRow[] {
  const listing = execFileSync('ps', ['-axo', 'pid=,ppid=,pgid=,stat=,lstart='], {
    encoding: 'utf8',
    timeout: 500,
    killSignal: 'SIGKILL',
    env: { ...process.env, LC_ALL: 'C' },
  });
  return listing
    .trim()
    .split('\n')
    .filter(Boolean)
    .map((line) => {
      const fields = line.trim().split(/\s+/);
      return {
        pid: Number(fields[0]),
        parent: Number(fields[1]),
        group: Number(fields[2]),
        state: fields[3] ?? '',
        birth: fields.slice(4).join(' '),
      };
    });
}

/** Retain observed groups after reparenting, without treating groups as an OS sandbox. */
function ownedProcesses(child: ChildProcess) {
  const pid = child.pid;
  let exited = child.exitCode !== null || child.signalCode !== null;
  let exitResolve: () => void = () => undefined;
  const exit = new Promise<void>((resolve) => {
    exitResolve = resolve;
  });
  const observed = new Map<number, string>();
  const groups = new Set<number>(pid ? [pid] : []);
  let started = false;
  let stopping: Promise<void> | undefined;
  const markExit = () => {
    exited = true;
    exitResolve();
  };
  child.once('spawn', () => {
    started = true;
  });
  child.once('exit', markExit);
  child.once('error', () => {
    if (!child.pid) markExit();
  });
  if (exited) exitResolve();

  const capture = (): ProcessRow[] => {
    if (process.platform === 'win32') return [];
    const rows = processRows();
    const present = new Map(rows.map((row) => [row.pid, row]));
    for (const [known, birth] of observed) if (present.get(known)?.birth !== birth) observed.delete(known);
    const owned = new Set(observed.keys());
    if (pid && !exited) owned.add(pid);
    for (let added = true; added;) {
      added = false;
      for (const row of rows)
        if (owned.has(row.parent) && !owned.has(row.pid)) {
          owned.add(row.pid);
          added = true;
        }
    }
    for (const row of rows)
      if (owned.has(row.pid)) {
        observed.set(row.pid, row.birth);
        groups.add(row.group);
      }
    // Never keep a retired group ID around for a later unrelated reuse.
    for (const group of groups) if (!rows.some((row) => row.group === group)) groups.delete(group);
    return rows;
  };
  const monitor =
    process.platform === 'win32'
      ? undefined
      : setInterval(() => {
          try {
            capture();
          } catch {
            /* Stop must obtain a fresh successful observation. */
          }
        }, 500);
  monitor?.unref();
  const dispose = () => {
    if (monitor) clearInterval(monitor);
  };
  const refuse = async (): Promise<never> => {
    // Even when observation fails, retain hard cancellation of every group
    // already known to this owner and its actual direct-child handle.
    for (const group of groups)
      try {
        process.kill(-group, 'SIGKILL');
      } catch {
        /* Confirmation still fails below. */
      }
    if (!exited) child.kill('SIGKILL');
    await Promise.race([exit, delay(1000)]);
    throw new HostedStopUnconfirmedError();
  };
  const stop = () => {
    if (stopping) return stopping;
    stopping = (async () => {
      dispose();
      if (!pid) {
        if (started) throw new HostedStopUnconfirmedError();
        return;
      }
      if (process.platform === 'win32') {
        if (!exited)
          execFileSync('taskkill', ['/pid', String(pid), '/T', '/F'], {
            stdio: 'ignore',
            timeout: 1500,
            killSignal: 'SIGKILL',
          });
        await Promise.race([
          exit,
          delay(1000).then(() => {
            throw new HostedStopUnconfirmedError();
          }),
        ]);
        return;
      }
      let rows: ProcessRow[];
      try {
        rows = capture();
      } catch {
        return await refuse();
      }
      const alive = () => rows.some((row) => groups.has(row.group) && !row.state.startsWith('Z'));
      if (exited && !alive()) return;
      const signal = (name: NodeJS.Signals) => {
        for (const group of groups)
          try {
            process.kill(-group, name);
          } catch (error) {
            if ((error as NodeJS.ErrnoException).code !== 'ESRCH') throw new HostedStopUnconfirmedError();
          }
      };
      signal('SIGTERM');
      await Promise.race([exit, delay(500)]);
      try {
        rows = capture();
      } catch {
        return await refuse();
      }
      if (exited && !alive()) return;
      signal('SIGKILL');
      const deadline = Date.now() + 1000;
      do {
        try {
          rows = capture();
        } catch {
          return await refuse();
        }
        if (exited && !alive()) return;
        await delay(25);
      } while (Date.now() < deadline);
      return await refuse();
    })();
    return stopping;
  };
  return { stop, dispose, hasExited: () => exited };
}

/**
 * Run an isolated command and retain bounded UTF-8 machine output privately.
 * @param input - Command, environment, cancellation and worker spawn seam.
 * @returns The exit code and decoded stdout after observed process shutdown.
 * @throws HostedStopUnconfirmedError when portable ownership cannot prove quiescence.
 */
export async function runHostedCommand(input: {
  command: string;
  args: string[];
  cwd: string;
  env: NodeJS.ProcessEnv;
  signal: AbortSignal;
  deps: CloudWorkerDependencies;
}): Promise<{ code: number; stdout: string }> {
  if (input.signal.aborted) throw new HostedCommandNotStartedError();
  let child: ChildProcess;
  try {
    child = input.deps.spawnProcess(input.command, input.args, {
      cwd: input.cwd,
      env: input.env,
      stdio: ['ignore', 'pipe', 'pipe'],
      detached: process.platform !== 'win32',
    });
  } catch {
    throw new HostedCommandNotStartedError();
  }
  const owner = ownedProcesses(child);
  return new Promise((resolve, reject) => {
    let error: Error | undefined;
    let closed = false;
    let code: number | null = null;
    let closeResolve: () => void = () => undefined;
    const close = new Promise<void>((done) => {
      closeResolve = done;
    });
    let exitTimer: ReturnType<typeof setTimeout> | undefined;
    let finishing = false;
    const chunks: Buffer[] = [];
    let bytes = 0;
    const finish = () => {
      if (finishing) return;
      finishing = true;
      void (async () => {
        await owner.stop();
        if (!closed)
          await Promise.race([
            close,
            delay(500).then(() => {
              throw new HostedStopUnconfirmedError();
            }),
          ]);
        if (error) throw error;
        if (input.signal.aborted) throw new Error('hosted_execution_cancelled');
        return { code: code ?? 1, stdout: Buffer.concat(chunks).toString('utf8') };
      })()
        .then(resolve, reject)
        .finally(() => {
          owner.dispose();
          input.signal.removeEventListener('abort', abort);
          if (exitTimer) clearTimeout(exitTimer);
          // Bound the caller even when an unowned reparented process holds a pipe.
          child.stdout?.destroy();
          child.stderr?.destroy();
        });
    };
    const abort = () => {
      finish();
    };
    input.signal.addEventListener('abort', abort, { once: true });
    child.stdout?.on('data', (chunk: Buffer) => {
      bytes += chunk.length;
      if (bytes > 8 * 1024 * 1024) {
        error = new Error('hosted_report_too_large');
        finish();
      } else chunks.push(Buffer.from(chunk));
    });
    child.stderr?.on('data', () => undefined);
    child.once('error', () => {
      error = child.pid ? new Error('hosted_command_unavailable') : new HostedCommandNotStartedError();
      finish();
    });
    child.once('exit', () => {
      // EOF should promptly follow a direct-child exit. Remaining inherited
      // pipes are evidence of descendants and must never hang the worker.
      exitTimer = setTimeout(() => {
        error ??= new HostedStopUnconfirmedError();
        finish();
      }, 200);
    });
    child.once('close', (value) => {
      closed = true;
      code = value;
      closeResolve();
      if (exitTimer) clearTimeout(exitTimer);
      finish();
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
  const owner = ownedProcesses(child);
  let exited = false;
  child.once('exit', () => {
    exited = true;
  });
  child.once('error', () => {
    exited = true;
  });
  const abort = () => {
    // Let the CLI capture its child groups before stopping the journal daemon
    // can cause those CLI parents to exit and reparent their descendants.
    queueMicrotask(() => {
      void owner.stop().catch(() => undefined);
    });
  };
  input.signal.addEventListener('abort', abort, { once: true });
  const close = async () => {
    input.signal.removeEventListener('abort', abort);
    try {
      await owner.stop();
    } finally {
      owner.dispose();
    }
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
