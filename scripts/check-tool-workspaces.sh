#!/usr/bin/env bash
# `cargo check --locked` every standalone tool workspace (tools/*/Cargo.toml) and
# the desktop shell library natively compiled games link.
# They are not members of the main workspace, so nothing else compiles them. Used by
# ci.yml's clippy job and therefore by local-gate.sh. A new tool is covered by the glob.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
for m in tools/*/Cargo.toml crates/fn64-shell/play/Cargo.toml; do
  [[ -f "$m" ]] || continue
  printf '== cargo check --locked --manifest-path %s\n' "$m"
  cargo check --locked --manifest-path "$m"
done
