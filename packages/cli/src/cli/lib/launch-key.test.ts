import { describe, expect, it } from 'vitest';

import { launchKeyMissing } from './launch-key.js';

describe('launchKeyMissing', () => {
  it('names an unusable launch key only when no valid launch key exists', () => {
    expect(launchKeyMissing({ RELAY_WORKSPACE_KEY: '${MISSING}' })).toBe('RELAY_WORKSPACE_KEY');
    expect(launchKeyMissing({ RELAY_API_KEY: '' })).toBe('RELAY_API_KEY');
    expect(launchKeyMissing({ RELAY_AGENT_TOKEN: '${MISSING}' })).toBe('RELAY_AGENT_TOKEN');
    expect(launchKeyMissing({ RELAY_AGENT_TOKEN: '   ' })).toBe('RELAY_AGENT_TOKEN');
    expect(launchKeyMissing({ RELAY_WORKSPACE_KEY: '${MISSING}', RELAY_AGENT_TOKEN: 'at_live_valid' })).toBe(
      'RELAY_WORKSPACE_KEY'
    );
    expect(launchKeyMissing({ RELAY_WORKSPACE_KEY: 'valid', RELAY_API_KEY: '' })).toBeUndefined();
    expect(launchKeyMissing({})).toBeUndefined();
  });
});
