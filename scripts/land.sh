#!/usr/bin/env bash
# Land the current branch on origin/main without a PR.
#   1. Full local gate on the branch (outside the lock, so lanes don't queue on it).
#   2. Queue the gated commit for the merge train (scripts/land-train.py).
#   3. Under ship-lock: unless an earlier train already landed or ejected this commit, run
#      the train in its own worktree: stack every queued commit on origin/main, gate the
#      tip with --fast (skipped when its tree has a receipt), fast-forward main to it;
#      on a failure bisect, eject the breaking commit and land the rest.
# GitHub CI still runs on the push as a Linux signal (Windows is paused, docs/CI.md); nothing waits on it.
#
# Usage: scripts/land.sh [--holder NAME] [--skip-full-gate]
#   The landing runs in its own process group; pidfile <git-common-dir>/fn64-gate-runs/<holder>.pid.
#   --skip-full-gate  the full gate already passed on this exact tree (a receipt exists)
set -euo pipefail
root="$(git rev-parse --show-toplevel)"
cd "$root"

branch="$(git rev-parse --abbrev-ref HEAD)"
# ship-lock refuses a second waiter with the same holder, so a detached HEAD adds its sha
# and this process's pid (two detached worktrees can sit at one commit).
[[ "$branch" == HEAD ]] && branch="HEAD-$(git rev-parse --short=12 HEAD)-$$"
holder="${USER}-$branch"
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

[[ -z "$(git status --porcelain --untracked-files=no)" ]] || { echo "land: commit or discard tracked changes first" >&2; exit 1; }

head="$(git rev-parse HEAD)"
tree="$(git rev-parse "$head^{tree}")"
# local-gate.sh records the (versioned) receipt itself, only for the tree it actually gated.
have_receipt() { python3 "$root/scripts/land-train.py" has-receipt --sha "$head"; }
if [[ $skip_full -eq 1 ]] && ! have_receipt; then
  echo "land: --skip-full-gate but no full-gate receipt for tree $tree" >&2; exit 1
fi
if ! have_receipt; then
  scripts/local-gate.sh
  have_receipt || { echo "land: the gate passed but not on tree $tree (did HEAD move?); land again" >&2; exit 1; }
fi

key="$(python3 "$root/scripts/land-train.py" enqueue --holder "$holder" --sha "$head" --pid $$)"
trap 'python3 "$root/scripts/land-train.py" withdraw --key "$key"' EXIT

lock_repo="$(cd "$(git rev-parse --git-common-dir)/.." && pwd)"
# The train records each commit's result (landed or ejected, with the reason); `status`
# reports this one's whoever ran the train, and still finds it after a failed lock wait.
lock_rc=0
# lock-run waits for ship-lock, then runs the train with origin/main's land-train.py
# (run-main), never this checkout's: the train judges every lane's queued entry. It stops
# waiting once another holder's train resolves this commit, and gives up only when trains
# stop making progress, not after a fixed time.
python3 "$root/scripts/land-train.py" lock-run --key "$key" --ship-lock "$ship_lock" \
  --repo "$lock_repo" --holder "$holder" || lock_rc=$?
# After the lock, `finish` reports this commit's result. If another holder's train has it
# (this land.sh lost its lock wait, say) it waits for that train; with no result and no
# claim it withdraws the entry first (reports err towards failure: see land-train.py).
rc=0
python3 "$root/scripts/land-train.py" finish --key "$key" --lock-rc "$lock_rc" || rc=$?
# The lane's branch is left as it is: main holds copies of its commits, and later
# trains never replay a commit that already landed (land-train.py, landed.jsonl).
exit "$rc"
