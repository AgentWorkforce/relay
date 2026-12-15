import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, delimiter } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const script = fileURLToPath(new URL('./changelog.mjs', import.meta.url));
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
      stdio: ['ignore', 'pipe', 'pipe'],
    });
  mkdirSync(join(cwd, 'changelog.d'));
  put('changelog.d/legacy.md', header + pending + history);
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

test('collect missing trunk merges and record repeat delivery only once', (t) => {
  const { cwd, put, read, json, command } = fixture(t);
  const git = (...args) => execFileSync('git', args, { cwd, encoding: 'utf8' }).trim();
  const commit = (title) => {
    git('commit', '--quiet', '--allow-empty', '-m', title);
    return git('rev-parse', 'HEAD');
  };
  git('init', '--quiet', '--initial-branch=trunk');
  git('config', 'user.name', 'Changelog Test');
  git('config', 'user.email', 'changelog-test@example.com');
  put('changelog.d/cutover', commit('Freeze trunk changelog') + '\n');

  const pull = (number, mergeCommit, base, title) => ({
    number,
    merge_commit_sha: mergeCommit,
    merged_at: mergedAt,
    merged: true,
    title,
    user: { login: 'octocat' },
    base: { ref: base },
    labels: [],
  });
  const bootstrapMerge = commit('PR #42');
  const bootstrapPull = pull(42, bootstrapMerge, 'trunk', 'fix(cli): Collect the cutover merge');
  const mainPull = pull(44, bootstrapMerge, 'main', 'fix(cli): Ignore another base');
  const delivered = pull(43, commit('PR #43'), 'trunk', 'feat(cli): Record a trunk merge');
  mkdirSync(join(cwd, '.git/bin'));
  put(
    '.git/bin/gh',
    `#!/usr/bin/env node
const path = process.argv.at(-1);
let response;
if (path.includes('/commits/${bootstrapMerge}/pulls')) response = [[${JSON.stringify(bootstrapPull)}, ${JSON.stringify(mainPull)}]];
else if (path.includes('/commits/${delivered.merge_commit_sha}/pulls')) response = [[]];
else if (path.includes('/pulls/') && path.includes('/files?')) response = { filename: 'packages/cli/index.js' };
else throw new Error('Unexpected GitHub API request: ' + path);
process.stdout.write(JSON.stringify(response));
`
  );
  execFileSync('chmod', ['+x', join(cwd, '.git/bin/gh')]);
  const env = {
    PATH: join(cwd, '.git/bin') + delimiter + process.env.PATH,
    GITHUB_REPOSITORY: 'owner/repo',
    GITHUB_EVENT_PATH: join(cwd, '.git/event.json'),
  };
  command(['collect', bootstrapMerge], env);
  json('.git/event.json', { pull_request: mainPull });
  assert.throws(() => command(['record-event'], env), /Expected a merged pull request targeting trunk/);
  json('.git/event.json', { pull_request: delivered });
  command(['record-event'], env);
  const file = 'changelog.d/pr-2026-12-10-43.json';
  const before = read(file);
  json('.git/event.json', { pull_request: { ...delivered, title: 'Updated after merge' } });
  command(['record-event'], env);
  assert.equal(read(file), before);
  assert.deepEqual(JSON.parse(before), {
    ...entry(43),
    title: delivered.title,
    author: 'octocat',
    mergeCommit: delivered.merge_commit_sha,
    section: 'Added',
    severity: 'Minor',
  });
  command(['collect', delivered.merge_commit_sha], env);
  command(['render']);
  const generated = read('CHANGELOG.md');
  assert.match(generated, /Collect the cutover merge \(#42, octocat, 2026-12-10\)/);
  assert.match(generated, /Record a trunk merge \(#43, octocat, 2026-12-10\)/);
  assert.doesNotMatch(generated, /#44|Updated after merge/);
  assert.equal(generated.match(/#43/g)?.length, 1);
  command(['check']);
});

test('keep web and feature guardian PRs in the record without rendering them', (t) => {
  const { cwd, put, read, json, command } = fixture(t);
  const git = (...args) => execFileSync('git', args, { cwd, encoding: 'utf8' }).trim();
  git('init', '--quiet', '--initial-branch=trunk');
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
      base: { ref: 'trunk' },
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
