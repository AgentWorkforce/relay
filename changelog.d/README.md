# Changelog records

Use the PR title as the change summary. When a PR merges into `trunk`, the
Changelog workflow adds `pr-YYYY-MM-DD-NUMBER.json` with its title, author,
merge timestamp and merge commit, then generates the root `CHANGELOG.md`.
GitHub checks reject direct edits to the generated file and changes to JSON
records in PRs. For an open PR targeting `trunk` that still carries a
pre-cutover `CHANGELOG.md` edit, drop that diff after the automation lands.
Keep the user-facing summary in the title and longer instructions in the
PR description or product docs.

Conventional titles like `feat(cli): …` and `fix(cli): …` set the changelog
section and pending SemVer level. A breaking `!:` title or the
`changelog:major` label raises that level to Major. The `changelog:minor`
label raises it to at least Minor. The rendered changelog omits release
bookkeeping, PRs labeled `changelog:skip`, and PRs whose changed files are all
under `web/` or `.agentworkforce/agents/relay-feature-guardian/`. CI saves a
record for every merged PR.

The pre-cutover changelog, including Unreleased, is frozen in `legacy.md`.
The companion `cutover` file records the `trunk` commit that supplied it.
Records track PRs that merge into `trunk` after that commit. Stable CLI
releases run from `main`, where the publish workflow generates the
numbered release sections.

The renderer reads only the files in this directory and uses the stored merge
and release dates. Run `node scripts/changelog.mjs check` to compare the
generated Markdown with the committed copy and
`node --test scripts/changelog.test.mjs` to test reproducibility. To recover
a missed merge, rerun its Changelog job or dispatch Changelog on `trunk`.
