import { createRequire } from 'node:module';

/**
 * This package's version. Read from `package.json` only when run from source:
 * `scripts/write-version.mjs` puts the version itself in the built file, since
 * in a bundle `../package.json` would be the host's.
 */
export const PACKAGE_VERSION: string = (
  createRequire(import.meta.url)('../package.json') as { version: string }
).version;
