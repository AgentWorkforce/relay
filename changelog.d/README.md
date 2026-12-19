# Changelog records

Use the PR title as the change summary. When a PR merges into `main`, the
Changelog workflow adds `pr-YYYY-MM-DD-NUMBER.json` with its title, author,
merge timestamp and merge commit, then generates the root `CHANGELOG.md`.
GitHub checks reject direct edits to the generated file and changes to JSON
records in PRs targeting `main`. If such a PR still carries a pre-cutover
`CHANGELOG.md` diff, drop it and keep the user-facing summary in the title.
Put longer migration instructions in the PR description or product docs.
Keep existing notes on PRs targeting `trunk` until they are retargeted to
`main`.

Conventional titles like `feat(cli): …` and `fix(cli): …` set the changelog
section and pending SemVer level. A breaking `!:` title or the
`changelog:major` label raises that level to Major. The `changelog:minor`
label raises it to at least Minor. The rendered changelog omits release
bookkeeping, PRs labeled `changelog:skip`, and PRs whose changed files are all
under `web/` or `.agentworkforce/agents/relay-feature-guardian/`. CI saves a
record for every merged PR.

The original frozen snapshot is in `legacy.md`. The pending notes and
18.22.0 section at cutover are frozen in `legacy-cutover.md`, taken from
the last commit before PR #2403 merged. The companion `legacy-cutover`
file lists the last legacy release commit on its first line and the PR
numbers covered by the frozen notes on its second line. Their merge
records remain in the archive, and the notes appear once in the rendered
changelog. The recovered pending text goes into the first stable CLI release
after the recovery. Releases tagged with the original snapshot keep their
original numbered notes. A new stable `all` or `main` publish requires a source commit
already on `main` with the latest finalized release records. It adds a
`release-VERSION.json` record with the PR metadata used to render that
release. The workflow can recover a PR whose changelog job is pending. The
release record keeps the numbered section identical on the tag and on
`main` even if the merge job recorded different metadata in the meantime.
Newer merges stay pending after finalization. Prereleases and SDK-only
releases leave these records alone.

The renderer reads only the files in this directory and uses the stored merge
and release dates. Run `node scripts/changelog.mjs check` to compare the
generated Markdown with the committed copy and
`node --test scripts/changelog.test.mjs` to test reproducibility. To recover
a missed merge, rerun its Changelog job or dispatch Changelog on `main`.
