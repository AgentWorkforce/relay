import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, delimiter } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const script = fileURLToPath(new URL('./changelog.mjs', import.meta.url));
const advanceRelease = fileURLToPath(new URL('./advance-release-branch.sh', import.meta.url));
const header = '# Changelog\n\n';
const pending = '## [Unreleased - Minor]\n\n### Added\n\n- Existing pending note\n\n';
const history = '## [1.0.0] - 2026-01-01\n\n### Fixed\n\n- Legacy note\n';
const mergedAt = '2026-12-10T13:30:01Z';

function fixture(t) {
  const cwd = mkdtempSync(join(tmpdir(), 'relay-changelog-'));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const put = (path, data) => writeFileSync(join(cwd, path), data);
  const read = (path) => readFileSync(join(cwd, path), 'utf8');
  const command = (args, env = {}) =>
    execFileSync(process.execPath, [script, ...args], {
      cwd,
      env: { ...process.env, ...env },
      encoding: 'utf8',
    });
  mkdirSync(join(cwd, 'changelog.d'));
  put('changelog.d/legacy.md', header + pending + history);
  put('changelog.d/legacy-cutover.md', pending.slice(0, -1));
  put('changelog.d/legacy-cutover', '0'.repeat(40) + '\n');
  return {
    cwd,
    put,
    read,
    command,
    json: (path, data) => put(path, JSON.stringify(data) + '\n'),
  };
}

function entry(number, overrides = {}) {
  return {
    number,
    title: `fix(cli): Preserve message ${number}`,
    author: 'relay-bot[bot]',
    mergedAt,
    mergeCommit: number.toString(16).padStart(40, '0'),
    section: 'Fixed',
    severity: 'Patch',
    visible: true,
    ...overrides,
  };
}

test('render is byte-identical across file creation order and time zones', (t) => {
  const first = fixture(t);
  const second = fixture(t);
  const entries = [
    entry(9, { title: 'fix(cli): Show <code>[message]</code>' }),
    entry(100),
    entry(102, { visible: false }),
  ];
  const input = (directory, list) => {
    for (const row of list) directory.json(`changelog.d/pr-2026-12-10-${row.number}.json`, row);
  };

  first.command(['render']);
  assert.equal(first.read('CHANGELOG.md'), header + pending + history);
  input(first, entries);
  input(second, [...entries].reverse());
  first.command(['render'], { TZ: 'Pacific/Kiritimati' });
  second.command(['render'], { TZ: 'America/Los_Angeles' });

  const expected =
    header +
    pending +
    '### Fixed\n\n' +
    '- fix(cli): Preserve message 100 (#100, relay-bot&#91;bot&#93;, 2026-12-10)\n' +
    '- fix(cli): Show &#60;code&#62;&#91;message&#93;&#60;/code&#62; (#9, relay-bot&#91;bot&#93;, 2026-12-10)\n\n' +
    history;
  assert.equal(first.read('CHANGELOG.md'), expected);
  assert.equal(second.read('CHANGELOG.md'), expected);
  first.command(['check']);
});

test('restore the pending and released notes at cutover without duplicating PR titles', (t) => {
  const { put, read, json, command } = fixture(t);
  const recoveredPending = '## [Unreleased]\n\n### Fixed\n\n- Curated pending fix\n\n';
  const recoveredRelease = '## [1.0.1] - 2026-12-10\n\n### Fixed\n\n- Curated shipped fix\n\n';
  put('changelog.d/legacy-cutover.md', (recoveredPending + recoveredRelease).slice(0, -1));
  put('changelog.d/legacy-cutover', '0'.repeat(40) + '\n41 42\n');
  json('changelog.d/pr-2026-12-10-41.json', entry(41));
  json('changelog.d/pr-2026-12-10-42.json', entry(42));
  command(['render']);
  assert.equal(read('CHANGELOG.md'), header + recoveredPending + recoveredRelease + history);
});

