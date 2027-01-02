#!/usr/bin/env bash
# Land the current branch on origin/main without a PR.
#   1. Full local gate on the branch (outside the lock, so lanes don't queue on it).
#   2. Queue the gated commit for the merge train (scripts/land-train.py).
#   3. Under ship-lock: unless an earlier train already landed or ejected this commit, run
#      the train in its own worktree: stack every queued commit on origin/main, gate the
#      tip with --fast (skipped when its tree has a receipt), fast-forward main to it;
#      on a failure bisect, eject the breaking commit and land the rest.
# GitHub CI runs on main (and on a 3-hour schedule via scheduled-main.yml); before gating or
# enqueueing, land.sh refuses standing landings when the latest completed authoritative main CI
# workflow is red (--allow-red-ci / FN64_ALLOW_RED_CI=1 overrides strictly for CI-recovery commits).
#
# Usage: scripts/land.sh [--holder NAME] [--skip-full-gate] [--stale-ok] [--full] [--allow-revert "REASON"] [--allow-red-ci] [--allow-regression CARD REASON] [--allow-hd-picture-change CARD REASON] [--allow-simulation-picture-change CARD REASON]
#   The landing runs in its own process group; pidfile <git-common-dir>/fn64-gate-runs/<holder>.pid.
#   --full  gate every crate, not just the changed ones and their reverse dependencies
#   --skip-full-gate  the full gate already passed on this exact tree (a receipt exists)
#   --stale-ok  land a branch whose merge-base is more than FN64_LAND_MAX_BEHIND (10) commits or
#          FN64_LAND_MAX_AGE_S (7200 s) behind origin/main. Without it land.sh refuses: run
#          scripts/sync-main.sh and gate again (the rebase changes the tree, so sync before the gate).
#   --allow-revert "REASON"  this branch undoes recent main commits on purpose. Without it a branch
#          that brings back what a recent main commit removed is refused, here before the gate and again
#          by the train (land-train.py check-revert). With it, HEAD gets an `Allow-Revert: <commit> REASON`
#          trailer per commit undone (the tree, and so the gate receipt, is unchanged), and the receipt
#          records the reasons. A commit saying "This reverts commit X." needs no flag for X.
#   --allow-red-ci  (or FN64_ALLOW_RED_CI=1) allow landing while the latest completed authoritative
#          main CI workflow is red (strictly for CI-recovery commits; always logged loudly).
#   After a successful landing it appends {sha, main, time, holder, subject} to
#   ~/.local/state/pm/fn64-main-landings.jsonl and updates ~/.local/state/pm/fn64-main-head.
set -euo pipefail
export PM_SLOT_CLASS="${PM_SLOT_CLASS:-land}"
root="$(git rev-parse --show-toplevel)"
cd "$root"

