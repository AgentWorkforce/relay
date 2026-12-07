import { describe, expect, it } from 'vitest';

import { assertSupportedNodeVersion, MINIMUM_NODE_VERSION } from './node-version.js';

describe('Node runtime baseline', () => {
  it('accepts Node.js 24.5.0 and newer', () => {
    expect(MINIMUM_NODE_VERSION).toBe('24.5.0');
    expect(() => assertSupportedNodeVersion('24.5.0')).not.toThrow();
    expect(() => assertSupportedNodeVersion('24.23.0')).not.toThrow();
    expect(() => assertSupportedNodeVersion('25.0.0')).not.toThrow();
  });

  it('rejects releases below 24.5.0, including ones without X25519MLKEM768', () => {
    expect(() => assertSupportedNodeVersion('22.14.0')).toThrow(/requires Node\.js 24\.5\.0 or newer/);
    expect(() => assertSupportedNodeVersion('24.4.1')).toThrow(/requires Node\.js 24\.5\.0 or newer/);
    expect(() => assertSupportedNodeVersion('22.0.0')).toThrow(/requires Node\.js 24\.5\.0 or newer/);
    expect(() => assertSupportedNodeVersion('20.19.0')).toThrow(/requires Node\.js 24\.5\.0 or newer/);
  });

  it('rejects malformed versions with upgrade guidance', () => {
    expect(() => assertSupportedNodeVersion('unknown')).toThrow(/Upgrade Node\.js/);
    expect(() => assertSupportedNodeVersion('24')).toThrow(/Upgrade Node\.js/);
  });

  it('does not apply the Node.js floor to the Bun standalone runtime', () => {
    expect(() => assertSupportedNodeVersion('22.14.0', { bun: '1.3.14' })).not.toThrow();
  });
});
