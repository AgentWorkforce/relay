import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import path from 'node:path';
import os from 'node:os';
import { execFileSync } from 'node:child_process';
import { mkdir, mkdtemp, readdir, readFile, realpath, rm, writeFile } from 'node:fs/promises';
import * as tar from 'tar';
import type { RunWorkflowResponse } from './types.js';

const s3SendMock = vi.hoisted(() => vi.fn());
const s3ClientConstructorMock = vi.hoisted(() => vi.fn());
const ensureAuthenticatedMock = vi.hoisted(() => vi.fn());
const authorizedApiFetchMock = vi.hoisted(() => vi.fn());

afterEach(() => {
  vi.unstubAllEnvs();
  vi.unstubAllGlobals();
});

vi.mock('@aws-sdk/client-s3', () => {
  class PutObjectCommand {
    input: unknown;
    constructor(input: unknown) {
      this.input = input;
    }
  }
  class S3Client {
    constructor() {
      s3ClientConstructorMock();
    }
    send(command: unknown) {
      return s3SendMock(command);
    }
  }
  return { PutObjectCommand, S3Client };
});

vi.mock('./auth.js', () => ({
  ensureAuthenticated: (...args: unknown[]) => ensureAuthenticatedMock(...args),
  authorizedApiFetch: (...args: unknown[]) => authorizedApiFetchMock(...args),
}));

import {
  listWorkflowSchedules,
  parseGitHubRemote,
  parseWorkflowPaths,
  relativizeWorkflowPath,
  runWorkflow,
  scheduleWorkflow,
} from './workflows.js';

const INLINE_WORKFLOW = [
  'version: "1.0"',
  'name: selector-contract',
  'swarm:',
  '  pattern: dag',
  'agents: []',
  'workflows: []',
].join('\n');

// The v2 kernel spec of the same thing: a flat `steps` list, no swarm roster.
// These selector tests assert the request body, but the document still has to
// match the generation being requested or validation refuses it before send.
const INLINE_V2_WORKFLOW = [
  'version: "0.1.0"',
  'name: selector-contract',
  'steps:',
  '  - id: noop',
  '    type: deterministic',
  '    command: "true"',
].join('\n');

describe('relayflow version request contract', () => {
  beforeEach(() => {
    ensureAuthenticatedMock.mockResolvedValue({ accessToken: 'token' });
  });

  afterEach(() => {
    vi.clearAllMocks();
  });

  function captureRunBodies(): string[] {
    const bodies: string[] = [];
    authorizedApiFetchMock.mockImplementation(async (_auth, requestPath, init) => {
      expect(requestPath).toBe('/api/v1/workflows/run');
      bodies.push(String(init?.body));
      return {
        auth: { accessToken: 'token' },
        response: new Response(JSON.stringify({ runId: 'run-1', status: 'pending' }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }),
      };
    });
    return bodies;
  }

  it('preserves the omitted run request byte-for-byte without a relayflowVersion field', async () => {
    const bodies = captureRunBodies();

    await runWorkflow(INLINE_WORKFLOW, { syncCode: false });

    expect(bodies).toEqual([JSON.stringify({ workflow: INLINE_WORKFLOW, fileType: 'yaml' })]);
    expect(bodies[0]).not.toContain('relayflowVersion');
  });

  it.each(['v1', 'v2'] as const)('sends an explicit %s run selector', async (relayflowVersion) => {
    const bodies = captureRunBodies();
    const workflow = relayflowVersion === 'v2' ? INLINE_V2_WORKFLOW : INLINE_WORKFLOW;

    await runWorkflow(workflow, { syncCode: false, relayflowVersion });

    expect(JSON.parse(bodies[0])).toEqual({
      workflow,
      fileType: 'yaml',
      relayflowVersion,
    });
  });

  it('keeps the explicit selector alongside all existing resume selectors', async () => {
    const bodies = captureRunBodies();

    await runWorkflow(INLINE_V2_WORKFLOW, {
      syncCode: false,
      relayflowVersion: 'v2',
      resume: 'run-resume',
      startFrom: 'repair',
      previousRunId: 'run-cache',
    });

    expect(JSON.parse(bodies[0])).toEqual({
      workflow: INLINE_V2_WORKFLOW,
      fileType: 'yaml',
      relayflowVersion: 'v2',
      resume: 'run-resume',
      startFrom: 'repair',
      previousRunId: 'run-cache',
    });
  });

  it('rejects an unknown run selector before authentication, filesystem, or network access', async () => {
    await expect(
      runWorkflow('missing-workflow.yaml', {
        syncCode: false,
        relayflowVersion: 'V2',
      } as never)
    ).rejects.toThrow('relayflowVersion must be v1 or v2');

    expect(ensureAuthenticatedMock).not.toHaveBeenCalled();
    expect(authorizedApiFetchMock).not.toHaveBeenCalled();
  });
});

describe('relativizeWorkflowPath', () => {
  let tmpRoot: string;
  let originalCwd: string;

  beforeEach(async () => {
    originalCwd = process.cwd();
    // On macOS os.tmpdir() is a symlink (e.g. /var → /private/var), so
    // after chdir() process.cwd() returns the realpath. Resolve both up
    // front so assertions that build absolute paths relative to the
    // temp dir compare apples to apples.
    tmpRoot = await realpath(await mkdtemp(path.join(os.tmpdir(), 'relativize-workflow-')));
    process.chdir(tmpRoot);
  });

  afterEach(async () => {
    process.chdir(originalCwd);
    await rm(tmpRoot, { recursive: true, force: true });
    vi.clearAllMocks();
  });

  it('returns a forward-slash relative path for a sibling of cwd', () => {
    const result = relativizeWorkflowPath('workflows/foo.ts');
    expect(result).toBe('workflows/foo.ts');
  });

  it('strips a leading ./', () => {
    const result = relativizeWorkflowPath('./workflows/foo.ts');
    expect(result).toBe('workflows/foo.ts');
  });

  it('relativizes an absolute path that lives inside cwd', () => {
    const abs = path.join(tmpRoot, 'nested', 'workflow.ts');
    const result = relativizeWorkflowPath(abs);
    expect(result).toBe('nested/workflow.ts');
  });

  it('returns null for an absolute path outside cwd', async () => {
    // realpath() so the comparison is symlink-stable on macOS (same
    // reason we realpath() tmpRoot above).
    const outsideDir = await realpath(os.tmpdir());
    const outside = path.resolve(outsideDir, 'not-in-cwd', 'workflow.ts');
    const result = relativizeWorkflowPath(outside);
    expect(result).toBeNull();
  });

  it('returns null for a path that escapes cwd via ..', () => {
    const result = relativizeWorkflowPath('../escaped.ts');
    expect(result).toBeNull();
  });

  it('returns null when the arg resolves to cwd itself', () => {
    const result = relativizeWorkflowPath('.');
    expect(result).toBeNull();
  });
});

