import { createHash, randomUUID } from 'node:crypto';
import { mkdir, readFile, writeFile, rename, lstat, rm, open, chmod, readdir } from 'node:fs/promises';
import path from 'node:path';
import type { ExecuteWorkerAssignment, WorkerWorkflowPayload } from '@agent-relay/cloud';
import { buildApiUrl, cloudWorkerStateDir } from '@agent-relay/cloud';
import type { CloudWorkerDependencies } from '../commands/cloud-worker.js';
import { buildWorkerRuntimeEnv } from '../commands/cloud-worker.js';
import { runHostedCommand, startHostedJournalDaemon } from './cloud-worker-hosted-process.js';
import { prepareWorkerAuthoredRuntime } from './cloud-worker-authored-runtime.js';
import { resolveAgentRelayCliChildCommand } from './agent-relay-cli-reentry.js';
import {
  cliLoginHome,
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
  loginFiles?: Array<{ credentialId: string; cli: string; name: string }>;
  loginWriteBackFailed?: string[];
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
    try {
      const receiptPath = path.join(root, 'receipt.json');
      let receipt: Receipt | undefined;
      try {
        const parsed = record(JSON.parse(await readFile(receiptPath, 'utf8')));
        if (
          typeof parsed.identity !== 'string' ||
          !['prepared', 'running', 'settled'].includes(String(parsed.phase)) ||
          (parsed.phase === 'settled' && !parsed.report) ||
          (parsed.phase !== 'settled' && parsed.report) ||
          (parsed.loginFiles !== undefined &&
            (!Array.isArray(parsed.loginFiles) ||
              !parsed.loginFiles.every((v) => {
                const f = record(v);
                return (
                  typeof f.credentialId === 'string' &&
                  /^[A-Za-z0-9_-]{1,128}$/.test(f.credentialId) &&
                  ['codex', 'grok'].includes(String(f.cli)) &&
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
            !parsed.loginWriteBackFailed.every((v) => ['codex', 'grok'].includes(String(v))))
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
          await readdir(path.join(root, 'journal')).catch((e: NodeJS.ErrnoException) => {
            if (e.code === 'ENOENT') return [];
            throw e;
          })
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
        if (!receipt?.loginFiles?.length || !payload.cliCredentials) return [] as string[];
        const home = cliLoginHome(root);
        if (
          !receipt.loginFiles.every((file) =>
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
            files: receipt.loginFiles.map((file) => ({
              credentialId: file.credentialId,
              cli: file.cli,
              filePath: path.join(home, file.name),
              original: '',
            })),
          },
          fetchImpl: deps.fetchImpl,
          log: deps.log,
        }).catch(() => ({ written: 0, failed: receipt!.loginFiles! }));
        return written.failed.map((file) => file.cli);
      };
      if (receipt?.phase === 'running') {
        try {
          await recoverLogins();
        } finally {
          await cleanupSecrets();
        }
        throw new Error('hosted_execution_outcome_unconfirmed');
      }
      // A settled receipt repairs a lost callback without replaying effects.
      if (
        receipt?.report &&
        (!state.answer || JSON.stringify(receipt.answer) === JSON.stringify(state.answer))
      ) {
        if (state.engineRunId && receipt.report.runId !== state.engineRunId)
          throw new Error('hosted_engine_run_changed');
        const result = outcome(receipt.report);
        try {
          const failed = [...new Set([...(receipt.loginWriteBackFailed ?? []), ...(await recoverLogins())])];
          if (failed.length) {
            warning(result, failed);
            receipt.loginWriteBackFailed = failed;
          }
          await privateFile(receiptPath, JSON.stringify(receipt));
        } finally {
          await cleanupSecrets();
        }
        return result;
      }
      if (!receipt)
        await privateFile(receiptPath, JSON.stringify({ identity, phase: 'prepared' } satisfies Receipt));
      const flowPath = path.join(root, payload.fileType === 'ts' ? 'workflow.flow.ts' : 'workflow.yaml');
      await privateFile(flowPath, payload.workflow);
      if (payload.fileType === 'ts') await prepareWorkerAuthoredRuntime(flowPath);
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
                  await Promise.all([
                    rm(tokenFile, { force: true }),
                    rm(path.join(root, 'gh'), { recursive: true, force: true }),
                  ]);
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
          const command = resolveAgentRelayCliChildCommand({
            execPath: process.execPath,
            cliEntrypoint: deps.resolveAgentRelayCliEntrypoint(),
            args: [...args, '--no-spawn'],
            cwd: root,
          });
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
        await privateFile(
          receiptPath,
          JSON.stringify({
            identity,
            phase: 'running',
            answer: state.answer,
            repositoryRemote,
            loginFiles,
          } satisfies Receipt)
        );
        const result = await invoke(args);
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
        settledReceipt = {
          identity,
          phase: 'settled',
          report,
          loginFiles,
          answer: state.answer,
          repositoryRemote,
        };
        await privateFile(receiptPath, JSON.stringify(settledReceipt));
        return settledOutcome;
      } finally {
        if (refreshTimer) clearInterval(refreshTimer);
        refreshAbort.abort();
        await refreshing;
        try {
          await stopDaemon?.();
        } finally {
          try {
            if (payload.cliCredentials && materialized) {
              const written = await writeBackCliCredentials({
                worker,
                credentials: payload.cliCredentials,
                materialized,
                fetchImpl: deps.fetchImpl,
                log: deps.log,
              }).catch(() => ({ written: 0, failed: materialized!.files }));
              if (written.failed.length && settledOutcome) {
                warning(
                  settledOutcome,
                  written.failed.map((f) => f.cli)
                );
                if (settledReceipt) {
                  settledReceipt.loginWriteBackFailed = written.failed.map((f) => f.cli);
                  await privateFile(receiptPath, JSON.stringify(settledReceipt));
                }
              }
            }
          } finally {
            await cleanupSecrets();
          }
        }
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
            ...({} as { cliLoginWriteBackFailed?: string[] }),
          },
        };
      }
    } finally {
      await lock.close();
      await rm(lockPath, { force: true });
    }
  };
}
