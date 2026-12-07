import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  ensureAuthenticated: vi.fn(),
  authorizedApiFetch: vi.fn(),
  connectDaytonaLocal: vi.fn(async () => ({ provider: 'daytona', success: true })),
}));

vi.mock('./auth.js', () => ({
  ensureAuthenticated: mocks.ensureAuthenticated,
  authorizedApiFetch: mocks.authorizedApiFetch,
}));

vi.mock('./connect-daytona-local.js', () => ({
  connectDaytonaLocal: mocks.connectDaytonaLocal,
}));

import { connectProvider, getProviderHelpText, normalizeProvider } from './connect.js';

const ttyDescriptors = {
  stdin: Object.getOwnPropertyDescriptor(process.stdin, 'isTTY'),
  stdout: Object.getOwnPropertyDescriptor(process.stdout, 'isTTY'),
};

function useTty(): void {
  Object.defineProperty(process.stdin, 'isTTY', { configurable: true, value: true });
  Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: true });
}

function restoreTty(): void {
  if (ttyDescriptors.stdin) Object.defineProperty(process.stdin, 'isTTY', ttyDescriptors.stdin);
  if (ttyDescriptors.stdout) Object.defineProperty(process.stdout, 'isTTY', ttyDescriptors.stdout);
}

describe('normalizeProvider', () => {
  it('maps friendly aliases to canonical provider ids', () => {
    expect(normalizeProvider('claude')).toBe('anthropic');
    expect(normalizeProvider('codex')).toBe('openai');
    expect(normalizeProvider('gemini')).toBe('google');
  });

  it('lowercases and trims unknown values without rewriting them', () => {
    expect(normalizeProvider('  Anthropic  ')).toBe('anthropic');
    expect(normalizeProvider('OpenAI')).toBe('openai');
    expect(normalizeProvider('something-new')).toBe('something-new');
  });
});

describe('connectProvider OpenSSH probe', () => {
  beforeEach(() => {
    mocks.ensureAuthenticated.mockReset();
    mocks.authorizedApiFetch.mockReset();
    mocks.connectDaytonaLocal.mockClear();
    useTty();
  });

  afterEach(() => {
    restoreTty();
  });

  it('refuses an incompatible client before requesting a sandbox', async () => {
    const probe = vi.fn(async () => false);

    await expect(
      connectProvider({
        provider: 'claude',
        io: { log: vi.fn(), error: vi.fn() },
        runtime: { systemOpenSshOffersMlkem768x25519: probe },
      })
    ).rejects.toThrow(/mlkem768x25519-sha256/);

    expect(probe).toHaveBeenCalledOnce();
    expect(mocks.ensureAuthenticated).not.toHaveBeenCalled();
    expect(mocks.authorizedApiFetch).not.toHaveBeenCalled();
  });

  it('probes OpenSSH before authenticating to Cloud', async () => {
    const order: string[] = [];
    const probe = vi.fn(async () => {
      order.push('probe');
      return true;
    });
    mocks.ensureAuthenticated.mockImplementation(async () => {
      order.push('auth');
      throw new Error('stop after auth');
    });

    await expect(
      connectProvider({
        provider: 'codex',
        io: { log: vi.fn(), error: vi.fn() },
        runtime: { systemOpenSshOffersMlkem768x25519: probe },
      })
    ).rejects.toThrow(/stop after auth/);

    expect(order).toEqual(['probe', 'auth']);
    expect(mocks.authorizedApiFetch).not.toHaveBeenCalled();
  });

  it('does not probe OpenSSH for the local Daytona flow', async () => {
    const probe = vi.fn(async () => false);

    const result = await connectProvider({
      provider: 'daytona',
      io: { log: vi.fn(), error: vi.fn() },
      runtime: { systemOpenSshOffersMlkem768x25519: probe },
    });

    expect(result).toEqual({ provider: 'daytona', success: true });
    expect(probe).not.toHaveBeenCalled();
    expect(mocks.ensureAuthenticated).not.toHaveBeenCalled();
  });
});

describe('getProviderHelpText', () => {
  it('lists known providers with their CLI aliases', () => {
    const help = getProviderHelpText();

    expect(help).toContain('anthropic (alias: claude)');
    expect(help).toContain('openai (alias: codex)');
    expect(help).toContain('google (alias: gemini)');
  });
});
