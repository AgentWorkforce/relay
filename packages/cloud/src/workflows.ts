import { lstatSync } from 'node:fs';
import fs from 'node:fs/promises';
import path from 'node:path';
import { execFileSync } from 'node:child_process';

import { PutObjectCommand, S3Client } from '@aws-sdk/client-s3';
import ignore from 'ignore';
import * as tar from 'tar';

import { ensureAuthenticated, authorizedApiFetch } from './auth.js';
import { WorkflowApiKeyClient } from './api-client.js';
import {
  defaultApiUrl,
  type RelayflowVersion,
  type RunWorkflowOptions,
  type WorkflowFileType,
  type RunWorkflowResponse,
  type ScheduleWorkflowOptions,
  type WorkflowLogsResponse,
  type WorkflowSchedule,
  type SyncPatchResponse,
  type PathSubmission,
} from './types.js';
import { inferWorkflowFileType, parseWorkflowPaths, shouldSyncCodeByDefault } from './workflow-paths.js';

// Re-exported so consumers (cloud package barrel, workflows tests) keep
// importing these from './workflows.js' after the parsers moved out.
export { inferWorkflowFileType, parseWorkflowPaths, shouldSyncCodeByDefault };

type ResolvedWorkflowInput = {
  workflow: string;
  fileType: WorkflowFileType;
  sourceFileType?: WorkflowFileType;
  /**
   * True when `workflow` was read from the file named by the argument, false
   * for inline workflow content. Only a file-backed workflow has a path inside
   * a synced code archive.
   */
  fromFile: boolean;
};

type S3Credentials = {
  backend?: 's3' | 'cloud-api';
  accessKeyId: string;
  secretAccessKey: string;
  sessionToken: string;
  bucket: string;
  prefix: string;
  cloudApiUrl?: string;
  cloudApiAccessToken?: string;
};

type PrepareWorkflowResponse = {
  runId: string;
  s3Credentials: S3Credentials;
  s3CodeKey: string;
  workflowStorage?: {
    backend?: 's3' | 'cloud-api';
  };
};

const PREPARED_RUN_ID_MARKER = 'AGENT_RELAY_CLOUD_PREPARED_RUN_ID=';

const RELAY_CREDENTIAL_SYNC_EXCLUDES = [
  '.agentworkforce/relay',
  '.agentworkforce/relay/**',
  '**/.agentworkforce/relay',
  '**/.agentworkforce/relay/**',
  'cloud-auth.json',
  'cloud-auth.json.*',
  '.cloud-auth.json.*',
  'cloud-identity.json',
  'relaycast-credentials.json',
  'relaycast-credentials.json.*',
];

const MANDATORY_CREDENTIAL_SYNC_EXCLUDES = [
  '.env',
  '.env.*',
  '.env.local',
  '.env.production',
  '*.pem',
  '*.key',
  'credentials.json',
  '.aws',
  '.ssh',
  ...RELAY_CREDENTIAL_SYNC_EXCLUDES,
];

const CODE_SYNC_EXCLUDES = ['.git', 'node_modules', '.sst', '.next', '.open-next'];
const PATH_NAME_RE = /^[A-Za-z][A-Za-z0-9_-]{0,63}$/;

function validateRelayflowVersion(value: unknown): asserts value is RelayflowVersion | undefined {
  if (value !== undefined && value !== 'v1' && value !== 'v2') {
    throw new Error('relayflowVersion must be v1 or v2');
  }
}

function validateScheduleRelayflowVersion(value: unknown): asserts value is 'v1' | undefined {
  validateRelayflowVersion(value);
  if (value === 'v2') {
    throw new Error('Relayflow v2 schedules are not supported; omit --relayflow-version or use v1.');
  }
}

function validateYamlWorkflow(content: string, relayflowVersion: RelayflowVersion | undefined): void {
  const hasField = (field: string) => new RegExp(`^${field}\\s*:`, 'm').test(content);

  if (!hasField('version')) {
    throw new Error('missing required field "version"');
  }
  if (relayflowVersion === 'v2') {
    // The v2 kernel spec is a flat `steps` list; `swarm`, `agents` and
    // `workflows` are v1 shapes that its parser rejects as unknown fields.
    // Requiring them here made `--relayflow-version v2` unusable for YAML:
    // every v2 spec failed this check before a request was ever sent, so the
    // flag only ever worked for documents that were v1 in all but name.
    if (!hasField('steps')) {
      throw new Error('missing required field "steps"');
    }
    return;
  }
  if (!hasField('swarm')) {
    throw new Error('missing required field "swarm"');
  }
  if (!hasField('agents')) {
    throw new Error('missing required field "agents"');
  }
  if (!hasField('workflows')) {
    throw new Error('missing required field "workflows"');
  }
}

