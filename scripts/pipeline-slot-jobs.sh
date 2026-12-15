#!/usr/bin/env bash
# Runs inside a held build slot (pipeline-slot.sh): pick CARGO_BUILD_JOBS from how many
# build slots are held right now, then exec the command. One cargo already fills 6 cores
# through the jobserver, so three busy slots at 6 jobs saturate the 18-core Studio before
# nextest, links or the run pool add anything; with all three held each build gets 4
# (sum near 14). The value is fixed for the build's life. An explicit CARGO_BUILD_JOBS,
# or FN64_BUILD_JOBS_ADAPTIVE=off, is left alone.
#
# Usage: pipeline-slot-jobs.sh <slot-cli> -- <command...>
set -euo pipefail
slot_cli="$1"; shift
[[ "${1:-}" == -- ]] && shift

if [[ -z "${CARGO_BUILD_JOBS:-}" && "${FN64_BUILD_JOBS_ADAPTIVE:-on}" != off ]]; then
  held="$(node "$slot_cli" status --pool build 2>/dev/null | sed -n 's/.*"active":\([0-9][0-9]*\).*/\1/p' | head -1 || true)"
  jobs=6
  [[ -n "$held" && "$held" -ge 3 ]] && jobs=4
  export CARGO_BUILD_JOBS="$jobs"
  echo "pipeline-slot: ${held:-?} build slot(s) held; CARGO_BUILD_JOBS=$jobs" >&2
fi
exec "$@"
