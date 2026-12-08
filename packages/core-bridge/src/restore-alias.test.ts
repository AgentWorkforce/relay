import { expect, it, vi } from 'vitest';
import { restoreAlias } from './restore-alias.js';

it('propagates unsupported restore without retrying by name', async () => {
  const error = new Error('method not found');
  const call = vi.fn().mockRejectedValue(error);
  const target = { kind: 'codex', id: 'session-id' };
  await expect(restoreAlias({ call }, target, 'fence', 'alias')).rejects.toBe(error);
  expect(call.mock.calls).toEqual([
    ['agents.restore_alias', { target, registration_fence: 'fence', new_name: 'alias' }],
  ]);
});