describe('parseWorkflowPaths', () => {
  it('extracts paths from YAML workflow source', () => {
    const paths = parseWorkflowPaths(
      [
        'version: "1.0"',
        'name: multi',
        'paths:',
        '  - name: cloud',
        '    path: .',
        '  - name: relay',
        '    path: ../relay',
        'swarm:',
        '  pattern: dag',
        'agents: []',
        'workflows: []',
      ].join('\n'),
      'yaml'
    );

    expect(paths).toEqual([
      { name: 'cloud', path: '.' },
      { name: 'relay', path: '../relay' },
    ]);
  });

  it('extracts push-back options from YAML workflow paths', () => {
    const paths = parseWorkflowPaths(
      [
        'version: "1.0"',
        'name: multi',
        'paths:',
        '  - name: cloud',
        '    path: .',
        '    pushBranch: feature/api-keys',
        '    pushBase: develop',
        '    pushPrBody: Custom body',
        'swarm:',
        '  pattern: dag',
        'agents: []',
        'workflows: []',
      ].join('\n'),
      'yaml'
    );

    expect(paths).toEqual([
      {
        name: 'cloud',
        path: '.',
        pushBranch: 'feature/api-keys',
        pushBase: 'develop',
        pushPrBody: 'Custom body',
      },
    ]);
  });

  it('keeps escaped YAML quotes in a path and PR body before a trailing comment', () => {
    const paths = parseWorkflowPaths(
      String.raw`paths:
  - name: docs
    path: '../team''s repo' # local checkout
    pushPrBody: "Fix \"example #42\" today" # note`,
      'yaml'
    );

    expect(paths).toEqual([{ name: 'docs', path: "../team's repo", pushPrBody: 'Fix "example #42" today' }]);
  });

  it('keeps escaped TypeScript quotes and backslashes in path declarations', () => {
    const paths = parseWorkflowPaths(
      String.raw`workflow('docs').paths([
        { name: 'docs', path: '..\\team\'s repo', pushPrBody: "Fix \"example\" today" }
      ])`,
      'ts'
    );

    expect(paths).toEqual([{ name: 'docs', path: "..\\team's repo", pushPrBody: 'Fix "example" today' }]);
  });

  it('decodes either escaped quote inside a TypeScript string', () => {
    const paths = parseWorkflowPaths(
      String.raw`const cfg = { paths: [{ name: 'docs', path: "team\'s", pushPrBody: 'Fix \"docs\"' }] };`,
      'ts'
    );

    expect(paths).toEqual([{ name: 'docs', path: "team's", pushPrBody: 'Fix "docs"' }]);
  });

  it('ignores path properties quoted in earlier TypeScript fields', () => {
    const paths = parseWorkflowPaths(
      String.raw`const cfg = { paths: [{
        name: 'docs',
        pushPrBody: "Show \"}]\" // path: 'other'",
        path: /* local */ "real\\"
      }] };`,
      'ts'
    );

    expect(paths).toEqual([{ name: 'docs', path: 'real\\', pushPrBody: `Show "}]" // path: 'other'` }]);
  });

  it('does not sync path declarations inside TypeScript strings or templates', () => {
    const paths = parseWorkflowPaths(
      [
        'const metadata = { paths: "[]" };',
        "const items = [{ name: 'unrelated', path: '../unrelated' }];",
        "const example = `workflow().paths([{ name: 'extra', path: '../extra' }])`;",
        "workflow().paths([{ name: 'docs', path: '.',",
        "  pushPrBody: \"Example paths: [{ name: 'demo', path: '../demo' }]\" }]);",
      ].join('\n'),
      'ts'
    );

    expect(paths).toEqual([
      { name: 'docs', path: '.', pushPrBody: "Example paths: [{ name: 'demo', path: '../demo' }]" },
    ]);
  });

  it('extracts paths from TS workflow source', () => {
    const paths = parseWorkflowPaths(
      `
      export const config = {
        version: '1.0',
        paths: [
          { name: 'cloud', path: '.' },
          { name: "relay", path: "../relay" },
        ],
        swarm: { pattern: 'dag' },
      };
      `,
      'ts'
    );

    expect(paths).toEqual([
      { name: 'cloud', path: '.' },
      { name: 'relay', path: '../relay' },
    ]);
  });

  it('accepts widened run workflow patch push response types', () => {
    const response = {
      runId: 'run-1',
      status: 'completed',
      patches: {
        cloud: {
          s3Key: 'user/run/changes-cloud.patch',
          pushedTo: {
            branch: 'agent-relay/run-run-1',
            prUrl: 'https://github.com/acme/cloud/pull/1',
            sha: 'abc123',
            base: { branch: 'main', sha: 'base123' },
            strategy: 'contents_api',
          },
        },
        relay: {
          s3Key: 'user/run/changes-relay.patch',
          pushError: {
            code: 'base_branch_moved',
            message: 'Base moved',
            observedBaseSha: 'base456',
            base: { branch: 'main', sha: 'base123' },
          },
        },
      },
    } satisfies RunWorkflowResponse;

    expect(response.patches.cloud.pushedTo.prUrl).toContain('/pull/1');
  });

  it('extracts paths from fluent TS workflow source', () => {
    const paths = parseWorkflowPaths(
      `
      workflow('probe')
        .paths([
          { name: 'cloud', path: '.' },
          { name: 'relay', path: '../relay' },
        ])
        .run();
      `,
      'ts'
    );

    expect(paths).toEqual([
      { name: 'cloud', path: '.' },
      { name: 'relay', path: '../relay' },
    ]);
  });

  it('reads a YAML block scalar pushPrBody', () => {
    const paths = parseWorkflowPaths(
      [
        'paths:',
        '  - name: cloud',
        '    path: .',
        '    pushPrBody: |',
        '      First line',
        '      Second line',
        '    pushBranch: feature/x',
        'swarm:',
        '  pattern: dag',
      ].join('\n'),
      'yaml'
    );

    expect(paths).toEqual([
      {
        name: 'cloud',
        path: '.',
        pushBranch: 'feature/x',
        pushPrBody: 'First line\nSecond line',
      },
    ]);
  });

  it('folds a YAML folded (>) pushPrBody', () => {
    const paths = parseWorkflowPaths(
      [
        'paths:',
        '  - name: cloud',
        '    path: .',
        '    pushPrBody: >',
        '      First line',
        '      still first paragraph',
        '',
        '      Second paragraph',
      ].join('\n'),
      'yaml'
    );

    expect(paths).toEqual([
      {
        name: 'cloud',
        path: '.',
        pushPrBody: 'First line still first paragraph\nSecond paragraph',
      },
    ]);
  });

  it('ignores commented-out paths in TS workflow source', () => {
    const paths = parseWorkflowPaths(
      `
      export const config = {
        // paths: [{ name: 'old', path: '../old' }],
        paths: [
          { name: 'cloud', path: '.' },
          /* { name: 'disabled', path: '../disabled' }, */
          { name: 'relay', path: '../relay' },
        ],
      };
      `,
      'ts'
    );

    expect(paths).toEqual([
      { name: 'cloud', path: '.' },
      { name: 'relay', path: '../relay' },
    ]);
  });

  it('does not treat // inside a TS string as a comment', () => {
    const paths = parseWorkflowPaths(
      `
      export const config = {
        paths: [
          { name: 'cloud', path: 'https://example.com/repo' },
        ],
      };
      `,
      'ts'
    );

    expect(paths).toEqual([{ name: 'cloud', path: 'https://example.com/repo' }]);
  });
});

describe('parseGitHubRemote', () => {
  it('parses scp-style GitHub remotes', () => {
    expect(parseGitHubRemote('git@github.com:Owner/Name.git')).toEqual({
      repoOwner: 'Owner',
      repoName: 'Name',
    });
  });

  it('parses HTTPS GitHub remotes', () => {
    expect(parseGitHubRemote('https://github.com/Owner/Name')).toEqual({
      repoOwner: 'Owner',
      repoName: 'Name',
    });
    expect(parseGitHubRemote('https://github.com/Owner/Name.git')).toEqual({
      repoOwner: 'Owner',
      repoName: 'Name',
    });
  });

  it('parses ssh:// GitHub remotes', () => {
    expect(parseGitHubRemote('ssh://git@github.com/Owner/Name.git')).toEqual({
      repoOwner: 'Owner',
      repoName: 'Name',
    });
  });

  it('returns null for non-GitHub remotes', () => {
    expect(parseGitHubRemote('https://gitlab.com/Owner/Name.git')).toBeNull();
    expect(parseGitHubRemote('not-a-url')).toBeNull();
  });
});

