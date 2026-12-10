#!/usr/bin/env bash
set -euo pipefail

git config user.name "GitHub Actions"
git config user.email "actions@github.com"

tag="v${VERSION}"
annotation=$(git for-each-ref --format='%(contents)' "refs/tags/${tag}")
grep -Fxq "Source: ${GITHUB_SHA}" <<<"$annotation"
grep -Fxq "Mode: ${PACKAGE_MODE}" <<<"$annotation"
git merge-base --is-ancestor "$GITHUB_SHA" "$tag"

branch=main
if [ "$IS_PRERELEASE" = "true" ]; then branch=staging; fi
ref="refs/heads/${branch}"
remote_ref="refs/remotes/origin/${branch}"

replay="$tag"
if git cat-file -e "${tag}:changelog.d/release-${VERSION}.json" 2>/dev/null; then
  # Leave out the tag's final changelog commit. Its Markdown will be rebuilt
  # with the full set of entries now on the branch.
  replay="${tag}^"
fi

for attempt in 1 2 3 4 5; do
  base="$GITHUB_SHA"
  remote_head=
  if git ls-remote --exit-code --heads origin "$ref" >/dev/null; then
    git fetch origin "${ref}:${remote_ref}"
    remote_head=$(git rev-parse "$remote_ref")
    base="$remote_head"
  else
    status=$?
    # The first prerelease can create staging. Other errors must fail.
    if [ "$status" -ne 2 ] || [ "$branch" != "staging" ]; then exit "$status"; fi
  fi

  if [ "$branch" = "main" ] && ! git merge-base --is-ancestor "$GITHUB_SHA" "$base"; then
    echo "::error::Stable CLI release source must already be on main." >&2
    exit 1
  fi
  git checkout --detach "$base"
  if [ "$branch" = "staging" ]; then
    # Staging can still point at an earlier prerelease's source.
    git merge --no-edit "$GITHUB_SHA"
    base=$(git rev-parse HEAD)
  fi

  git rebase --onto "$base" "$GITHUB_SHA" "$replay"
  if [ "$replay" != "$tag" ]; then
    node scripts/changelog.mjs replay-release "$VERSION"
    node scripts/changelog.mjs render
    git add changelog.d CHANGELOG.md
    if ! git diff --staged --quiet; then
      git commit -m "chore(changelog): record v${VERSION}"
    fi
  fi
  test "$(node -p "require('./package.json').version")" = "$VERSION"

  if git push origin "HEAD:${ref}"; then exit 0; fi
  # Retry only when the remote moved. A denied push on the same head should
  # fail immediately, and every attempt must remain a fast-forward push.
  latest=$(git ls-remote --heads origin "$ref" | cut -f1)
  if [ "$latest" = "$remote_head" ]; then exit 1; fi
  if [ "$attempt" -lt 5 ]; then sleep "$((attempt * 2))"; fi
done

echo "::error::Could not advance ${branch} after five attempts."
exit 1
