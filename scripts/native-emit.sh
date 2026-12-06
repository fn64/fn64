#!/usr/bin/env bash
# Print a verified whole-ROM Rust crate directory. Defaults to the OOTU inputs
# in FN64_GAME_DIR; FN64_CONFIG, FN64_ROM and FN64_EMIT_CACHE override them.
# --force checks one fresh emit against an existing good generation.
# --audit compares two independent fresh emits and any retained good generation.
set -euo pipefail
cd "$(dirname "$0")/.."
FN64_ROOT="$(pwd -P)"
guard="$FN64_ROOT/scripts/memory-guard.zsh"
export FN64_GUARD_MAX_RSS_MIB="${FN64_GUARD_MAX_RSS_MIB:-2048}"
export FN64_GUARD_MIN_FREE_PERCENT="${FN64_GUARD_MIN_FREE_PERCENT:-40}"
export CARGO_BUILD_JOBS=1

mode=run
case "${1:-}" in
  "") ;;
  --force) mode=force ;;
  --audit) mode=audit ;;
  --dry-run) mode=dry-run ;;
  --selftest) mode=selftest ;;
  *) echo "usage: scripts/native-emit.sh [--force|--audit|--dry-run|--selftest]" >&2; exit 2 ;;
esac
if [ "$#" -gt 1 ]; then
  echo "usage: scripts/native-emit.sh [--force|--audit|--dry-run|--selftest]" >&2
  exit 2
fi
if [ "$mode" = selftest ]; then
  [ -x "$guard" ] || { echo "native-emit self-test: memory guard is unavailable" >&2; exit 1; }
  python3 "$FN64_ROOT/scripts/test-native-emit.py" >&2
  echo "native-emit self-test: PASS"
  exit 0
fi
if [ "$mode" = dry-run ]; then
  printf '{"schema":"fn64.native-emit-plan.v1","status":"dry-run","cargo_jobs":1,"max_rss_mib":%s,"min_free_percent":%s,"guarded_phases":["driver_build","rom_emit"]}\n' \
    "$FN64_GUARD_MAX_RSS_MIB" "$FN64_GUARD_MIN_FREE_PERCENT"
  exit 0
fi
# FN64_GAME_DIR: the workspace holding YOUR ROM-derived material. No default --
# a path baked in here works for one machine and fails confusingly elsewhere.
# An unset var just means "use the default", so a silent rename would let a
# stale OOT_CONFIG=... point at one config while we emit from another.
for legacy in OOT_CONFIG OOT_ROM OOT_OUT; do
  if [ -n "${!legacy:-}" ]; then
    echo "native-emit: $legacy was renamed to FN64_${legacy#OOT_}; unset $legacy and set FN64_${legacy#OOT_} instead" >&2
    exit 2
  fi
done

FN64_CONFIG="${FN64_CONFIG:-${FN64_GAME_DIR:?set FN64_GAME_DIR (your ROM-derived workspace), or set FN64_CONFIG and FN64_ROM directly}/games/OOTU/oot.toml}"
FN64_ROM="${FN64_ROM:-${FN64_GAME_DIR:?set FN64_GAME_DIR, or set FN64_ROM directly}/games/OOTU/oot-ntsc-1.0.z64}"
CACHE_ROOT="${FN64_EMIT_CACHE:-/tmp/fn64-emit-cache}"

[ -f "$FN64_CONFIG" ] || { echo "no config: $FN64_CONFIG" >&2; exit 2; }
[ -f "$FN64_ROM" ]    || { echo "no ROM: $FN64_ROM" >&2; exit 2; }

# Cargo selects the artifact through workspace, target and host configuration.
# Read the artifact stream while the guarded build runs and pin its executable.
DRIVER=recompile_rom
exec python3 - "$mode" "$CACHE_ROOT" "$guard" "$DRIVER" --config "$FN64_CONFIG" --rom "$FN64_ROM" -- \
  "$guard" cargo build -j1 --release -q -p fn64-cpu-runtime-codegen --bin recompile_rom \
  --message-format=json-render-diagnostics <<'PY'
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import tomllib
import uuid

mode, cache, guard, driver_name, _, config_arg, _, rom_arg, _, *build = sys.argv[1:]
manifest = Path.cwd() / "crates/fn64-cpu-runtime-codegen/Cargo.toml"
config = Path(config_arg)


def sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def cargo_driver():
    selected = None
    with subprocess.Popen(build, stdout=subprocess.PIPE, text=True) as cargo:
        for line in cargo.stdout:
            try:
                message = json.loads(line)
            except ValueError:
                print(line, end="", file=sys.stderr)
                continue
            if message.get("reason") == "compiler-message":
                diagnostic = message["message"].get("rendered")
                if diagnostic:
                    print(diagnostic, end="", file=sys.stderr)
            if (message.get("reason") != "compiler-artifact"
                    or message["target"]["name"] != driver_name
                    or message["target"]["kind"] != ["bin"]
                    or Path(message["manifest_path"]).resolve() != manifest.resolve()):
                continue
            source = Path(message["executable"])
            if selected is not None or not source.is_absolute() or not os.access(source, os.X_OK):
                raise ValueError("ambiguous or unusable Cargo driver artifact")
            # Capture on receipt. Shared Cargo target directories can replace
            # the executable again before a cache miss reaches the emitter.
            with source.open("rb") as original:
                if not stat.S_ISREG(os.fstat(original.fileno()).st_mode):
                    raise ValueError("Cargo driver artifact must be a regular file")
                selected = source, original.read()
        if cargo.wait():
            raise subprocess.CalledProcessError(cargo.returncode, build)
    if selected is None:
        raise ValueError("Cargo reported no workspace recompile_rom binary artifact")
    return selected


