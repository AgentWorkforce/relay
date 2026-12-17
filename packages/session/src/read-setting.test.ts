import { describe, expect, it } from 'vitest';
import { readSetting } from './read-setting.js';

describe('readSetting', () => {
  it('trims values and ignores blanks and unresolved templates', () => {
    expect(readSetting('  value  ')).toBe('value');
    expect(readSetting(undefined)).toBeUndefined();
    expect(readSetting('   ')).toBeUndefined();
    expect(readSetting(' ${SETTING} ')).toBeUndefined();
    expect(readSetting('prefix-${SETTING}')).toBeUndefined();
    expect(readSetting('${SETTING:-${FALLBACK}}')).toBeUndefined();
  });
});
