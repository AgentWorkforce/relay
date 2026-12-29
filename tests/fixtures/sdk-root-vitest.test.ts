import { readFileSync } from 'node:fs';
import { expect, it } from 'vitest';

it('lets the root vitest suite collect packages/sdk tests', () => {
  const config = readFileSync(new URL('../../vitest.config.ts', import.meta.url), 'utf8');
  const excludeBlock = config.match(/exclude:\s*\[([\s\S]*?)\]/);
  expect(excludeBlock?.[1] ?? '').not.toMatch(/packages\/sdk\/\*\*/);
  expect(config).toMatch(/packages\/\*\*\/src\/\*\*\/\*\.test\.mts/);
});
