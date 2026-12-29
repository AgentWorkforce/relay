import { open } from 'node:fs/promises';

/**
 * The longest spawn task a node accepts, in UTF-8 bytes. Mirrors
 * `MAX_TASK_BYTES` in `crates/relay-node/src/relay/spawn/wire.rs`, which is
 * Cloud's own limit. A longer task is placed and only then refused by the
 * node, so it is rejected here before anything is provisioned.
 */
export const MAX_TASK_BYTES = 8192;

export async function readTaskInput(
  task: unknown,
  taskFile: unknown,
  required = false
): Promise<string | undefined> {
  if (task !== undefined && taskFile !== undefined)
    throw new Error('Specify exactly one of --task or --task-file');
  if (task === undefined && taskFile === undefined) {
    if (required) throw new Error('Specify exactly one of --task or --task-file');
    return undefined;
  }
  const text = taskFile === undefined ? task : await readTaskFile(String(taskFile));
  if (typeof text !== 'string' || !text.trim()) throw new Error('Task must not be empty');
  validateTaskSize(text);
  return text;
}

/** Validate a task as the node receives it; recheck after anything is appended to it. */
export function validateTaskSize(text: string): void {
  validateTaskBytes(Buffer.byteLength(text, 'utf8'));
}

function validateTaskBytes(bytes: number): void {
  if (bytes > MAX_TASK_BYTES) {
    throw new Error(
      `Task exceeds ${MAX_TASK_BYTES} UTF-8 bytes, the most a node accepts for a spawn; use a brief file on the node and send a short pointer`
    );
  }
}

/**
 * Read a UTF-8 task file, never more than one byte past the limit: that is
 * enough to reject an oversized file without materializing all of it. Size is
 * checked before decoding, since the cut can split a character, and malformed
 * UTF-8 is rejected rather than replaced, so the agent never gets different text.
 */
async function readTaskFile(path: string): Promise<string> {
  const handle = await open(path, 'r');
  try {
    const maxBytes = MAX_TASK_BYTES + 1;
    const buffer = Buffer.alloc(maxBytes);
    let length = 0;
    while (length < maxBytes) {
      const { bytesRead } = await handle.read(buffer, length, maxBytes - length, null);
      if (bytesRead === 0) break;
      length += bytesRead;
    }
    validateTaskBytes(length);
    try {
      return new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(buffer.subarray(0, length));
    } catch {
      throw new Error(`Task file ${path} is not valid UTF-8`);
    }
  } finally {
    await handle.close();
  }
}
