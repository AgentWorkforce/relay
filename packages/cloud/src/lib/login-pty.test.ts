import { describe, expect, it } from 'vitest';

import { selectInstalledNodePty } from './login-pty.js';

function missing(request: string): never {
  throw Object.assign(new Error(`Cannot find module '${request}'`), { code: 'MODULE_NOT_FOUND' });
}

describe('selectInstalledNodePty', () => {
  it('uses node-pty from the caller location when it is installed there', () => {
    const local = { name: 'local' };
    const cloud = () => {
      throw new Error('cloud lookup should not run');
    };
    expect(selectInstalledNodePty(() => local, cloud)).toBe(local);
  });

  it('loads node-pty from the cloud package when the bundle cannot see it', () => {
    const installed = { name: 'cloud' };
    expect(
      selectInstalledNodePty(
        () => missing('node-pty'),
        () => installed
      )
    ).toBe(installed);
  });

  it('does not search again when the installed module fails to load', () => {
    expect(() =>
      selectInstalledNodePty(
        () => {
          throw Object.assign(new Error('dlopen failed'), { code: 'ERR_DLOPEN_FAILED' });
        },
        () => {
          throw new Error('cloud lookup should not run');
        }
      )
    ).toThrow(/dlopen failed/);
  });

  it('reports a missing module when neither location has it', () => {
    expect(() =>
      selectInstalledNodePty(
        () => missing('node-pty'),
        () => missing('node-pty')
      )
    ).toThrow(/Cannot find module 'node-pty'/);
  });
});
