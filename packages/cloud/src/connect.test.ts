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
import { DEFAULT_REFRESH_TIMEOUT_MS } from './types.js';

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
  else delete (process.stdin as { isTTY?: boolean }).isTTY;
  if (ttyDescriptors.stdout) Object.defineProperty(process.stdout, 'isTTY', ttyDescriptors.stdout);
  else delete (process.stdout as { isTTY?: boolean }).isTTY;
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

  it('launches the ssh executable that passed the probe', async () => {
    const spawnLoginPty = vi.fn(() => ({
      write: vi.fn(),
      resize: vi.fn(),
      onData: vi.fn(),
      onExit: (cb: (status: { exitCode: number | null; signal: string | null }) => void) => {
        queueMicrotask(() => cb({ exitCode: 0, signal: null }));
      },
      kill: vi.fn(),
    }));
    mocks.ensureAuthenticated.mockResolvedValue({ token: 't' });
    mocks.authorizedApiFetch.mockResolvedValue({
      response: {
        ok: true,
        status: 200,
        statusText: 'OK',
        json: async () => ({
          sessionId: 'sess-1',
          remoteCommand: 'claude',
          ssh: { host: 'sandbox.example', port: 22, user: 'daytona', password: 'pw' },
        }),
      },
      auth: { token: 't' },
    });

    const timeout = vi.spyOn(AbortSignal, 'timeout');
    try {
      await expect(
        connectProvider({
          provider: 'claude',
          io: { log: vi.fn(), error: vi.fn() },
          runtime: {
            probeSystemOpenSsh: async () => ({
              executable: '/opt/openssh/bin/ssh',
              offersMlkem768x25519: true,
            }),
            spawnLoginPty,
            createAskpassScript: () => '/tmp/ar-askpass-missing-connect',
          },
        })
      ).rejects.toThrow(/did not complete/);
      expect(timeout).toHaveBeenCalledWith(DEFAULT_REFRESH_TIMEOUT_MS);
    } finally {
      timeout.mockRestore();
    }

    expect(spawnLoginPty.mock.calls[0]?.[0]).toBe('/opt/openssh/bin/ssh');
    const args = spawnLoginPty.mock.calls[0]?.[1] as string[];
    expect(args).toContain('ControlPath=none');
    expect(args.join(' ')).not.toContain('claude');
    const createCall = mocks.authorizedApiFetch.mock.calls.find((call) => call[1] === '/api/v1/cli/auth');
    expect(createCall).toBeDefined();
    expect(createCall?.[2]).not.toHaveProperty('signal');
    expect(createCall?.[3]).toBeUndefined();
    expect(mocks.authorizedApiFetch).toHaveBeenCalledWith(
      expect.anything(),
      '/api/v1/cli/auth/complete',
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify({ sessionId: 'sess-1', success: false }),
        signal: expect.any(AbortSignal),
      }),
      { retryAfterLoginTimeoutMs: DEFAULT_REFRESH_TIMEOUT_MS }
    );
  });

  it('marks the cloud session failed when the ssh session throws, and keeps that error', async () => {
    const original = new Error('askpass failed');
    mocks.ensureAuthenticated.mockResolvedValue({ token: 't' });
    mocks.authorizedApiFetch
      .mockResolvedValueOnce({
        response: {
          ok: true,
          status: 200,
          statusText: 'OK',
          json: async () => ({
            sessionId: 'sess-9',
            remoteCommand: 'claude',
            ssh: { host: 'sandbox.example', port: 22, user: 'daytona', password: 'pw' },
          }),
        },
        auth: { token: 't' },
      })
      .mockRejectedValueOnce(new Error('complete failed'));

    const timeout = vi.spyOn(AbortSignal, 'timeout');
    try {
      await expect(
        connectProvider({
          provider: 'claude',
          io: { log: vi.fn(), error: vi.fn() },
          runtime: {
            systemOpenSshOffersMlkem768x25519: async () => true,
            createAskpassScript: () => {
              throw original;
            },
          },
        })
      ).rejects.toBe(original);
      expect(timeout).toHaveBeenCalledWith(DEFAULT_REFRESH_TIMEOUT_MS);
    } finally {
      timeout.mockRestore();
    }

    expect(mocks.authorizedApiFetch).toHaveBeenLastCalledWith(
      expect.anything(),
      '/api/v1/cli/auth/complete',
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify({ sessionId: 'sess-9', success: false }),
        signal: expect.any(AbortSignal),
      }),
      { interactive: false }
    );
  });

  it('reports a rejected failure completion and still throws the ssh error', async () => {
    const original = new Error('askpass failed');
    const error = vi.fn();
    mocks.ensureAuthenticated.mockResolvedValue({ token: 't' });
    mocks.authorizedApiFetch
      .mockResolvedValueOnce({
        response: {
          ok: true,
          status: 200,
          statusText: 'OK',
          json: async () => ({
            sessionId: 'sess-9',
            remoteCommand: 'claude',
            ssh: { host: 'sandbox.example', port: 22, user: 'daytona', password: 'pw' },
          }),
        },
        auth: { token: 't' },
      })
      .mockResolvedValueOnce({
        response: {
          ok: false,
          status: 503,
          statusText: 'Service Unavailable',
          text: async () => JSON.stringify({ error: 'session still open' }),
        },
        auth: { token: 't' },
      });

    await expect(
      connectProvider({
        provider: 'claude',
        io: { log: vi.fn(), error },
        runtime: {
          systemOpenSshOffersMlkem768x25519: async () => true,
          createAskpassScript: () => {
            throw original;
          },
        },
      })
    ).rejects.toBe(original);

    expect(String(error.mock.calls)).toContain('session still open');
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
