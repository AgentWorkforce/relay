import fs from 'node:fs/promises';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const AUTH_LOCK_RETRY_DELAY_MS = 50;
const AUTH_LOCK_STALE_MS = 30_000;
const AUTH_LOCK_TIMEOUT_MS = 30_000;

function isNodeErrorWithCode(error: unknown, code: string): boolean {
  return (
    typeof error === 'object' &&
    error !== null &&
    'code' in error &&
    (error as { code: unknown }).code === code
  );
}

async function removeStaleStoredAuthLock(lockPath: string): Promise<boolean> {
  try {
    const lockStats = await fs.stat(lockPath);
    if (Date.now() - lockStats.mtimeMs < AUTH_LOCK_STALE_MS) {
      return false;
    }
  } catch (error) {
    if (isNodeErrorWithCode(error, 'ENOENT')) {
      return true;
    }
    throw error;
  }

  await fs.rm(lockPath, { recursive: true, force: true });
  return true;
}

async function acquireStoredAuthLock(
  lockPath: string,
  timeoutMs: number,
  signal?: AbortSignal
): Promise<void> {
  const startedAt = Date.now();

  while (true) {
    if (signal?.aborted) {
      throw signal.reason ?? new Error('Cloud auth lock acquisition aborted');
    }

    try {
      await fs.mkdir(lockPath, { mode: 0o700 });
      return;
    } catch (error) {
      if (!isNodeErrorWithCode(error, 'EEXIST')) {
        throw error;
      }
    }

    if (await removeStaleStoredAuthLock(lockPath)) {
      continue;
    }

    if (Date.now() - startedAt >= timeoutMs) {
      throw new Error(`Timed out waiting for cloud auth lock at ${lockPath}`);
    }

    await delay(AUTH_LOCK_RETRY_DELAY_MS, undefined, { signal });
  }
}

/**
 * Serialize file replacement and the validation that must precede it.
 * @param file - Store protected by an adjacent lock directory
 * @param callback - Work to perform under the lock
 * @param options - Cancellation signal and optional contention budget
 * @returns The result of the protected operation
 */
export async function withStoreLock<T>(
  file: string,
  callback: () => Promise<T>,
  options: { signal?: AbortSignal; timeoutMs?: number } = {}
): Promise<T> {
  const lockPath = `${file}.lock`;
  await fs.mkdir(path.dirname(file), {
    recursive: true,
    mode: 0o700,
  });
  await acquireStoredAuthLock(lockPath, options.timeoutMs ?? AUTH_LOCK_TIMEOUT_MS, options.signal);

  try {
    return await callback();
  } finally {
    await fs.rm(lockPath, { recursive: true, force: true });
  }
}