async function validateTypeScriptWorkflow(content: string): Promise<void> {
  // Strategy: use bun's built-in TS transpiler when available (the CLI is
  // bun-compiled, so this covers the common case with zero external deps).
  // Fall back to esbuild for Node.js environments, and skip validation
  // gracefully if neither is available — the cloud sandbox will catch real
  // syntax errors at execution time anyway.
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const Bun = (globalThis as any).Bun;
  if (typeof Bun !== 'undefined') {
    try {
      // Bun.build validates TS syntax during transpilation. A syntax error
      // throws synchronously or returns build failures.
      const result = await Bun.build({
        stdin: { contents: content, loader: 'ts' },
        throw: false,
      });
      if (!result.success && result.logs?.length) {
        const errors = result.logs
          .filter((l: { level?: string }) => l.level === 'error')
          .map((l: { message?: string }) => l.message)
          .join('\n');
        if (errors) {
          throw new Error(`Workflow file has syntax errors:\n${errors}`);
        }
      }
      return;
    } catch (error) {
      if (error instanceof Error && error.message.startsWith('Workflow file has syntax errors')) {
        throw error;
      }
      // Bun.build failed for a non-syntax reason — skip validation
      return;
    }
  }

  // Fallback: try esbuild via npx (for Node.js environments)
  try {
    const { execSync } = await import('node:child_process');
    execSync('npx --yes esbuild --loader=ts', {
      input: content,
      encoding: 'utf-8',
      stdio: ['pipe', 'pipe', 'pipe'],
      timeout: 30000,
    });
  } catch (error) {
    const err = error as { status?: number; killed?: boolean; stderr?: unknown };
    const stderr = typeof err.stderr === 'string' ? err.stderr.trim() : '';
    // Skip validation when esbuild/npx is unavailable: killed by timeout,
    // no exit status, exit 127 (command not found), or stderr mentions
    // "command not found" / "not found".
    if (err.killed || !err.status || err.status === 127 || /command not found|not found/i.test(stderr)) {
      return;
    }
    const message = stderr || 'TypeScript validation failed';
    throw new Error(`Workflow file has syntax errors:\n${message}`);
  }
}

function normalizeRepoName(repoName: string): string {
  return repoName.replace(/\.git$/i, '');
}

function parseGitHubPath(pathname: string): { repoOwner: string; repoName: string } | null {
  const parts = pathname.replace(/^\/+|\/+$/g, '').split('/');
  if (parts.length < 2) return null;
  const repoOwner = parts[0];
  const repoName = normalizeRepoName(parts[1]);
  if (!repoOwner || !repoName) return null;
  return { repoOwner, repoName };
}

export function parseGitHubRemote(remote: string): { repoOwner: string; repoName: string } | null {
  const trimmed = remote.trim();
  const scpMatch = trimmed.match(/^git@github\.com:([^/]+)\/(.+?)\/?$/i);
  if (scpMatch) {
    return {
      repoOwner: scpMatch[1],
      repoName: normalizeRepoName(scpMatch[2]),
    };
  }

  try {
    const url = new URL(trimmed);
    if (url.hostname.toLowerCase() !== 'github.com') return null;
    if (url.protocol !== 'https:' && url.protocol !== 'ssh:') return null;
    return parseGitHubPath(url.pathname);
  } catch {
    return null;
  }
}

function parseGitHubRemoteForPath(absPath: string): { repoOwner: string; repoName: string } | null {
  try {
    const remote = execFileSync('git', ['-C', absPath, 'remote', 'get-url', 'origin'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
      timeout: 5000,
    });
    return parseGitHubRemote(remote);
  } catch {
    return null;
  }
}

export async function resolveWorkflowInput(
  workflowArg: string,
  explicitFileType?: WorkflowFileType
): Promise<ResolvedWorkflowInput> {
  const looksLikeFile =
    path.isAbsolute(workflowArg) ||
    workflowArg.includes(path.sep) ||
    inferWorkflowFileType(workflowArg) !== null;

  try {
    const workflow = await fs.readFile(workflowArg, 'utf-8');
    const fileType = explicitFileType ?? inferWorkflowFileType(workflowArg);
    if (!fileType) {
      throw new Error(`Could not infer workflow type from ${workflowArg}. Use --file-type.`);
    }
    return { workflow, fileType, fromFile: true };
  } catch (error) {
    const err = error as NodeJS.ErrnoException;
    if (err.code === 'EISDIR') {
      throw new Error(`Workflow path is not a file: ${workflowArg}`);
    }
    if (!isMissingFileError(error)) {
      throw error;
    }
  }

  if (looksLikeFile) {
    throw new Error(`Workflow file not found: ${workflowArg}`);
  }

  return {
    workflow: workflowArg,
    fileType: explicitFileType ?? 'yaml',
    fromFile: false,
  };
}

