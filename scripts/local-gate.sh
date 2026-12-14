#!/usr/bin/env bash
# Local landing gate: the same checks .github/workflows/ci.yml runs, on this host.
# fn64 lands on main from local branches (scripts/land.sh); GitHub CI is a
# post-push signal for Linux/Windows, not a merge blocker. Keep this list in
# step with ci.yml when either changes.
#
# Usage: scripts/local-gate.sh [--fast]
#   --fast  skip the full workspace nextest (clippy + docs + touched-crate tests only)
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

fast=0
[[ "${1:-}" == "--fast" ]] && fast=1

# One Studio build slot for the whole gate (see scripts/pipeline-slot.sh).
if [[ -z "${FN64_BUILD_SLOT_HELD:-}" && "${FN64_BUILD_SLOT:-}" != "off" ]]; then
  exec "$PWD/scripts/pipeline-slot.sh" -- "$PWD/scripts/local-gate.sh" "$@"
fi

export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}"
export NEXTEST_TEST_THREADS="${NEXTEST_TEST_THREADS:-6}"

step() { printf '\n== %s\n' "$*"; }
run() { step "$*"; "$@"; }

clippy=(-- -D warnings -A clippy::all)
run cargo clippy --workspace --all-targets "${clippy[@]}"
run cargo clippy -p fn64-render-wgpu --lib "${clippy[@]}"
run cargo clippy -p fn64-render-wgpu --lib --features rt64-port-characterization "${clippy[@]}"
run cargo clippy -p fn64-abi --all-targets --features recomp-rs "${clippy[@]}"
run cargo clippy -p fn64-abi --all-targets --features dynamic-mapped-runtime "${clippy[@]}"
run cargo clippy -p fn64-cpu-runtime --no-default-features --features production-aot "${clippy[@]}"
run cargo clippy -p fn64-boot-harness --no-default-features --all-targets --features recomp-rs "${clippy[@]}"
run cargo clippy -p fn64-release-harness --no-default-features --all-targets --features recomp-rs "${clippy[@]}"

run python3 scripts/lint-docs.py
run python3 scripts/test-lint-docs-anchors.py

if [[ $fast -eq 0 ]]; then
  run cargo nextest run --workspace
fi

# Desktop job (macOS leg of ci.yml desktop-platforms).
run cargo nextest run -p fn64-ui
run cargo nextest run -p fn64-ui --no-default-features
run cargo nextest run -p fn64-rom-intake
run cargo nextest run -p fn64-audio -E 'test(device_loss_recovery) | test(presentation_controls)'
run cargo nextest run -p fn64-shell -E 'not test(live_clock_anchor_brackets_instant_and_passes_its_rate_check)'

step "local gate PASS at $(git rev-parse --short HEAD)"
