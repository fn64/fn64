#!/usr/bin/env bash
# Exit 1 when HEAD's merge-base with origin/main is more than FN64_LAND_MAX_BEHIND (10) commits
# or FN64_LAND_MAX_AGE_S (7200) seconds behind it. Uses the last fetched origin/main; land.sh
# fetches first. Used by land.sh so a branch cannot sit on a stale base (docs/PIPELINE.md,
# "Stay on the latest landing").
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
git rev-parse -q --verify refs/remotes/origin/main >/dev/null || exit 0
merge_base="$(git merge-base HEAD refs/remotes/origin/main || true)"
[[ -n "$merge_base" ]] || exit 0
behind="$(git rev-list --count "$merge_base..refs/remotes/origin/main")"
age_s=$(( $(git log -1 --format=%ct refs/remotes/origin/main) - $(git log -1 --format=%ct "$merge_base") ))
if (( behind > ${FN64_LAND_MAX_BEHIND:-10} || age_s > ${FN64_LAND_MAX_AGE_S:-7200} )); then
  echo "this branch is based on $(git rev-parse --short "$merge_base"), $behind commits and $((age_s / 60)) min behind origin/main" >&2
  exit 1
fi
