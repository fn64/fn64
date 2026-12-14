#!/usr/bin/env bash
# `cargo` under a Studio build slot: scripts/cargo-slot.sh nextest run -p fn64-foo
# Every fn64 lane uses this for every cargo/nextest call. See pipeline-slot.sh.
exec "$(dirname "${BASH_SOURCE[0]}")/pipeline-slot.sh" -- cargo "$@"
