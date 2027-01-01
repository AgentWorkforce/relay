import { createHash, randomUUID } from 'node:crypto';
import { mkdir, readFile, writeFile, rename, lstat, rm, open, chmod, readdir } from 'node:fs/promises';
import path from 'node:path';
import type { ExecuteWorkerAssignment, WorkerWorkflowPayload } from '@agent-relay/cloud';
import { buildApiUrl, cloudWorkerStateDir } from '@agent-relay/cloud';
import { buildWorkerRuntimeEnv, type CloudWorkerDependencies } from './cloud-worker-runtime-env.js';
import {
  HostedCommandNotStartedError,
  supportsHostedRuntime,
  HostedStopUnconfirmedError,
  runHostedCommand,
  startHostedJournalDaemon,
} from './cloud-worker-hosted-process.js';
import {
  hasLinkedSurface,
  prepareWorkerAuthoredRuntime,
  restoreWorkerSurface,
  UNRECORDED_SURFACE_VERSION,
} from './cloud-worker-authored-runtime.js';
import { resolveAgentRelayCliChildCommand } from './agent-relay-cli-reentry.js';
import {
  cliLoginHome,
  hasBoundCliLogin,
  materializeCliCredentials,
  removeLoginHome,
  writeBackCliCredentials,
  type MaterializedCliCredentials,
} from './cloud-worker-cli-credentials.js';

const UUID = /^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$/i;
const ENGINE = /^[A-Za-z0-9_-]{1,128}$/;
type Report = Record<string, unknown> & {
  runId?: string;
  humanWait?: { waitId: string; question: string; to: string };
};
type Receipt = {
  identity: string;
  phase: 'prepared' | 'running' | 'settled';
  report?: Report;
  answer?: { waitId: string; answer: boolean; answeredBy: string };
  repositoryRemote?: string;
  pendingRepositoryRemote?: string;
  /** Surface the worker linked into this run; a resume needs the same one. */
  surfaceVersion?: string;
  loginFiles?: Array<{ credentialId: string; cli: string; name: string }>;
  loginWriteBackFailed?: string[];
  runtimeStopped?: boolean;
  cleanupWarnings?: string[];
  cleanupPending?: boolean;
};
const record = (v: unknown): Record<string, unknown> =>
  v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : {};

async function privateDirectory(directory: string) {
  await mkdir(directory, { recursive: true, mode: 0o700 });
  const stat = await lstat(directory);
  if (!stat.isDirectory() || stat.isSymbolicLink()) throw new Error('hosted_state_directory_invalid');
  await chmod(directory, 0o700);
}
async function privateFile(file: string, text: string, mode = 0o600) {
  const temporary = `${file}.${process.pid}.${randomUUID()}.tmp`;
  await writeFile(temporary, text, { mode, flag: 'wx' });
  try {
    await rename(temporary, file);
  } finally {
    await rm(temporary, { force: true });
  }
}

/**
 * Bind hosted state to a canonical assignment, never a client-provided path.
 * @param payload - Assignment returned by the authenticated control plane.
 * @returns The immutable source/input/repository identity for the root receipt.
 */
export function validateHostedPayload(payload: WorkerWorkflowPayload): string {
  const state = payload.hostedRuntime;
  if (
    !state ||
    state.version !== 1 ||
    payload.metadata?.controlPlane !== 'relaycontrol' ||
    !UUID.test(state.stateRunId) ||
    !UUID.test(payload.runId) ||
    !UUID.test(payload.workspaceId) ||
    (state.engineRunId !== undefined && !ENGINE.test(state.engineRunId)) ||
    payload.resumeRunId ||
    payload.previousRunId ||
    payload.startFrom ||
    (state.answer !== undefined &&
      (!state.engineRunId ||
        !/^human-[1-9]\d*$/.test(state.answer.waitId) ||
        typeof state.answer.answer !== 'boolean' ||
        !/^slack:[UW][A-Z0-9]{6,}$/.test(state.answer.answeredBy)))
  ) {
    throw new Error('hosted_assignment_binding_invalid');
  }
  const authority = payload.repository;
  if (
    authority &&
    (!['github', 'gitlab'].includes(authority.repository.host) ||
      authority.runId !== payload.runId ||
      authority.workspaceId !== payload.workspaceId ||
      !payload.providerCredential ||
      !Number.isSafeInteger(authority.repositoryId) ||
      authority.repositoryId <= 0 ||
      !/^[a-f0-9]{40}$/.test(authority.repository.baseSha) ||
      !/^relayflow\/[A-Za-z0-9_./-]+$/.test(authority.repository.branch) ||
      authority.repository.branch.includes('..') ||
      authority.repository.owner.length > 240 ||
      !/^[A-Za-z0-9_-]+(?:[./][A-Za-z0-9_-]+)*$/.test(authority.repository.owner) ||
      !/^[A-Za-z0-9_.-]+$/.test(authority.repository.repo) ||
      ['.', '..'].includes(authority.repository.repo))
  )
    throw new Error('hosted_repository_binding_invalid');
  if (
    payload.providerCredential &&
    (!authority ||
      !payload.providerCredential.token.startsWith('sh_fp_') ||
      payload.providerCredential.credentialPath !==
        `/api/v1/workflows/runs/${payload.runId}/repository/credential` ||
      payload.providerCredential.gitlabPath !== `/api/v1/workflows/runs/${payload.runId}/gitlab`)
  )
    throw new Error('hosted_repository_binding_invalid');
  return createHash('sha256')
    .update(
      JSON.stringify({
        workspace: payload.workspaceId,
        source: payload.workflow,
        fileType: payload.fileType,
        inputs: payload.inputs ?? {},
        repository: authority?.repository ?? null,
        repositoryId: authority?.repositoryId ?? null,
      })
    )
    .digest('hex');
}

