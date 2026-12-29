import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it, expect } from 'vitest';
import { readTaskInput, validateTaskSize, MAX_TASK_BYTES } from './task-input.js';
describe('task input', () => {
  it('requires exactly one source for fleet, allows neither locally', async () => {
    await expect(readTaskInput(undefined, undefined, true)).rejects.toThrow('exactly one');
    await expect(readTaskInput('hi', 'brief.md')).rejects.toThrow('exactly one');
    expect(await readTaskInput(undefined, undefined)).toBeUndefined();
  });
  it('reads requester files without stripping whitespace or normalizing CRLF', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'relay-task-'));
    try {
      const file = join(dir, 'brief.md');
      await writeFile(file, '  héllo\r\nworld\n');
      expect(await readTaskInput(undefined, file, true)).toBe('  héllo\r\nworld\n');
      // A leading BOM is file text like any other, as it would be via --task.
      await writeFile(file, '﻿brief\n');
      expect(await readTaskInput(undefined, file, true)).toBe('﻿brief\n');
      await writeFile(file, '  ');
      await expect(readTaskInput(undefined, file)).rejects.toThrow('empty');
      await expect(readTaskInput(undefined, join(dir, 'missing'))).rejects.toThrow();
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
  // Only one byte past the limit is ever read, so an oversized or endless
  // --task-file fails cheaply instead of being materialized in memory.
  it.skipIf(process.platform === 'win32')(
    'reads at most one byte past the limit from a task file',
    async () => {
      await expect(readTaskInput(undefined, '/dev/zero')).rejects.toThrow('UTF-8 bytes');
    },
    2000
  );
  it('counts UTF-8 bytes', async () => {
    expect(await readTaskInput('a'.repeat(MAX_TASK_BYTES), undefined)).toHaveLength(MAX_TASK_BYTES);
    await expect(readTaskInput('é'.repeat(MAX_TASK_BYTES / 2 + 1), undefined)).rejects.toThrow(
      `${MAX_TASK_BYTES} UTF-8 bytes`
    );
  });
  // A node refuses a longer spawn task after it is placed (MAX_TASK_BYTES in
  // crates/relay-node/src/relay/spawn/wire.rs), so the CLI must not accept one.
  it('rejects a task the node would refuse, whatever the harness', async () => {
    expect(MAX_TASK_BYTES).toBe(8192);
    const atLimit = 'é'.repeat(MAX_TASK_BYTES / 2);
    const over = `${atLimit}a`;
    expect(await readTaskInput(atLimit, undefined, true)).toBe(atLimit);
    await expect(readTaskInput(over, undefined, true)).rejects.toThrow(`${MAX_TASK_BYTES} UTF-8 bytes`);
    expect(() => validateTaskSize(atLimit)).not.toThrow();
    expect(() => validateTaskSize(over)).toThrow('brief file on the node');
    const dir = await mkdtemp(join(tmpdir(), 'relay-task-'));
    try {
      const file = join(dir, 'brief.md');
      await writeFile(file, atLimit);
      expect(await readTaskInput(undefined, file, true)).toBe(atLimit);
      await writeFile(file, over);
      await expect(readTaskInput(undefined, file, true)).rejects.toThrow(`${MAX_TASK_BYTES} UTF-8 bytes`);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
  it('rejects a task file that is not valid UTF-8 instead of altering its text', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'relay-task-'));
    try {
      const file = join(dir, 'brief.md');
      await writeFile(file, Buffer.from([0x68, 0x69, 0xff, 0x0a]));
      await expect(readTaskInput(undefined, file)).rejects.toThrow('not valid UTF-8');
      // An oversized file whose cut lands inside a character is reported by
      // size, not as invalid UTF-8.
      await writeFile(file, 'é'.repeat(MAX_TASK_BYTES));
      await expect(readTaskInput(undefined, file)).rejects.toThrow('UTF-8 bytes');
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});
