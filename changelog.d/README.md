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

Released history predating this workflow is frozen in `legacy.md`. That
snapshot was taken before 18.22.0 shipped, so `legacy-cutover.md` holds the
notes as they stood when the workflow landed: the 18.22.0 section, and the
pending notes that shipped in 18.23.0. `legacy-cutover` lists the PRs those
notes already describe, so their titles are not repeated. The 18.23.0 section
on `main` therefore differs from its tag, which lists the 18.22.0 notes by
mistake.

A new stable `all` or `main` publish requires a source commit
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