export async function runWorkflow(
  workflowArg: string,
  options: RunWorkflowOptions = {}
): Promise<RunWorkflowResponse> {
  validateRelayflowVersion(options.relayflowVersion);
  const apiUrl = options.apiUrl ?? defaultApiUrl();
  const api = await workflowApiClient(apiUrl);
  const input = await resolveWorkflowInput(workflowArg, options.fileType);

  if (input.fileType === 'ts') {
    await validateTypeScriptWorkflow(input.workflow);
  } else if (input.fileType === 'yaml') {
    console.error('Validating workflow...');
    validateYamlWorkflow(input.workflow, options.relayflowVersion);
  }

  const syncCode = options.syncCode ?? shouldSyncCodeByDefault(workflowArg, options.fileType);
  const requestBody: Record<string, unknown> = {
    workflow: input.workflow,
    fileType: input.fileType,
  };
  if (options.relayflowVersion !== undefined) {
    requestBody.relayflowVersion = options.relayflowVersion;
  }
  if (options.resume) {
    requestBody.resume = options.resume;
  }
  if (options.startFrom) {
    requestBody.startFrom = options.startFrom;
  }
  if (options.previousRunId) {
    requestBody.previousRunId = options.previousRunId;
  }
  if (input.sourceFileType) {
    requestBody.sourceFileType = input.sourceFileType;
  }

  if (syncCode) {
    const declaredPaths = parseWorkflowPaths(input.workflow, input.fileType);
    await validateSnapshotRoots(declaredPaths);
    const t0 = Date.now();
    console.error('Preparing run...');
    const prepResponse = await api.fetch('/api/v1/workflows/prepare', {
      method: 'POST',
      headers: { Accept: 'application/json' },
    });

    const prepPayload = await readJsonResponse(prepResponse);
    if (!prepResponse.ok) {
      throw new Error(`Workflow prepare failed: ${describeResponseError(prepResponse, prepPayload)}`);
    }

    if (!isPrepareWorkflowResponse(prepPayload)) {
      throw new Error('Workflow prepare response was not valid JSON.');
    }

    const prepared = prepPayload;
    // Trusted automation can opt into this machine-readable progress record
    // before code upload and final submission. It lets a supervising process
    // cancel the prepared run if the CLI is interrupted after the launch POST
    // has completed but before the final JSON response is observed.
    if (process.env.AGENT_RELAY_CLOUD_REPORT_PREPARED_RUN_ID === '1') {
      console.error(`${PREPARED_RUN_ID_MARKER}${prepared.runId}`);
    }
    console.error(`  Prepared in ${((Date.now() - t0) / 1000).toFixed(1)}s`);

    let s3Client: S3Client | null = null;
    const uploadCodeObject = async (objectKey: string, tarball: Buffer) => {
      if (isCloudApiWorkflowStorage(prepared)) {
        await uploadCodeObjectToCloudWorkflowStorage(api, prepared.runId, objectKey, tarball);
        return;
      }

      s3Client ??= createScopedS3Client(prepared.s3Credentials);
      const key = scopedCodeKey(prepared.s3Credentials.prefix, objectKey);
      await s3Client.send(
        new PutObjectCommand({
          Bucket: prepared.s3Credentials.bucket,
          Key: key,
          Body: tarball,
          ContentType: 'application/gzip',
        })
      );
    };
    requestBody.runId = prepared.runId;

    if (declaredPaths.length > 0) {
      const seenNames = new Set<string>();
      const pathSubmissions: PathSubmission[] = [];
      const resolvedPathRoots: string[] = [];

      console.error(`Creating ${declaredPaths.length} path tarball(s)...`);
      for (const pathDef of declaredPaths) {
        if (!PATH_NAME_RE.test(pathDef.name) || seenNames.has(pathDef.name)) {
          throw new Error(`Invalid or duplicate workflow path name: ${pathDef.name}`);
        }
        seenNames.add(pathDef.name);

        const absolutePath = path.resolve(process.cwd(), pathDef.path);
        resolvedPathRoots.push(absolutePath);
        const s3CodeKey = `code-${pathDef.name}.tar.gz`;

        const t1 = Date.now();
        const tarball = await createTarball(absolutePath);
        console.error(
          `  ${pathDef.name}: ${(tarball.length / 1024).toFixed(0)}KB in ${((Date.now() - t1) / 1000).toFixed(1)}s`
        );

        const t2 = Date.now();
        await uploadCodeObject(s3CodeKey, tarball);
        console.error(`  ${pathDef.name}: uploaded in ${((Date.now() - t2) / 1000).toFixed(1)}s`);

        const repo = parseGitHubRemoteForPath(absolutePath);
        pathSubmissions.push({
          name: pathDef.name,
          s3CodeKey,
          ...(repo ? { repoOwner: repo.repoOwner, repoName: repo.repoName } : {}),
          ...(pathDef.pushBranch ? { pushBranch: pathDef.pushBranch } : {}),
          ...(pathDef.pushBase ? { pushBase: pathDef.pushBase } : {}),
          ...(pathDef.pushPrBody ? { pushPrBody: pathDef.pushPrBody } : {}),
        });
      }

      requestBody.paths = pathSubmissions;
      // The workflow file may live under any declared path, not just the first.
      // Pick the root that actually contains it; otherwise drop the hint and
      // let the server fall back to the legacy $HOME upload path.
      let workflowPath: string | null = null;
      for (const root of resolvedPathRoots) {
        workflowPath = relativizeWorkflowPathFromRoot(workflowArg, root);
        if (workflowPath) break;
      }
      if (workflowPath) {
        requestBody.workflowPath = workflowPath;
      }
    } else {
      const t1 = Date.now();
      console.error('Creating tarball...');
      const tarball = await createTarball(process.cwd());
      console.error(
        `  Tarball: ${(tarball.length / 1024).toFixed(0)}KB in ${((Date.now() - t1) / 1000).toFixed(1)}s`
      );

      const t2 = Date.now();
      console.error('Uploading to workflow storage...');
      await uploadCodeObject(prepared.s3CodeKey, tarball);
      console.error(`  Uploaded in ${((Date.now() - t2) / 1000).toFixed(1)}s`);

      requestBody.s3CodeKey = prepared.s3CodeKey;

      // Send the workflow's path inside the synced tarball so the cloud
      // launcher can set WORKFLOW_FILE directly — no $HOME upload dance,
      // sibling-relative imports (e.g. `../shared/models.ts`) resolve
      // against the repo layout. The tarball was produced from
      // process.cwd(), so relativize the user-typed argument against cwd.
      //
      // Absolute paths outside cwd OR paths that would escape the tarball
      // via `..` are dropped silently — the server falls back to the
      // legacy $HOME upload path in that case.
      const workflowPath = relativizeWorkflowPath(workflowArg);
      if (workflowPath) {
        requestBody.workflowPath = workflowPath;
      }
    }
  }

  const t3 = Date.now();
  console.error('Launching workflow...');
  const response = await api.fetch('/api/v1/workflows/run', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      Accept: 'application/json',
    },
    body: JSON.stringify(requestBody),
  });

  console.error(`  Launched in ${((Date.now() - t3) / 1000).toFixed(1)}s`);

  const payload = await readJsonResponse(response);
  if (!response.ok) {
    throw new Error(`Workflow run failed: ${describeResponseError(response, payload)}`);
  }

  if (
    !payload ||
    typeof payload !== 'object' ||
    typeof (payload as { runId?: unknown }).runId !== 'string' ||
    typeof (payload as { status?: unknown }).status !== 'string'
  ) {
    throw new Error('Workflow run response was not valid JSON.');
  }

  return payload as RunWorkflowResponse;
}

