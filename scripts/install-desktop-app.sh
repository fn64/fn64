#!/usr/bin/env bash
# Build and install the desktop app together with the native engine it compiles
# games with, both from this clean checkout's HEAD.
#
#   scripts/install-desktop-app.sh [APP]   # APP defaults to ~/.local/bin/fn64
#
# The app looks for exactly its own revision under <data dir>/fn64/aot-engine
# (crates/fn64-shell/src/aot_manager.rs). FN64_DATA_DIR overrides the data dir's
# fn64 folder, for a --profile-dir run. Everything is tuned for this machine's
# CPU, so the results are not portable. Older engines are left in place; delete
# them by hand once no installed app uses them.
set -euo pipefail
unset CDPATH
cd "$(dirname "${BASH_SOURCE[0]}")/.."
[[ $# -le 1 ]] || { echo 'usage: scripts/install-desktop-app.sh [APP]' >&2; exit 2; }
app=${1:-$HOME/.local/bin/fn64}
if [[ -n $(git status --porcelain) ]]; then
  echo 'install-desktop-app: commit first; native games are bound to a clean revision' >&2
  exit 2
fi
revision=$(git rev-parse --verify HEAD)
case "$(uname -s)" in
  Darwin) data="$HOME/Library/Application Support/fn64" ;;
  *) data="${XDG_DATA_HOME:-$HOME/.local/share}/fn64" ;;
esac
data=${FN64_DATA_DIR:-$data}
export FN64_BUILD_SLOT=${FN64_BUILD_SLOT:-off}

mkdir -p "$data/aot-engine" "$(dirname "$app")"
engine=$(cd "$data/aot-engine" && pwd -P)/$revision
if [[ ! -f $engine/engine.json ]]; then
  # Built in place before relativizing shell.jsonl and emitting relocatable
  # engine.json v2; the manifest goes last, so an interrupted build is not an engine.
  mkdir -p "$engine"
  scripts/build-aot-gate.sh > "$engine/generator.jsonl"
  generator=$(python3 -c '
import json, sys
found = [m["executable"] for m in map(json.loads, open(sys.argv[1]))
         if m.get("reason") == "compiler-artifact" and m["target"]["name"] == "fn64-discover" and m["executable"]]
print(found[-1])' "$engine/generator.jsonl")
  install -m 755 "$generator" "$engine/fn64-discover"
  # The shards are compiled for this CPU, so the library they link is too.
  # Strip LLVM bitcode from fn64-shell-play rlibs while preserving caller flags.
  if [[ ${CARGO_ENCODED_RUSTFLAGS+x} ]]; then
    shell_flags="${CARGO_ENCODED_RUSTFLAGS:+$CARGO_ENCODED_RUSTFLAGS$'\x1f'}-Ctarget-cpu=native"$'\x1f'"-Cembed-bitcode=no"
    CARGO_ENCODED_RUSTFLAGS="$shell_flags" CARGO_TARGET_DIR="$engine/target" \
      scripts/build-aot-gate.sh --shell > "$engine/shell.jsonl"
  else
    RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-Ctarget-cpu=native -Cembed-bitcode=no" \
      CARGO_TARGET_DIR="$engine/target" \
      scripts/build-aot-gate.sh --shell > "$engine/shell.jsonl"
  fi
  sysroot=$(rustc --print sysroot)
  python3 - "$engine" "$PWD" "$revision" "$sysroot" <<'PY'
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("install_desktop_app", "scripts/install-desktop-app.py")
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
engine_dir = pathlib.Path(sys.argv[1])
repo_root = pathlib.Path(sys.argv[2])
revision = sys.argv[3]
sysroot = pathlib.Path(sys.argv[4])
mod.relativize_shell_jsonl(engine_dir / "shell.jsonl", engine_dir, repo_root)
rlib_dir = mod.detect_rlib_dir(engine_dir, engine_dir / "shell.jsonl")
mod.write_engine_manifest(
    engine_dir,
    revision,
    sysroot / "bin",
    toolchain_root=sysroot,
    rlib_dir=rlib_dir,
)
PY
fi

mkdir -p "$engine/scripts" "$engine/crates/fn64-ui/assets/fonts/LICENSES"
install -m 644 scripts/{fn64-pack.py,package-macos-game.py,macos-game-launcher.m,clean-ip-bundle-audit.py,rom-content-audit-search.py} "$engine/scripts/"
install -m 644 crates/fn64-ui/assets/fonts/LICENSES/OFL-*.txt "$engine/crates/fn64-ui/assets/fonts/LICENSES/"

target=${CARGO_TARGET_DIR:-$PWD/target}
RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-Ctarget-cpu=native" FN64_BUILD_SHA=$revision \
  FN64_AOT_CACHE_REVISION=$revision CARGO_TARGET_DIR="$target/desktop-app" \
  scripts/cargo-slot.sh build --locked --release -p fn64-shell --bin fn64
# Renamed into place: overwriting a running or signed executable breaks it.
install -m 755 "$target/desktop-app/release/fn64" "$app.new"
mv -f "$app.new" "$app"
echo "installed $app"
echo "engine    $engine"
