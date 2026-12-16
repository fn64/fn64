#!/usr/bin/env bash
# `cargo` under a Studio build slot: scripts/cargo-slot.sh nextest run -p fn64-foo
# Every fn64 lane uses this for every cargo/nextest call. See pipeline-slot.sh.
if [[ -z "${PM_SLOT_CLASS:-}" ]]; then
  if [[ "${PM_SHIP_LOCK_HELD:-}" == "1" ]]; then
    export PM_SLOT_CLASS=land
  else
    export PM_SLOT_CLASS=diag
  fi
fi
exec "$(dirname "${BASH_SOURCE[0]}")/pipeline-slot.sh" -- cargo "$@"