export async function scheduleWorkflow(
  workflowArg: string,
  options: ScheduleWorkflowOptions = {}
): Promise<WorkflowSchedule> {
  validateScheduleRelayflowVersion(options.relayflowVersion);
  const hasCron = typeof options.cron === 'string' && options.cron.trim().length > 0;
  const hasAt = typeof options.at === 'string' && options.at.trim().length > 0;
  if (hasCron === hasAt) {
    throw new Error('Provide exactly one of --cron or --at.');
  }

  // Everything that can reject the schedule locally is checked before the
  // snapshot is prepared and uploaded, so a typo never allocates a prepared
  // run scope or uploads an archive that no schedule will reference.
  let scheduledAt: string | undefined;
  if (hasAt) {
    const date = new Date(String(options.at));
    if (Number.isNaN(date.getTime())) {
      throw new Error(`Invalid date for --at: ${options.at}`);
    }
    scheduledAt = date.toISOString();
  }

  const apiUrl = options.apiUrl ?? defaultApiUrl();
  const api = await workflowApiClient(apiUrl);
  const input = await resolveWorkflowInput(workflowArg, options.fileType);

  if (input.fileType === 'ts') {
    await validateTypeScriptWorkflow(input.workflow);
  } else if (input.fileType === 'yaml') {
    console.error('Validating workflow...');
    validateYamlWorkflow(input.workflow, options.relayflowVersion);
  }

  const declaredPaths = parseWorkflowPaths(input.workflow, input.fileType);
  const seenPathNames = new Set<string>();
  for (const pathDef of declaredPaths) {
    if (!PATH_NAME_RE.test(pathDef.name) || seenPathNames.has(pathDef.name)) {
      throw new Error(`Invalid or duplicate workflow path name: ${pathDef.name}`);
    }
    seenPathNames.add(pathDef.name);
  }

  const requestBody: Record<string, unknown> = {
    name: options.name?.trim() || path.basename(workflowArg),
    schedule_type: hasCron ? 'cron' : 'once',
    timezone: options.timezone?.trim() || 'UTC',
    workflowRequest: {
      workflow: input.workflow,
      fileType: input.fileType,
      ...(options.relayflowVersion === undefined ? {} : { relayflowVersion: options.relayflowVersion }),
      ...(input.sourceFileType ? { sourceFileType: input.sourceFileType } : {}),
      ...(options.envSecrets && Object.keys(options.envSecrets).length > 0
        ? { envSecrets: options.envSecrets }
        : {}),
    },
  };
  if (options.description?.trim()) {
    requestBody.description = options.description.trim();
  }
  if (hasCron) {
    requestBody.cron_expression = options.cron?.trim();
  } else {
    requestBody.scheduled_at = scheduledAt;
  }

  // Schedules are snapshots, not future clones: upload the same archive a
  // synced `cloud run` would upload, then let Cloud copy it into each fire's
  // fresh run scope. The prepared-run id is only a storage source reference;
  // it is never launched and no credential is stored in the schedule.
  await validateSnapshotRoots(declaredPaths);
  console.error('Preparing scheduled code snapshot...');
  const prepResponse = await api.fetch('/api/v1/workflows/prepare', {
    method: 'POST',
    headers: { Accept: 'application/json' },
  });
  const prepPayload = await readJsonResponse(prepResponse);
  if (!prepResponse.ok) {
    throw new Error(`Workflow prepare failed: ${describeResponseError(prepResponse, prepPayload)}`);
  }
  if (!isPrepareWorkflowResponse(prepPayload)) {
    throw new Error('Workflow prepare response was not valid JSON.');
  }
  const prepared = prepPayload;
  if (!isCloudApiWorkflowStorage(prepared)) {
    throw new Error(
      `Scheduled workflow snapshots require Cloud's R2 workflow storage; prepare returned backend ${workflowStorageBackend(prepared)}.`
    );
  }
  const scheduledWorkflowRequest = requestBody.workflowRequest as Record<string, unknown>;
  scheduledWorkflowRequest.codeSourceRunId = prepared.runId;
  const uploadedObjectKeys: string[] = [];
  let schedulePostSent = false;
  let schedulePostResponse: Response | undefined;
  const uploadScheduledSnapshot = async (objectKey: string, tarball: Buffer) => {
    await uploadCodeObjectToCloudWorkflowStorage(api, prepared.runId, objectKey, tarball);
    uploadedObjectKeys.push(objectKey);
  };

  try {
    if (declaredPaths.length > 0) {
      const pathSubmissions: PathSubmission[] = [];
      const resolvedPathRoots: string[] = [];
      console.error(`Creating ${declaredPaths.length} scheduled path tarball(s)...`);
      for (const pathDef of declaredPaths) {
        const absolutePath = path.resolve(process.cwd(), pathDef.path);
        resolvedPathRoots.push(absolutePath);
        const s3CodeKey = `code-${pathDef.name}.tar.gz`;
        const tarball = await createTarball(absolutePath);
        await uploadScheduledSnapshot(s3CodeKey, tarball);
        const repo = parseGitHubRemoteForPath(absolutePath);
        pathSubmissions.push({
          name: pathDef.name,
          s3CodeKey,
          ...(repo ? { repoOwner: repo.repoOwner, repoName: repo.repoName } : {}),
          ...(pathDef.pushBranch ? { pushBranch: pathDef.pushBranch } : {}),
          ...(pathDef.pushBase ? { pushBase: pathDef.pushBase } : {}),
          ...(pathDef.pushPrBody ? { pushPrBody: pathDef.pushPrBody } : {}),
        });
      }
      scheduledWorkflowRequest.paths = pathSubmissions;
      // Inline workflow content has no file inside the snapshot; a path hint
      // would point every fire at a file that does not exist.
      if (input.fromFile) {
        for (const root of resolvedPathRoots) {
          const workflowPath = relativizeWorkflowPathFromRoot(workflowArg, root);
          if (workflowPath) {
            scheduledWorkflowRequest.workflowPath = workflowPath;
            break;
          }
        }
      }
    } else {
      const tarball = await createTarball(process.cwd());
      await uploadScheduledSnapshot(prepared.s3CodeKey, tarball);
      scheduledWorkflowRequest.s3CodeKey = prepared.s3CodeKey;
      const workflowPath = input.fromFile ? relativizeWorkflowPath(workflowArg) : null;
      if (workflowPath) {
        scheduledWorkflowRequest.workflowPath = workflowPath;
      }
    }

    schedulePostSent = true;
    const response = await api.fetch('/api/v1/workflows/schedules', {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Accept: 'application/json',
      },
      body: JSON.stringify(requestBody),
    });
    schedulePostResponse = response;

    const payload = await readJsonResponse(response);
    if (!response.ok) {
      throw new Error(`Workflow schedule failed: ${describeResponseError(response, payload)}`);
    }

    if (!isWorkflowScheduleEnvelope(payload)) {
      throw new Error('Workflow schedule response was not valid JSON.');
    }

    return payload.schedule;
  } catch (error) {
    // Once the POST is in flight, the server may have created the schedule even
    // if the client never receives a usable response. Its snapshot must remain
    // intact unless the server definitively rejected the POST.
    if (!schedulePostSent || (schedulePostResponse && !schedulePostResponse.ok)) {
      const cleanupFailures = await cleanupFailedScheduledSnapshot(api, prepared.runId, uploadedObjectKeys);
      rethrowScheduleFailure(error, cleanupFailures);
    }
    rethrowUncertainScheduleFailure(error);
  }
}

