import { execFileSync } from 'node:child_process';
import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const records = 'changelog.d';
const sections = [
  'Breaking Changes',
  'Migration Guidance',
  'Added',
  'Changed',
  'Deprecated',
  'Removed',
  'Fixed',
  'Security',
];
const severities = ['', 'Patch', 'Minor', 'Major'];
const shaPattern = /^[a-f0-9]{40}$/;
const versionPattern = /^\d+\.\d+\.\d+(?:\+[\da-z-]+(?:\.[\da-z-]+)*)?$/i;
const timestampPattern = /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$/;
const prPattern = /^pr-\d{4}-\d\d-\d\d-\d+\.json$/;
const pendingPattern = /^## \[Unreleased(?: - (Patch|Minor|Major))?\]\n\n([\s\S]*?)(?=^## \[|(?![\s\S]))/m;

const git = (...args) => execFileSync('git', args, { encoding: 'utf8' });
const read = (name) => readFileSync(join(records, name), 'utf8');
const day = (timestamp) => timestamp.slice(0, 10);
const descending = (a, b) => (a < b ? 1 : a > b ? -1 : 0);
const prName = (entry) => `pr-${day(entry.mergedAt)}-${entry.number}.json`;
const releaseName = (version) => `release-${version}.json`;
const [legacyRelease, ...legacyPrNumbers] = read('legacy-cutover').trim().split(/\s+/);
const legacyPullRequests = new Set(legacyPrNumbers.map(Number));

const github = (...args) =>
  execFileSync('gh', ['api', ...args], { encoding: 'utf8', maxBuffer: 32 * 1024 * 1024 });

function checkPr(entry, name) {
  if (
    !entry ||
    !Number.isSafeInteger(entry.number) ||
    entry.number <= 0 ||
    typeof entry.title !== 'string' ||
    !entry.title.trim() ||
    typeof entry.author !== 'string' ||
    !/^[\w-]+(?:\[bot\])?$/.test(entry.author) ||
    !timestampPattern.test(entry.mergedAt) ||
    !shaPattern.test(entry.mergeCommit) ||
    !sections.includes(entry.section) ||
    !severities.slice(1).includes(entry.severity) ||
    typeof entry.visible !== 'boolean' ||
    (name !== undefined && name !== prName(entry))
  ) {
    throw new Error(`Invalid PR changelog record ${name ?? `#${entry?.number ?? '?'}`}`);
  }
}

function checkRelease(release, name) {
  if (
    !versionPattern.test(release.version) ||
    !timestampPattern.test(release.startedAt) ||
    !shaPattern.test(release.source) ||
    (release.legacySnapshot !== undefined && release.legacySnapshot !== 'cutover') ||
    !Array.isArray(release.pullRequests) ||
    name !== releaseName(release.version)
  ) {
    throw new Error(`Invalid changelog release record ${name}`);
  }
  for (const entry of release.pullRequests) checkPr(entry);
}

function loadRecords() {
  const entries = new Map();
  const releases = [];
  for (const name of readdirSync(records).filter((name) => name.endsWith('.json'))) {
    const data = JSON.parse(read(name));
    if (prPattern.test(name)) {
      checkPr(data, name);
      if (entries.has(data.number)) throw new Error(`Duplicate record for PR #${data.number}`);
      entries.set(data.number, data);
    } else {
      checkRelease(data, name);
      releases.push(data);
    }
  }
  releases.sort((a, b) => descending(a.startedAt, b.startedAt) || descending(a.version, b.version));
  return { entries, releases };
}

function writeRecord(name, value) {
  writeFileSync(join(records, name), JSON.stringify(value, null, 2) + '\n', { flag: 'wx' });
}

function presentation(title, labels, files) {
  const [, type = '', breaking] = /^([\w-]+)(?:\([^)]+\))?(!)?:/i.exec(title) ?? [];
  const kind = type.toLowerCase();
  const major = Boolean(breaking || labels.has('changelog:major'));
  const minor = kind === 'feat' || labels.has('changelog:minor');
  const sectionByType = new Map([
    ['feat', 'Added'],
    ['fix', 'Fixed'],
    ['security', 'Security'],
    ['deprecate', 'Deprecated'],
    ['deprecated', 'Deprecated'],
    ['remove', 'Removed'],
    ['removed', 'Removed'],
  ]);
  const section = major ? 'Breaking Changes' : (sectionByType.get(kind) ?? 'Changed');
  const visible =
    !labels.has('changelog:skip') &&
    !/^chore\((?:pre)?release\):/i.test(title) &&
    !(
      files.length > 0 &&
      files.every(
        (file) => file.startsWith('web/') || file.startsWith('.agentworkforce/agents/relay-feature-guardian/')
      )
    );
  return { section, severity: major ? 'Major' : minor ? 'Minor' : 'Patch', visible };
}

