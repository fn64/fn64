#!/usr/bin/env bash
# Run a command while holding one Studio `build` slot (FactoryOS build-slot pool,
# capacity 3 across every project). CARGO_BUILD_JOBS is per invocation, so without
# a shared cap 7+ concurrent builds oversubscribe the 18 cores; a slot is the cap.
#
# Usage: scripts/pipeline-slot.sh [--holder NAME] [--wait-sec N] -- <command...>
#        scripts/pipeline-slot.sh <command...>
#
# Re-entrant: FN64_BUILD_SLOT_HELD marks a process tree that already owns a slot,
# so nested calls (land.sh -> local-gate.sh -> cargo-slot.sh) run straight through.
# Lock order (pm/scripts/lib/slot-lock.mjs): take ship-lock before a slot, never
# wait for ship-lock while holding one.
# FN64_BUILD_SLOT=off opts out (hosts without the Studio pm tooling).
# Target dirs live under $FN64_BUILD_ROOT (pipeline-build-root.sh).
set -euo pipefail

holder="fn64-${FN64_LANE:-$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo unknown)}"
wait_sec=3600
while [[ $# -gt 0 ]]; do
  case "$1" in
    --holder) holder="$2"; shift 2 ;;
    --wait-sec) wait_sec="$2"; shift 2 ;;
    --) shift; break ;;
    *) break ;;
  esac
done
[[ $# -gt 0 ]] || { echo "pipeline-slot: no command given" >&2; exit 2; }

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-6}"
# shellcheck source=pipeline-build-root.sh
source "$(dirname "${BASH_SOURCE[0]}")/pipeline-build-root.sh"
fn64_build_root_setup

if [[ -n "${FN64_BUILD_SLOT_HELD:-}" || "${FN64_BUILD_SLOT:-}" == "off" ]]; then
  exec "$@"
fi

slot_cli=""
for c in "${FN64_BUILD_SLOT_CLI:-}" "$HOME/.config/pm/bin/build-slot.mjs" /Volumes/External/Code/pm/scripts/build-slot.mjs; do
  [[ -n "$c" && -f "$c" ]] && { slot_cli="$c"; break; }
done
[[ -n "$slot_cli" ]] || { echo "pipeline-slot: build-slot.mjs not found; set FN64_BUILD_SLOT_CLI or FN64_BUILD_SLOT=off" >&2; exit 1; }

echo "pipeline-slot: waiting for build slot (holder $holder)" >&2
exec node "$slot_cli" exec --pool build --holder "$holder" --wait-sec "$wait_sec" -- \
  env FN64_BUILD_SLOT_HELD=1 "$@"