export async function listWorkflowSchedules(options: { apiUrl?: string } = {}): Promise<WorkflowSchedule[]> {
  const apiUrl = options.apiUrl ?? defaultApiUrl();
  const api = await workflowApiClient(apiUrl);
  const response = await api.fetch('/api/v1/workflows/schedules', {
    headers: { Accept: 'application/json' },
  });

  const payload = await readJsonResponse(response);
  if (!response.ok) {
    throw new Error(`Schedule list failed: ${describeResponseError(response, payload)}`);
  }
  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
    throw new Error('Schedule list response was not valid JSON.');
  }

  const schedules = (payload as { schedules?: unknown }).schedules;
  if (!Array.isArray(schedules)) {
    throw new Error('Schedule list response was not valid JSON.');
  }

  return schedules.filter(isWorkflowSchedule);
}

export async function getRunStatus(
  runId: string,
  options: { apiUrl?: string } = {}
): Promise<Record<string, unknown>> {
  const apiUrl = options.apiUrl ?? defaultApiUrl();
  const api = await workflowApiClient(apiUrl);
  const response = await api.fetch(`/api/v1/workflows/runs/${encodeURIComponent(runId)}`, {
    headers: { Accept: 'application/json' },
  });

  const payload = await readJsonResponse(response);
  if (!response.ok) {
    throw new Error(`Status request failed: ${describeResponseError(response, payload)}`);
  }

  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
    throw new Error('Status response was not valid JSON.');
  }

  return payload as Record<string, unknown>;
}

export async function cancelWorkflow(
  runId: string,
  options: { apiUrl?: string } = {}
): Promise<{ runId: string; status: string }> {
  const apiUrl = options.apiUrl ?? defaultApiUrl();
  const api = await workflowApiClient(apiUrl);
  const response = await api.fetch(`/api/v1/workflows/runs/${encodeURIComponent(runId)}/cancel`, {
    method: 'POST',
    headers: { Accept: 'application/json' },
  });

  const payload = await readJsonResponse(response);
  if (!response.ok) {
    throw new Error(`Cancel failed: ${describeResponseError(response, payload)}`);
  }

  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
    throw new Error('Cancel response was not valid JSON.');
  }

  return payload as { runId: string; status: string };
}

export async function getRunLogs(
  runId: string,
  options: {
    apiUrl?: string;
    offset?: number;
    sandboxId?: string;
  } = {}
): Promise<WorkflowLogsResponse> {
  const apiUrl = options.apiUrl ?? defaultApiUrl();
  const api = await workflowApiClient(apiUrl);
  const searchParams = new URLSearchParams();
  if (typeof options.offset === 'number') {
    searchParams.set('offset', String(options.offset));
  }
  if (options.sandboxId) {
    searchParams.set('sandboxId', options.sandboxId);
  }

  const requestPath = `/api/v1/workflows/runs/${encodeURIComponent(runId)}/logs${searchParams.size ? `?${searchParams.toString()}` : ''}`;

  const response = await api.fetch(requestPath, {
    headers: { Accept: 'application/json' },
  });

  const payload = await readJsonResponse(response);
  if (!response.ok) {
    throw new Error(`Log request failed: ${describeResponseError(response, payload)}`);
  }

  if (
    !payload ||
    typeof payload !== 'object' ||
    typeof (payload as { content?: unknown }).content !== 'string' ||
    typeof (payload as { offset?: unknown }).offset !== 'number' ||
    typeof (payload as { totalSize?: unknown }).totalSize !== 'number' ||
    typeof (payload as { done?: unknown }).done !== 'boolean'
  ) {
    throw new Error('Log response was not valid JSON.');
  }

  return payload as WorkflowLogsResponse;
}

