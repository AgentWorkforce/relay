import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, it } from 'vitest';
import { parse } from 'yaml';

it('queues merge events without replacing pending changelog jobs', () => {
  const file = new URL('../../.github/workflows/changelog.yml', import.meta.url);
  const workflow = parse(readFileSync(file, 'utf8'));
  const concurrency = workflow.jobs.update.concurrency;
  expect(concurrency).toMatchObject({ group: 'changelog-main', queue: 'max' });
  expect(concurrency['cancel-in-progress']).not.toBe(true);
});

it.each(['pr-2026-12-10-42.json', 'release-1.0.0.json'])(
  'rejects a PR that adds %s while allowing the migration and README',
  (record) => {
    const file = new URL('../../.github/workflows/changelog.yml', import.meta.url);
    const workflow = parse(readFileSync(file, 'utf8'));
    const check = workflow.jobs.check.steps.find(
      (step: { name?: string }) => step.name === 'Check changelog changes'
    );
    const cwd = mkdtempSync(join(tmpdir(), 'relay-changelog-check-'));
    try {
      const git = (...args: string[]) => execFileSync('git', args, { cwd, stdio: 'pipe' });
      const run = () => execFileSync('bash', ['-ec', check.run], { cwd, stdio: 'pipe' });
      git('init', '-q');
      git('config', 'user.name', 'Changelog test');
      git('config', 'user.email', 'changelog-test@example.test');
      git('commit', '--allow-empty', '-qm', 'base');
      mkdirSync(join(cwd, 'changelog.d'));
      writeFileSync(join(cwd, 'changelog.d/legacy.md'), '# Frozen changelog\n');
      writeFileSync(join(cwd, 'changelog.d/cutover'), 'cutover\n');
      writeFileSync(join(cwd, 'changelog.d/README.md'), '# Changelog records\n');
      git('add', 'changelog.d');
      git('commit', '-qm', 'bootstrap');
      expect(run).not.toThrow();

      writeFileSync(join(cwd, 'changelog.d/README.md'), '# Generating the changelog\n');
      git('commit', '-qam', 'update instructions');
      expect(run).not.toThrow();

      writeFileSync(join(cwd, 'changelog.d', record), '{}\n');
      git('add', 'changelog.d');
      git('commit', '-qm', 'add record');
      expect(run).toThrow();
    } finally {
      rmSync(cwd, { recursive: true, force: true });
    }
  }
);

it('authorizes both release creation steps with the existing App token', () => {
  const file = new URL('../../.github/workflows/publish.yml', import.meta.url);
  const workflow = parse(readFileSync(file, 'utf8'));
  const job = workflow.jobs['create-release'];
  expect(job.permissions.contents).toBe('read');
  const releaseSteps = job.steps.filter((step: { uses?: string }) =>
    step.uses?.startsWith('softprops/action-gh-release@')
  );
  expect(releaseSteps.map((step: { name: string }) => step.name)).toEqual([
    'Create GitHub Release (stable)',
    'Create GitHub Release (prerelease)',
  ]);
  for (const step of releaseSteps) {
    expect(step.with.token).toBe('${{ steps.create_github_app_token.outputs.token }}');
  }
});
