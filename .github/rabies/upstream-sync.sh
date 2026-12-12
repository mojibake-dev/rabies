#!/bin/sh
# rabies: merge goose upstream into master. Where upstream and rabies changed the same lines,
# the rabies side wins (git merge -X ours); everything else upstream changed comes in. A conflict
# -X ours cannot settle, such as upstream deleting a file rabies changed, stops the merge at the
# first upstream commit that has one: the branch upstream-conflict/<sha> marks that commit and one
# issue reports it, closed again once master contains it.
#
# The merge goes to the candidate branch. The rabies-sync workflow runs this, then builds and
# tests the candidate and moves master to it only if that passes. DRY_RUN=1 pushes and reports
# nothing, so it can be run by hand in a clone.
set -eu
: "${UPSTREAM_URL:=https://github.com/aaif-goose/goose.git}" "${TARGET:=master}" "${CANDIDATE:=upstream-sync}"
: "${DRY_RUN:=0}"

push() { if [ "$DRY_RUN" = 1 ]; then echo "dry run: git push $*"; else git push --quiet origin "$@"; fi; }
live() { [ "$DRY_RUN" != 1 ] && [ -n "${GH_TOKEN:-}" ]; }
report() {  # GitHub sends an issue in the owner's own repository to the owner; the mention makes sure
  if live; then
    gh issue create --title "$1" --body "$2 @${GITHUB_REPOSITORY_OWNER:-}" >/dev/null || echo "could not open an issue"
  else
    echo "report: $1: $2"
  fi
}
resolved() {
  live || return 0
  gh issue list --state open --search "$1 in:title" --json number --jq '.[].number' |
    while read -r n; do gh issue close "$n" --comment "master now contains $1." >/dev/null; done
}
ours() { git merge-tree --write-tree --no-messages -X ours "$@" >/dev/null; }

git fetch --quiet --no-tags "$UPSTREAM_URL" +refs/heads/main:refs/remotes/upstream/main
git fetch --quiet origin "+refs/heads/$TARGET:refs/remotes/origin/$TARGET"
git checkout --quiet --detach "origin/$TARGET"
base=$(git merge-base HEAD upstream/main)
echo "upstream/main is $(git rev-list --count --first-parent "$base..upstream/main") commits ahead of $TARGET"

# Conflict branches whose commit master now contains were merged by hand: delete them.
git ls-remote origin 'refs/heads/upstream-conflict/*' | while read -r sha ref; do
  if git merge-base --is-ancestor "$sha" HEAD 2>/dev/null; then
    push --delete "$ref"
    resolved "${ref#refs/heads/upstream-conflict/}"
  fi
done
[ "$(git rev-parse upstream/main)" != "$base" ] || exit 0

# Upstream main is linear and the merge base merges by definition, so bisect for the first
# upstream commit that even -X ours cannot merge. merge-tree touches no work tree or index.
tip=upstream/main first=
if ! ours HEAD "$tip"; then
  git bisect start --no-checkout --first-parent "$tip" "$base" >/dev/null
  T=$(git rev-parse HEAD) git bisect run sh -c 'git merge-tree --write-tree --no-messages -X ours "$T" BISECT_HEAD >/dev/null' >/dev/null
  first=$(git rev-parse refs/bisect/bad)
  git bisect reset >/dev/null 2>&1
  tip=$(git rev-parse "$first^")
fi

if [ "$(git rev-parse "$tip")" != "$base" ]; then
  # A candidate with the same two parents was already built by an earlier run: leave it.
  git fetch --quiet origin "+refs/heads/$CANDIDATE:refs/remotes/origin/$CANDIDATE" 2>/dev/null || true
  if [ "$(git rev-parse "origin/$CANDIDATE^1" "origin/$CANDIDATE^2" 2>/dev/null)" = "$(git rev-parse HEAD "$tip")" ]; then
    echo "candidate $(git rev-parse --short "origin/$CANDIDATE") is already this merge"
  else
    # The files where a plain merge conflicts are the ones where rabies' side was kept.
    kept=$(git merge-tree --write-tree --name-only --no-messages HEAD "$tip" | tail -n +2 || true)
    msg="$(git rev-parse --git-dir)/RABIES_SYNC_MSG"
    {
      echo "Merge goose upstream $(git rev-parse --short "$tip")"
      if [ -n "$kept" ]; then printf '\nrabies kept its side of the lines both changed in:\n%s\n' "$kept"; fi
      printf '\nRun: %s\n' "${RUN_URL:-by hand}"
    } > "$msg"
    git merge --quiet --no-ff -X ours --log=1000 -F "$msg" "$tip"
    push --force "HEAD:refs/heads/$CANDIDATE"
    echo "sha=$(git rev-parse HEAD)" >> "${GITHUB_OUTPUT:-/dev/null}"
    echo "candidate $(git rev-parse --short HEAD): $(git rev-list --count --first-parent "$base..$tip") upstream commits"
    if [ -n "$kept" ]; then echo "rabies kept its side in:"; echo "$kept"; fi
  fi
fi

if [ -n "$first" ]; then
  short=$(git rev-parse --short=10 "$first")
  conflicts=$(git merge-tree --write-tree --name-only --no-messages -X ours HEAD "$first" | tail -n +2 | paste -sd ' ' - || true)
  echo "stops at $short $(git log -1 --format=%s "$first"); conflicts in: $conflicts"
  if git ls-remote --exit-code origin "refs/heads/upstream-conflict/$short" >/dev/null; then
    echo "upstream-conflict/$short was already reported"
  else
    push "$first:refs/heads/upstream-conflict/$short"
    report "upstream sync stops at $short" \
      "Upstream commit $short ($(git log -1 --format=%s "$first")) conflicts with rabies in a way keeping the rabies side cannot settle: $conflicts. Merge it by hand: \`git fetch origin && git merge $short\`, then push master."
  fi
fi
