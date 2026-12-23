import { describe, expect, it } from 'vitest';
import {
  alternativesFor,
  assessMemory,
  DEFAULT_MEMORY_POLICY,
  GIB,
  memoryLowMessage,
  memoryRefusal,
  MemoryPolicyError,
  parseBytes,
  parseHarnessUsage,
  parseMemoryPolicy,
  rankCandidates,
  type HarnessUsage,
  type PlacementCandidate,
} from './index.js';
import { GOLDEN_FIXTURES, type GoldenFixture } from './fixtures.js';

type Raw = Record<string, unknown>;
const record = (value: unknown): Raw | null =>
  value && typeof value === 'object' && !Array.isArray(value) ? (value as Raw) : null;
const num = (value: unknown): number | null =>
  typeof value === 'number' && Number.isFinite(value) ? value : null;

/** The reference adapter: what each control plane's own adapter must agree with. */
function candidateFrom(node: Raw, fixture: GoldenFixture): PlacementCandidate {
  const capabilities = (node.capabilities as Raw[]).map(record).filter((c): c is Raw => !!c);
  const configured = capabilities
    .map((c) => record(record(c.metadata)?.configured))
    .filter((c): c is Raw => !!c);
  const lives = capabilities.map((c) => record(record(c.metadata)?.live)).filter((c): c is Raw => !!c);
  const newest = [...lives].sort((a, b) =>
    String(b.observed_at ?? '').localeCompare(String(a.observed_at ?? ''))
  )[0];
  const resources = record(newest?.resources);
  const owner = fixture.owners[String(node.id)];
  const kind = configured.some((c) => c.node_kind === 'desktop') ? 'desktop' : 'broker';
  return {
    id: String(node.id),
    kind,
    allowed: owner ? owner.userId === fixture.userId : kind === 'broker',
    isYours: owner?.userId === fixture.userId,
    harnesses: capabilities.map((c) => String(c.name).slice('spawn:'.length)),
    repositories: [...new Set(configured.flatMap((c) => (c.repositories as string[]) ?? []))],
    maxAgents: node.max_agents as number,
    activeAgents: node.active_agents as number,
    reservedAgents: node.reserved_agents as number,
    utilization: null,
    load1m: num(resources?.load_1m),
    cpus: num(resources?.cpus),
    memory: {
      availableBytes: num(resources?.memory_available_bytes),
      totalBytes: num(resources?.memory_total_bytes),
      observedAt: typeof newest?.observed_at === 'string' ? newest.observed_at : null,
    },
    nodeFloorBytes: configured.map((c) => num(c.memory_floor_bytes)).find((v) => v !== null) ?? null,
    pendingLaunches: fixture.pendingLaunches?.[String(node.id)] ?? 0,
  };
}

describe('golden fixtures', () => {
  for (const fixture of GOLDEN_FIXTURES) {
    it(fixture.name, () => {
      const policy = parseMemoryPolicy(fixture.settings);
      const ranked = rankCandidates(
        fixture.nodes.map((node) => candidateFrom(node, fixture)),
        { harness: fixture.harness, policy, now: new Date(fixture.now) }
      );
      expect(ranked.map((entry) => entry.candidate.id)).toEqual(fixture.expected.order);
      for (const entry of ranked) {
        const { tier, admissible, reason } = entry.memory;
        expect({ tier, admissible, reason }, entry.candidate.id).toEqual(
          fixture.expected.memory[entry.candidate.id]
        );
      }
      const refusal = fixture.expected.refusal;
      if (refusal) {
        const target = ranked.find((entry) => entry.candidate.id === refusal.target)!;
        expect(memoryRefusal(target, policy) !== null).toBe(refusal.memoryLow);
        expect(
          alternativesFor(ranked, fixture.harness ?? 'claude', {
            id: refusal.target,
            repositories: target.candidate.repositories,
          }).map((entry) => entry.candidate.id)
        ).toEqual(refusal.alternatives);
      }
    });
  }
});

const base: PlacementCandidate = {
  id: 'n',
  kind: 'desktop',
  allowed: true,
  isYours: true,
  harnesses: ['claude'],
  repositories: [],
  maxAgents: 0,
  activeAgents: 0,
  reservedAgents: 0,
  utilization: null,
  load1m: 1,
  cpus: 4,
  memory: { availableBytes: 2.5 * GIB, totalBytes: 16 * GIB, observedAt: '2026-11-19T12:00:00.000Z' },
};
const now = new Date('2026-11-19T12:00:05.000Z');