describe('runWorkflow code sync', () => {
  let tmpRoot: string;
  let originalCwd: string;
  const s3Credentials = {
    accessKeyId: 'access',
    secretAccessKey: 'secret',
    sessionToken: 'session',
    bucket: 'bucket',
    prefix: 'user/run',
  };

  beforeEach(async () => {
    originalCwd = process.cwd();
    tmpRoot = await realpath(await mkdtemp(path.join(os.tmpdir(), 'cloud-run-workflow-')));
    process.chdir(tmpRoot);
    ensureAuthenticatedMock.mockResolvedValue({ accessToken: 'token' });
    s3SendMock.mockResolvedValue({});
  });

  afterEach(async () => {
    process.chdir(originalCwd);
    await rm(tmpRoot, { recursive: true, force: true });
    vi.clearAllMocks();
  });

  function mockPrepareAndRun(runBodies: unknown[]) {
    authorizedApiFetchMock.mockImplementation(async (_auth, requestPath, init) => {
      if (requestPath === '/api/v1/workflows/prepare') {
        return {
          auth: { accessToken: 'token' },
          response: new Response(
            JSON.stringify({
              runId: 'run-1',
              s3Credentials,
              s3CodeKey: 'code.tar.gz',
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } }
          ),
        };
      }
      if (requestPath === '/api/v1/workflows/run') {
        runBodies.push(JSON.parse(String(init?.body)));
        return {
          auth: { accessToken: 'token' },
          response: new Response(JSON.stringify({ runId: 'run-1', status: 'pending' }), {
            status: 200,
            headers: { 'Content-Type': 'application/json' },
          }),
        };
      }
      throw new Error(`unexpected request: ${requestPath}`);
    });
  }

  // A real v2 spec on disk: `steps`, and none of v1's swarm roster. Before
  // the validator branched on the requested generation this threw
  // `missing required field "swarm"` before any request was sent.
  const V2_WORKFLOW = [
    'version: "0.1.0"',
    'name: drive-cloud-v2',
    'steps:',
    '  - id: sync',
    '    type: deterministic',
    '    command: echo SYNCED',
  ].join('\n');

  it('sends an explicit relayflow engine generation with a run', async () => {
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(workflowPath, V2_WORKFLOW);
    const runBodies: unknown[] = [];
    mockPrepareAndRun(runBodies);

    await runWorkflow(workflowPath, { syncCode: false, relayflowVersion: 'v2' });

    expect(runBodies[0]).toMatchObject({ relayflowVersion: 'v2' });
  });

  it('rejects a v2 spec with no steps', async () => {
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(workflowPath, ['version: "0.1.0"', 'name: empty'].join('\n'));
    mockPrepareAndRun([]);

    await expect(runWorkflow(workflowPath, { syncCode: false, relayflowVersion: 'v2' })).rejects.toThrow(
      'missing required field "steps"'
    );
  });

  // The loosening must be scoped to v2. A v2-shaped document submitted on v1
  // would reach the v1 engine, which cannot run it.
  it('still requires the v1 shape when no version is requested', async () => {
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(workflowPath, V2_WORKFLOW);
    mockPrepareAndRun([]);

    await expect(runWorkflow(workflowPath, { syncCode: false })).rejects.toThrow(
      'missing required field "swarm"'
    );
  });

  it('uploads one tarball per declared path and sends paths[]', async () => {
    await mkdir('cloud', { recursive: true });
    await mkdir('relay', { recursive: true });
    await writeFile('cloud/README.md', 'cloud\n');
    await writeFile('relay/README.md', 'relay\n');
    execFileSync('git', ['init', '-q'], { cwd: path.join(tmpRoot, 'cloud') });
    execFileSync('git', ['remote', 'add', 'origin', 'git@github.com:AgentWorkforce/cloud.git'], {
      cwd: path.join(tmpRoot, 'cloud'),
    });
    execFileSync('git', ['add', 'README.md'], { cwd: path.join(tmpRoot, 'cloud') });

    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      [
        'version: "1.0"',
        'name: multi',
        'paths:',
        '  - name: cloud',
        '    path: cloud',
        '    pushBranch: feature/api-keys',
        '    pushBase: develop',
        '    pushPrBody: Custom body',
        '  - name: relay',
        '    path: relay',
        'swarm:',
        '  pattern: dag',
        'agents: []',
        'workflows: []',
      ].join('\n')
    );
    const runBodies: unknown[] = [];
    mockPrepareAndRun(runBodies);

    await runWorkflow(workflowPath);

    expect(s3SendMock).toHaveBeenCalledTimes(2);
    const keys = s3SendMock.mock.calls.map(([command]) => command.input.Key);
    expect(keys).toEqual(['user/run/code-cloud.tar.gz', 'user/run/code-relay.tar.gz']);
    expect(runBodies[0]).toMatchObject({
      runId: 'run-1',
      paths: [
        {
          name: 'cloud',
          s3CodeKey: 'code-cloud.tar.gz',
          repoOwner: 'AgentWorkforce',
          repoName: 'cloud',
          pushBranch: 'feature/api-keys',
          pushBase: 'develop',
          pushPrBody: 'Custom body',
        },
        {
          name: 'relay',
          s3CodeKey: 'code-relay.tar.gz',
        },
      ],
    });
    expect((runBodies[0] as { s3CodeKey?: unknown }).s3CodeKey).toBeUndefined();
  });

  it('relativizes workflowPath against the declared path that contains it, not paths[0]', async () => {
    await mkdir('cloud', { recursive: true });
    await mkdir('relay/workflows', { recursive: true });
    await writeFile('cloud/README.md', 'cloud\n');
    await writeFile('relay/README.md', 'relay\n');

    // Workflow file lives inside the SECOND declared path (relay/), not the first (cloud/).
    const workflowPath = path.join(tmpRoot, 'relay/workflows/thing.yaml');
    await writeFile(
      workflowPath,
      [
        'version: "1.0"',
        'name: multi',
        'paths:',
        '  - name: cloud',
        '    path: ../cloud',
        '  - name: relay',
        '    path: ../relay',
        'swarm:',
        '  pattern: dag',
        'agents: []',
        'workflows: []',
      ].join('\n')
    );
    const runBodies: unknown[] = [];
    mockPrepareAndRun(runBodies);

    // Run from the relay dir so `../cloud` and `../relay` resolve correctly.
    const prevCwd = process.cwd();
    process.chdir(path.join(tmpRoot, 'relay'));
    try {
      await runWorkflow(workflowPath);
    } finally {
      process.chdir(prevCwd);
    }

    expect((runBodies[0] as { workflowPath?: string }).workflowPath).toBe('workflows/thing.yaml');
  });

  it('falls back to the legacy single tarball when no paths are declared', async () => {
    await writeFile('README.md', 'legacy\n');
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      ['version: "1.0"', 'name: legacy', 'swarm:', '  pattern: dag', 'agents: []', 'workflows: []'].join('\n')
    );
    const runBodies: unknown[] = [];
    mockPrepareAndRun(runBodies);

    await runWorkflow(workflowPath);

    expect(s3SendMock).toHaveBeenCalledTimes(1);
    expect(s3SendMock.mock.calls[0][0].input.Key).toBe('user/run/code.tar.gz');
    expect(runBodies[0]).toMatchObject({
      runId: 'run-1',
      s3CodeKey: 'code.tar.gz',
    });
    expect((runBodies[0] as { paths?: unknown }).paths).toBeUndefined();
  });

  async function uploadedFiles(): Promise<Record<string, string>> {
    const outDir = await mkdtemp(path.join(os.tmpdir(), 'cloud-uploaded-'));
    try {
      const archivePath = path.join(outDir, 'code.tar.gz');
      await writeFile(archivePath, s3SendMock.mock.calls[0][0].input.Body);
      const cwd = path.join(outDir, 'out');
      await mkdir(cwd);
      // The cloud worker also unpacks this archive with these safety options.
      await tar.extract({ file: archivePath, cwd, strict: true, preservePaths: false });
      const entries = await readdir(cwd, { recursive: true, withFileTypes: true });
      const files = entries.filter((entry) => entry.isFile()).map((e) => path.join(e.parentPath, e.name));
      return Object.fromEntries(
        await Promise.all(
          files.map(async (file) => {
            const name = path.relative(cwd, file).split(path.sep).join('/');
            return [name, await readFile(file, 'utf-8')] as const;
          })
        )
      );
    } finally {
      await rm(outDir, { recursive: true, force: true });
    }
  }

  const LEGACY_WORKFLOW = [
    'version: "1.0"',
    'name: legacy',
    'swarm:',
    '  pattern: dag',
    'agents: []',
    'workflows: []',
  ].join('\n');

  it('uploads a readable archive without ignored files outside a git repo', async () => {
    await mkdir('src');
    await writeFile('src/index.txt', 'content\n');
    await writeFile('.gitignore', 'ignored.txt\n');
    await writeFile('ignored.txt', 'ignored\n');
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(workflowPath, LEGACY_WORKFLOW);
    mockPrepareAndRun([]);

    await runWorkflow(workflowPath);

    expect(await uploadedFiles()).toEqual({
      '.gitignore': 'ignored.txt\n',
      'src/index.txt': 'content\n',
      'workflow.yaml': LEGACY_WORKFLOW,
    });
  });

  it('uploads only tracked files when one was deleted from the working tree', async () => {
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(workflowPath, LEGACY_WORKFLOW);
    await writeFile('kept.txt', 'kept\n');
    await writeFile('deleted.txt', 'deleted\n');
    execFileSync('git', ['init', '-q']);
    execFileSync('git', ['add', '.']);
    await rm('deleted.txt');
    await writeFile('untracked.txt', 'untracked\n');
    mockPrepareAndRun([]);

    await runWorkflow(workflowPath);

    expect(await uploadedFiles()).toEqual({ 'kept.txt': 'kept\n', 'workflow.yaml': LEGACY_WORKFLOW });
  });

  it('reports the prepared run id before upload when supervising automation opts in', async () => {
    await writeFile('README.md', 'supervised\n');
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      ['version: "1.0"', 'name: supervised', 'swarm:', '  pattern: dag', 'agents: []', 'workflows: []'].join(
        '\n'
      )
    );
    const runBodies: unknown[] = [];
    mockPrepareAndRun(runBodies);
    const errors: string[] = [];
    const errorSpy = vi.spyOn(console, 'error').mockImplementation((value) => {
      errors.push(String(value));
    });
    process.env.AGENT_RELAY_CLOUD_REPORT_PREPARED_RUN_ID = '1';
    try {
      await runWorkflow(workflowPath);
    } finally {
      delete process.env.AGENT_RELAY_CLOUD_REPORT_PREPARED_RUN_ID;
      errorSpy.mockRestore();
    }

    const preparedIndex = errors.indexOf('AGENT_RELAY_CLOUD_PREPARED_RUN_ID=run-1');
    const uploadIndex = errors.indexOf('Uploading to workflow storage...');
    const launchIndex = errors.indexOf('Launching workflow...');
    expect(preparedIndex).toBeGreaterThanOrEqual(0);
    expect(preparedIndex).toBeLessThan(uploadIndex);
    expect(preparedIndex).toBeLessThan(launchIndex);
  });

  it('uploads code through the cloud API when prepare returns cloud-api storage', async () => {
    await writeFile('README.md', 'cloud-api\n');
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      ['version: "1.0"', 'name: cloud-api', 'swarm:', '  pattern: dag', 'agents: []', 'workflows: []'].join(
        '\n'
      )
    );

    const runBodies: unknown[] = [];
    const uploadPaths: string[] = [];
    authorizedApiFetchMock.mockImplementation(async (_auth, requestPath, init) => {
      if (requestPath === '/api/v1/workflows/prepare') {
        return {
          auth: { accessToken: 'token' },
          response: new Response(
            JSON.stringify({
              runId: 'run-1',
              s3Credentials: {
                ...s3Credentials,
                backend: 'cloud-api',
                cloudApiUrl: 'https://agentrelay.com/cloud',
                cloudApiAccessToken: 'token',
              },
              s3CodeKey: 'code.tar.gz',
              workflowStorage: { backend: 'cloud-api' },
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } }
          ),
        };
      }
      if (requestPath === '/api/v1/workflows/runs/run-1/storage/code.tar.gz') {
        uploadPaths.push(requestPath);
        expect(init?.method).toBe('PUT');
        expect(init?.headers).toMatchObject({ 'content-type': 'application/gzip' });
        expect(init?.body).toBeInstanceOf(Buffer);
        return {
          auth: { accessToken: 'token' },
          response: new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { 'Content-Type': 'application/json' },
          }),
        };
      }
      if (requestPath === '/api/v1/workflows/run') {
        runBodies.push(JSON.parse(String(init?.body)));
        return {
          auth: { accessToken: 'token' },
          response: new Response(JSON.stringify({ runId: 'run-1', status: 'pending' }), {
            status: 200,
            headers: { 'Content-Type': 'application/json' },
          }),
        };
      }
      throw new Error(`unexpected request: ${requestPath}`);
    });

    await runWorkflow(workflowPath);

    expect(s3SendMock).not.toHaveBeenCalled();
    expect(uploadPaths).toEqual(['/api/v1/workflows/runs/run-1/storage/code.tar.gz']);
    expect(runBodies[0]).toMatchObject({
      runId: 'run-1',
      s3CodeKey: 'code.tar.gz',
    });
  });

  async function extractTarballContents(tarball: Buffer): Promise<{
    files: string[];
    contents: string;
  }> {
    const extractDir = await mkdtemp(path.join(os.tmpdir(), 'cloud-tar-inspect-'));
    try {
      const archivePath = path.join(extractDir, '..', `${path.basename(extractDir)}.tar.gz`);
      await writeFile(archivePath, tarball);
      try {
        await tar.extract({ file: archivePath, cwd: extractDir });
      } finally {
        await rm(archivePath, { force: true });
      }
      const files: string[] = [];
      const contentChunks: string[] = [];

      const walk = async (dir: string): Promise<void> => {
        const entries = await readdir(dir, { withFileTypes: true });
        for (const entry of entries) {
          const full = path.join(dir, entry.name);
          const rel = path.relative(extractDir, full).split(path.sep).join('/');
          if (entry.isDirectory()) {
            files.push(`${rel}/`);
            await walk(full);
          } else {
            files.push(rel);
            contentChunks.push(await readFile(full, 'utf8'));
          }
        }
      };

      await walk(extractDir);
      return { files, contents: contentChunks.join('\n') };
    } finally {
      await rm(extractDir, { recursive: true, force: true });
    }
  }

  it('excludes custom AGENT_RELAY_HOME and Relay credential files from workflow archives while keeping tracked artifacts', async () => {
    const customHome = path.join(
      tmpRoot,
      process.platform === 'win32' ? 'custom-relay-home' : 'custom\\relay-home'
    );
    await mkdir('subpkg/.agentworkforce/relay', { recursive: true });
    await writeFile('subpkg/.agentworkforce/relay/workspace-key.json', 'synthetic nested state');
    await writeFile('subpkg/workspace-key.json', 'project fixture');
    await mkdir(path.join(customHome, 'cloud-auth.json.lock'), { recursive: true });
    await mkdir(path.join(tmpRoot, '.agentworkforce', 'relay'), { recursive: true });
    await mkdir(path.join(tmpRoot, '.agentworkforce', 'trajectories'), { recursive: true });

    const leakedAccessSentinel = 'synthetic-leak-sentinel-access-token';
    const leakedRefreshSentinel = 'synthetic-leak-sentinel-refresh-token';
    const leakedHomeFileSentinel = 'synthetic-custom-home-extra-secret';

    await writeFile('README.md', 'workflow workspace\n');
    await writeFile('.agentworkforce/trajectories/note.md', 'keep-trajectory\n');
    await writeFile(
      path.join(customHome, 'cloud-auth.json'),
      JSON.stringify({ accessToken: leakedAccessSentinel, refreshToken: leakedRefreshSentinel })
    );
    await writeFile(path.join(customHome, 'cloud-auth.json.lock', 'owner'), leakedRefreshSentinel);
    await writeFile(path.join(customHome, 'profile-notes.txt'), leakedHomeFileSentinel);
    await writeFile(
      '.agentworkforce/relay/cloud-auth.json',
      JSON.stringify({ accessToken: leakedAccessSentinel })
    );
    await writeFile('cloud-auth.json', JSON.stringify({ accessToken: leakedAccessSentinel }));

    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      [
        'version: "1.0"',
        'name: exclude-creds',
        'swarm:',
        '  pattern: dag',
        'agents: []',
        'workflows: []',
      ].join('\n')
    );

    vi.stubEnv('AGENT_RELAY_HOME', customHome);
    const runBodies: unknown[] = [];
    mockPrepareAndRun(runBodies);

    await runWorkflow(workflowPath);

    expect(s3SendMock).toHaveBeenCalledTimes(1);
    const uploadedBuffer = s3SendMock.mock.calls[0][0].input.Body as Buffer;
    const { files, contents } = await extractTarballContents(uploadedBuffer);

    expect(files).toContain('subpkg/workspace-key.json');
    expect(files).toContain('README.md');
    expect(files).toContain('workflow.yaml');
    expect(files).toContain('.agentworkforce/trajectories/note.md');
    expect(files.some((entry) => entry.includes(path.basename(customHome)))).toBe(false);
    expect(files.some((entry) => entry.includes('.agentworkforce/relay'))).toBe(false);
    expect(files.some((entry) => entry.includes('cloud-auth.json'))).toBe(false);
    expect(contents).not.toContain(leakedAccessSentinel);
    expect(contents).not.toContain(leakedRefreshSentinel);
    expect(contents).not.toContain(leakedHomeFileSentinel);
    expect(JSON.stringify(runBodies)).not.toContain(leakedAccessSentinel);
    expect(JSON.stringify(runBodies)).not.toContain(leakedRefreshSentinel);
  });

  it('rejects a workflow snapshot rooted at Relay home before uploading', async () => {
    vi.stubEnv('AGENT_RELAY_HOME', tmpRoot);
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      'version: "1.0"\nname: home-root\nswarm:\n  pattern: dag\nagents: []\nworkflows: []'
    );
    mockPrepareAndRun([]);
    await expect(runWorkflow(workflowPath)).rejects.toThrow('inside AGENT_RELAY_HOME');
    expect(authorizedApiFetchMock).not.toHaveBeenCalled();
    expect(s3SendMock).not.toHaveBeenCalled();
  });

  it.each(['filtered index', 'gitlink'])('keeps untracked files out of a %s snapshot', async (kind) => {
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      'version: "1.0"\nname: archive\nswarm:\n  pattern: dag\nagents: []\nworkflows: []'
    );
    execFileSync('git', ['init', '-q'], { cwd: tmpRoot });
    if (kind === 'gitlink') {
      await mkdir('vendor');
      await writeFile('vendor/notes.txt', 'untracked');
      execFileSync('git', ['update-index', '--add', '--cacheinfo', '160000', '1'.repeat(40), 'vendor']);
    } else {
      await writeFile('cloud-auth.json', '{}');
      execFileSync('git', ['add', '-f', 'cloud-auth.json']);
    }
    mockPrepareAndRun([]);
    await runWorkflow(workflowPath);
    const { files } = await extractTarballContents(s3SendMock.mock.calls[0][0].input.Body as Buffer);
    expect(files).toEqual(kind === 'gitlink' ? ['vendor/'] : []);
  });

  it.each([true, false])('skips unstaged deletions with a surviving tracked file: %s', async (keepFile) => {
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      'version: "1.0"\nname: archive\nswarm:\n  pattern: dag\nagents: []\nworkflows: []'
    );
    execFileSync('git', ['init', '-q'], { cwd: tmpRoot });
    await writeFile('deleted.txt', 'removed after staging');
    execFileSync('git', ['add', 'deleted.txt', ...(keepFile ? ['workflow.yaml'] : [])]);
    await rm('deleted.txt');

    mockPrepareAndRun([]);
    await runWorkflow(workflowPath);
    const { files } = await extractTarballContents(s3SendMock.mock.calls[0][0].input.Body as Buffer);
    expect(files).toEqual(keepFile ? ['workflow.yaml'] : []);
  });

  it('strips accidentally git-tracked Relay credentials from workflow archives', async () => {
    const customHome = path.join(tmpRoot, 'git-custom-home');
    await mkdir('subpkg/.agentworkforce/relay', { recursive: true });
    await writeFile('subpkg/.agentworkforce/relay/workspace-key.json', 'synthetic nested state');
    await writeFile('subpkg/workspace-key.json', 'project fixture');
    await mkdir(customHome, { recursive: true });
    await mkdir(path.join(tmpRoot, '.agentworkforce', 'relay'), { recursive: true });
    await writeFile('app.ts', 'export const ok = true;\n');
    await writeFile(path.join(customHome, 'custom-secret.txt'), 'synthetic-git-custom-home-secret');
    await writeFile(
      '.agentworkforce/relay/cloud-auth.json',
      '{"accessToken":"synthetic-git-tracked-secret"}'
    );

    const projectFiles = ['workspaces.json', 'fleet-enrollments.json', 'workspace-key.json'];
    if (process.platform !== 'win32') projectFiles.push('\\notes.txt');
    for (const name of projectFiles) await writeFile(name, 'project artifact');

    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      ['version: "1.0"', 'name: git-exclude', 'swarm:', '  pattern: dag', 'agents: []', 'workflows: []'].join(
        '\n'
      )
    );

    execFileSync('git', ['init', '-q'], { cwd: tmpRoot });
    execFileSync(
      'git',
      [
        'add',
        '-f',
        ...projectFiles,
        'subpkg',
        'app.ts',
        'workflow.yaml',
        path.join(customHome, 'custom-secret.txt'),
        '.agentworkforce/relay/cloud-auth.json',
      ],
      {
        cwd: tmpRoot,
      }
    );

    vi.stubEnv('AGENT_RELAY_HOME', customHome);
    const runBodies: unknown[] = [];
    mockPrepareAndRun(runBodies);

    await runWorkflow(workflowPath);

    const uploadedBuffer = s3SendMock.mock.calls[0][0].input.Body as Buffer;
    const { files, contents } = await extractTarballContents(uploadedBuffer);

    expect(files).toContain('subpkg/workspace-key.json');
    expect(files).toEqual(expect.arrayContaining(projectFiles));
    expect(files).toContain('app.ts');
    expect(files).toContain('workflow.yaml');
    expect(files.some((entry) => entry.includes('git-custom-home'))).toBe(false);
    expect(files.some((entry) => entry.includes('.agentworkforce/relay'))).toBe(false);
    expect(contents).not.toContain('synthetic-git-custom-home-secret');
    expect(contents).not.toContain('synthetic-git-tracked-secret');
  });

  it('excludes literal AGENT_RELAY_HOME directories whose names begin with #', async () => {
    const hashHome = path.join(tmpRoot, '#relay-home');
    await mkdir(hashHome, { recursive: true });
    await mkdir(path.join(tmpRoot, '#app-data'), { recursive: true });
    await writeFile('#app-data/keep.txt', 'ordinary-hash-dir\n');
    await writeFile(path.join(hashHome, 'cloud-auth.json'), '{"accessToken":"synthetic-hash-home-token"}');
    await writeFile(path.join(hashHome, 'profile-extra.txt'), 'synthetic-hash-home-secret');

    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      ['version: "1.0"', 'name: hash-home', 'swarm:', '  pattern: dag', 'agents: []', 'workflows: []'].join(
        '\n'
      )
    );

    vi.stubEnv('AGENT_RELAY_HOME', hashHome);
    const runBodies: unknown[] = [];
    mockPrepareAndRun(runBodies);

    await runWorkflow(workflowPath);

    const uploadedBuffer = s3SendMock.mock.calls[0][0].input.Body as Buffer;
    const { files, contents } = await extractTarballContents(uploadedBuffer);

    expect(files).toContain('workflow.yaml');
    expect(files).toContain('#app-data/keep.txt');
    expect(files.some((entry) => entry.includes('#relay-home'))).toBe(false);
    expect(contents).not.toContain('synthetic-hash-home-token');
    expect(contents).not.toContain('synthetic-hash-home-secret');
  });

  it('keeps mandatory credentials excluded even when repository .gitignore contains negation rules', async () => {
    await mkdir(path.join(tmpRoot, '.agentworkforce', 'relay'), { recursive: true });
    await mkdir(path.join(tmpRoot, 'ignored-dir'), { recursive: true });
    await writeFile(
      '.gitignore',
      [
        'ignored-dir/*',
        '!ignored-dir/keep.ts',
        '!cloud-auth.json',
        '!.agentworkforce/relay',
        '!.agentworkforce/relay/**',
        '!.env',
      ].join('\n')
    );
    await writeFile('ignored-dir/drop.ts', 'export const drop = true;\n');
    await writeFile('ignored-dir/keep.ts', 'export const keep = true;\n');
    await writeFile('cloud-auth.json', '{"accessToken":"synthetic-negated-root-token"}');
    await writeFile(
      '.agentworkforce/relay/cloud-auth.json',
      '{"accessToken":"synthetic-negated-relay-token"}'
    );
    await writeFile('.env', 'SECRET=synthetic-negated-dotenv-secret\n');

    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      [
        'version: "1.0"',
        'name: gitignore-negation',
        'swarm:',
        '  pattern: dag',
        'agents: []',
        'workflows: []',
      ].join('\n')
    );

    const runBodies: unknown[] = [];
    mockPrepareAndRun(runBodies);

    await runWorkflow(workflowPath);

    const uploadedBuffer = s3SendMock.mock.calls[0][0].input.Body as Buffer;
    const { files, contents } = await extractTarballContents(uploadedBuffer);

    expect(files).toContain('workflow.yaml');
    expect(files).toContain('ignored-dir/keep.ts');
    expect(files).not.toContain('ignored-dir/drop.ts');
    expect(files.some((entry) => entry.includes('cloud-auth.json'))).toBe(false);
    expect(files.some((entry) => entry.includes('.agentworkforce/relay'))).toBe(false);
    expect(files).not.toContain('.env');
    expect(contents).not.toContain('synthetic-negated-root-token');
    expect(contents).not.toContain('synthetic-negated-relay-token');
    expect(contents).not.toContain('synthetic-negated-dotenv-secret');
  });
});