export async function syncWorkflowPatch(
  runId: string,
  options: { apiUrl?: string } = {}
): Promise<SyncPatchResponse> {
  const apiUrl = options.apiUrl ?? defaultApiUrl();
  const api = await workflowApiClient(apiUrl);

  // Verify the run is completed
  const statusResponse = await api.fetch(`/api/v1/workflows/runs/${encodeURIComponent(runId)}`, {
    headers: { Accept: 'application/json' },
  });

  if (!statusResponse.ok) {
    const payload = await readJsonResponse(statusResponse);
    throw new Error(`Failed to fetch run status: ${describeResponseError(statusResponse, payload)}`);
  }

  const runData = (await statusResponse.json()) as { status?: string };
  if (runData.status !== 'completed' && runData.status !== 'failed' && runData.status !== 'cancelled') {
    throw new Error(`Run is still ${runData.status ?? 'unknown'}. Wait for completion before syncing.`);
  }

  // Download the patch
  const response = await api.fetch(`/api/v1/workflows/runs/${encodeURIComponent(runId)}/patch`, {
    headers: { Accept: 'application/json' },
  });

  const payload = await readJsonResponse(response);
  if (!response.ok) {
    throw new Error(`Patch download failed: ${describeResponseError(response, payload)}`);
  }

  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
    throw new Error('Patch response was not valid JSON.');
  }

  const obj = payload as { hasChanges?: unknown; patches?: unknown };
  const hasLegacyShape = typeof obj.hasChanges === 'boolean';
  const hasMultiShape =
    obj.patches !== null && typeof obj.patches === 'object' && !Array.isArray(obj.patches);
  if (!hasLegacyShape && !hasMultiShape) {
    throw new Error('Patch response was not valid JSON.');
  }

  return payload as SyncPatchResponse;
}

// ── Internal helpers ──────────────────────────────────────────────────────────

type WorkflowHttpClient = {
  fetch(requestPath: string, init?: RequestInit): Promise<Response>;
};

async function storedWorkflowClient(apiUrl: string): Promise<WorkflowHttpClient> {
  let auth = await ensureAuthenticated(apiUrl);
  return {
    async fetch(requestPath, init = {}) {
      const result = await authorizedApiFetch(auth, requestPath, init);
      auth = result.auth;
      return result.response;
    },
  };
}

async function workflowApiClient(apiUrl: string): Promise<WorkflowHttpClient> {
  return WorkflowApiKeyClient.fromEnv(apiUrl) ?? storedWorkflowClient(apiUrl);
}

async function readJsonResponse(response: Response): Promise<unknown> {
  const rawBody = await response.text();
  if (!rawBody) {
    return null;
  }

  try {
    return JSON.parse(rawBody);
  } catch {
    return rawBody;
  }
}

function describeResponseError(response: Response, payload: unknown): string {
  if (typeof payload === 'string' && payload.trim()) {
    return `${response.status} ${response.statusText}: ${payload.trim()}`;
  }

  if (payload && typeof payload === 'object' && !Array.isArray(payload)) {
    const record = payload as Record<string, unknown>;
    const message = record.error ?? record.message;
    if (typeof message === 'string' && message.trim()) {
      return `${response.status} ${response.statusText}: ${message.trim()}`;
    }
  }

  return `${response.status} ${response.statusText}`;
}

function isWorkflowScheduleEnvelope(payload: unknown): payload is { schedule: WorkflowSchedule } {
  return (
    Boolean(payload) &&
    typeof payload === 'object' &&
    !Array.isArray(payload) &&
    isWorkflowSchedule((payload as { schedule?: unknown }).schedule)
  );
}

function isWorkflowSchedule(value: unknown): value is WorkflowSchedule {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    return false;
  }
  const record = value as Record<string, unknown>;
  const hasNullableString = (field: string): boolean =>
    record[field] === null || typeof record[field] === 'string';
  return (
    typeof record.id === 'string' &&
    typeof record.relaycronScheduleId === 'string' &&
    typeof record.userId === 'string' &&
    typeof record.workspaceId === 'string' &&
    typeof record.organizationId === 'string' &&
    typeof record.name === 'string' &&
    hasNullableString('description') &&
    (record.scheduleType === 'once' || record.scheduleType === 'cron') &&
    hasNullableString('cronExpression') &&
    hasNullableString('scheduledAt') &&
    typeof record.timezone === 'string' &&
    typeof record.status === 'string' &&
    hasNullableString('lastTriggeredRunId') &&
    hasNullableString('lastTriggeredAt') &&
    typeof record.createdAt === 'string' &&
    typeof record.updatedAt === 'string'
  );
}

function isMissingFileError(error: unknown): error is NodeJS.ErrnoException {
  return Boolean(error && typeof error === 'object' && 'code' in error && error.code === 'ENOENT');
}

function isPrepareWorkflowResponse(payload: unknown): payload is PrepareWorkflowResponse {
  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
    return false;
  }

  const record = payload as Record<string, unknown>;
  const s3Creds = record.s3Credentials;
  if (!s3Creds || typeof s3Creds !== 'object' || Array.isArray(s3Creds)) {
    return false;
  }

  const creds = s3Creds as Record<string, unknown>;
  return (
    typeof record.runId === 'string' &&
    typeof record.s3CodeKey === 'string' &&
    typeof creds.accessKeyId === 'string' &&
    typeof creds.secretAccessKey === 'string' &&
    typeof creds.sessionToken === 'string' &&
    typeof creds.bucket === 'string' &&
    typeof creds.prefix === 'string' &&
    (creds.backend === undefined || creds.backend === 's3' || creds.backend === 'cloud-api')
  );
}