describe('assessMemory', () => {
  it('reports the worked example from the spec', () => {
    const memory = assessMemory(base, 'claude', DEFAULT_MEMORY_POLICY, now);
    expect(memory).toMatchObject({
      tier: 'low',
      reason: 'available',
      floor_bytes: 2 * GIB,
      need_bytes: 1.5 * GIB,
      agents_fit: 0,
      memory_cap: 14,
      age_seconds: 5,
      fresh: true,
    });
    expect(memoryLowMessage('studio', 'claude', memory)).toBe(
      'Node "studio" has 2.5 GB free; launching claude needs 1.5 GB on top of the 2 GB it keeps free.'
    );
  });

  it('gives a harness named like an Object member the default budget', () => {
    for (const harness of ['constructor', 'toString', '__proto__']) {
      expect(assessMemory(base, harness, DEFAULT_MEMORY_POLICY, now)).toMatchObject({
        need_bytes: 1.5 * GIB,
        tier: 'low',
      });
    }
  });

  it('fails open on unparseable or absent samples', () => {
    for (const memory of [
      null,
      { ...base.memory!, observedAt: 'yesterday' },
      { ...base.memory!, availableBytes: null },
    ]) {
      expect(assessMemory({ ...base, memory }, 'claude', DEFAULT_MEMORY_POLICY, now)).toMatchObject({
        tier: 'unknown',
        admissible: true,
      });
    }
  });

  it('limits agents_fit by free slots and the density cap', () => {
    const roomy = { ...base, memory: { ...base.memory!, availableBytes: 14 * GIB } };
    expect(assessMemory(roomy, 'codex', DEFAULT_MEMORY_POLICY, now).agents_fit).toBe(12);
    expect(
      assessMemory({ ...roomy, maxAgents: 5, activeAgents: 2 }, 'codex', DEFAULT_MEMORY_POLICY, now)
        .agents_fit
    ).toBe(3);
    expect(assessMemory({ ...roomy, activeAgents: 10 }, 'codex', DEFAULT_MEMORY_POLICY, now).agents_fit).toBe(
      4
    );
  });
});

describe('rankCandidates', () => {
  it('does not admit a node that lacks the named harness', () => {
    const roomy = { ...base, memory: { ...base.memory!, availableBytes: 40 * GIB, totalBytes: 64 * GIB } };
    const policy = parseMemoryPolicy({ mode: 'rank' });
    const ranked = rankCandidates(
      [
        { ...roomy, id: 'codex-only', harnesses: ['codex'] },
        { ...base, id: 'claude-low' },
        { ...roomy, id: 'claude-ok' },
      ],
      { harness: 'claude', policy, now }
    );
    expect(ranked.map((entry) => [entry.candidate.id, entry.admissible])).toEqual([
      ['claude-ok', true],
      ['codex-only', false],
      ['claude-low', false],
    ]);
  });
});