describe('workflow schedules', () => {
  let tmpRoot: string;
  let originalCwd: string;

  beforeEach(async () => {
    originalCwd = process.cwd();
    tmpRoot = await realpath(await mkdtemp(path.join(os.tmpdir(), 'cloud-schedule-workflow-')));
    process.chdir(tmpRoot);
    ensureAuthenticatedMock.mockResolvedValue({ accessToken: 'token' });
  });

  afterEach(async () => {
    process.chdir(originalCwd);
    await rm(tmpRoot, { recursive: true, force: true });
    vi.clearAllMocks();
  });

  async function writeScheduleWorkflow(): Promise<string> {
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      ['version: "1.0"', 'name: eval', 'swarm:', '  pattern: dag', 'agents: []', 'workflows: []'].join('\n')
    );
    return workflowPath;
  }

  function scheduleRecord(overrides: Record<string, unknown> = {}): Record<string, unknown> {
    return {
      id: 'sched-1',
      relaycronScheduleId: 'relaycron-sched-1',
      userId: 'user-1',
      workspaceId: 'workspace-1',
      organizationId: 'org-1',
      name: 'Hourly eval',
      description: null,
      scheduleType: 'cron',
      cronExpression: '0 * * * *',
      scheduledAt: null,
      timezone: 'UTC',
      status: 'active',
      lastTriggeredRunId: null,
      lastTriggeredAt: null,
      createdAt: '2026-05-09T00:00:00.000Z',
      updatedAt: '2026-05-09T00:00:00.000Z',
      ...overrides,
    };
  }

  function mockScheduleRequests(
    onSchedule: (body: Record<string, unknown>) => Response,
    onStorageUpload: (requestPath: string, init: RequestInit | undefined) => Response = () =>
      new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      })
  ): void {
    authorizedApiFetchMock.mockImplementation(async (_auth, requestPath, init) => {
      if (requestPath === '/api/v1/workflows/prepare') {
        return {
          auth: { accessToken: 'token' },
          response: new Response(
            JSON.stringify({
              runId: '11111111-1111-4111-8111-111111111111',
              s3Credentials: {
                accessKeyId: 'access',
                secretAccessKey: 'secret',
                sessionToken: 'session',
                bucket: 'bucket',
                prefix: 'user/11111111-1111-4111-8111-111111111111',
                backend: 'cloud-api',
              },
              s3CodeKey: 'code.tar.gz',
              workflowStorage: { backend: 'cloud-api' },
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } }
          ),
        };
      }
      if (requestPath.startsWith('/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/storage/')) {
        return { auth: { accessToken: 'token' }, response: onStorageUpload(requestPath, init) };
      }
      if (requestPath === '/api/v1/workflows/schedules') {
        return { auth: { accessToken: 'token' }, response: onSchedule(JSON.parse(String(init?.body))) };
      }
      throw new Error(`unexpected request: ${requestPath}`);
    });
  }

  it("uploads scheduled code snapshots through Cloud's R2 workflow storage without constructing an S3 client", async () => {
    const workflowPath = await writeScheduleWorkflow();
    const uploadPaths: string[] = [];
    const scheduleBodies: Record<string, unknown>[] = [];
    mockScheduleRequests(
      (body) => {
        scheduleBodies.push(body);
        return new Response(JSON.stringify({ schedule: scheduleRecord() }), {
          status: 201,
          headers: { 'Content-Type': 'application/json' },
        });
      },
      (requestPath, init) => {
        uploadPaths.push(requestPath);
        expect(init?.method).toBe('PUT');
        expect(init?.headers).toMatchObject({ 'content-type': 'application/gzip' });
        expect(init?.body).toBeInstanceOf(Buffer);
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
    );

    await scheduleWorkflow(workflowPath, { cron: '0 * * * *' });

    expect(uploadPaths).toEqual([
      '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/storage/code.tar.gz',
    ]);
    expect(s3ClientConstructorMock).not.toHaveBeenCalled();
    expect(s3SendMock).not.toHaveBeenCalled();
    expect(scheduleBodies[0]?.workflowRequest).toMatchObject({
      codeSourceRunId: '11111111-1111-4111-8111-111111111111',
      s3CodeKey: 'code.tar.gz',
      workflowPath: 'workflow.yaml',
    });
  });

  it('rejects S3 prepare responses before uploading a scheduled snapshot', async () => {
    const workflowPath = await writeScheduleWorkflow();
    const requestPaths: string[] = [];
    authorizedApiFetchMock.mockImplementation(async (_auth, requestPath) => {
      requestPaths.push(requestPath);
      if (requestPath === '/api/v1/workflows/prepare') {
        return {
          auth: { accessToken: 'token' },
          response: new Response(
            JSON.stringify({
              runId: '11111111-1111-4111-8111-111111111111',
              s3Credentials: {
                accessKeyId: 'access',
                secretAccessKey: 'secret',
                sessionToken: 'session',
                bucket: 'bucket',
                prefix: 'user/11111111-1111-4111-8111-111111111111',
                backend: 's3',
              },
              s3CodeKey: 'code.tar.gz',
              workflowStorage: { backend: 's3' },
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } }
          ),
        };
      }
      throw new Error(`unexpected request: ${requestPath}`);
    });

    await expect(scheduleWorkflow(workflowPath, { cron: '0 * * * *' })).rejects.toThrow(
      "Scheduled workflow snapshots require Cloud's R2 workflow storage; prepare returned backend s3."
    );

    expect(requestPaths).toEqual(['/api/v1/workflows/prepare']);
    expect(s3ClientConstructorMock).not.toHaveBeenCalled();
    expect(s3SendMock).not.toHaveBeenCalled();
  });

  it('creates a cron schedule with an immutable code snapshot', async () => {
    const workflowPath = await writeScheduleWorkflow();
    const scheduleBodies: unknown[] = [];
    mockScheduleRequests((body) => {
      scheduleBodies.push(body);
      return new Response(JSON.stringify({ schedule: scheduleRecord() }), {
        status: 201,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    const result = await scheduleWorkflow(workflowPath, {
      cron: '0 * * * *',
      name: 'Hourly eval',
      relayflowVersion: 'v1',
      envSecrets: {
        AI_CLI_UPDATES_DRY_RUN: 'true',
        AI_CLI_UPDATES_ONLY: 'codex',
      },
    });

    expect(result.id).toBe('sched-1');
    expect(scheduleBodies[0]).toMatchObject({
      name: 'Hourly eval',
      schedule_type: 'cron',
      cron_expression: '0 * * * *',
      timezone: 'UTC',
      workflowRequest: {
        fileType: 'yaml',
        relayflowVersion: 'v1',
        envSecrets: {
          AI_CLI_UPDATES_DRY_RUN: 'true',
          AI_CLI_UPDATES_ONLY: 'codex',
        },
      },
    });
    expect((scheduleBodies[0] as { workflowRequest: Record<string, unknown> }).workflowRequest).toMatchObject(
      {
        s3CodeKey: 'code.tar.gz',
        codeSourceRunId: '11111111-1111-4111-8111-111111111111',
        workflowPath: 'workflow.yaml',
      }
    );
  });

  it('keeps an omitted relayflowVersion omitted while storing the code snapshot', async () => {
    const workflowPath = await writeScheduleWorkflow();
    const scheduleBodyBytes: string[] = [];
    mockScheduleRequests((body) => {
      scheduleBodyBytes.push(JSON.stringify(body));
      return new Response(JSON.stringify({ schedule: scheduleRecord() }), {
        status: 201,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    await scheduleWorkflow(workflowPath, {
      cron: '0 * * * *',
      name: 'Hourly eval',
    });

    expect(JSON.parse(scheduleBodyBytes[0]).workflowRequest).toMatchObject({
      s3CodeKey: 'code.tar.gz',
      codeSourceRunId: '11111111-1111-4111-8111-111111111111',
    });
    expect(scheduleBodyBytes[0]).not.toContain('relayflowVersion');
  });

  it('stores each declared path archive in a multi-path schedule snapshot', async () => {
    await mkdir(path.join(tmpRoot, 'app'));
    const workflowPath = path.join(tmpRoot, 'app', 'workflow.yaml');
    await writeFile(path.join(tmpRoot, 'app', 'README.md'), 'application\n');
    await writeFile(
      workflowPath,
      [
        'version: "1.0"',
        'name: paths',
        'paths:',
        '  - name: app',
        '    path: app',
        'swarm:',
        '  pattern: dag',
        'agents: []',
        'workflows: []',
      ].join('\n')
    );
    const scheduleBodies: Record<string, unknown>[] = [];
    mockScheduleRequests((body) => {
      scheduleBodies.push(body);
      return new Response(JSON.stringify({ schedule: scheduleRecord() }), {
        status: 201,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    await scheduleWorkflow(workflowPath, { cron: '0 * * * *' });

    expect(scheduleBodies[0]?.workflowRequest).toMatchObject({
      codeSourceRunId: '11111111-1111-4111-8111-111111111111',
      workflowPath: 'workflow.yaml',
      paths: [{ name: 'app', s3CodeKey: 'code-app.tar.gz' }],
    });
    expect(s3ClientConstructorMock).not.toHaveBeenCalled();
    expect(s3SendMock).not.toHaveBeenCalled();
  });

  it('tombstones uploaded path snapshots and cancels the prepared run when a later upload fails', async () => {
    await mkdir(path.join(tmpRoot, 'app'));
    await mkdir(path.join(tmpRoot, 'worker'));
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(path.join(tmpRoot, 'app', 'README.md'), 'application\n');
    await writeFile(path.join(tmpRoot, 'worker', 'README.md'), 'worker\n');
    await writeFile(
      workflowPath,
      [
        'version: "1.0"',
        'name: paths',
        'paths:',
        '  - name: app',
        '    path: app',
        '  - name: worker',
        '    path: worker',
        'swarm:',
        '  pattern: dag',
        'agents: []',
        'workflows: []',
      ].join('\n')
    );
    const requests: Array<{ path: string; bodyLength?: number }> = [];
    authorizedApiFetchMock.mockImplementation(async (_auth, requestPath, init) => {
      const bodyLength = init?.body instanceof Buffer ? init.body.length : undefined;
      requests.push({ path: requestPath, bodyLength });
      if (requestPath === '/api/v1/workflows/prepare') {
        return {
          auth: { accessToken: 'token' },
          response: new Response(
            JSON.stringify({
              runId: '11111111-1111-4111-8111-111111111111',
              s3Credentials: {
                accessKeyId: 'access',
                secretAccessKey: 'secret',
                sessionToken: 'session',
                bucket: 'bucket',
                prefix: 'user/11111111-1111-4111-8111-111111111111',
                backend: 'cloud-api',
              },
              s3CodeKey: 'code.tar.gz',
              workflowStorage: { backend: 'cloud-api' },
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } }
          ),
        };
      }
      if (requestPath.endsWith('/storage/code-app.tar.gz')) {
        return {
          auth: { accessToken: 'token' },
          response: new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { 'Content-Type': 'application/json' },
          }),
        };
      }
      if (requestPath.endsWith('/storage/code-worker.tar.gz')) {
        return {
          auth: { accessToken: 'token' },
          response: new Response(JSON.stringify({ error: 'upload failed' }), {
            status: 500,
            headers: { 'Content-Type': 'application/json' },
          }),
        };
      }
      if (requestPath.endsWith('/cancel')) {
        return {
          auth: { accessToken: 'token' },
          response: new Response(
            JSON.stringify({ runId: '11111111-1111-4111-8111-111111111111', status: 'cancelled' }),
            {
              status: 200,
              headers: { 'Content-Type': 'application/json' },
            }
          ),
        };
      }
      throw new Error(`unexpected request: ${requestPath}`);
    });

    await expect(scheduleWorkflow(workflowPath, { cron: '0 * * * *' })).rejects.toThrow(
      'Workflow storage upload failed: 500'
    );

    expect(requests).toEqual([
      { path: '/api/v1/workflows/prepare', bodyLength: undefined },
      {
        path: '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/storage/code-app.tar.gz',
        bodyLength: expect.any(Number),
      },
      {
        path: '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/storage/code-worker.tar.gz',
        bodyLength: expect.any(Number),
      },
      {
        path: '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/storage/code-app.tar.gz',
        bodyLength: 0,
      },
      { path: '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/cancel', bodyLength: undefined },
    ]);
  });

  it.each([400, 503])(
    'tombstones the uploaded snapshot and cancels the prepared run when the schedule POST returns %i',
    async (status) => {
      const workflowPath = await writeScheduleWorkflow();
      const requests: Array<{ path: string; bodyLength?: number }> = [];
      mockScheduleRequests(
        () =>
          new Response(JSON.stringify({ error: 'schedule unavailable' }), {
            status,
            headers: { 'Content-Type': 'application/json' },
          }),
        (requestPath, init) => {
          requests.push({
            path: requestPath,
            bodyLength: init?.body instanceof Buffer ? init.body.length : undefined,
          });
          return new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { 'Content-Type': 'application/json' },
          });
        }
      );
      const originalMock = authorizedApiFetchMock.getMockImplementation()!;
      authorizedApiFetchMock.mockImplementation(async (auth, requestPath, init) => {
        if (requestPath.endsWith('/cancel')) {
          requests.push({ path: requestPath });
          return {
            auth: { accessToken: 'token' },
            response: new Response(
              JSON.stringify({ runId: '11111111-1111-4111-8111-111111111111', status: 'cancelled' }),
              {
                status: 200,
                headers: { 'Content-Type': 'application/json' },
              }
            ),
          };
        }
        return originalMock(auth, requestPath, init);
      });

      await expect(scheduleWorkflow(workflowPath, { cron: '0 * * * *' })).rejects.toThrow(
        `Workflow schedule failed: ${status}`
      );

      expect(requests).toEqual([
        {
          path: '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/storage/code.tar.gz',
          bodyLength: expect.any(Number),
        },
        {
          path: '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/storage/code.tar.gz',
          bodyLength: 0,
        },
        { path: '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/cancel' },
      ]);
    }
  );

  it('leaves the uploaded snapshot and prepared run intact when the schedule POST fails in transport', async () => {
    const workflowPath = await writeScheduleWorkflow();
    const requests: string[] = [];
    mockScheduleRequests(
      () => {
        throw new Error('schedule request dropped');
      },
      (requestPath) => {
        requests.push(requestPath);
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
    );

    await expect(scheduleWorkflow(workflowPath, { cron: '0 * * * *' })).rejects.toThrow(
      /schedule request dropped.*schedule may have been created; the scheduled snapshot was left in place/i
    );

    expect(requests).toEqual([
      '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/storage/code.tar.gz',
    ]);
  });

  it('leaves the uploaded snapshot and prepared run intact after a successful schedule POST with a malformed envelope', async () => {
    const workflowPath = await writeScheduleWorkflow();
    const requests: string[] = [];
    mockScheduleRequests(
      () =>
        new Response(JSON.stringify({ unexpected: 'response' }), {
          status: 201,
          headers: { 'Content-Type': 'application/json' },
        }),
      (requestPath) => {
        requests.push(requestPath);
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
    );

    await expect(scheduleWorkflow(workflowPath, { cron: '0 * * * *' })).rejects.toThrow(
      /Workflow schedule response was not valid JSON.*schedule may have been created; the scheduled snapshot was left in place/i
    );

    expect(requests).toEqual([
      '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/storage/code.tar.gz',
    ]);
  });

  it('reports cleanup failures without hiding the original schedule failure', async () => {
    const workflowPath = await writeScheduleWorkflow();
    const requests: string[] = [];
    mockScheduleRequests(
      () =>
        new Response(JSON.stringify({ error: 'schedule unavailable' }), {
          status: 503,
          headers: { 'Content-Type': 'application/json' },
        }),
      (requestPath, init) => {
        requests.push(`${requestPath}:${init?.body instanceof Buffer ? init.body.length : 'unknown'}`);
        if (init?.body instanceof Buffer && init.body.length === 0) {
          return new Response(JSON.stringify({ error: 'tombstone unavailable' }), {
            status: 500,
            headers: { 'Content-Type': 'application/json' },
          });
        }
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      }
    );
    const originalMock = authorizedApiFetchMock.getMockImplementation()!;
    authorizedApiFetchMock.mockImplementation(async (auth, requestPath, init) => {
      if (requestPath.endsWith('/cancel')) {
        requests.push(`${requestPath}:cancel`);
        return {
          auth: { accessToken: 'token' },
          response: new Response(JSON.stringify({ error: 'cancel unavailable' }), {
            status: 500,
            headers: { 'Content-Type': 'application/json' },
          }),
        };
      }
      return originalMock(auth, requestPath, init);
    });

    await expect(scheduleWorkflow(workflowPath, { cron: '0 * * * *' })).rejects.toThrow(
      /Workflow schedule failed: 503[\s\S]*scheduled snapshot cleanup failed:.*tombstone unavailable[\s\S]*cancel unavailable/
    );
    expect(requests[0]).toMatch(
      /^\/api\/v1\/workflows\/runs\/11111111-1111-4111-8111-111111111111\/storage\/code\.tar\.gz:[1-9]\d*$/
    );
    expect(requests.slice(1)).toEqual([
      '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/storage/code.tar.gz:0',
      '/api/v1/workflows/runs/11111111-1111-4111-8111-111111111111/cancel:cancel',
    ]);
  });

  it('rejects unsupported v2 schedules before authentication, filesystem, or network access', async () => {
    await expect(
      scheduleWorkflow('missing-workflow.yaml', {
        cron: '0 * * * *',
        relayflowVersion: 'v2',
      } as never)
    ).rejects.toThrow('Relayflow v2 schedules are not supported; omit --relayflow-version or use v1.');

    expect(ensureAuthenticatedMock).not.toHaveBeenCalled();
    expect(authorizedApiFetchMock).not.toHaveBeenCalled();
  });

  it('rejects an unknown schedule selector before authentication, filesystem, or network access', async () => {
    await expect(
      scheduleWorkflow('missing-workflow.yaml', {
        cron: '0 * * * *',
        relayflowVersion: 'v3',
      } as never)
    ).rejects.toThrow('relayflowVersion must be v1 or v2');

    expect(ensureAuthenticatedMock).not.toHaveBeenCalled();
    expect(authorizedApiFetchMock).not.toHaveBeenCalled();
  });

  it('creates a one-time schedule with an immutable code snapshot', async () => {
    const workflowPath = await writeScheduleWorkflow();
    const scheduleBodies: unknown[] = [];
    mockScheduleRequests((body) => {
      scheduleBodies.push(body);
      return new Response(
        JSON.stringify({
          schedule: scheduleRecord({
            name: 'One-off eval',
            scheduleType: 'once',
            cronExpression: null,
            scheduledAt: '2026-05-10T09:00:00.000Z',
          }),
        }),
        { status: 201, headers: { 'Content-Type': 'application/json' } }
      );
    });

    const result = await scheduleWorkflow(workflowPath, {
      at: '2026-05-10T09:00:00Z',
      name: 'One-off eval',
    });

    expect(result.id).toBe('sched-1');
    expect(scheduleBodies[0]).toMatchObject({
      name: 'One-off eval',
      schedule_type: 'once',
      scheduled_at: '2026-05-10T09:00:00.000Z',
      timezone: 'UTC',
      workflowRequest: {
        fileType: 'yaml',
      },
    });
    expect((scheduleBodies[0] as { cron_expression?: unknown }).cron_expression).toBeUndefined();
    expect((scheduleBodies[0] as { workflowRequest: Record<string, unknown> }).workflowRequest).toMatchObject(
      {
        s3CodeKey: 'code.tar.gz',
        codeSourceRunId: '11111111-1111-4111-8111-111111111111',
      }
    );
  });

  it('rejects invalid schedule option combinations', async () => {
    await expect(
      scheduleWorkflow('workflow.yaml', { cron: '0 * * * *', at: '2026-05-10T09:00:00Z' })
    ).rejects.toThrow('Provide exactly one of --cron or --at.');
    await expect(scheduleWorkflow('workflow.yaml', {})).rejects.toThrow(
      'Provide exactly one of --cron or --at.'
    );
  });

  it('rejects invalid one-time schedule timestamps before preparing or uploading a snapshot', async () => {
    const workflowPath = await writeScheduleWorkflow();

    await expect(scheduleWorkflow(workflowPath, { at: 'next tuesday' })).rejects.toThrow(
      'Invalid date for --at: next tuesday'
    );

    expect(ensureAuthenticatedMock).not.toHaveBeenCalled();
    expect(authorizedApiFetchMock).not.toHaveBeenCalled();
    expect(s3SendMock).not.toHaveBeenCalled();
  });

  it('rejects duplicate declared path names before preparing or uploading a snapshot', async () => {
    await mkdir(path.join(tmpRoot, 'app'));
    const workflowPath = path.join(tmpRoot, 'workflow.yaml');
    await writeFile(
      workflowPath,
      [
        'version: "1.0"',
        'name: paths',
        'paths:',
        '  - name: app',
        '    path: app',
        '  - name: app',
        '    path: app',
        'swarm:',
        '  pattern: dag',
        'agents: []',
        'workflows: []',
      ].join('\n')
    );
    mockScheduleRequests(() => new Response(null, { status: 500 }));

    await expect(scheduleWorkflow(workflowPath, { cron: '0 * * * *' })).rejects.toThrow(
      'Invalid or duplicate workflow path name: app'
    );

    expect(authorizedApiFetchMock).not.toHaveBeenCalled();
    expect(s3SendMock).not.toHaveBeenCalled();
  });

  it('snapshots code for an inline workflow without pointing fires at a nonexistent workflow file', async () => {
    const scheduleBodies: Record<string, unknown>[] = [];
    mockScheduleRequests((body) => {
      scheduleBodies.push(body);
      return new Response(JSON.stringify({ schedule: scheduleRecord() }), {
        status: 201,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    await scheduleWorkflow(INLINE_WORKFLOW, { cron: '0 * * * *', name: 'Inline eval' });

    const workflowRequest = scheduleBodies[0]?.workflowRequest as Record<string, unknown>;
    expect(workflowRequest).toMatchObject({
      workflow: INLINE_WORKFLOW,
      s3CodeKey: 'code.tar.gz',
      codeSourceRunId: '11111111-1111-4111-8111-111111111111',
    });
    expect(workflowRequest).not.toHaveProperty('workflowPath');
  });

  it('omits the workflow path hint for an inline workflow with declared paths', async () => {
    await mkdir(path.join(tmpRoot, 'app'));
    const inlineWithPaths = [
      'version: "1.0"',
      'name: inline-paths',
      'paths:',
      '  - name: app',
      '    path: app',
      'swarm:',
      '  pattern: dag',
      'agents: []',
      'workflows: []',
    ].join('\n');
    const scheduleBodies: Record<string, unknown>[] = [];
    mockScheduleRequests((body) => {
      scheduleBodies.push(body);
      return new Response(JSON.stringify({ schedule: scheduleRecord() }), {
        status: 201,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    await scheduleWorkflow(inlineWithPaths, { cron: '0 * * * *', name: 'Inline paths' });

    const workflowRequest = scheduleBodies[0]?.workflowRequest as Record<string, unknown>;
    expect(workflowRequest).toMatchObject({ paths: [{ name: 'app', s3CodeKey: 'code-app.tar.gz' }] });
    expect(workflowRequest).not.toHaveProperty('workflowPath');
  });

  it('lists workflow schedules', async () => {
    authorizedApiFetchMock.mockResolvedValueOnce({
      auth: { accessToken: 'token' },
      response: new Response(
        JSON.stringify({
          schedules: [scheduleRecord(), scheduleRecord({ id: 123 })],
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      ),
    });

    const schedules = await listWorkflowSchedules();

    expect(authorizedApiFetchMock).toHaveBeenCalledWith(
      { accessToken: 'token' },
      '/api/v1/workflows/schedules',
      expect.objectContaining({ headers: { Accept: 'application/json' } })
    );
    expect(schedules).toHaveLength(1);
    expect(schedules[0].id).toBe('sched-1');
  });

  it('uses the non-refreshing workflow API-key client without stored authentication', async () => {
    vi.stubEnv('CLOUD_API_KEY', 'ci-api-key');
    const fetchSpy = vi.fn(
      async () =>
        new Response(JSON.stringify({ schedules: [scheduleRecord()] }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        })
    );
    vi.stubGlobal('fetch', fetchSpy);

    const schedules = await listWorkflowSchedules({ apiUrl: 'https://ci.example/cloud' });

    expect(schedules).toHaveLength(1);
    expect(ensureAuthenticatedMock).not.toHaveBeenCalled();
    expect(authorizedApiFetchMock).not.toHaveBeenCalled();
    expect(fetchSpy).toHaveBeenCalledOnce();
    const [url, init] = fetchSpy.mock.calls[0];
    expect(String(url)).toBe('https://ci.example/cloud/api/v1/workflows/schedules');
    expect(new Headers(init?.headers).get('authorization')).toBe('Bearer ci-api-key');
  });
});
