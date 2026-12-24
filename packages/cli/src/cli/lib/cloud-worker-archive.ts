import { extract } from 'tar';

/** Largest expanded size of one code snapshot. */
export const MAX_SNAPSHOT_BYTES = 8 * 1024 ** 3;

// Snapshots are gzip, and DEFLATE cannot expand data more than 1032:1. tar's
// default limit of 1000 is below that, so it rejects valid snapshots of highly
// compressible files. This accepts all gzip data and still bounds other codecs.
const MAX_DECOMPRESSION_RATIO = 1100;

const TAR_HEADER_BYTES = 512;

/** Unpack a code snapshot made by `createTarball` in `@agent-relay/cloud`. */
export async function extractCodeSnapshot(
  file: string,
  cwd: string,
  maxBytes = MAX_SNAPSHOT_BYTES
): Promise<void> {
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