describe('harness usage', () => {
  const roomy: PlacementCandidate = {
    ...base,
    memory: { ...base.memory!, availableBytes: 40 * GIB, totalBytes: 64 * GIB },
  };
  const reading = (used: number, extra: Partial<HarnessUsage> = {}): HarnessUsage => ({
    used_percent: used,
    windows: [{ window: 'weekly', used_percent: used, resets_at: '2026-11-20T00:00:00Z' }],
    exhausted: used === 100,
    limited_until: null,
    observed_at: '2026-11-19T12:00:00Z',
    ...extra,
  });
  const ids = (ranked: ReturnType<typeof rankCandidates>) =>
    ranked.map((entry) => [entry.candidate.id, entry.admissible]);

  for (const mode of ['off', 'rank'] as const) {
    const policy = parseMemoryPolicy({ mode });

    it(`${mode}: an exhausted subscription until later is not admissible and ranks last`, () => {
      const exhausted = reading(100, { limited_until: '2026-11-19T13:00:00Z' });
      const ranked = rankCandidates(
        [
          { ...roomy, id: 'used-up', usage: { claude: exhausted } },
          { ...roomy, id: 'no-room', maxAgents: 1, activeAgents: 1 },
          { ...roomy, id: 'fresh' },
        ],
        { harness: 'claude', policy, now }
      );
      expect(ids(ranked)).toEqual([
        ['fresh', true],
        ['no-room', false],
        ['used-up', false],
      ]);
      expect(ranked.map((entry) => entry.limited)).toEqual([false, false, true]);
      // No limited_until: limited until a reading says otherwise.
      const open = rankCandidates([{ ...roomy, usage: { claude: reading(100) } }], {
        harness: 'claude',
        policy,
        now,
      });
      expect(open[0]).toMatchObject({ admissible: false, limited: true });
    });

    it(`${mode}: a limit that has passed is admissible`, () => {
      const passed = reading(100, { limited_until: '2026-11-19T12:00:05Z' });
      const ranked = rankCandidates([{ ...roomy, usage: { claude: passed } }], {
        harness: 'claude',
        policy,
        now,
      });
      expect(ranked[0]).toMatchObject({ admissible: true, limited: false });
    });

    it(`${mode}: lower use ranks first, unknown counts as 0%, other harnesses are ignored`, () => {
      const ranked = rankCandidates(
        [
          { ...roomy, id: 'high', usage: { claude: reading(80) } },
          { ...roomy, id: 'codex-out', usage: { codex: reading(100), claude: reading(30) } },
          { ...roomy, id: 'unknown', usage: { codex: reading(100) } },
          { ...roomy, id: 'low', usage: { claude: reading(10) } },
        ],
        { harness: 'claude', policy, now }
      );
      expect(ids(ranked)).toEqual([
        ['unknown', true],
        ['low', true],
        ['codex-out', true],
        ['high', true],
      ]);
    });
  }

  it('leaves the order alone without usage or a named harness', () => {
    const policy = parseMemoryPolicy({ mode: 'rank' });
    const candidates = [
      { ...roomy, id: 'a', usage: { claude: reading(100) } },
      { ...roomy, id: 'b' },
    ];
    expect(ids(rankCandidates(candidates, { harness: null, policy, now }))).toEqual([
      ['a', true],
      ['b', true],
    ]);
  });

  it('parses what relay-node sends and drops what it never would', () => {
    const sent = {
      observed_at: '2026-11-30T09:00:00Z',
      source: 'claude-oauth-usage',
      plan: 'max',
      account: 'acct_1',
      used_percent: 100,
      exhausted: true,
      limited_until: '2026-11-30T20:00:00Z',
      windows: [
        { window: 'five_hour', used_percent: 12, resets_at: '2026-11-30T12:00:00Z' },
        { window: 'weekly', used_percent: 100, resets_at: '2026-11-30T20:00:00Z', window_minutes: 10080 },
      ],
    };
    const ok = {
      used_percent: 12,
      exhausted: false,
      limited_until: null,
      observed_at: sent.observed_at,
      windows: [{ window: 'weekly', used_percent: 12, resets_at: null }],
    };
    const windows = (n: number) =>
      Array.from({ length: n }, (_, i) => ({ window: `w${i}`, used_percent: 1, resets_at: null }));
    const bad: unknown[] = [
      null,
      'full',
      [],
      { ...ok, used_percent: 100.1 },
      { ...ok, used_percent: -1 },
      { ...ok, used_percent: Number.NaN },
      { ...ok, used_percent: '12' },
      { ...ok, exhausted: 'false' },
      { ...ok, exhausted: true },
      { ...ok, limited_until: '2026-11-30T20:00:00Z' },
      { ...ok, observed_at: undefined },
      { ...ok, observed_at: '2026-11-30T09:00:00.000Z' },
      { ...ok, observed_at: '2026-11-30T09:00:00+00:00' },
      { ...ok, observed_at: '2026-02-30T09:00:00Z' },
      { ...ok, plan: 'p'.repeat(65) },
      { ...ok, plan: ' max' },
      { ...ok, plan: 7 },
      { ...ok, windows: [] },
      { ...ok, windows: windows(7) },
      { ...ok, windows: [{ window: '', used_percent: 1, resets_at: null }] },
      { ...ok, windows: [{ window: 'w'.repeat(65), used_percent: 1, resets_at: null }] },
      { ...ok, windows: [{ window: 'weekly', used_percent: 101, resets_at: null }] },
      { ...ok, windows: [{ window: 'weekly', used_percent: 1, resets_at: 'tomorrow' }] },
      { ...ok, windows: [null] },
    ];
    const parsed = parseHarnessUsage({
      claude: sent,
      codex: ok,
      ...Object.fromEntries(bad.map((value, i) => [`bad${i}`, value])),
      '': ok,
    });
    expect(parsed).toEqual({
      claude: {
        observed_at: sent.observed_at,
        plan: 'max',
        used_percent: 100,
        exhausted: true,
        limited_until: sent.limited_until,
        windows: [
          { window: 'five_hour', used_percent: 12, resets_at: '2026-11-30T12:00:00Z' },
          { window: 'weekly', used_percent: 100, resets_at: '2026-11-30T20:00:00Z' },
        ],
      },
      codex: ok,
    });
    expect(
      parseHarnessUsage({ ok: { ...ok, windows: windows(6), plan: 'é'.repeat(64) } })?.ok?.windows
    ).toHaveLength(6);
    expect(parseHarnessUsage(JSON.parse(`{"__proto__": ${JSON.stringify(ok)}}`))).toEqual({
      ['__proto__']: ok,
    });
    expect(Object.getPrototypeOf(parseHarnessUsage(JSON.parse(`{"__proto__": ${JSON.stringify(ok)}}`)))).toBe(
      Object.prototype
    );
    for (const value of [undefined, null, [], 'x', { claude: null }])
      expect(parseHarnessUsage(value)).toBeUndefined();
  });
});