function isCloudApiWorkflowStorage(prepared: PrepareWorkflowResponse): boolean {
  return prepared.workflowStorage?.backend === 'cloud-api' || prepared.s3Credentials.backend === 'cloud-api';
}

function workflowStorageBackend(prepared: PrepareWorkflowResponse): string {
  return prepared.workflowStorage?.backend ?? prepared.s3Credentials.backend ?? 's3';
}

function workflowStorageObjectPath(runId: string, objectKey: string): string {
  const encodedRunId = encodeURIComponent(runId);
  const encodedKey = objectKey.split('/').map(encodeURIComponent).join('/');
  return `/api/v1/workflows/runs/${encodedRunId}/storage/${encodedKey}`;
}

async function uploadCodeObjectToCloudWorkflowStorage(
  api: WorkflowHttpClient,
  runId: string,
  objectKey: string,
  tarball: Buffer
): Promise<void> {
  const response = await api.fetch(workflowStorageObjectPath(runId, objectKey), {
    method: 'PUT',
    headers: {
      'content-type': 'application/gzip',
      accept: 'application/json',
    },
    body: tarball as unknown as BodyInit,
  });
  const payload = await readJsonResponse(response);
  if (!response.ok) {
    throw new Error(`Workflow storage upload failed: ${describeResponseError(response, payload)}`);
  }
}

async function tombstoneCodeObjectInCloudWorkflowStorage(
  api: WorkflowHttpClient,
  runId: string,
  objectKey: string
): Promise<void> {
  // Cloud's workflow-storage route has no object-delete operation. An empty
  // overwrite erases the uploaded archive before the prepared run is cancelled;
  // the now-empty run-scoped object is retained under Cloud's storage lifecycle.
  const response = await api.fetch(workflowStorageObjectPath(runId, objectKey), {
    method: 'PUT',
    headers: {
      'content-type': 'application/octet-stream',
      accept: 'application/json',
    },
    body: Buffer.alloc(0) as unknown as BodyInit,
  });
  const payload = await readJsonResponse(response);
  if (!response.ok) {
    throw new Error(`Workflow storage tombstone failed: ${describeResponseError(response, payload)}`);
  }
}

async function cancelPreparedWorkflow(api: WorkflowHttpClient, runId: string): Promise<void> {
  const response = await api.fetch(`/api/v1/workflows/runs/${encodeURIComponent(runId)}/cancel`, {
    method: 'POST',
    headers: { Accept: 'application/json' },
  });
  const payload = await readJsonResponse(response);
  if (!response.ok) {
    throw new Error(`Prepared workflow cancellation failed: ${describeResponseError(response, payload)}`);
  }
}

async function cleanupFailedScheduledSnapshot(
  api: WorkflowHttpClient,
  runId: string,
  uploadedObjectKeys: readonly string[]
): Promise<unknown[]> {
  const cleanupFailures: unknown[] = [];
  for (const objectKey of uploadedObjectKeys) {
    try {
      await tombstoneCodeObjectInCloudWorkflowStorage(api, runId, objectKey);
    } catch (error) {
      cleanupFailures.push(error);
    }
  }
  try {
    await cancelPreparedWorkflow(api, runId);
  } catch (error) {
    cleanupFailures.push(error);
  }
  return cleanupFailures;
}

function rethrowScheduleFailure(error: unknown, cleanupFailures: readonly unknown[]): never {
  if (cleanupFailures.length === 0) {
    throw error;
  }

  const cleanupMessage = cleanupFailures
    .map((failure) => (failure instanceof Error ? failure.message : String(failure)))
    .join('; ');
  if (error instanceof Error) {
    error.message = `${error.message} (scheduled snapshot cleanup failed: ${cleanupMessage})`;
    throw error;
  }
  throw new Error(`${String(error)} (scheduled snapshot cleanup failed: ${cleanupMessage})`, {
    cause: error,
  });
}

function rethrowUncertainScheduleFailure(error: unknown): never {
  const note = 'The schedule may have been created; the scheduled snapshot was left in place.';
  if (error instanceof Error) {
    error.message = `${error.message} (${note})`;
    throw error;
  }
  throw new Error(`${String(error)} (${note})`, { cause: error });
}

function createScopedS3Client(s3Credentials: S3Credentials): S3Client {
  return new S3Client({
    region: process.env.AWS_REGION ?? process.env.AWS_DEFAULT_REGION ?? 'us-east-1',
    credentials: {
      accessKeyId: s3Credentials.accessKeyId,
      secretAccessKey: s3Credentials.secretAccessKey,
      sessionToken: s3Credentials.sessionToken,
    },
  });
}

async function validateSnapshotRoots(paths: readonly { path: string }[]): Promise<void> {
  const roots = paths.length ? paths.map((entry) => path.resolve(entry.path)) : [process.cwd()];
  for (const root of roots) await resolveRelativeRelayHome(root);
}

async function resolveRelativeRelayHome(
  rootDir: string,
  env: NodeJS.ProcessEnv = process.env
): Promise<string | null> {
  const configured = env.AGENT_RELAY_HOME?.trim();
  if (!configured) return null;

  const realRoot = await fs.realpath(rootDir).catch(() => path.resolve(rootDir));
  const realHome = await fs.realpath(configured).catch(() => path.resolve(configured));
  const rootWithinHome = path.relative(realHome, realRoot);
  if (
    !rootWithinHome ||
    (rootWithinHome !== '..' &&
      !rootWithinHome.startsWith(`..${path.sep}`) &&
      !path.isAbsolute(rootWithinHome))
  ) {
    throw new Error('Cannot archive a workflow inside AGENT_RELAY_HOME.');
  }
  const rel = path.relative(realRoot, realHome);
  const normalized = normalizeEntryPath(rel).replace(/\/+$/, '');
  if (
    !normalized ||
    normalized === '.' ||
    normalized === '..' ||
    normalized.startsWith('../') ||
    path.isAbsolute(rel)
  ) {
    return null;
  }
  return normalized;
}

