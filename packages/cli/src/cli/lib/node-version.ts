export const MINIMUM_NODE_VERSION = '24.5.0';

/**
 * Fail before CLI initialization when Relay is run on an unsupported Node release.
 * The Bun standalone binary links Bun's TLS stack, not Node's OpenSSL, so the
 * Node.js floor does not apply to it.
 */
export function assertSupportedNodeVersion(
  version = process.versions.node,
  runtime: { node?: string; bun?: string } = process.versions
): void {
  if (runtime.bun) return;
  if (isBelowMinimum(version)) {
    throw new Error(
      `Agent Relay requires Node.js ${MINIMUM_NODE_VERSION} or newer (found ${version}). Upgrade Node.js before running agent-relay.`
    );
  }
}

function isBelowMinimum(version: string): boolean {
  const parsed = parseNodeVersion(version);
  const minimum = parseNodeVersion(MINIMUM_NODE_VERSION);
  if (!parsed || !minimum) return true;
  for (let index = 0; index < 3; index += 1) {
    const found = parsed[index] ?? 0;
    const required = minimum[index] ?? 0;
    if (found !== required) return found < required;
  }
  return false;
}

function parseNodeVersion(version: string): [number, number, number] | null {
  const match = /^(\d+)\.(\d+)\.(\d+)/.exec(version);
  if (!match) return null;
  return [Number(match[1]), Number(match[2]), Number(match[3])];
}
