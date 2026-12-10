import { readFileSync } from 'node:fs';
import { expect, it } from 'vitest';
import { parse } from 'yaml';

it('queues merge events without replacing pending changelog jobs', () => {
  const file = new URL('../../.github/workflows/changelog.yml', import.meta.url);
  const workflow = parse(readFileSync(file, 'utf8'));
  const concurrency = workflow.jobs.update.concurrency;
  expect(concurrency).toMatchObject({ group: 'changelog-main', queue: 'max' });
  expect(concurrency['cancel-in-progress']).not.toBe(true);
});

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
