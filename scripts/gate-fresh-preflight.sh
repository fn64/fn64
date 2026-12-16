#!/usr/bin/env bash
# Usage: scripts/gate-fresh-preflight.sh WHEN
# Refuse to gate a branch that land.sh would refuse to land as stale (scripts/check-base-fresh.sh),
# so a gate is not spent on a base that must be synced and gated again. local-gate.sh runs it
# before it queues for a slot and again once it holds one, because a slot wait can outlast the
# freshness limit. It fetches origin/main first. A HEAD already on origin/main (main-watch's head,
# its bisect steps) is never refused: there is nothing to land.
set -euo pipefail
when="${1:?usage: gate-fresh-preflight.sh WHEN}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$(git rev-parse --show-toplevel)"
if ! git fetch -q origin +refs/heads/main:refs/remotes/origin/main 2>/dev/null; then
  echo "local-gate: warning: could not fetch origin/main; the freshness check used the last fetch" >&2
fi
if git rev-parse -q --verify refs/remotes/origin/main >/dev/null \
  && git merge-base --is-ancestor HEAD refs/remotes/origin/main; then
  exit 0
fi
if ! "$here/check-base-fresh.sh"; then
  echo "local-gate: refused $when: land.sh would refuse this base. Run scripts/sync-main.sh, then scripts/land.sh (it gates and lands); --stale-ok gates this base on purpose." >&2
  exit 1
fi