branch="$(git rev-parse --abbrev-ref HEAD)"
# ship-lock refuses a second waiter with the same holder, so a detached HEAD adds its sha
# and this process's pid (two detached worktrees can sit at one commit).
[[ "$branch" == HEAD ]] && branch="HEAD-$(git rev-parse --short=12 HEAD)-$$"
holder="${USER}-$branch"
skip_full=0
stale_ok=0
whole=0
allow_red_ci=0
revert_reason=()
flagship_args=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --holder) holder="$2"; shift 2 ;;
    --skip-full-gate) skip_full=1; shift ;;
    --stale-ok) stale_ok=1; shift ;;
    --full) whole=1; shift ;;
    --allow-red-ci) allow_red_ci=1; shift ;;
    --allow-regression)
      [[ $# -ge 3 ]] || { echo "expected --allow-regression CARD REASON" >&2; exit 2; }
      flagship_args+=(--allow-regression "$2" "$3"); shift 3 ;;
    --allow-hd-picture-change)
      [[ $# -ge 3 ]] || { echo "expected --allow-hd-picture-change CARD REASON" >&2; exit 2; }
      flagship_args+=(--allow-hd-picture-change "$2" "$3"); shift 3 ;;
    --allow-simulation-picture-change)
      [[ $# -ge 3 ]] || { echo "expected --allow-simulation-picture-change CARD REASON" >&2; exit 2; }
      flagship_args+=(--allow-simulation-picture-change "$2" "$3"); shift 3 ;;
    --allow-revert) [[ $# -ge 2 && -n "$2" ]] || { echo "land: --allow-revert needs a reason" >&2; exit 2; }
      revert_reason=(--reason "$2"); shift 2 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

# Own process group + pidfile for the whole landing (gate included); see pipeline-gate-run.py.
if [[ -z "${FN64_GATE_RUN:-}" ]]; then
  relaunch=(--holder "$holder")
  [[ ${#flagship_args[@]} -gt 0 ]] && relaunch+=("${flagship_args[@]}")
  [[ $skip_full -eq 1 ]] && relaunch+=(--skip-full-gate)
  [[ $stale_ok -eq 1 ]] && relaunch+=(--stale-ok)
  [[ $whole -eq 1 ]] && relaunch+=(--full)
  [[ $allow_red_ci -eq 1 ]] && relaunch+=(--allow-red-ci)
  [[ ${#revert_reason[@]} -gt 0 ]] && relaunch+=(--allow-revert "${revert_reason[1]}")
  exec python3 "$root/scripts/pipeline-gate-run.py" --holder "$holder" -- "$root/scripts/land.sh" "${relaunch[@]}"
fi

ship_lock="${FN64_SHIP_LOCK:-${FN64_CODE_ROOT:-/Volumes/External/Code}/pm/scripts/ship-lock.mjs}"

# The post-land full gate (scripts/main-watch.py) may have reverted an earlier landing of
# this holder since its last run; say so before anything else.
python3 "$root/scripts/main-watch.py" reverts --holder "$holder" >&2 \
  || echo "land: could not read main-watch reverts (fn64-land-train/reverted.jsonl)" >&2

[[ -z "$(git status --porcelain --untracked-files=no)" ]] || { echo "land: commit or discard tracked changes first" >&2; exit 1; }

# A branch that sits on an old base lands on a main that has moved under it, and the train
# re-stacks and re-gates it for that. Refuse before spending a gate; the fix is to sync first.
if ! git fetch -q origin +refs/heads/main:refs/remotes/origin/main; then
  echo "land: warning: could not fetch origin/main; the stale-base check used the last fetch" >&2
fi
if [[ $stale_ok -eq 0 ]] && ! "$root/scripts/check-base-fresh.sh"; then
  echo "land: run scripts/sync-main.sh, then gate again (a rebase changes the tree, so an older gate no longer counts); --stale-ok overrides." >&2
  exit 1
fi

# A stale copy of a file (a squash onto a moved origin/main, a file copied from an older checkout)
# rebases cleanly and silently undoes what main landed since; refuse before spending a gate.
# With --allow-revert the check amends HEAD's message, so HEAD is read after it.
python3 "$root/scripts/land-train.py" check-revert --sha HEAD ${revert_reason[@]+"${revert_reason[@]}"} || exit 1
head="$(git rev-parse HEAD)"
# runtime gate
base="$(git rev-parse --verify 'refs/remotes/origin/main^{commit}')"
git show "$base:scripts/runtime_main.py" | python3 -I -S - "$base" "$head"
# runtime gate
# Refuse standing landings while the latest completed authoritative main CI workflow is red
# (before spending a local gate). CI-recovery commits override explicitly with --allow-red-ci
# or FN64_ALLOW_RED_CI=1.
ci_args=()
[[ $allow_red_ci -eq 1 ]] && ci_args+=(--allow-red-ci)
python3 "$root/scripts/land-train.py" check-ci ${ci_args[@]+"${ci_args[@]}"} || exit 1
tree="$(git rev-parse "$head^{tree}")"
# local-gate.sh records the (versioned) receipt itself, only for the tree it actually gated.
receipt_args=(--sha "$head")
[[ $whole -eq 1 ]] && receipt_args+=(--full)
have_receipt() { python3 "$root/scripts/land-train.py" has-receipt "${receipt_args[@]}"; }
if [[ $skip_full -eq 1 ]] && ! have_receipt; then
  echo "land: --skip-full-gate but no full-gate receipt for tree $tree" >&2; exit 1
fi
if ! have_receipt; then
  gate_args=()
  [[ ${#flagship_args[@]} -gt 0 ]] && gate_args+=("${flagship_args[@]}")
  [[ $whole -eq 1 ]] && gate_args+=(--full)
  [[ $stale_ok -eq 1 ]] && gate_args+=(--stale-ok)
  FN64_GATE_CLASS=land scripts/local-gate.sh ${gate_args[@]+"${gate_args[@]}"}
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
if [[ $rc -eq 0 ]]; then
  python3 "$root/scripts/pipeline-landed-signal.py" --key "$key" --holder "$holder" \
    || echo "land: landed, but the post-land signal was not written (see above)" >&2
fi
# The lane's branch is left as it is: main holds copies of its commits, and later
# trains never replay a commit that already landed (land-train.py, landed.jsonl).
exit "$rc"
