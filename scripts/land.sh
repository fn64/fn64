#!/usr/bin/env bash
# Land the current branch on origin/main without a PR.
#   1. Full local gate on the branch (outside the lock, so lanes don't queue on it).
#   2. Under ship-lock: rebase onto origin/main; if main moved, rerun the --fast
#      gate on the rebased tree; fast-forward push HEAD to main.
# GitHub CI still runs on the push as a Linux signal (Windows is manual, docs/CI.md); nothing waits on it.
#
# Usage: scripts/land.sh [--holder NAME] [--skip-full-gate]
#   The landing runs in its own process group; pidfile <git-common-dir>/fn64-gate-runs/<holder>.pid.
#   --skip-full-gate  the full gate already passed on this exact tree (recorded below)
set -euo pipefail
root="$(git rev-parse --show-toplevel)"
cd "$root"

holder="${USER}-$(git rev-parse --abbrev-ref HEAD)"
skip_full=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --holder) holder="$2"; shift 2 ;;
    --skip-full-gate) skip_full=1; shift ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

# Own process group + pidfile for the whole landing (gate included); see pipeline-gate-run.py.
if [[ -z "${FN64_GATE_RUN:-}" ]]; then
  relaunch=(--holder "$holder")
  [[ $skip_full -eq 1 ]] && relaunch+=(--skip-full-gate)
  exec python3 "$root/scripts/pipeline-gate-run.py" --holder "$holder" -- "$root/scripts/land.sh" "${relaunch[@]}"
fi

ship_lock="${FN64_SHIP_LOCK:-/Volumes/External/Code/pm/scripts/ship-lock.mjs}"
receipts="$(git rev-parse --git-common-dir)/fn64-gate-receipts"
mkdir -p "$receipts"

[[ -z "$(git status --porcelain --untracked-files=no)" ]] || { echo "land: commit or discard tracked changes first" >&2; exit 1; }

tree="$(git rev-parse 'HEAD^{tree}')"
if [[ $skip_full -eq 1 && ! -f "$receipts/$tree" ]]; then
  echo "land: --skip-full-gate but no gate receipt for tree $tree" >&2; exit 1
fi
if [[ ! -f "$receipts/$tree" ]]; then
  scripts/local-gate.sh
  touch "$receipts/$tree"
fi

land_locked() {
  set -euo pipefail
  git fetch -q origin main
  git rebase -q origin/main
  local rebased
  rebased="$(git rev-parse 'HEAD^{tree}')"
  if [[ "$rebased" != "$tree" && ! -f "$receipts/$rebased" ]]; then
    scripts/local-gate.sh --fast
    touch "$receipts/$rebased"
  fi
  git push -q origin HEAD:main
  echo "landed $(git rev-parse --short HEAD) on main"
}
export -f land_locked
export receipts tree

lock_repo="$(cd "$(git rev-parse --git-common-dir)/.." && pwd)"
node "$ship_lock" exec --repo "$lock_repo" --holder "$holder" --wait-sec 1800 --ttl-sec 1800 -- bash -c land_locked