function parseReport(text: string): Report {
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    throw new Error('hosted_runner_report_invalid');
  }
  const report = record(parsed);
  if (typeof report.runId !== 'string' || !ENGINE.test(report.runId))
    throw new Error('hosted_runner_report_invalid');
  return report as Report;
}

function annotateCleanup(result: Awaited<ReturnType<ExecuteWorkerAssignment>>, codes: string[]) {
  result.result ??= {};
  const previous = Array.isArray(result.result.workerCleanupWarnings)
    ? result.result.workerCleanupWarnings.filter((v): v is string => typeof v === 'string')
    : [];
  result.result.workerCleanupWarnings = [...new Set([...previous, ...codes])];
  if (!result.summary?.includes('Worker cleanup needs operator review'))
    result.summary =
      (result.summary ?? 'The journal outcome was recorded.') +
      ' Worker cleanup needs operator review before this flow can continue.';
}

/**
 * Execute or continue a self-hosted assignment against its original private journal.
 * @param deps - Worker filesystem, provider HTTP and process dependencies.
 * @param options - Whether the SDK should host a local agent.
 * @returns An assignment executor with bound receipts and credential cleanup.
 */
export function createHostedAssignmentRunner(
  deps: CloudWorkerDependencies,
  options: { localAgent?: boolean } = {}
): ExecuteWorkerAssignment {
  return async (input) => {
    if (!supportsHostedRuntime()) throw new Error('hosted_runtime_platform_unsupported');
    const { payload, worker, signal } = input;
    const started = Date.now();
    const identity = validateHostedPayload(payload);
    const state = payload.hostedRuntime!;
    const root = path.join(cloudWorkerStateDir(deps.env), 'hosted-v2', state.stateRunId);
    await privateDirectory(root);
    const lockPath = path.join(root, 'execution.lock');
    const lock = await open(lockPath, 'wx', 0o600).catch(() => {
      throw new Error('hosted_execution_locked');
    });
    let retainLock = false;
    const receiptPath = path.join(root, 'receipt.json');
    const execute = async () => {
      let receipt: Receipt | undefined;
      try {
        const parsed = record(JSON.parse(await readFile(receiptPath, 'utf8')));
        if (
          typeof parsed.identity !== 'string' ||
          typeof parsed.phase !== 'string' ||
          !['prepared', 'running', 'settled'].includes(parsed.phase) ||
          (parsed.phase === 'settled' && !parsed.report) ||
          (parsed.phase !== 'settled' && parsed.report) ||
          (parsed.loginFiles !== undefined &&
            (!Array.isArray(parsed.loginFiles) ||
              !parsed.loginFiles.every((v) => {
                const f = record(v);
                return (
                  typeof f.credentialId === 'string' &&
                  /^[A-Za-z0-9_-]{1,128}$/.test(f.credentialId) &&
                  typeof f.cli === 'string' &&
                  ['codex', 'grok'].includes(f.cli) &&
                  f.name === `.${f.cli}/auth.json`
                );
              })))
        )
          throw new Error('hosted_receipt_invalid');
        if (parsed.answer !== undefined) {
          const answer = record(parsed.answer);
          if (
            typeof answer.waitId !== 'string' ||
            !/^human-[1-9]\d*$/.test(answer.waitId) ||
            typeof answer.answer !== 'boolean' ||
            typeof answer.answeredBy !== 'string' ||
            !/^slack:[UW][A-Z0-9]{6,}$/.test(answer.answeredBy)
          )
            throw new Error('hosted_receipt_invalid');
        }
        if (parsed.report) parseReport(JSON.stringify(parsed.report));
        if (
          parsed.loginWriteBackFailed !== undefined &&
          (!Array.isArray(parsed.loginWriteBackFailed) ||
            !parsed.loginWriteBackFailed.every((v) => typeof v === 'string' && ['codex', 'grok'].includes(v)))
        )
          throw new Error('hosted_receipt_invalid');
        if (parsed.cleanupPending !== undefined && typeof parsed.cleanupPending !== 'boolean')
          throw new Error('hosted_receipt_invalid');
        if (
          parsed.surfaceVersion !== undefined &&
          (typeof parsed.surfaceVersion !== 'string' ||
            !/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(parsed.surfaceVersion))
        )
          throw new Error('hosted_receipt_invalid');
        if (parsed.runtimeStopped !== undefined && typeof parsed.runtimeStopped !== 'boolean')
          throw new Error('hosted_receipt_invalid');
        if (
          parsed.cleanupWarnings !== undefined &&
          (!Array.isArray(parsed.cleanupWarnings) ||
            !parsed.cleanupWarnings.every((v) => typeof v === 'string' && /^worker_[a-z_]+$/.test(v)))
        )
          throw new Error('hosted_receipt_invalid');
        receipt = parsed as Receipt;
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
      }
      if (receipt && receipt.identity !== identity) throw new Error('hosted_journal_binding_changed');
      if (
        (!receipt || receipt.phase === 'prepared') &&
        (
          await readdir(path.join(root, 'journal', ...(receipt?.phase === 'prepared' ? ['runs'] : []))).catch(
            (e: NodeJS.ErrnoException) => {
              if (e.code === 'ENOENT') return [];
              throw e;
            }
          )
        ).length
      )
        throw new Error('hosted_journal_receipt_missing');
      if (!receipt && state.engineRunId) throw new Error('hosted_journal_unavailable');
      const cleanupSecrets = async () => {
        const temporaryTokens = (await readdir(root)).filter((name) =>
          /^repository-token\.\d+(?:\.[a-f0-9-]{36})?\.tmp$/.test(name)
        );
        const failures = await Promise.allSettled([
          ...temporaryTokens.map((name) => rm(path.join(root, name), { force: true })),
          rm(path.join(root, 'repository-token'), { force: true }),
          rm(path.join(root, 'gh'), { recursive: true, force: true }),
          removeLoginHome(cliLoginHome(root)),
        ]);
        if (failures.some((v) => v.status === 'rejected')) throw new Error('hosted_secret_cleanup_failed');
      };
      const recoverLogins = async () => {
        if (!receipt?.loginFiles?.length) return [] as string[];
        const home = cliLoginHome(root);
        const pending: NonNullable<Receipt['loginFiles']> = [];
        for (const file of receipt.loginFiles) {
          if (!(await hasBoundCliLogin(home, { cli: file.cli, filePath: path.join(home, file.name) })))
            continue;
          pending.push(file);
        }
        if (!pending.length) return [] as string[];
        if (!payload.cliCredentials) return pending.map((file) => file.cli);
        if (
          !pending.every((file) =>
            payload.cliCredentials?.credentials?.some(
              (offered) => offered.credentialId === file.credentialId && offered.cli === file.cli
            )
          )
        )
          throw new Error('hosted_login_receipt_binding_changed');
        const written = await writeBackCliCredentials({
          worker,
          credentials: payload.cliCredentials,
          materialized: {
            home,
            env: {},
            files: pending.map((file) => ({
              credentialId: file.credentialId,
              cli: file.cli,
              filePath: path.join(home, file.name),
              original: '',
            })),
          },
          fetchImpl: deps.fetchImpl,
          log: deps.log,
        }).catch(() => ({ written: 0, failed: pending }));
        return written.failed.map((file) => file.cli);
      };
      if (receipt?.phase === 'running') {
        retainLock = true;
        // A crash may leave a live runtime. A lock cleared by age alone is
        // insufficient evidence to write back or delete its private files.
        if (receipt.runtimeStopped !== true) {
          retainLock = true;
          throw new Error('hosted_execution_outcome_unconfirmed');
        }
        if (receipt.cleanupPending === false) throw new Error('hosted_execution_outcome_unconfirmed');
        try {
          receipt.cleanupPending = true;
          await privateFile(receiptPath, JSON.stringify(receipt));
          const failed = await recoverLogins();
          if (failed.length) {
            receipt.loginWriteBackFailed = [...new Set([...(receipt.loginWriteBackFailed ?? []), ...failed])];
            await privateFile(receiptPath, JSON.stringify(receipt));
          }
          await cleanupSecrets();
          receipt.cleanupPending = false;
          await privateFile(receiptPath, JSON.stringify(receipt));
        } catch {
          receipt.cleanupWarnings = [
            ...new Set([...(receipt.cleanupWarnings ?? []), 'worker_credential_cleanup_failed']),
          ];
          receipt.cleanupPending = true;
          try {
            await privateFile(receiptPath, JSON.stringify(receipt));
          } catch {
            retainLock = true;
          }
        }
        throw new Error('hosted_execution_outcome_unconfirmed');
      }
      if (
        receipt?.report &&
        (!state.answer || JSON.stringify(receipt.answer) === JSON.stringify(state.answer))
      ) {
        if (state.engineRunId && receipt.report.runId !== state.engineRunId)
          throw new Error('hosted_engine_run_changed');
        const result = outcome(receipt.report);
        if (receipt.runtimeStopped !== true) {
          retainLock = true;
          cleanupWarning(result, ['worker_runtime_stop_unconfirmed']);
          return result;
        }
        const cleanup = new Set(receipt.cleanupWarnings ?? []);
        const recoverPending = receipt.cleanupPending !== false;
        receipt.cleanupPending = true;
        try {
          await privateFile(receiptPath, JSON.stringify(receipt));
        } catch {
          retainLock = true;
          cleanupWarning(result, ['worker_cleanup_state_unconfirmed']);
          return result;
        }
        const failed = [
          ...new Set([
            ...(receipt.loginWriteBackFailed ?? []),
            ...(recoverPending
              ? await recoverLogins().catch(() => receipt!.loginFiles?.map((file) => file.cli) ?? [])
              : []),
          ]),
        ];
        if (failed.length) {
          warning(result, failed);
          receipt.loginWriteBackFailed = failed;
          try {
            await privateFile(receiptPath, JSON.stringify(receipt));
          } catch {
            retainLock = true;
            cleanupWarning(result, ['worker_cleanup_state_unconfirmed']);
            return result;
          }
        }
        try {
          await cleanupSecrets();
          receipt.cleanupPending = false;
        } catch {
          cleanup.add('worker_credential_cleanup_failed');
        }
        if (cleanup.size) {
          receipt.cleanupWarnings = [...cleanup];
          cleanupWarning(result, [...cleanup]);
        }
        try {
          await privateFile(receiptPath, JSON.stringify(receipt));
        } catch {
          retainLock = true;
          cleanupWarning(result, ['worker_cleanup_state_unconfirmed']);
        }
        return result;
      }
      // Recover a stopped predecessor before a continuation can replace its login home.
      if (
        receipt?.phase === 'settled' &&
        receipt.cleanupPending !== false &&
        receipt.runtimeStopped === true
      ) {
        try {
          receipt.cleanupPending = true;
          await privateFile(receiptPath, JSON.stringify(receipt));
          const failed = await recoverLogins();
          if (failed.length) {
            receipt.loginWriteBackFailed = [...new Set([...(receipt.loginWriteBackFailed ?? []), ...failed])];
            await privateFile(receiptPath, JSON.stringify(receipt));
            throw new Error('hosted_login_recovery_unconfirmed');
          }
          await cleanupSecrets();
          receipt.cleanupPending = false;
          await privateFile(receiptPath, JSON.stringify(receipt));
        } catch {
          retainLock = true;
          throw new Error('hosted_login_recovery_unconfirmed');
        }
      }
      if (receipt?.runtimeStopped === false) {
        retainLock = true;
        throw new HostedStopUnconfirmedError();
      }
      if (!receipt)
        await privateFile(receiptPath, JSON.stringify({ identity, phase: 'prepared' } satisfies Receipt));
      const flowPath = path.join(root, payload.fileType === 'ts' ? 'workflow.flow.ts' : 'workflow.yaml');
      await privateFile(flowPath, payload.workflow);
      let surfaceVersion = receipt?.surfaceVersion;
      const recordSurface = async (version: string | undefined) => {
        if (!version || version === surfaceVersion) return;
        surfaceVersion = version;
        receipt = { ...(receipt ?? { identity, phase: 'prepared' }), surfaceVersion };
        await privateFile(receiptPath, JSON.stringify(receipt));
      };
      if (payload.fileType === 'ts') {
        if (state.engineRunId) {
          // Record before touching the link, so a retry still knows which
          // Surface to restore after an interrupted swap.
          if (!surfaceVersion && (await hasLinkedSurface(flowPath)))
            await recordSurface(UNRECORDED_SURFACE_VERSION);
          if (surfaceVersion) await restoreWorkerSurface(flowPath, surfaceVersion);
        }
        await recordSurface(await prepareWorkerAuthoredRuntime(flowPath));
      }
      const dataDir = path.join(root, 'journal');
      let repositoryRemote = receipt?.repositoryRemote;
      let materialized: MaterializedCliCredentials | null = null;
      let settledOutcome: ReturnType<typeof outcome> | undefined;
      let settledReceipt: Receipt | undefined;
      let loginFiles: Receipt['loginFiles'];
      let refreshTimer: ReturnType<typeof setInterval> | undefined;
      const refreshAbort = new AbortController();
      let refreshing: Promise<void> | undefined;
      let stopDaemon: (() => Promise<void>) | undefined;
      let runtimeStopped = false;
      let committed = false;
      let refreshCleanupFailed = false;
      const cleanupWarnings = new Set<string>();
      let executionFailed = false;
      let executionError: unknown;
      try {
        if (payload.cliCredentials)
          materialized = await materializeCliCredentials({
            worker,
            credentials: payload.cliCredentials,
            runDir: root,
            fetchImpl: deps.fetchImpl,
            signal,
            log: deps.log,
          });
        loginFiles = materialized?.files.map((f) => ({
          credentialId: f.credentialId,
          cli: f.cli,
          name: path.relative(materialized!.home, f.filePath),
        }));
        const env = buildWorkerRuntimeEnv(payload, deps, materialized?.env);
        let cwd = root;
        if (payload.repository) {
          // A run cannot replace git trust controls through inherited or supplied environment.
          for (const key of Object.keys(env))
            if (
              /^(?:GIT_|GH_|GITHUB_|GITLAB_|WORKFORCE_INTEGRATION_(?:GITHUB|GITLAB)_|LD_|DYLD_|BASH_ENV$|ENV$)|(?:^|_)PROXY$/.test(
                key.toUpperCase()
              )
            )
              delete env[key];
          const tokenFile = path.join(root, 'repository-token');
          const askpass = path.join(root, 'askpass.sh');
          await privateFile(
            askpass,
            '#!/bin/sh\ncase "$1" in *Username*) printf "%s\\n" "$RELAYFLOW_V2_GIT_USERNAME" ;; *) cat "$RELAYFLOW_V2_REPOSITORY_TOKEN_FILE" ;; esac\n',
            0o700
          );
          Object.assign(env, {
            GIT_ASKPASS: askpass,
            GIT_TERMINAL_PROMPT: '0',
            GIT_CONFIG_NOSYSTEM: '1',
            GIT_CONFIG_GLOBAL: process.platform === 'win32' ? 'NUL' : '/dev/null',
            RELAYFLOW_V2_REPOSITORY_TOKEN_FILE: tokenFile,
            RELAYFLOW_V2_GIT_USERNAME:
              payload.repository.repository.host === 'github' ? 'x-access-token' : 'oauth2',
          });
          const base = new URL(worker.baseUrl);
          const proxy = payload.providerCredential!;
          const credentialUrl = buildApiUrl(worker.baseUrl, proxy.credentialPath);
          if (credentialUrl.origin !== base.origin || credentialUrl.username || credentialUrl.password)
            throw new Error('hosted_provider_origin_invalid');
          const refresh = async (phase: 'launch' | 'refresh') => {
            let response: Response;
            try {
              response = await deps.fetchImpl(credentialUrl, {
                method: 'POST',
                redirect: 'error',
                headers: { authorization: `Bearer ${proxy.token}`, 'content-type': 'application/json' },
                body: JSON.stringify({ phase }),
                signal: AbortSignal.any([signal, refreshAbort.signal, AbortSignal.timeout(30_000)]),
              });
            } catch {
              throw new Error('hosted_repository_credential_unavailable');
            }
            if (!response.ok) throw new Error('hosted_repository_credential_refused');
            const value = record(await response.json());
            if (
              value.host !== payload.repository!.repository.host ||
              value.repositoryId !== payload.repository!.repositoryId
            )
              throw new Error('hosted_repository_credential_binding_invalid');
            const token = value.host === 'gitlab' ? proxy.token : value.token;
            if (
              typeof token !== 'string' ||
              !token ||
              /\s/.test(token) ||
              [...token].some((character) => character.charCodeAt(0) < 32)
            )
              throw new Error('hosted_repository_credential_invalid');
            await privateFile(tokenFile, token);
            if (value.host === 'github') {
              // gh reads this file for each request; a child environment cannot
              // rotate an hour-long GH_TOKEN after the child has started.
              const ghDir = path.join(root, 'gh');
              await privateDirectory(ghDir);
              await privateFile(
                path.join(ghDir, 'hosts.yml'),
                JSON.stringify({
                  'github.com': { oauth_token: token, git_protocol: 'https', user: 'x-access-token' },
                })
              );
              env.GH_CONFIG_DIR = ghDir;
            }
          };
          await refresh(state.engineRunId ? 'refresh' : 'launch');
          refreshTimer = setInterval(() => {
            if (!refreshing)
              refreshing = refresh('refresh')
                .catch(async () => {
                  if (refreshAbort.signal.aborted || signal.aborted) return;
                  const removed = await Promise.allSettled([
                    rm(tokenFile, { force: true }),
                    rm(path.join(root, 'gh'), { recursive: true, force: true }),
                  ]);
                  if (removed.some((value) => value.status === 'rejected')) refreshCleanupFailed = true;
                })
                .catch(() => {
                  refreshCleanupFailed = true;
                })
                .finally(() => {
                  refreshing = undefined;
                });
          }, 45 * 60_000);
          refreshTimer.unref();
          const repository = payload.repository.repository;
          const remote =
            repository.host === 'github'
              ? `https://github.com/${repository.owner}/${repository.repo}.git`
              : buildApiUrl(worker.baseUrl, proxy.gitlabPath).toString();
          cwd = path.join(root, 'repository');
          const git = async (args: string[], directory = cwd) => {
            const result = await runHostedCommand({
              command: 'git',
              args: [
                '-c',
                'credential.helper=',
                '-c',
                'core.hooksPath=/dev/null',
                '-c',
                'protocol.file.allow=never',
                '-c',
                'protocol.ext.allow=never',
                ...args,
              ],
              cwd: directory,
              env,
              signal,
              deps,
            });
            if (result.code !== 0) throw new Error('hosted_repository_operation_failed');
            return result.stdout.trim();
          };
          if (!state.engineRunId && (!receipt || receipt.phase === 'prepared')) {
            // No workflow was started before the prepared receipt; retrying setup can safely rebuild this checkout.
            await rm(cwd, { recursive: true, force: true });
            await privateDirectory(cwd);
            await git(['init']);
            await git(['remote', 'add', 'origin', remote]);
            await git(['fetch', '--no-tags', '--depth=1', 'origin', repository.baseSha]);
            await git(['checkout', '-b', repository.branch, 'FETCH_HEAD']);
          }
          const existingRemote = await git(['remote', 'get-url', 'origin']);
          if (repository.host === 'gitlab' && state.engineRunId && existingRemote !== remote) {
            // A continuation has a new run capability and proxy path. Only
            // rebind the exact prior trusted remote; never reset its checkout.
            if (
              ![receipt?.repositoryRemote, receipt?.pendingRepositoryRemote].includes(existingRemote) ||
              new URL(existingRemote).origin !== base.origin
            )
              throw new Error('hosted_repository_checkout_changed');
            // Publish both sides before changing git config. If the process
            // fails before or after set-url, a later authorized continuation
            // can recognize either exact remote without trusting arbitrary URLs.
            receipt = { ...receipt!, repositoryRemote: existingRemote, pendingRepositoryRemote: remote };
            await privateFile(receiptPath, JSON.stringify(receipt));
            await git(['remote', 'set-url', 'origin', remote]);
          }
          if (
            (await git(['remote', 'get-url', 'origin'])) !== remote ||
            (await git(['branch', '--show-current'])) !== repository.branch
          )
            throw new Error('hosted_repository_checkout_changed');
          repositoryRemote = remote;
          await git(['merge-base', '--is-ancestor', repository.baseSha, 'HEAD']);
          env.RELAYFLOW_V2_REPOSITORY_DIR = cwd;
          env.RELAYFLOW_V2_REPOSITORY_JSON = JSON.stringify(payload.repository);
          if (repository.host === 'gitlab') {
            env.GITLAB_TOKEN = proxy.token;
            env.RELAYFLOW_V2_GITLAB_PROXY_URL = remote;
          }
        }
        let args: string[];
        if (state.engineRunId)
          args = [
            'flows',
            'resume',
            state.engineRunId,
            '--data-dir',
            dataDir,
            '--json',
            ...(options.localAgent ? ['--local-agent'] : []),
          ];
        else {
          const inputPath = path.join(root, 'input.json');
          await privateFile(inputPath, JSON.stringify(payload.inputs ?? {}));
          args = [
            'flows',
            'run',
            flowPath,
            '--data-dir',
            dataDir,
            '--json',
            ...(payload.fileType === 'ts' ? ['--input', inputPath] : []),
            ...(options.localAgent ? ['--local-agent'] : []),
          ];
        }
        stopDaemon = await startHostedJournalDaemon({ dataDir, cwd, env, signal, deps });
        const invoke = async (args: string[]) => {
          let command: ReturnType<typeof resolveAgentRelayCliChildCommand>;
          try {
            command = resolveAgentRelayCliChildCommand({
              execPath: process.execPath,
              cliEntrypoint: deps.resolveAgentRelayCliEntrypoint(),
              args: [...args, '--no-spawn'],
              cwd: root,
            });
          } catch {
            throw new HostedCommandNotStartedError();
          }
          return runHostedCommand({ command: command.command, args: command.args, cwd, env, signal, deps });
        };
        if (state.answer) {
          if (
            !receipt?.report?.humanWait ||
            receipt.report.runId !== state.engineRunId ||
            receipt.report.humanWait.waitId !== state.answer.waitId
          )
            throw new Error('hosted_answer_wait_changed');
          const answered = await invoke([
            'flows',
            'answer',
            state.engineRunId!,
            state.answer.waitId,
            state.answer.answer ? 'yes' : 'no',
            '--data-dir',
            dataDir,
            '--by',
            state.answer.answeredBy,
            '--json',
          ]);
          if (answered.code !== 0) {
            const existing = parseReport(answered.stdout);
            const marker = `already has an answer to ${state.answer.waitId} (${state.answer.answer ? 'yes' : 'no'})`;
            if (
              !Array.isArray(existing.diagnostics) ||
              !existing.diagnostics.some(
                (v) => record(v).kind === 'human_wait_unknown' && String(record(v).message).includes(marker)
              )
            )
              throw new Error('hosted_answer_not_recorded');
          }
        }
        const priorReceipt = receipt ?? { identity, phase: 'prepared' as const };
        await privateFile(
          receiptPath,
          JSON.stringify({
            identity,
            phase: 'running',
            answer: state.answer,
            repositoryRemote,
            surfaceVersion,
            loginFiles,
          } satisfies Receipt)
        );
        let result: Awaited<ReturnType<typeof invoke>>;
        try {
          result = await invoke(args);
        } catch (error) {
          if (error instanceof HostedCommandNotStartedError)
            await privateFile(receiptPath, JSON.stringify(priorReceipt));
          throw error;
        }
        const report = parseReport(result.stdout);
        if (state.engineRunId && report.runId !== state.engineRunId)
          throw new Error('hosted_engine_run_changed');
        if (
          result.code !== 0 &&
          !(result.code === 3 && report.humanWait) &&
          !(report.status === 'failed' && typeof report.completionReason === 'string')
        )
          throw new Error('hosted_workflow_failed');
        settledOutcome = outcome(report);
        try {
          await stopDaemon();
          runtimeStopped = true;
        } catch {
          retainLock = true;
          cleanupWarnings.add('worker_runtime_stop_unconfirmed');
        }
        settledReceipt = {
          identity,
          phase: 'settled',
          report,
          loginFiles,
          answer: state.answer,
          repositoryRemote,
          surfaceVersion,
          runtimeStopped,
          cleanupPending: true,
        };
        await privateFile(receiptPath, JSON.stringify(settledReceipt));
        committed = true;
        return settledOutcome;
      } catch (error) {
        if (error instanceof HostedStopUnconfirmedError) retainLock = true;
        executionFailed = true;
        executionError = error;
      } finally {
        if (refreshTimer) clearInterval(refreshTimer);
        refreshAbort.abort();
        await refreshing?.catch(() => {
          refreshCleanupFailed = true;
        });
        if (refreshCleanupFailed) cleanupWarnings.add('worker_refresh_cleanup_failed');
        try {
          if (stopDaemon && !runtimeStopped) {
            try {
              await stopDaemon();
              runtimeStopped = true;
            } catch {
              retainLock = true;
              cleanupWarnings.add('worker_runtime_stop_unconfirmed');
            }
          }
          if (!retainLock) {
            if (payload.cliCredentials && materialized) {
              const written = await writeBackCliCredentials({
                worker,
                credentials: payload.cliCredentials,
                materialized,
                fetchImpl: deps.fetchImpl,
                log: deps.log,
              }).catch(() => ({ written: 0, failed: materialized!.files }));
              if (written.failed.length) {
                const names = written.failed.map((file) => file.cli);
                if (committed && settledOutcome && settledReceipt) {
                  warning(settledOutcome, names);
                  settledReceipt.loginWriteBackFailed = names;
                  try {
                    await privateFile(receiptPath, JSON.stringify(settledReceipt));
                  } catch {
                    retainLock = true;
                    cleanupWarnings.add('worker_cleanup_state_unconfirmed');
                  }
                } else {
                  try {
                    const current = record(JSON.parse(await readFile(receiptPath, 'utf8')));
                    await privateFile(
                      receiptPath,
                      JSON.stringify({ ...current, loginWriteBackFailed: names, cleanupPending: true })
                    );
                  } catch {
                    retainLock = true;
                  }
                }
              }
            }
            if (!retainLock)
              try {
                await cleanupSecrets();
                if (settledReceipt) settledReceipt.cleanupPending = false;
              } catch {
                cleanupWarnings.add('worker_credential_cleanup_failed');
              }
          }
        } catch {
          retainLock = true;
          cleanupWarnings.add('worker_cleanup_unconfirmed');
        }
        if (committed && settledOutcome && settledReceipt) {
          settledReceipt.runtimeStopped = runtimeStopped && !retainLock;
          if (cleanupWarnings.size) {
            settledReceipt.cleanupWarnings = [...cleanupWarnings];
            cleanupWarning(settledOutcome, [...cleanupWarnings]);
          }
          try {
            await privateFile(receiptPath, JSON.stringify(settledReceipt));
          } catch {
            retainLock = true;
            cleanupWarning(settledOutcome, ['worker_cleanup_state_unconfirmed']);
          }
        } else {
          if (cleanupWarnings.size) {
            try {
              const current = record(JSON.parse(await readFile(receiptPath, 'utf8')));
              await privateFile(
                receiptPath,
                JSON.stringify({
                  ...current,
                  cleanupPending: true,
                  cleanupWarnings: [
                    ...new Set([
                      ...(Array.isArray(current.cleanupWarnings) ? current.cleanupWarnings : []),
                      ...cleanupWarnings,
                    ]),
                  ],
                })
              );
            } catch {
              retainLock = true;
            }
          }
          if (runtimeStopped && !retainLock) {
            try {
              const current = record(JSON.parse(await readFile(receiptPath, 'utf8')));
              if (current.identity === identity && current.phase === 'running')
                await privateFile(receiptPath, JSON.stringify({ ...current, runtimeStopped: true }));
            } catch {
              retainLock = true;
            }
          }
          if (retainLock) {
            executionFailed = true;
            executionError = new HostedStopUnconfirmedError();
          }
        }
      }
      if (executionFailed) throw executionError;
      throw new Error('hosted_runner_outcome_missing');
      function cleanupWarning(result: ReturnType<typeof outcome>, codes: string[]) {
        annotateCleanup(result, codes);
      }
      function warning(result: ReturnType<typeof outcome>, names: string[]) {
        result.result.cliLoginWriteBackFailed = [...new Set(names)];
        result.summary += ` The refreshed ${result.result.cliLoginWriteBackFailed.join(', ')} login could not be stored; sign in again if the next run fails.`;
      }
      function outcome(report: Report) {
        const wait = report.humanWait;
        if (
          wait &&
          (!/^human-[1-9]\d*$/.test(wait.waitId) ||
            typeof wait.question !== 'string' ||
            typeof wait.to !== 'string')
        )
          throw new Error('hosted_human_wait_invalid');
        const failed = report.status === 'failed';
        if (failed && typeof report.completionReason !== 'string')
          throw new Error('hosted_runner_report_invalid');
        if (
          !wait &&
          !failed &&
          !(report.status === 'completed' && report.ok === true && report.completionReason === 'success')
        )
          throw new Error('hosted_runner_report_invalid');
        const completionReason = wait ? 'needs_human' : failed ? String(report.completionReason) : 'success';
        return {
          exitCode: wait ? 3 : failed ? 1 : 0,
          durationMs: Date.now() - started,
          summary: wait
            ? 'Waiting for a human answer. Reply to the approval question when it arrives in Slack.'
            : failed
              ? 'Workflow failed.'
              : 'Workflow completed.',
          result: {
            engineRunId: report.runId,
            completionReason,
            ...(wait ? { humanWait: wait } : {}),
            ...({} as { cliLoginWriteBackFailed?: string[]; workerCleanupWarnings?: string[] }),
          },
        };
      }
    };
    let result: Awaited<ReturnType<ExecuteWorkerAssignment>> | undefined;
    let failed = false;
    let error: unknown;
    try {
      result = await execute();
    } catch (value) {
      failed = true;
      error = value;
    }
    let finalizationFailed = false;
    try {
      await lock.close();
    } catch {
      retainLock = true;
      finalizationFailed = true;
    }
    if (!retainLock)
      try {
        await rm(lockPath, { force: true });
      } catch {
        retainLock = true;
        finalizationFailed = true;
      }
    if (finalizationFailed) {
      if (result) {
        annotateCleanup(result, ['worker_lock_cleanup_unconfirmed']);
        try {
          const current = record(JSON.parse(await readFile(receiptPath, 'utf8')));
          if (current.identity === identity && current.phase === 'settled')
            await privateFile(
              receiptPath,
              JSON.stringify({
                ...current,
                cleanupWarnings: [
                  ...new Set([
                    ...(Array.isArray(current.cleanupWarnings) ? current.cleanupWarnings : []),
                    'worker_lock_cleanup_unconfirmed',
                  ]),
                ],
              })
            );
        } catch {
          /* The retained lock prevents an unsafe replay after lost metadata. */
        }
      } else if (!failed) {
        failed = true;
        error = new Error('hosted_state_cleanup_failed');
      }
    }
    if (failed) throw error;
    return result!;
  };
}