function recordPull(pull, entries) {
  if (!Number.isSafeInteger(pull.number) || pull.number <= 0) {
    throw new Error('Invalid pull request number');
  }
  const existing = entries.get(pull.number);
  if (existing) {
    if (existing.mergeCommit !== pull.merge_commit_sha) {
      throw new Error(`PR #${pull.number} has two merge commits`);
    }
    return;
  }
  const labels = new Set(pull.labels.map(({ name }) => name));
  const paths = github(
    '--paginate',
    '--jq',
    '.[] | {filename, previous_filename} | tojson',
    `repos/${process.env.GITHUB_REPOSITORY}/pulls/${pull.number}/files?per_page=100`
  );
  const files = paths
    .trim()
    .split('\n')
    .filter(Boolean)
    .flatMap((line) => {
      const { filename, previous_filename } = JSON.parse(line);
      return previous_filename ? [filename, previous_filename] : [filename];
    });
  const entry = {
    number: pull.number,
    title: pull.title,
    author: pull.user?.login ?? 'ghost',
    mergedAt: pull.merged_at,
    mergeCommit: pull.merge_commit_sha,
    ...presentation(pull.title, labels, files),
  };
  const name = prName(entry);
  checkPr(entry, name);
  writeRecord(name, entry);
  entries.set(entry.number, entry);
}

function collect(source, { entries, releases }) {
  const start = releases[0]?.source ?? legacyRelease;
  if (!shaPattern.test(start) || !shaPattern.test(source)) {
    throw new Error('Invalid changelog source commit');
  }
  git('merge-base', '--is-ancestor', start, source);
  const commits = new Set(
    git('rev-list', '--first-parent', `${start}..${source}`).trim().split(/\s+/).filter(Boolean)
  );
  const known = new Set([...entries.values()].map(({ mergeCommit }) => mergeCommit));
  for (const sha of commits) {
    if (known.has(sha)) continue;
    const pulls = JSON.parse(
      github(
        '--paginate',
        '--slurp',
        `repos/${process.env.GITHUB_REPOSITORY}/commits/${sha}/pulls?per_page=100`
      )
    ).flat();
    for (const pull of pulls) {
      if (pull.merged_at && pull.merge_commit_sha === sha && pull.base.ref === 'main') {
        recordPull(pull, entries);
      }
    }
  }
  return [...entries.values()]
    .filter(({ mergeCommit }) => commits.has(mergeCommit))
    .sort((a, b) => a.number - b.number);
}

