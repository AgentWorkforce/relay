import { execFileSync } from 'node:child_process';
import { readdirSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { expect, it } from 'vitest';

const REPO_ROOT = fileURLToPath(new URL('../..', import.meta.url));
const SDK_SRC = path.join(REPO_ROOT, 'packages/sdk/src');
const VITEST_BIN = path.join(REPO_ROOT, 'node_modules/vitest/vitest.mjs');

function listSdkTestFiles(directory: string): string[] {
  const files: string[] = [];
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const fullPath = path.join(directory, entry.name);
    if (entry.isDirectory()) {
      files.push(...listSdkTestFiles(fullPath));
      continue;
    }
    if (entry.name.endsWith('.test.ts') || entry.name.endsWith('.test.mts')) {
      files.push(path.relative(REPO_ROOT, fullPath).split(path.sep).join('/'));
    }
  }
  return files.sort();
}

function listCollectedSdkFiles(): string[] {
  let listed = '';
  try {
    listed = execFileSync(process.execPath, [VITEST_BIN, 'list', 'packages/sdk', '--filesOnly'], {
      cwd: REPO_ROOT,
      encoding: 'utf8',
      timeout: 30_000,
    });
  } catch (error) {
    listed =
      error && typeof error === 'object' && 'stdout' in error && typeof error.stdout === 'string'
        ? error.stdout
        : '';
  }
  return listed
    .split('\n')
    .map((line) => line.trim())
    .filter((line) => line.startsWith('packages/sdk/'))
    .sort();
}

it('lets the root vitest suite collect packages/sdk tests', () => {
  const expected = listSdkTestFiles(SDK_SRC);
  expect(expected).toContain('packages/sdk/src/__tests__/relaycast-translate.test.ts');
  expect(expected).toContain('packages/sdk/src/messaging/placement.test.mts');
  expect(listCollectedSdkFiles()).toEqual(expected);
});
