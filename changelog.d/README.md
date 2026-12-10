# Changelog records

Use the PR title as the change summary. When a PR merges into `main`, the
Changelog workflow adds `pr-YYYY-MM-DD-NUMBER.json` with its title, author,
merge timestamp and merge commit, then generates the root `CHANGELOG.md`.
Open PRs should leave the generated file and existing records alone.

Conventional titles like `feat(cli): …` and `fix(cli): …` set the changelog
section and pending SemVer level. A breaking `!:` title or the
`changelog:major` label raises that level to Major. The `changelog:minor`
label raises it to at least Minor. The rendered changelog omits release
bookkeeping, PRs labeled `changelog:skip`, and PRs whose changed files are all
under `web/` or `.agentworkforce/agents/relay-feature-guardian/`. CI saves a
record for every merged PR.

Released history predating this workflow is frozen in `legacy.md`.
The existing pending text goes into the first stable CLI release after
migration. Stable `all` and `main` publishes require a source commit already
on `main` and add a `release-VERSION.json` record listing the PRs included in
that release. The release workflow can
recover PRs whose changelog job is still pending. It rebuilds the tagged
changelog from the release source and rebuilds again on the branch after
verification so newer merges stay pending. Prereleases and SDK-only releases
leave these records alone.

The renderer reads only the files in this directory and uses the stored merge
and release dates. Run `node scripts/changelog.mjs check` to compare the
generated Markdown with the committed copy and
`node --test scripts/changelog.test.mjs` to test reproducibility. To recover
a missed merge, rerun its Changelog job or dispatch Changelog on `main`.