function formatEntry({ title, number, author, mergedAt }) {
  const literal = (value) =>
    value
      .replace(/\s+/g, ' ')
      .trim()
      .replace(/[&<>"'\\`*_\[\]~|]/g, (char) => `&#${char.charCodeAt(0)};`);
  return `- ${literal(title)} (#${number}, ${literal(author)}, ${day(mergedAt)})`;
}

function formatBody(seed, entries) {
  if (entries.length === 0) return seed;
  const blocks = new Map();
  // The frozen pending Markdown keeps the original text and section order.
  for (const block of seed.split(/(?=^### )/m).filter(Boolean)) {
    const title = /^### (.+)$/m.exec(block)?.[1];
    if (!title) throw new Error('Invalid section in the legacy pending changelog');
    blocks.set(title, block.trimEnd());
  }
  const groups = new Map(sections.map((section) => [section, []]));
  for (const entry of entries) groups.get(entry.section).push(formatEntry(entry));
  return (
    [...new Set([...sections, ...blocks.keys()])]
      .map((section) => {
        const additions = groups.get(section) ?? [];
        const existing = blocks.get(section);
        if (additions.length === 0) return existing;
        return `${existing ?? `### ${section}\n`}\n${additions.join('\n')}`;
      })
      .filter(Boolean)
      .join('\n\n') + '\n\n'
  );
}

function visibleEntries(entries, covered = legacyPullRequests) {
  return entries
    .filter(({ number, visible }) => visible && !covered.has(number))
    .sort((a, b) => descending(a.mergedAt, b.mergedAt) || b.number - a.number);
}

function renderChangelog() {
  const { entries, releases } = loadRecords();
  const original = read('legacy.md');
  const unreleasedAt = original.indexOf('## [Unreleased');
  const releasesAt = original.indexOf('\n## [', unreleasedAt + 1) + 1;
  if (unreleasedAt < 0 || releasesAt === 0) throw new Error('Missing sections in the legacy changelog');
  const legacy =
    original.slice(0, unreleasedAt) + read('legacy-cutover.md') + '\n' + original.slice(releasesAt);
  const originalPending = pendingPattern.exec(original);
  const pending = pendingPattern.exec(legacy);
  if (!originalPending || !pending) throw new Error('Missing pending section in the legacy changelog');
  const [, legacySeverity = '', legacyBody] = pending;
  const firstWithRecovery = releases.findLastIndex(({ legacySnapshot }) => legacySnapshot === 'cutover');
  const noCoveredPulls = new Set();
  const assigned = new Set();
  const published = releases.map((release, index) => {
    for (const { number, mergeCommit } of release.pullRequests) {
      if (entries.get(number)?.mergeCommit !== mergeCommit || assigned.has(number)) {
        throw new Error(
          `Release ${release.version} references an unknown merge or already released PR #${number}`
        );
      }
      assigned.add(number);
    }
    const withRecovery = release.legacySnapshot === 'cutover';
    let seed = '';
    if (withRecovery && index === firstWithRecovery) seed = legacyBody;
    if (!withRecovery && index === releases.length - 1) seed = originalPending[2];
    const body = formatBody(
      seed,
      visibleEntries(release.pullRequests, withRecovery ? legacyPullRequests : noCoveredPulls)
    );
    return `## [${release.version}] - ${day(release.startedAt)}\n\n${body}`;
  });
  const unreleased = visibleEntries([...entries.values()].filter(({ number }) => !assigned.has(number)));
  const severity =
    severities[
      Math.max(
        severities.indexOf(firstWithRecovery < 0 ? legacySeverity : ''),
        ...unreleased.map((entry) => severities.indexOf(entry.severity))
      )
    ];
  const heading = severity ? `Unreleased - ${severity}` : 'Unreleased';
  return (
    legacy.slice(0, pending.index) +
    `## [${heading}]\n\n` +
    formatBody(firstWithRecovery < 0 ? legacyBody : '', unreleased) +
    published.join('') +
    legacy.slice(pending.index + pending[0].length)
  );
}

function main([command, ...args]) {
  if (command === 'render' || command === 'check') {
    const rendered = renderChangelog();
    if (command === 'render') writeFileSync('CHANGELOG.md', rendered);
    else if (readFileSync('CHANGELOG.md', 'utf8') !== rendered) {
      throw new Error('CHANGELOG.md differs from the generated output. See changelog.d/README.md.');
    }
    return;
  }
  const state = loadRecords();
  if (command === 'record-event') {
    const { pull_request: pull } = JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, 'utf8'));
    if (!pull?.merged || !pull.merged_at || pull.base.ref !== 'main') {
      throw new Error('Expected a merged pull request targeting main');
    }
    if (!shaPattern.test(pull.merge_commit_sha)) throw new Error('Invalid PR merge commit');
    git('merge-base', '--is-ancestor', pull.merge_commit_sha, 'HEAD');
    recordPull(pull, state.entries);
  } else if (command === 'collect') {
    collect(args[0], state);
  } else if (command === 'release') {
    const [version, source] = args;
    const startedAt = github(
      '--jq',
      '.created_at',
      `repos/${process.env.GITHUB_REPOSITORY}/actions/runs/${process.env.GITHUB_RUN_ID}`
    ).trim();
    const name = releaseName(version);
    const release = { version, startedAt, source, legacySnapshot: 'cutover', pullRequests: [] };
    checkRelease(release, name);
    release.pullRequests = collect(source, state);
    writeRecord(name, release);
  } else if (command === 'replay-release') {
    const [version] = args;
    if (!versionPattern.test(version)) throw new Error('Invalid release version');
    const tag = `refs/tags/v${version}`;
    const filenames = git('diff', '--name-only', '--diff-filter=A', `${tag}^`, tag, '--', records)
      .trim()
      .split('\n')
      .filter(Boolean);
    const marker = join(records, releaseName(version));
    if (!filenames.includes(marker)) throw new Error(`Missing release marker in ${tag}`);
    for (const file of filenames) {
      const name = file.slice(records.length + 1);
      const data = JSON.parse(git('show', `${tag}:${file}`));
      if (file === marker) {
        checkRelease(data, name);
        // A rerun may follow a successful branch advance and a failed promotion.
        if (!state.releases.some((release) => release.version === version)) writeRecord(name, data);
      } else {
        checkPr(data, name);
        const existing = state.entries.get(data.number);
        if (existing && prName(existing) === name && existing.mergeCommit === data.mergeCommit) continue;
        if (existing) throw new Error(`Conflicting PR record for #${data.number}`);
        writeRecord(name, data);
      }
    }
  } else {
    throw new Error(`Unknown changelog command: ${command}`);
  }
}

main(process.argv.slice(2));
