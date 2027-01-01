#!/usr/bin/env bash
# `cargo` under a Studio build slot: scripts/cargo-slot.sh nextest run -p fn64-foo
# Every fn64 lane uses this for every cargo/nextest call. See pipeline-slot.sh.
#
# Shared local sccache auto-wiring (fail-open & hermetic):
# - Set FN64_SCCACHE=off (or 0/false/no) to bypass sccache completely (exports
#   RUSTC_WRAPPER="" so even a global ~/.cargo/config.toml rustc-wrapper is cleared).
# - Preserves any caller-supplied RUSTC_WRAPPER or CARGO_BUILD_RUSTC_WRAPPER (including "").
# - Skips auto-enabling for `xwin` and Windows cross-compile targets (`--target` or
#   CARGO_BUILD_TARGET containing `windows`) so xwin / clang-cl cross-compilation stays safe.
# - Otherwise, when `sccache` is on PATH, exports RUSTC_WRAPPER, SCCACHE_DIR (defaulting
#   to $FN64_BUILD_ROOT/sccache when present, else /Volumes/External/sccache when
#   /Volumes/External exists, else ${XDG_CACHE_HOME:-$HOME/.cache}/fn64-sccache), and
#   SCCACHE_CACHE_SIZE (default 40G). Fails open silently when `sccache` is absent.
set -euo pipefail

if [[ -z "${PM_SLOT_CLASS:-}" ]]; then
  if [[ "${PM_SHIP_LOCK_HELD:-}" == "1" ]]; then
    export PM_SLOT_CLASS=land
  else
    export PM_SLOT_CLASS=diag
  fi
fi

fn64_is_cross_or_xwin() {
  local arg prev=""
  [[ "${1:-}" == "xwin" ]] && return 0
  [[ "${CARGO_BUILD_TARGET:-}" == *windows* ]] && return 0
  for arg in ${1+"$@"}; do
    case "$arg" in
      *windows-msvc*|*windows-gnu*) return 0 ;;
    esac
    if [[ "$prev" == "--target" && "$arg" == *windows* ]]; then
      return 0
    fi
    prev="$arg"
  done
  return 1
}

case "${FN64_SCCACHE:-auto}" in
  off|OFF|0|false|FALSE|no|NO)
    export RUSTC_WRAPPER=""
    ;;
  *)
    if [[ -z "${RUSTC_WRAPPER+x}" && -z "${CARGO_BUILD_RUSTC_WRAPPER+x}" ]] && ! fn64_is_cross_or_xwin ${1+"$@"}; then
      sccache_bin="$(command -v sccache 2>/dev/null || true)"
      if [[ -n "$sccache_bin" && -x "$sccache_bin" ]]; then
        export RUSTC_WRAPPER="$sccache_bin"
        if [[ -z "${SCCACHE_DIR:-}" ]]; then
          build_root="${FN64_BUILD_ROOT:-/Volumes/External/fn64-builds}"
          if [[ -d "$build_root/sccache" ]]; then
            export SCCACHE_DIR="$build_root/sccache"
          elif [[ -d /Volumes/External ]]; then
            export SCCACHE_DIR="/Volumes/External/sccache"
          else
            export SCCACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/fn64-sccache"
          fi
        fi
        export SCCACHE_CACHE_SIZE="${SCCACHE_CACHE_SIZE:-40G}"
      fi
    fi
    ;;
esac

exec "$(dirname "${BASH_SOURCE[0]}")/pipeline-slot.sh" -- cargo ${1+"$@"}