def capture_inputs(driver):
    config_bytes = config.read_bytes()
    symbols = config.parent / tomllib.loads(config_bytes.decode())["input"]["symbols_file_path"]
    files = {"config.toml": config_bytes, "rom.bin": Path(rom_arg).read_bytes(),
             "symbols.toml": symbols.read_bytes()}
    explicit = os.environ.get("RECOMP_RS_PROFILE")
    profile = Path(explicit) if explicit is not None else config.with_name("profile.toml")
    if explicit is not None or profile.is_file():
        files["profile.toml"] = profile.read_bytes()
    digests = {name: hashlib.sha256(data).hexdigest() for name, data in files.items()}
    # The report includes the original ROM argument, including its spelling.
    identity = ["fn64.native-emit.v4", rom_arg, hashlib.sha256(driver).hexdigest(), digests]
    return hashlib.sha256(json.dumps(identity, sort_keys=True).encode()).hexdigest(), files


def generated_files(root, *, published=False):
    if root.is_symlink() or not root.is_dir():
        raise ValueError("missing generated directory")
    for name in ("Cargo.toml", "gap-report.md", "src/lib.rs"):
        file = root / name
        if file.is_symlink() or not file.is_file() or file.stat().st_size == 0:
            raise ValueError(f"incomplete generated file {name}")
    if (root / "src").is_symlink():
        raise ValueError("symlinked generated source directory")
    lib = (root / "src/lib.rs").read_bytes()
    modules = re.findall(rb"^mod (part_[0-9]+);$", lib, re.MULTILINE)
    if not modules or len(set(modules)) != len(modules):
        raise ValueError("missing or duplicate generated shard declarations")
    expected_src = {"lib.rs", *(f"{name.decode()}.rs" for name in modules)}
    # Standalone Cargo consumers can write Cargo.lock and target/ alongside
    # the generated crate. Neither is an emitter output.
    root_names = {p.name for p in root.iterdir()}
    if published:
        root_names -= {"Cargo.lock", "target"}
    src_names = {p.name for p in (root / "src").iterdir()}
    if root_names != {"Cargo.toml", "gap-report.md", "src"} or src_names != expected_src:
        raise ValueError("generated shard/file inventory mismatch")
    expected = {"Cargo.toml", "gap-report.md", *(f"src/{name}" for name in expected_src)}
    result = {}
    for name in sorted(expected):
        path = root / name
        info = path.lstat()
        if not stat.S_ISREG(info.st_mode) or info.st_size == 0:
            raise ValueError(f"incomplete generated file {name}")
        result[name] = sha(path)
    return result


def run():
    source, driver = cargo_driver()
    key, inputs = capture_inputs(driver)
    slot = Path(cache).absolute() / key
    slot.mkdir(parents=True, exist_ok=True)
    with (slot / "lock").open("ab") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        current = slot / "current.json"
        previous = None
        if current.exists():
            try:
                receipt = json.loads(current.read_bytes())
                generation = receipt["generation"]
                if not re.fullmatch(r"emit-[0-9a-f]{32}", generation):
                    raise ValueError("invalid generation name")
                old = slot / generation
                files = generated_files(old, published=True)
                if receipt.get("key") != key or files != receipt["files"]:
                    raise ValueError("generated file checksum mismatch")
                previous = old, files
            except (OSError, KeyError, TypeError, ValueError) as error:
                print(f"native-emit: ignoring invalid cache entry: {error}", file=sys.stderr)
        if previous and mode == "run":
            print(f"recomp-rs-emit: cache HIT {key}", file=sys.stderr)
            print(previous[0])
            return

        # The cache may be mounted noexec. Only the pinned driver needs the
        # executable filesystem selected by Cargo.
        with tempfile.TemporaryDirectory(prefix=".stage-", dir=slot) as work, \
             tempfile.TemporaryDirectory(prefix=".fn64-driver-", dir=source.parent) as binary_dir:
            executable = Path(binary_dir) / driver_name
            executable.write_bytes(driver)
            executable.chmod(0o500)
            snapshot = Path(work) / "inputs"
            snapshot.mkdir()
            for name, data in inputs.items():
                path = snapshot / name
                path.write_bytes(data)
                path.chmod(0o400)

            def emit(name):
                directory = Path(work) / name
                directory.mkdir()
                subprocess.run([guard, executable, "--config", config_arg, "--rom", rom_arg,
                                "--input-snapshot", snapshot, "--out", directory],
                               check=True, stdout=sys.stderr)
                return directory, generated_files(directory)

            fresh, files = emit("first")
            if mode == "audit" and emit("second")[1] != files:
                raise ValueError("independent fresh emits differ")
            if previous:
                if previous[1] != files:
                    raise ValueError("fresh emit differs from the verified cache")
                chosen = previous[0]
            else:
                chosen = slot / f"emit-{uuid.uuid4().hex}"
                receipt = Path(work) / "receipt.json"
                receipt.write_text(json.dumps({"key": key, "generation": chosen.name, "files": files}))
                # Readers get an immutable generation. Publishing the pointer last
                # keeps an interrupted force/repair from replacing a usable crate.
                fresh.rename(chosen)
                os.replace(receipt, current)
            print(f"native-emit: {'determinism audit passed' if mode == 'audit' else 'verified emit'} {key}", file=sys.stderr)
            print(chosen)


try:
    run()
except subprocess.CalledProcessError as error:
    print(f"native-emit: guarded command failed (exit {error.returncode})", file=sys.stderr)
    sys.exit(3)
except (OSError, KeyError, TypeError, ValueError) as error:
    sys.exit(f"native-emit: {error}")
PY
