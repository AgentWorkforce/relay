import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { create } from 'tar';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import { extractCodeSnapshot } from './cloud-worker-archive.js';

describe('extractCodeSnapshot', () => {
  let root: string;
  let archive: string;
  let out: string;

  beforeEach(() => {
    root = fs.mkdtempSync(path.join(os.tmpdir(), 'cloud-worker-archive-'));
    archive = path.join(root, 'code.tar.gz');
    out = path.join(root, 'out');
    fs.mkdirSync(path.join(root, 'src'));
    fs.mkdirSync(out);
  });

  afterEach(() => fs.rmSync(root, { recursive: true, force: true }));

  /** Packs with the options of `createTarball` in packages/cloud/src/workflows.ts. */
  async function pack(files: Record<string, Buffer>): Promise<number> {
    const cwd = path.join(root, 'src');
    for (const [name, content] of Object.entries(files)) fs.writeFileSync(path.join(cwd, name), content);
    const stream = create({ gzip: true, cwd, portable: true }, Object.keys(files));
    fs.writeFileSync(archive, Buffer.from(await new Response(stream).arrayBuffer()));
    return fs.statSync(archive).size;
  }

  it('unpacks a snapshot that compresses more than 1000:1', async () => {
    const zeros = Buffer.alloc(8 * 1024 * 1024);
    const packedBytes = await pack({ 'zeros.bin': zeros });
    expect(zeros.length / packedBytes).toBeGreaterThan(1000);

    await extractCodeSnapshot(archive, out);

    expect(fs.readFileSync(path.join(out, 'zeros.bin')).equals(zeros)).toBe(true);
  });

  it('refuses an archive that is not gzip', async () => {
    fs.writeFileSync(path.join(root, 'src', 'a.txt'), 'a');
    await create({ file: archive, cwd: path.join(root, 'src') }, ['a.txt']);

    await expect(extractCodeSnapshot(archive, out)).rejects.toThrow(
      'The code snapshot is not a gzip archive.'
    );

    expect(fs.readdirSync(out)).toEqual([]);
  });

  it('stops at the expanded-size limit, counted over all entries', async () => {
    await pack({ 'a.bin': Buffer.alloc(4096), 'b.bin': Buffer.alloc(4096) });

    await expect(extractCodeSnapshot(archive, out, 8192)).rejects.toThrow(
      'The code snapshot expands to more than 8192 bytes.'
    );

    expect(fs.existsSync(path.join(out, 'b.bin'))).toBe(false);
  });
});