describe('parseMemoryPolicy', () => {
  it('parses every setting', () => {
    const policy = parseMemoryPolicy({
      mode: 'ENFORCE',
      floor: 'desktop=3GiB/12.5%',
      harnessMemory: 'claude=2GiB,muse=512MiB',
      agentMemory: '768MiB',
      densityCapsConfigured: 'true',
      freshSeconds: '60',
    });
    expect(policy.mode).toBe('enforce');
    expect(policy.floor.desktop).toEqual({ bytes: 3 * GIB, fraction: 0.125 });
    expect(policy.floor.broker).toEqual(DEFAULT_MEMORY_POLICY.floor.broker);
    expect(policy.harnessNeedBytes).toMatchObject({ claude: 2 * GIB, muse: 512 * 1024 ** 2, codex: GIB });
    expect(policy.agentSteadyBytes).toBe(768 * 1024 ** 2);
    expect(policy.densityCapsConfigured).toBe(true);
    expect(policy.freshSeconds).toBe(60);
    expect(Object.isFrozen(policy)).toBe(true);
  });

  it('keeps defaults for empty settings', () => {
    expect(parseMemoryPolicy({ mode: '', floor: ' ' })).toEqual(DEFAULT_MEMORY_POLICY);
  });

  it.each([
    [{ mode: 'strict' }, 'mode'],
    [{ floor: 'laptop=1GiB/5%' }, 'floor'],
    [{ floor: 'desktop=1GiB' }, 'floor'],
    [{ floor: 'desktop=1GiB/100%' }, 'floor'],
    [{ harnessMemory: 'Claude=1GiB' }, 'harnessMemory'],
    [{ harnessMemory: 'claude=0' }, 'harnessMemory'],
    [{ harnessMemory: 'claude' }, 'harnessMemory'],
    [{ agentMemory: 'lots' }, 'agentMemory'],
    [{ densityCapsConfigured: 'yes' }, 'densityCapsConfigured'],
    [{ freshSeconds: '0' }, 'freshSeconds'],
    [{ freshSeconds: '4.5' }, 'freshSeconds'],
  ])('refuses %j', (settings, setting) => {
    expect(() => parseMemoryPolicy(settings)).toThrow(MemoryPolicyError);
    try {
      parseMemoryPolicy(settings);
    } catch (error) {
      expect((error as MemoryPolicyError).setting).toBe(setting);
    }
  });

  it('parses sizes', () => {
    expect(parseBytes('1.5GiB')).toBe(1.5 * GIB);
    expect(parseBytes('2GB')).toBe(2e9);
    expect(parseBytes('4096')).toBe(4096);
    expect(parseBytes('1.5')).toBeNull();
    expect(parseBytes('-1GiB')).toBeNull();
    expect(parseBytes('1TiB')).toBeNull();
    expect(parseBytes(' 1.5 GiB ')).toBe(1.5 * GIB);
    // Long whitespace runs are trimmed or refused, never backtracked over (CodeQL js/polynomial-redos).
    const started = Date.now();
    expect(parseBytes('0' + '\t'.repeat(50_000) + 'x')).toBeNull();
    expect(parseBytes('0' + '\t'.repeat(50_000))).toBe(0);
    expect(Date.now() - started).toBeLessThan(100);
    expect(parseBytes('1 constructor')).toBeNull();
  });
});
