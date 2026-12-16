#!/usr/bin/env bash
# Usage: scripts/gate-fresh-preflight.sh WHEN
# Refuse to gate a branch that land.sh would refuse to land as stale (scripts/check-base-fresh.sh),
# so a gate is not spent on a base that must be synced and gated again. A standalone local-gate.sh
# runs it before it queues for a slot and again once it holds one, because a slot wait can outlast
# the freshness limit. A HEAD already on origin/main (main-watch's head, its bisect steps) is never
# refused and never fetches: there is nothing to land. Otherwise it fetches origin/main first,
# without touching FETCH_HEAD (a `local-gate.sh --base FETCH_HEAD` compares against it).
# It also refuses a branch that undoes recent main commits (land-train.py check-revert), which
# land.sh and the train would refuse.
set -euo pipefail
when="${1:?usage: gate-fresh-preflight.sh WHEN}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$(git rev-parse --show-toplevel)"
on_main() {
  git rev-parse -q --verify refs/remotes/origin/main >/dev/null \
    && git merge-base --is-ancestor HEAD refs/remotes/origin/main
}
on_main && exit 0
if ! git fetch -q --no-write-fetch-head origin +refs/heads/main:refs/remotes/origin/main 2>/dev/null; then
  echo "local-gate: warning: could not fetch origin/main; the freshness check used the last fetch" >&2
fi
on_main && exit 0
if ! "$here/check-base-fresh.sh"; then
  echo "local-gate: refused $when: land.sh would refuse this base. Run scripts/sync-main.sh, then scripts/land.sh (it gates and lands); --stale-ok gates this base on purpose." >&2
  exit 1
fi
if ! python3 "$here/land-train.py" check-revert --sha HEAD; then
  echo "local-gate: refused $when: land.sh would refuse this branch (above); --stale-ok gates it anyway." >&2
  exit 1
fi
