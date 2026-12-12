import type { spawn } from 'node:child_process';
import type { WorkerWorkflowPayload } from '@agent-relay/cloud';
import { withoutCfAccessSecrets } from './cf-access.js';
import type { WorkerEnrollmentTokenStream } from './cloud-worker-enrollment-token.js';

type ExitFn = (code: number) => never;

/** Injectable host services shared by worker commands and assignment runtimes. */
export interface CloudWorkerDependencies {
  log: (...args: unknown[]) => void;
  error: (...args: unknown[]) => void;
  exit: ExitFn;
  env: NodeJS.ProcessEnv;
  spawnProcess: typeof spawn;
  now: () => Date;
  cwd: () => string;
  fetchImpl: typeof fetch;
  stdin?: WorkerEnrollmentTokenStream;
  resolveAgentRelayCliEntrypoint: () => string;
}

/**
 * Build the per-assignment environment without mutating inherited host settings.
 * @param payload - Bound worker assignment and per-run secrets.
 * @param deps - Injected host environment.
 * @param cliCredentialEnv - Private materialized login directories taking precedence.
 * @returns The child environment with per-run identity and supported SDK settings.
 */
export function buildWorkerRuntimeEnv(
  payload: WorkerWorkflowPayload,
  deps: CloudWorkerDependencies,
  cliCredentialEnv: Record<string, string> = {}
): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = {
    // The host's Cloudflare Access token is the CLI's, not the assignment's
    // (relay-node strips it from agents the same way).
    ...withoutCfAccessSecrets(deps.env),
    ...payload.envSecrets,
    // Materialised subscription logins (CODEX_HOME/GROK_HOME pointing into the
    // run dir) win over anything inherited or delivered under those names.
    ...cliCredentialEnv,
    AGENT_RELAY_CLOUD_WORKER_RUN_ID: payload.runId,
    RELAY_WORKSPACE_ID: payload.relayWorkspaceId,
    RELAY_API_KEY: payload.relaycastApiKey,
    RELAYCAST_API_KEY: payload.relaycastApiKey,
    ...(payload.relaycastBaseUrl ? { RELAYCAST_BASE_URL: payload.relaycastBaseUrl } : {}),
  };
  // Without a per-run Relayfile credential, set neither: an empty
  // RELAYFILE_TOKEN would look configured to the SDK and fail its first call.
  if (payload.relayfileUrl && payload.relayfileToken) {
    env.RELAYFILE_URL = payload.relayfileUrl;
    env.RELAYFILE_TOKEN = payload.relayfileToken;
  } else {
    delete env.RELAYFILE_URL;
    delete env.RELAYFILE_TOKEN;
  }
  if (payload.fileType === 'ts') {
    const [major, minor] = process.versions.node.split('.').map(Number);
    if (!process.versions.bun && (major! < 22 || (major === 22 && minor! < 12))) {
      throw new Error('Authored worker assignments require Node.js 22.12 or newer, or Bun.');
    }
    // Node 22.14 needs this opt-in to import .flow.ts. Keep it scoped to
    // this assignment and inherited by the standalone Bun CLI's SDK Node child.
    env.NODE_OPTIONS = `${env.NODE_OPTIONS ?? ''} --experimental-strip-types`.trim();
  }
  return env;
}
