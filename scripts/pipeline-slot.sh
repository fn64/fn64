#!/usr/bin/env bash
# Run a command while holding one shared `build` slot (host-wide pool,
# capacity 3 across every project). CARGO_BUILD_JOBS is per invocation, so without
# a shared cap 7+ concurrent builds oversubscribe the 18 cores; a slot is the cap.
# Once it holds the slot the build gets CARGO_BUILD_JOBS=6, fewer as more slots are held or the
# host is busier (scripts/pipeline-slot-jobs.sh); an explicit value wins.
# `--pool run` takes a `run` slot instead: heavy non-cargo work (probes, sweeps,
# captures), one process per slot; the pool admits a holder only under a load cap.
#
# Usage: scripts/pipeline-slot.sh [--pool build|run] [--holder NAME] [--wait-sec N] [--class land|candidate|diag|ci] -- <command...>
#        scripts/pipeline-slot.sh <command...>
#
# Waiting class: --class, else $PM_SLOT_CLASS, else `land` under PM_SHIP_LOCK_HELD=1,
# else `diag` (priority order: land > candidate > diag > ci).
#
# Re-entrant per pool: FN64_BUILD_SLOT_HELD (FN64_RUN_SLOT_HELD) marks a process
# tree that already owns a slot of that pool, so nested calls
# (land.sh -> local-gate.sh -> cargo-slot.sh) run straight through.
# Lock order (pm/scripts/lib/slot-lock.mjs): take ship-lock before a slot, never
# wait for ship-lock while holding one.
# FN64_BUILD_SLOT=off opts out (hosts without the Studio pm tooling).
# Target dirs live under $FN64_BUILD_ROOT (pipeline-build-root.sh).
set -euo pipefail

holder="fn64-${FN64_LANE:-$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo unknown)}"
wait_sec=3600
pool=build
slot_class=""
value() {
  [[ $# -ge 2 && -n "$2" ]] || { echo "pipeline-slot: $1 needs a value" >&2; exit 2; }
}
while [[ $# -gt 0 ]]; do
  case "$1" in
    --pool) value "$@"; pool="$2"; shift 2 ;;
    --holder) value "$@"; holder="$2"; shift 2 ;;
    --wait-sec) value "$@"; wait_sec="$2"; shift 2 ;;
    --class) value "$@"; slot_class="$2"; shift 2 ;;
    --) shift; break ;;
    *) break ;;
  esac
done
if [[ -z "$slot_class" ]]; then
  if [[ -n "${PM_SLOT_CLASS:-}" ]]; then
    slot_class="$PM_SLOT_CLASS"
  elif [[ "${PM_SHIP_LOCK_HELD:-}" == "1" ]]; then
    slot_class="land"
  else
    slot_class="diag"
  fi
fi
[[ $# -gt 0 ]] || { echo "pipeline-slot: no command given" >&2; exit 2; }
case "$pool" in
  build)
    held_var=FN64_BUILD_SLOT_HELD
    # shellcheck source=pipeline-build-root.sh
    source "$(dirname "${BASH_SOURCE[0]}")/pipeline-build-root.sh"
    fn64_build_root_setup
    ;;
  run) held_var=FN64_RUN_SLOT_HELD ;;
  *) echo "pipeline-slot: unknown pool '$pool' (build, run)" >&2; exit 2 ;;
esac

if [[ -n "${!held_var:-}" || "${FN64_BUILD_SLOT:-}" == "off" ]]; then
  [[ "$pool" == build ]] && export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-6}"
  exec "$@"
fi

slot_cli=""
for c in "${FN64_BUILD_SLOT_CLI:-}" "$HOME/.config/pm/bin/build-slot.mjs" "${FN64_CODE_ROOT:-/Volumes/External/Code}/pm/scripts/build-slot.mjs"; do
  [[ -n "$c" && -f "$c" ]] && { slot_cli="$c"; break; }
done
[[ -n "$slot_cli" ]] || { echo "pipeline-slot: build-slot.mjs not found; set FN64_BUILD_SLOT_CLI or FN64_BUILD_SLOT=off" >&2; exit 1; }

echo "pipeline-slot: waiting for $pool slot (holder $holder, class $slot_class)" >&2
wrapped=("$@")
[[ "$pool" == build ]] && wrapped=("$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/pipeline-slot-jobs.sh" "$slot_cli" -- "$@")
exec node "$slot_cli" exec --pool "$pool" --holder "$holder" --wait-sec "$wait_sec" --class "$slot_class" -- \
  env "$held_var=1" "${wrapped[@]}"
