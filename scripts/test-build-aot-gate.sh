#!/usr/bin/env bash
# Exercise checkout, symlinked target and split OUT_DIR paths with ROM-free builds.
# Set FN64_BUILD_SLOT=off on hosts without the Studio pool.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
if [[ -z ${FN64_BUILD_SLOT_HELD:-} && ${FN64_BUILD_SLOT:-} != off ]]; then
  exec scripts/pipeline-slot.sh -- scripts/test-build-aot-gate.sh
fi
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
scratch=$(cd "$scratch" && pwd -P)

(
  source scripts/aot-env.sh
  export FN64_AOT_ROOT="$scratch/aot"
  unset CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR
  fn64_aot_env
  [[ $TMPDIR == "$FN64_AOT_ROOT/tmp" && $CARGO_TARGET_DIR == "$FN64_AOT_ROOT"/targets/* ]]
  export CARGO_BUILD_TARGET_DIR="$scratch/worktree target"
  fn64_aot_env
  [[ $CARGO_TARGET_DIR == "$CARGO_BUILD_TARGET_DIR" ]]
  export CARGO_TARGET_DIR="$scratch/explicit target"
  fn64_aot_env
  [[ $CARGO_TARGET_DIR == "$scratch/explicit target" ]]
)

for tree in a "longer checkout"; do
  root="$scratch/$tree"
  mkdir -p "$root"/{src,scripts,runtime/src}
  cp scripts/{build-aot-gate,cargo-slot,pipeline-slot,pipeline-build-root}.sh "$root/scripts/"
  cat > "$root/Cargo.toml" <<'TOML'
[package]
name = "fn64-discover"
version = "0.0.0"
edition = "2021"
[dependencies]
fn64-cpu-runtime = { path = "runtime" }
[profile.release]
lto = "thin"
codegen-units = 1
TOML
  cat > "$root/runtime/Cargo.toml" <<'TOML'
[package]
name = "fn64-cpu-runtime"
version = "0.0.0"
edition = "2021"
TOML
  echo 'fn main() { println!("{} {}", fn64_cpu_runtime::checkout(), fn64_cpu_runtime::source()); }' > "$root/src/main.rs"
  cat > "$root/runtime/build.rs" <<'RS'
fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("source.rs"), "pub fn source() -> &'static str { file!() }").unwrap();
}
RS
  echo "#[inline(never)] pub fn checkout() -> &'static str { file!() }" > "$root/runtime/src/location.rs"
  cat > "$root/runtime/src/lib.rs" <<'RS'
include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/location.rs"));
include!(concat!(env!("OUT_DIR"), "/source.rs"));
RS
  (
    cd "$root"
    unset CARGO_BUILD_BUILD_DIR CARGO_BUILD_TARGET_DIR
    export CARGO_TARGET_DIR="$scratch/output $tree"
    if [[ $tree != a ]]; then
      mkdir -p "$CARGO_TARGET_DIR"
      ln -s "$CARGO_TARGET_DIR" target
      export CARGO_TARGET_DIR="$root/target"
      export CARGO_BUILD_BUILD_DIR="$scratch/intermediate $tree"
    fi
    scripts/cargo-slot.sh generate-lockfile --offline
    scripts/build-aot-gate.sh > messages.jsonl
    python3 - <<'PY'
import hashlib, json
from pathlib import Path

messages = [json.loads(line) for line in Path("messages.jsonl").read_text().splitlines()]
assert messages[-1]["reason"] == "build-finished" and messages[-1]["success"]
archive, = (Path(f) for m in messages if m.get("target", {}).get("name") == "fn64_cpu_runtime"
            for f in m["filenames"] if f.endswith(".rlib"))
# Cargo can link its own binary with LTO even when the standalone gate
# driver cannot use the same release archive. Force a non-inlined call.
import subprocess
Path("generated_runner.rs").write_text(
    'fn main() { assert!(fn64_cpu_runtime::checkout().ends_with("location.rs")); }'
)
subprocess.run(["rustc", "--edition=2021", "-C", "opt-level=1", "-C", "debuginfo=0",
                "-C", "codegen-units=4", "--extern", f"fn64_cpu_runtime={archive}",
                "-L", f"dependency={archive.parent}", "generated_runner.rs", "-o", "generated_runner"],
               check=True)
subprocess.run(["./generated_runner"], check=True)
data = archive.read_bytes()
assert b"/fn64/target/" in data and b"/fn64/runtime/src/location.rs" in data
Path("digest").write_text(hashlib.sha256(data).hexdigest())
PY
  )
done
cmp "$scratch/a/digest" "$scratch/longer checkout/digest"