test('preserve numbered notes if a release was tagged before the recovery', (t) => {
  const { put, read, json, command } = fixture(t);
  const recoveredPending = '## [Unreleased]\n\n### Fixed\n\n- Recovered pending fix\n\n';
  const row = entry(41);
  const olderHeading = '## [1.1.0] - 2026-12-11';
  const olderSection =
    olderHeading +
    '\n\n### Added\n\n- Existing pending note\n\n### Fixed\n\n' +
    '- fix(cli): Preserve message 41 (#41, relay-bot&#91;bot&#93;, 2026-12-10)\n\n';
  const newerHeading = '## [1.2.0] - 2026-12-12';
  put('changelog.d/legacy-cutover.md', recoveredPending.slice(0, -1));
  put('changelog.d/legacy-cutover', '0'.repeat(40) + '\n41\n');
  json('changelog.d/pr-2026-12-10-41.json', row);
  json('changelog.d/release-1.1.0.json', {
    version: '1.1.0',
    startedAt: '2026-12-11T00:00:00Z',
    source: row.mergeCommit,
    pullRequests: [row],
  });
  command(['render']);
  assert.equal(read('CHANGELOG.md'), header + recoveredPending + olderSection + history);

  json('changelog.d/release-1.2.0.json', {
    version: '1.2.0',
    startedAt: '2026-12-12T00:00:00Z',
    source: row.mergeCommit,
    legacySnapshot: 'cutover',
    pullRequests: [],
  });
  command(['render']);
  assert.equal(
    read('CHANGELOG.md'),
    header +
      '## [Unreleased]\n\n' +
      recoveredPending.replace('## [Unreleased]', newerHeading) +
      olderSection +
      history
  );
});