function isUnderRelativePath(entryPath: string, relativeRoot: string | null): boolean {
  if (!relativeRoot) return false;
  const normalized = normalizeEntryPath(entryPath).replace(/\/+$/, '');
  if (!normalized) return false;
  if (process.platform === 'win32') {
    const entryLower = normalized.toLowerCase();
    const rootLower = relativeRoot.toLowerCase();
    return entryLower === rootLower || entryLower.startsWith(`${rootLower}/`);
  }
  return normalized === relativeRoot || normalized.startsWith(`${relativeRoot}/`);
}

async function buildCredentialExcluder(
  rootDir: string,
  patterns: readonly string[],
  env: NodeJS.ProcessEnv = process.env
): Promise<(entryPath: string) => boolean> {
  const credentialIg = ignore().add(patterns);
  const relayHomeRel = await resolveRelativeRelayHome(rootDir, env);
  return (entryPath: string): boolean => {
    const normalized = normalizeEntryPath(entryPath);
    if (!normalized || normalized === '.') return false;
    return isUnderRelativePath(normalized, relayHomeRel) || credentialIg.ignores(normalized);
  };
}

async function createTarball(rootDir: string, env: NodeJS.ProcessEnv = process.env): Promise<Buffer> {
  const absoluteRoot = path.resolve(rootDir);

  let gitFiles: string | undefined;
  try {
    const { execSync } = await import('node:child_process');
    gitFiles = execSync('git ls-files -z', {
      cwd: absoluteRoot,
      encoding: 'utf-8',
      maxBuffer: 50 * 1024 * 1024,
      stdio: ['ignore', 'pipe', 'ignore'],
    });
  } catch {
    // Git is unavailable here. Apply repository ignore rules during the directory walk.
  }

  if (gitFiles !== undefined) {
    const excluded = await buildCredentialExcluder(absoluteRoot, RELAY_CREDENTIAL_SYNC_EXCLUDES, env);
    // The index retains unstaged deletions. lstat also preserves tracked dangling symlinks.
    const files = gitFiles
      .split('\0')
      .filter(
        (file) =>
          file && !excluded(file) && lstatSync(path.join(absoluteRoot, file), { throwIfNoEntry: false })
      );
    // Only archive explicit Git entries. A tracked directory may be a submodule.
    const tarStream = tar.create(
      { gzip: true, cwd: absoluteRoot, portable: true, noDirRecurse: true },
      files.length ? files.map((file) => `./${file}`) : ['.']
    );
    return readTarStream(tarStream);
  }

  const isMandatoryCredentialExcluded = await buildCredentialExcluder(
    absoluteRoot,
    MANDATORY_CREDENTIAL_SYNC_EXCLUDES,
    env
  );
  const repoIg = await buildRepoIgnoreMatcher(absoluteRoot);
  const tarStream = tar.create(
    {
      gzip: true,
      cwd: absoluteRoot,
      portable: true,
      filter(entryPath: string): boolean {
        const normalized = normalizeEntryPath(entryPath);
        if (!normalized || normalized === '.') return true;
        return !isMandatoryCredentialExcluded(normalized) && !repoIg.ignores(normalized);
      },
    },
    ['.']
  );

  return readTarStream(tarStream);
}

// tar 8 returns a web ReadableStream, which not every TypeScript lib types as async-iterable.
async function readTarStream(stream: ReadableStream<Uint8Array>): Promise<Buffer> {
  return Buffer.from(await new Response(stream).arrayBuffer());
}

async function buildRepoIgnoreMatcher(rootDir: string): Promise<ignore.Ignore> {
  const ig = ignore();
  ig.add(CODE_SYNC_EXCLUDES);

  try {
    const gitignoreContent = await fs.readFile(path.join(rootDir, '.gitignore'), 'utf-8');
    ig.add(gitignoreContent);
  } catch (error) {
    if (!isMissingFileError(error)) {
      throw error;
    }
  }

  return ig;
}

function normalizeEntryPath(entryPath: string): string {
  return entryPath.split(path.sep).join('/').replace(/^\.\//, '');
}

function scopedCodeKey(prefix: string, key: string): string {
  return [prefix, key].filter(Boolean).join('/');
}

/**
 * Turn the user-typed workflow path into a path **relative to the tarball
 * root** (process.cwd()) that the cloud launcher can append to
 * `/project/` to locate the file inside the synced code tree.
 *
 * Returns `null` when the result would escape the tarball (absolute
 * outside cwd, or contains `..`). Callers drop the hint in that case —
 * the server falls back to the legacy $HOME upload path, which still
 * works (it just breaks sibling-relative imports, the pre-existing
 * behaviour this field was added to fix).
 */
export function relativizeWorkflowPath(workflowArg: string): string | null {
  return relativizeWorkflowPathFromRoot(workflowArg, process.cwd());
}

function relativizeWorkflowPathFromRoot(workflowArg: string, rootDir: string): string | null {
  const absolute = path.resolve(process.cwd(), workflowArg);
  let rel = path.relative(rootDir, absolute);
  if (rel.length === 0) return null;
  // Normalize to forward slashes so the server-side validator (which
  // runs on Linux Lambda) gets the same shape regardless of the CLI OS.
  rel = rel.split(path.sep).join('/');
  if (rel.startsWith('../') || rel === '..') return null;
  if (path.isAbsolute(rel)) return null;
  return rel;
}
