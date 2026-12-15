#!/usr/bin/env bash
# Rebase the current branch onto origin/main, so a measurement or a gate runs on the
# latest landing (docs/PIPELINE.md, "Stay on the latest landing").
#
# Usage: scripts/sync-main.sh
#   Needs a clean tracked tree and a branch (not a detached HEAD). A conflict aborts the
#   rebase, restores the branch exactly as it was and lists the conflicting files; the
#   tree is never left half-rebased. A rebase changes the tree, so a gate receipt for the
#   old tree no longer counts: sync before the gate, not between the gate and land.sh.
#   The last line is `fn64_sha=<origin/main sha>`, the value for a run record's fn64_sha.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

branch="$(git rev-parse --abbrev-ref HEAD)"
[[ "$branch" != HEAD ]] || { echo "sync-main: detached HEAD; switch to a branch first" >&2; exit 2; }
[[ -z "$(git status --porcelain --untracked-files=no)" ]] \
  || { echo "sync-main: tracked changes in this worktree; commit or discard them first" >&2; exit 1; }
if [[ -d "$(git rev-parse --git-path rebase-merge)" || -d "$(git rev-parse --git-path rebase-apply)" ]]; then
  echo "sync-main: a rebase is already in progress here" >&2; exit 1
fi

git fetch -q origin +refs/heads/main:refs/remotes/origin/main
main="$(git rev-parse refs/remotes/origin/main)"
if git merge-base --is-ancestor "$main" HEAD; then
  echo "sync-main: $branch already contains origin/main ($(git rev-parse --short "$main"))"
  echo "fn64_sha=$main"
  exit 0
fi
if [[ -n "$(git rev-list --merges "$main..HEAD")" ]]; then
  echo "sync-main: $branch has merge commits above origin/main; a rebase would drop their changes. Rebase by hand." >&2
  exit 3
fi

before="$(git rev-parse HEAD)"
ahead="$(git rev-list --count "$main..HEAD")"
if ! git rebase -q "$main" >/dev/null 2>&1; then
  conflicts="$(git diff --name-only --diff-filter=U || true)"
  git rebase --abort >/dev/null 2>&1 || true
  [[ "$(git rev-parse HEAD)" == "$before" ]] || { echo "sync-main: could not restore $branch to $before" >&2; exit 4; }
  echo "sync-main: $branch does not rebase onto origin/main ($(git rev-parse --short "$main")); rebase aborted, branch unchanged." >&2
  echo "conflicting files:" >&2
  sed 's/^/  /' <<<"${conflicts:-(none listed)}" >&2
  exit 1
fi
echo "sync-main: rebased $ahead commit(s) of $branch onto origin/main ($(git rev-parse --short "$main")); the tree changed, so gate it again"
echo "fn64_sha=$main"
