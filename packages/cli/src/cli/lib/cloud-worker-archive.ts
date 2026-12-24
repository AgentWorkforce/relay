import { open } from 'node:fs/promises';

import { extract } from 'tar';

/** Largest expanded size of one code snapshot. */
export const MAX_SNAPSHOT_BYTES = 8 * 1024 ** 3;

// Snapshots are gzip, and DEFLATE cannot expand data more than 1032:1. tar's
// default limit of 1000 is below that, so it rejects valid snapshots of highly
// compressible files. This accepts all gzip data.
const MAX_DECOMPRESSION_RATIO = 1100;

const TAR_HEADER_BYTES = 512;

/** tar also reads plain tar, which has no ratio limit, and other codecs. */
async function assertGzip(file: string): Promise<void> {
  const handle = await open(file);
  try {
    const { bytesRead, buffer } = await handle.read(Buffer.alloc(2), 0, 2, 0);
    if (bytesRead < 2 || buffer[0] !== 0x1f || buffer[1] !== 0x8b) {
      throw new Error('The code snapshot is not a gzip archive.');
    }
  } finally {
    await handle.close();
  }
}

/** Unpack a code snapshot made by `createTarball` in `@agent-relay/cloud`. */
export async function extractCodeSnapshot(
  file: string,
  cwd: string,
  maxBytes = MAX_SNAPSHOT_BYTES
): Promise<void> {
  await assertGzip(file);
  let expandedBytes = 0;
  await extract({
    file,
    cwd,
    strict: true,
    preservePaths: false,
    maxDecompressionRatio: MAX_DECOMPRESSION_RATIO,
    // Runs before an entry is written, so an oversized one never reaches disk.
    filter: (_path, entry) => {
      expandedBytes += TAR_HEADER_BYTES + entry.size;
      if (expandedBytes > maxBytes) {
        throw new Error(`The code snapshot expands to more than ${maxBytes} bytes.`);
      }
      return true;
    },
  });
}
