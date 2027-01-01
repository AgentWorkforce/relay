import { randomUUID } from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const LOCK_RETRY_DELAY_MS = 50;
const LOCK_STALE_MS = 30_000;
const LOCK_TIMEOUT_MS = 30_000;
// Bound PID reuse using the same renewable lease window as CLI integrations.
const OWNER_LEASE_MS = 15 * 60_000;
const RENEW_MS = 5 * 60_000;
const CLOCK_SKEW_MS = 2 * 60_000;

function isFresh(mtimeMs: number, lifetimeMs: number): boolean {
  const age = Date.now() - mtimeMs;
  return age >= -CLOCK_SKEW_MS && age < lifetimeMs;
}

function hasCode(error: unknown, ...codes: string[]): boolean {
  return typeof error === 'object' && error !== null && 'code' in error && codes.includes(String(error.code));
}

function isSharingViolation(error: unknown): boolean {
  return process.platform === 'win32' && hasCode(error, 'EACCES', 'EBUSY', 'EPERM');
}

async function ownerExpired(lock: string, entry: string): Promise<boolean> {
  const match = /^(\d+)-[a-f0-9-]{36}$/.exec(entry);
  if (!match) return false;
  const pid = Number(match[1]);
  if (!Number.isSafeInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0); // Existence check only. A slow refresh may still own the lock.
  } catch (error) {
    if (hasCode(error, 'ESRCH')) return true;
  }
  // A clock correction can put a live owner's heartbeat in the future.
  // Rebase that specific marker once, giving it a normal renewal window.
  // A reused PID without a heartbeat will still expire after one lease.
  const markerPath = path.join(lock, entry);
  const marker = await fs.lstat(markerPath);
  if (!marker.isDirectory()) return false;
  const now = Date.now();
  if (marker.mtimeMs > now + CLOCK_SKEW_MS) {
    await fs.utimes(markerPath, new Date(now), new Date(now));
    return false;
  }
  return now - marker.mtimeMs >= OWNER_LEASE_MS;
}

async function removeEmptyDirectory(directory: string): Promise<void> {
  for (let attempt = 0; ; attempt++) {
    try {
      await fs.rmdir(directory);
      return;
    } catch (error) {
      // Another waiter may have removed it or a new owner may have moved in.
      if (hasCode(error, 'ENOENT', 'ENOTEMPTY', 'EEXIST')) return;
      if (!isSharingViolation(error) || attempt >= 3) throw error;
      await delay(LOCK_RETRY_DELAY_MS);
    }
  }
}

async function recoverAbandonedLock(lock: string): Promise<void> {
  try {
    const stats = await fs.lstat(lock);
    if (!stats.isDirectory() || isFresh(stats.mtimeMs, LOCK_STALE_MS)) return;
    // Remove only the specific dead owners observed here. A fresh lock at the
    // same path has a different marker, so the final rmdir cannot remove it.
    for (const entry of await fs.readdir(lock)) {
      if (await ownerExpired(lock, entry)) await removeEmptyDirectory(path.join(lock, entry));
    }
    await removeEmptyDirectory(lock);
  } catch (error) {
    if (!hasCode(error, 'ENOENT') && !isSharingViolation(error)) throw error;
  }
}

async function claimLock(lock: string, owner: string): Promise<boolean> {
  try {
    await fs.mkdir(lock, { mode: 0o700 });
  } catch (error) {
    if (isSharingViolation(error)) return false;
    if (!hasCode(error, 'EEXIST')) throw error;
    await recoverAbandonedLock(lock);
    return false;
  }

  try {
    await fs.mkdir(path.join(lock, owner), { mode: 0o700 });
    // A stale-lock waiter could have removed the empty directory between
    // the two mkdir calls. Never enter alongside a replacement owner.
    const entries = await fs.readdir(lock);
    if (entries.length === 1 && entries[0] === owner) return true;
  } catch (error) {
    await releaseLock(lock, owner);
    if (!hasCode(error, 'ENOENT') && !isSharingViolation(error)) throw error;
    return false;
  }
  await releaseLock(lock, owner);
  return false;
}

async function releaseLock(lock: string, owner: string): Promise<void> {
  await removeEmptyDirectory(path.join(lock, owner));
  await removeEmptyDirectory(lock);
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
  callback: (assertOwned: () => Promise<void>) => Promise<T>,
  options: { signal?: AbortSignal; timeoutMs?: number } = {}
): Promise<T> {
  const lock = `${file}.lock`;
  let owner = `${process.pid}-${randomUUID()}`;
  await fs.mkdir(path.dirname(file), { recursive: true, mode: 0o700 });
  const requested = options.timeoutMs ?? LOCK_TIMEOUT_MS;
  const timeout =
    Number.isFinite(requested) && requested > 0
      ? Math.min(LOCK_TIMEOUT_MS, Math.max(1, Math.floor(requested)))
      : LOCK_TIMEOUT_MS;
  const startedAt = performance.now();
  while (true) {
    options.signal?.throwIfAborted();
    if (await claimLock(lock, owner)) break;
    if (performance.now() - startedAt >= timeout) {
      throw new Error(`Timed out waiting for cloud auth lock at ${lock}`);
    }
    await delay(LOCK_RETRY_DELAY_MS, undefined, { signal: options.signal });
  }

  // Renewal and reclamation compete for the same directory entry. Rename
  // publishes a new version atomically: either rmdir wins and renewal fails,
  // or a waiter using the old name can no longer remove the renewed lease.
  let renewedAt = Date.now();
  let pending: Promise<void> | undefined;
  const renew = () => {
    if (pending) return pending;
    const current = path.join(lock, owner);
    const next = `${process.pid}-${randomUUID()}`;
    const now = new Date(Date.now());
    pending = fs
      .utimes(current, now, now)
      .then(() => fs.rename(current, path.join(lock, next)))
      .then(() => {
        owner = next;
        renewedAt = now.getTime();
      })
      .finally(() => {
        pending = undefined;
      });
    return pending;
  };
  const renewal = setInterval(() => {
    void renew().catch(() => undefined);
  }, RENEW_MS);
  renewal.unref();
  try {
    options.signal?.throwIfAborted();
    return await callback(async () => {
      // A suspended process may resume before the timer callback executes.
      // Finish any outstanding renewal before authorizing a write.
      while (true) {
        if (pending || !isFresh(renewedAt, RENEW_MS)) await renew();
        const observed = owner;
        const entries = await fs.readdir(lock);
        if (pending || observed !== owner || !isFresh(renewedAt, RENEW_MS)) continue;
        if (!entries.includes(owner)) throw new Error('Lost cloud store lock');
        return;
      }
    });
  } finally {
    clearInterval(renewal);
    await pending?.catch(() => undefined);
    await releaseLock(lock, owner);
  }
}
