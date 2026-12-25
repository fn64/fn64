#!/usr/bin/env bash
# Emit Cargo messages for the gate, its standalone K10 field runtime, or the
# desktop shell library that natively compiled games link.
set -euo pipefail
unset CDPATH
cd "$(dirname "${BASH_SOURCE[0]}")/.."
# Resolve Cargo's paths after the shared slot wrapper has set up the build.
if [[ -z ${FN64_BUILD_SLOT_HELD:-} && ${FN64_BUILD_SLOT:-} != off ]]; then
  exec scripts/pipeline-slot.sh -- scripts/build-aot-gate.sh "$@"
fi
root=$(pwd -P)
manifest=Cargo.toml
targets=(-p fn64-discover --bin fn64-discover)
if [[ $# == 1 && ${1:-} == --k10 ]]; then
  manifest=tools/k10-probe/Cargo.toml
  targets=(--lib --bin fn64-k10-probe)
elif [[ $# == 2 && $1 == --k10 && $2 == --turn-check ]]; then
  manifest=tools/k10-probe/Cargo.toml
  targets=(--lib --bin fn64-k10-probe --features turn-check)
elif [[ $# == 1 && ${1:-} == --shell ]]; then
  manifest=crates/fn64-shell/play/Cargo.toml
  targets=(--lib)
elif [[ $# != 0 ]]; then
  echo 'usage: scripts/build-aot-gate.sh [--k10 [--turn-check]|--shell]' >&2
  exit 2
fi
if revision=$(git rev-parse --verify HEAD 2>/dev/null); then
  export FN64_BUILD_SHA="$revision"
  changes=$(git status --porcelain)
  if [[ -n $changes ]]; then export FN64_BUILD_DIRTY=true; else export FN64_BUILD_DIRTY=false; fi
fi

physical_directory() {
  mkdir -p "$1" && cd "$1" && pwd -P
}

target=${CARGO_TARGET_DIR:-${CARGO_BUILD_TARGET_DIR:-}}
if [[ -z $target ]]; then
  # Respect a target-dir configured by Cargo even if the slot sets no variable.
  target=$(scripts/cargo-slot.sh metadata --manifest-path "$manifest" --locked --no-deps --format-version=1 |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
fi
target=$(physical_directory "$target")
export CARGO_TARGET_DIR="$target"
build=$target
if [[ -n ${CARGO_BUILD_BUILD_DIR:-} ]]; then
  case "$CARGO_BUILD_BUILD_DIR" in
    *'{workspace-root}'*|*'{workspace-path-hash}'*|*'{cargo-cache-home}'*)
      echo 'build-aot-gate: set CARGO_BUILD_BUILD_DIR to a resolved path for stable remapping' >&2
      exit 2 ;;
  esac
  build=$(physical_directory "$CARGO_BUILD_BUILD_DIR")
  export CARGO_BUILD_BUILD_DIR="$build"
fi

# The shard cache hashes the linked runtime archive, including its source map.
# Keep the remap local to this build and preserve any caller-supplied flags.
if [[ ${CARGO_ENCODED_RUSTFLAGS+x} ]]; then
  flags=$CARGO_ENCODED_RUSTFLAGS
else
  flags=
  if [[ -n ${RUSTFLAGS:-} ]]; then
    read -r -a words <<< "${RUSTFLAGS//$'\n'/ }"
    flags=$(IFS=$'\x1f'; printf '%s' "${words[*]:-}")
  fi
fi
flags="${flags:+$flags$'\x1f'}--remap-path-prefix=$root=/fn64"
flags="$flags"$'\x1f'"--remap-path-prefix=$target=/fn64/target"
if [[ $build != "$target" ]]; then
  # OUT_DIR moves to the intermediate tree in a split Cargo layout.
  flags="$flags"$'\x1f'"--remap-path-prefix=$build=/fn64/target"
fi
if [[ $manifest == tools/k10-probe/Cargo.toml ]]; then
  # Use one K10 runtime for every field preset, including final cross-crate ThinLTO.
  flags="$flags"$'\x1f''-Cembed-bitcode=yes'
elif [[ $manifest == crates/fn64-shell/play/Cargo.toml ]]; then
  # The desktop shell links play-native with lto=off; skip bitcode bloat.
  flags="$flags"$'\x1f''-Cembed-bitcode=no'
else
  # Stage A links these rlibs with a separate non-LTO rustc driver. Cargo's
  # release ThinLTO otherwise leaves only LLVM bitcode for the system linker.
  export CARGO_PROFILE_RELEASE_LTO=off
fi
# Only this controlled non-PGO build can participate in field executable reuse.
export FN64_AOT_CACHE_REVISION=
if [[ ${FN64_BUILD_DIRTY:-} == false && $flags != *profile-generate* && $flags != *profile-use* ]]; then
  export FN64_AOT_CACHE_REVISION="${FN64_BUILD_SHA:-}"
fi
export CARGO_ENCODED_RUSTFLAGS="$flags"
exec scripts/cargo-slot.sh build --locked --release --manifest-path "$manifest" \
  "${targets[@]}" --message-format=json-render-diagnostics
