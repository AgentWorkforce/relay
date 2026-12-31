/**
 * Per-harness subscription usage a node reports under
 * `metadata.live.usage` of its `spawn:<harness>` capability. The bounds
 * mirror the relay-node emitter (`crates/relay-node/src/relay/spawn/usage.rs`):
 * anything it would never send is dropped, never thrown on.
 */

/** The most windows one harness reports (`MAX_WINDOWS`). */
export const MAX_USAGE_WINDOWS = 6;
/** The longest free-text field kept (`MAX_LABEL`), in Unicode scalar values. */
export const MAX_USAGE_LABEL = 64;

/** One rolling limit, such as Claude's five-hour or weekly window. */
export interface HarnessUsageWindow {
  window: string;
  /** 0 to 100. */
  used_percent: number;
  /** ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`), or null when the provider did not say. */
  resets_at: string | null;
}

/** One harness's reading, as relay-node sends it (fields this package uses only). */
export interface HarnessUsage {
  /** The fullest window, 0 to 100; 100 only when a window is used up. */
  used_percent: number;
  windows: HarnessUsageWindow[];
  /** A window is used up. */
  exhausted: boolean;
  /** When every exhausted window resets, the latest reset; null when unknown or not exhausted. */
  limited_until: string | null;
  plan?: string;
  observed_at: string;
}

type Raw = Record<string, unknown>;

function record(value: unknown): Raw | null {
  return value !== null && typeof value === 'object' && !Array.isArray(value) ? (value as Raw) : null;
}

function own(raw: Raw, key: string): unknown {
  return Object.hasOwn(raw, key) ? raw[key] : undefined;
}

/** A trimmed, non-blank label of at most `MAX_USAGE_LABEL` scalar values. */
function label(value: unknown): string | null {
  if (typeof value !== 'string' || value.trim() !== value || value === '') return null;
  return [...value].length <= MAX_USAGE_LABEL ? value : null;
}

function percent(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 && value <= 100 ? value : null;
}

const TIMESTAMP = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})Z$/;

/** relay-node's `to_rfc3339_opts(SecondsFormat::Secs, true)` form, and a real instant. */
function timestamp(value: unknown): string | null {
  if (typeof value !== 'string' || !TIMESTAMP.test(value)) return null;
  const at = new Date(value);
  return !Number.isNaN(at.getTime()) && at.toISOString() === value.replace('Z', '.000Z') ? value : null;
}

/** `null`/absent → null; anything else must be a valid timestamp (else `undefined` = malformed). */
function optionalTimestamp(value: unknown): string | null | undefined {
  return value === null || value === undefined ? null : (timestamp(value) ?? undefined);
}

function parseWindow(value: unknown): HarnessUsageWindow | null {
  const raw = record(value);
  if (!raw) return null;
  const window = label(own(raw, 'window'));
  const used = percent(own(raw, 'used_percent'));
  const resets = optionalTimestamp(own(raw, 'resets_at'));
  if (window === null || used === null || resets === undefined) return null;
  return { window, used_percent: used, resets_at: resets };
}

/**
 * One harness's `usage` object, or undefined when any field is outside what
 * relay-node sends. Unknown fields (`source`, `account`, `window_minutes`) are ignored.
 *
 * @param value The raw `metadata.live.usage` of one `spawn:<harness>` capability.
 * @returns The bounded reading, or undefined.
 */
export function parseHarnessUsageEntry(value: unknown): HarnessUsage | undefined {
  const raw = record(value);
  if (!raw) return undefined;
  const observedAt = timestamp(own(raw, 'observed_at'));
  const used = percent(own(raw, 'used_percent'));
  const exhausted = own(raw, 'exhausted');
  const limitedUntil = optionalTimestamp(own(raw, 'limited_until'));
  const rawWindows = own(raw, 'windows');
  const rawPlan = own(raw, 'plan');
  const plan = rawPlan === undefined || rawPlan === null ? undefined : label(rawPlan);
  if (
    observedAt === null ||
    used === null ||
    typeof exhausted !== 'boolean' ||
    limitedUntil === undefined ||
    plan === null ||
    !Array.isArray(rawWindows) ||
    rawWindows.length === 0 ||
    rawWindows.length > MAX_USAGE_WINDOWS ||
    // relay-node's invariants: 100 is reserved for a used-up window, and only a used-up harness has a reset.
    exhausted !== (used === 100) ||
    (!exhausted && limitedUntil !== null)
  )
    return undefined;
  const windows = rawWindows.map(parseWindow);
  if (windows.some((window) => window === null)) return undefined;
  return {
    used_percent: used,
    windows: windows as HarnessUsageWindow[],
    exhausted,
    limited_until: limitedUntil,
    ...(plan !== undefined ? { plan } : {}),
    observed_at: observedAt,
  };
}

/**
 * Usage keyed by harness name. Malformed entries are dropped, not thrown on.
 *
 * @param value `{ <harness>: <usage> }`, for example gathered from each
 *   `spawn:<harness>` capability's `metadata.live.usage`.
 * @returns The well-formed entries, or undefined when there are none.
 */
export function parseHarnessUsage(value: unknown): Record<string, HarnessUsage> | undefined {
  const raw = record(value);
  if (!raw) return undefined;
  const entries: Array<[string, HarnessUsage]> = [];
  for (const harness of Object.keys(raw)) {
    const usage = label(harness) === null ? undefined : parseHarnessUsageEntry(raw[harness]);
    if (usage) entries.push([harness, usage]);
  }
  // fromEntries defines own properties, so a `__proto__` key cannot reach the prototype.
  return entries.length ? Object.fromEntries(entries) : undefined;
}

/**
 * The reading for `harness`, looked up as an own property only.
 *
 * @param usage A candidate's usage map.
 * @param harness The requested harness.
 * @returns The reading, or undefined.
 */
export function usageFor(
  usage: Readonly<Record<string, HarnessUsage>> | undefined,
  harness: string | null | undefined
): HarnessUsage | undefined {
  return usage && harness && Object.hasOwn(usage, harness) ? usage[harness] : undefined;
}

/**
 * The harness's subscription is used up at `now`: `exhausted`, and
 * `limited_until` is absent or later than `now`.
 *
 * @param usage The harness's reading, if any.
 * @param now The caller's clock.
 * @returns True when a launch of this harness would hit the provider's limit.
 */
export function usageLimited(usage: HarnessUsage | undefined, now: Date): boolean {
  if (!usage?.exhausted) return false;
  if (usage.limited_until === null) return true;
  const until = Date.parse(usage.limited_until);
  return Number.isNaN(until) || until > now.getTime();
}
