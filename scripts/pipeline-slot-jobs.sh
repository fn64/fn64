#!/usr/bin/env bash
# Runs inside a held build slot (pipeline-slot.sh): pick CARGO_BUILD_JOBS from how many
# build slots are held and how busy the host is, then exec the command. One cargo already
# fills 6 cores through the jobserver, so three busy slots at 6 jobs saturate the 18-core
# Studio before nextest, links or the run pool add anything.
#   jobs 3  four slots held (the landing's reserved slot on top of three), or load5 above 32
#   jobs 4  three slots held, or load5 at or above 20
#   jobs 12 at most with one holder and load below half the logical cores
#   jobs 6  otherwise
# An explicit CARGO_BUILD_JOBS, or FN64_BUILD_JOBS_ADAPTIVE=off, is left alone. When this
# script chose the value it exports FN64_BUILD_JOBS_AUTO=1 and FN64_BUILD_JOBS_CLI, so a long
# command (scripts/local-gate.sh) can re-pick before each cargo step with `--pick`, because the
# slots held and the load change over a 15-minute gate.
#
# Usage: pipeline-slot-jobs.sh <slot-cli> -- <command...>
#        pipeline-slot-jobs.sh <slot-cli> --pick     print the value for right now
set -euo pipefail
slot_cli="$1"; shift

pick_jobs() {
  local held load5 cores jobs=6
  held="$(node "$slot_cli" status --pool build 2>/dev/null | sed -n 's/.*"active":\([0-9][0-9]*\).*/\1/p' | head -1 || true)"
  load5="$(sysctl -n vm.loadavg 2>/dev/null | awk '{print int($3)}' || true)"
  if [[ "$held" == 1 && "$load5" =~ ^[0-9]+$ ]]; then
    cores="$(sysctl -n hw.logicalcpu 2>/dev/null || true)"
    if [[ "$cores" =~ ^[0-9]+$ ]] && (( cores > 8 && load5 * 2 < cores )); then
      jobs=$((cores * 2 / 3))
      (( jobs <= 12 )) || jobs=12
    fi
  fi
  [[ -n "$held" && "$held" -ge 3 ]] && jobs=4
  [[ -n "$load5" && "$load5" -ge 20 ]] && jobs=4
  [[ ( -n "$held" && "$held" -ge 4 ) || ( -n "$load5" && "$load5" -gt 32 ) ]] && jobs=3
  echo "$jobs ${held:-?} ${load5:-?}"
}

if [[ "${1:-}" == --pick ]]; then
  read -r jobs _ <<< "$(pick_jobs)"
  echo "$jobs"
  exit 0
fi
[[ "${1:-}" == -- ]] && shift

if [[ -z "${CARGO_BUILD_JOBS:-}" && "${FN64_BUILD_JOBS_ADAPTIVE:-on}" != off ]]; then
  read -r jobs held load5 <<< "$(pick_jobs)"
  export CARGO_BUILD_JOBS="$jobs" FN64_BUILD_JOBS_AUTO=1 FN64_BUILD_JOBS_CLI="$slot_cli"
  echo "pipeline-slot: ${held} build slot(s) held, load5 ${load5}; CARGO_BUILD_JOBS=$jobs" >&2
fi
exec "$@"