test('recover a missing merge and retry release replay after a concurrent push', (t) => {
  const { cwd, put, read, json, command } = fixture(t);
  const git = (...args) => execFileSync('git', args, { cwd, encoding: 'utf8' }).trim();
  const commit = (title) => {
    git('add', '-A');
    git('commit', '--quiet', '--allow-empty', '-m', title);
    return git('rev-parse', 'HEAD');
  };
  git('init', '--quiet', '--initial-branch=main');
  git('config', 'user.name', 'Changelog Test');
  git('config', 'user.email', 'changelog-test@example.com');
  mkdirSync(join(cwd, 'scripts'));
  put('scripts/changelog.mjs', readFileSync(script, 'utf8'));
  const cutover = commit('Freeze legacy changelog');
  put('changelog.d/cutover', cutover + '\n');
  put('changelog.d/legacy-cutover', cutover + '\n');
  const source = commit('PR #42');
  const next = commit('PR #43');

  const pull = (number, sha, title) => ({
    number,
    merge_commit_sha: sha,
    merged_at: mergedAt,
    merged: true,
    title,
    user: { login: 'octocat' },
    base: { ref: 'main' },
    labels: [],
  });
  const released = pull(42, source, 'fix(cli): Include this merge in the tag');
  const pending = pull(43, next, 'feat(cli): Keep this newer merge pending');
  mkdirSync(join(cwd, '.git/bin'));
  put(
    '.git/bin/gh',
    `#!/usr/bin/env node
const path = process.argv.at(-1);
let response;
if (path.includes('/commits/${source}/pulls')) response = [[${JSON.stringify(released)}]];
else if (path.includes('/pulls/') && path.includes('/files?')) response = { filename: 'packages/cli/index.js' };
else if (path.includes('/actions/runs/')) response = '2026-12-11T00:00:00Z';
else throw new Error('Unexpected GitHub API request: ' + path);
process.stdout.write(typeof response === 'string' ? response : JSON.stringify(response));
`
  );
  execFileSync('chmod', ['+x', join(cwd, '.git/bin/gh')]);
  const env = {
    PATH: join(cwd, '.git/bin') + delimiter + process.env.PATH,
    GITHUB_REPOSITORY: 'owner/repo',
    GITHUB_RUN_ID: '123',
    GITHUB_EVENT_PATH: join(cwd, '.git/event.json'),
  };

  git('checkout', '--quiet', '--detach', source);
  put('package.json', '{"version":"1.1.0"}\n');
  commit('Bump release package version');
  command(['release', '1.1.0', source], env);
  command(['render']);
  assert.match(read('CHANGELOG.md'), /## \[Unreleased\]\n\n## \[1\.1\.0\] - 2026-12-11/);
  assert.match(read('CHANGELOG.md'), /Existing pending note[\s\S]*#42/);
  assert.doesNotMatch(read('CHANGELOG.md'), /#43/);
  const releaseHeading = '## [1.1.0]';
  const publishedSection = read('CHANGELOG.md').split(releaseHeading)[1];
  const releaseRecord = read('changelog.d/release-1.1.0.json');
  commit('Write release records');
  git('tag', '-a', 'v1.1.0', '-m', `Source: ${source}`, '-m', 'Mode: all');

  git('checkout', '--quiet', 'main');
  const branchRecord = {
    ...released,
    title: 'fix(cli): Keep the branch title',
    labels: [{ name: 'changelog:skip' }],
  };
  json('.git/event.json', { pull_request: branchRecord });
  command(['record-event'], env);
  const before = read('changelog.d/pr-2026-12-10-42.json');
  assert.equal(JSON.parse(before).visible, false);
  json('.git/event.json', { pull_request: released });
  command(['record-event'], env);
  assert.equal(read('changelog.d/pr-2026-12-10-42.json'), before);
  json('.git/event.json', { pull_request: pending });
  command(['record-event'], env);
  command(['render']);
  const current = commit('Record merged pull requests');
  git('branch', 'concurrent-writer', current);
  git('checkout', '--quiet', '--detach', source);
  git('branch', '--force', 'main', next);
  const upstream = join(cwd, '.git/upstream');
  git('clone', '--quiet', '--bare', cwd, upstream);
  git('remote', 'add', 'origin', upstream);
  const realGit = execFileSync('which', ['git'], { encoding: 'utf8' }).trim();
  const attempts = join(cwd, '.git/push-attempts');
  put(
    '.git/bin/git',
    `#!/usr/bin/env bash
set -euo pipefail
if [ "$1" = push ]; then
  if [ ! -f "$RELEASE_TEST_ATTEMPTS" ]; then
    "$RELEASE_TEST_GIT" --git-dir="$RELEASE_TEST_UPSTREAM" update-ref refs/heads/main "$RELEASE_TEST_CONCURRENT"
  fi
  echo push >> "$RELEASE_TEST_ATTEMPTS"
fi
exec "$RELEASE_TEST_GIT" "$@"
`
  );
  execFileSync('chmod', ['+x', join(cwd, '.git/bin/git')]);
  execFileSync('bash', [advanceRelease], {
    cwd,
    env: {
      ...process.env,
      ...env,
      GITHUB_SHA: source,
      VERSION: '1.1.0',
      PACKAGE_MODE: 'all',
      IS_PRERELEASE: 'false',
      RELEASE_TEST_GIT: realGit,
      RELEASE_TEST_UPSTREAM: upstream,
      RELEASE_TEST_CONCURRENT: current,
      RELEASE_TEST_ATTEMPTS: attempts,
    },
    encoding: 'utf8',
  });
  assert.equal(read('.git/push-attempts'), 'push\npush\n');
  assert.equal(git('--git-dir', upstream, 'rev-parse', 'refs/heads/main'), git('rev-parse', 'HEAD'));
  git('merge-base', '--is-ancestor', current, 'HEAD');
  assert.equal(JSON.parse(read('package.json')).version, '1.1.0');
  const result = read('CHANGELOG.md');
  const [unreleased, release] = result.split(releaseHeading);
  assert.match(unreleased, /Unreleased - Minor[\s\S]*#43/);
  assert.doesNotMatch(unreleased, /#42|Existing pending note/);
  assert.match(release, /Existing pending note[\s\S]*Include this merge in the tag \(#42/);
  assert.equal(release, publishedSection);
  assert.equal(read('changelog.d/release-1.1.0.json'), releaseRecord);
  assert.equal(read('changelog.d/pr-2026-12-10-42.json'), before);
  assert.ok(result.endsWith(history));
  command(['replay-release', '1.1.0']);
  command(['check']);
});

test('keep web and feature guardian PRs in the record without rendering them', (t) => {
  const { cwd, put, read, json, command } = fixture(t);
  const git = (...args) => execFileSync('git', args, { cwd, encoding: 'utf8' }).trim();
  git('init', '--quiet', '--initial-branch=main');
  git(
    '-c',
    'user.name=Changelog Test',
    '-c',
    'user.email=changelog-test@example.com',
    'commit',
    '--quiet',
    '--allow-empty',
    '-m',
    'PR #44'
  );
  mkdirSync(join(cwd, '.git/bin'));
  put(
    '.git/bin/gh',
    `#!/usr/bin/env node
console.log(JSON.stringify({ filename: 'web/index.html' }));
console.log(JSON.stringify({ filename: '.agentworkforce/agents/relay-feature-guardian/SKILL.md' }));
`
  );
  execFileSync('chmod', ['+x', join(cwd, '.git/bin/gh')]);
  json('.git/event.json', {
    pull_request: {
      number: 44,
      merged: true,
      merged_at: mergedAt,
      merge_commit_sha: git('rev-parse', 'HEAD'),
      title: 'feat!: Internal changes',
      user: { login: 'octocat' },
      base: { ref: 'main' },
      labels: [],
    },
  });
  command(['record-event'], {
    PATH: join(cwd, '.git/bin') + delimiter + process.env.PATH,
    GITHUB_REPOSITORY: 'owner/repo',
    GITHUB_EVENT_PATH: join(cwd, '.git/event.json'),
  });
  const record = JSON.parse(read('changelog.d/pr-2026-12-10-44.json'));
  assert.equal(record.visible, false);
  assert.equal(record.severity, 'Major');
  command(['render']);
  assert.equal(read('CHANGELOG.md'), header + pending + history);
});
