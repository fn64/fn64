"""Private AOT mode of probe-at-main.sh. Rust owns admission, profiles and the driver cache."""
from __future__ import annotations

import fcntl
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

SLOT = Path(__file__).resolve().with_name("pipeline-slot.sh")
KEEP_TOOLS = 3  # baseline, candidate and one previous export


def digest(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def tool_key(sha: str) -> str:
    # Cargo release settings affect the generator and the runtime independently of the field preset.
    flags = {k: v for k, v in os.environ.items() if k.startswith(("CARGO_PROFILE_", "CARGO_TARGET_"))
             or k in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTUP_TOOLCHAIN", "RUSTC",
                      "CARGO_BUILD_TARGET", "RUSTC_WRAPPER", "SDKROOT", "MACOSX_DEPLOYMENT_TARGET")}
    flags.pop("CARGO_TARGET_DIR", None)  # fn64_aot_env selects a different target in every checkout
    return hashlib.sha256(json.dumps([sha, flags], sort_keys=True).encode()).hexdigest()


def tool_stamp(bundle: Path, sha: str) -> dict:
    src = bundle / "src"
    return dict(revision=sha, generator=digest(bundle / "discover"), records=digest(bundle / "k10.jsonl"),
                rustc=subprocess.check_output(["rustc", "-vV"], cwd=src, text=True),
                cargo=subprocess.check_output(["cargo", "-V"], cwd=src, text=True))


def ready(bundle: Path, sha: str) -> bool:
    try:
        return json.loads((bundle / "ready.json").read_bytes()) == tool_stamp(bundle, sha)
    except (OSError, ValueError):
        return False


def tools_root() -> Path:
    root = Path(os.environ["FN64_AOT_ROOT"]) / "probe-at-main-v1"
    root.mkdir(exist_ok=True)
    if root.is_symlink() or root.stat().st_uid != os.getuid() or root.stat().st_mode & 0o077:
        sys.exit("probe-at-main: expected a private AOT tools directory")
    return root


def prepare(top: str, sha: str, bundle: Path) -> None:
    # Keep the export at its build path. Cargo records and CARGO_MANIFEST_DIR
    # must resolve to the very same canonical manifests on a later lookup.
    if bundle.exists():
        shutil.rmtree(bundle)
    src = bundle / "src"
    src.mkdir(parents=True)
    with subprocess.Popen(["git", "-C", top, "archive", sha], stdout=subprocess.PIPE) as archive:
        subprocess.run(["tar", "-xf", "-", "-C", src], stdin=archive.stdout, check=True)
        if archive.wait():
            sys.exit("probe-at-main: git archive failed")
    script = src / "scripts/build-aot-gate.sh"
    env = dict(os.environ, FN64_BUILD_SHA=sha, FN64_BUILD_DIRTY="false",
               GIT_CEILING_DIRECTORIES=str(bundle))
    env.pop("CARGO_BUILD_BUILD_DIR", None)
    for name, args in (("discover", []), ("k10", ["--k10"])):
        env["CARGO_TARGET_DIR"] = str(bundle / (name + "-target"))
        with (bundle / (name + ".jsonl")).open("wb") as records:
            subprocess.run([script, *args], cwd=src, env=env, stdout=records, check=True)
    messages = [json.loads(line) for line in (bundle / "discover.jsonl").read_bytes().splitlines()]
    exe, = [m["executable"] for m in messages if m.get("reason") == "compiler-artifact"
            and m["target"]["name"] == "fn64-discover" and m.get("executable")]
    if sha.encode() not in Path(exe).read_bytes():
        sys.exit("probe-at-main: generator lacks the requested build stamp")
    shutil.copy2(exe, bundle / "discover")
    tmp = bundle / "ready.tmp"
    tmp.write_text(json.dumps(tool_stamp(bundle, sha)))
    tmp.replace(bundle / "ready.json")
    others = sorted((d for d in bundle.parent.iterdir() if d != bundle and re.fullmatch("[0-9a-f]{64}", d.name)
                     and (d / "ready.json").is_file()), key=lambda d: d.stat().st_mtime, reverse=True)
    for old in others[KEEP_TOOLS - 1:]:
        shutil.rmtree(old)


def field(bundle: Path, rom: str, profile: str, output: Path, lookup: bool) -> list:
    return [bundle / "discover", "build-aot-probe", "--rom", rom, "--profile", profile,
            "--probe-artifacts", bundle / "k10.jsonl", "--out", output, "--driver-cache",
            *(["--cache-only"] if lookup else [])]


def driver(top: str, sha: str, rom: str, profile: str, receipt: str, output: Path) -> Path:
    root = tools_root()
    bundle = root / tool_key(sha)

    def lookup() -> Path | None:
        # Pin manifests against eviction while Rust reads the original Cargo paths.
        with (root / "exports.lock").open("a") as exports:
            fcntl.flock(exports, fcntl.LOCK_SH)
            if not ready(bundle, sha):
                return None
            result = subprocess.run(field(bundle, rom, profile, output, True), cwd=bundle / "src",
                                    stdout=subprocess.PIPE)
            if result.returncode or json.loads(result.stdout)["status"] != "cache_miss":
                return verify(result, sha, profile, receipt, output)
            return None

    # Hits bypass an unrelated miss waiting for a Studio slot. Two misses can
    # race through lookup, so the waiter must recheck after the first publishes.
    with (root / "tools.lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            if path := lookup():
                return path
            fcntl.flock(lock, fcntl.LOCK_EX)
        if path := lookup():
            return path
        result = subprocess.run([SLOT, "--holder", "fn64-probe-at-main-aot", "--", sys.executable,
                                 __file__, "--build", top, sha, rom, profile, output],
                                stdout=subprocess.PIPE)
        return verify(result, sha, profile, receipt, output)


def verify(result: subprocess.CompletedProcess, sha: str, profile: str, receipt: str, output: Path) -> Path:
    if result.stdout:
        report = json.loads(result.stdout)
        if report["fn64_sha"] != sha or report["dirty"] != "false" or report["profile"] != profile:
            sys.exit("probe-at-main: mismatched AOT build stamp or profile")
        if receipt:
            with Path(receipt).open("xb") as f:
                f.write(result.stdout)
        print(result.stdout.decode().strip(), file=sys.stderr)
    if result.returncode:
        sys.exit(result.returncode)
    if not result.stdout or report["status"] != "built":
        sys.exit("probe-at-main: missing AOT build receipt")
    entry = report["driver_cache"]
    key = entry["key"]
    if not re.fullmatch("[0-9a-f]{64}", key):
        sys.exit("probe-at-main: invalid driver key")
    path = Path(os.environ["TMPDIR"]) / "fn64.aot-driver.v1" / key / "driver"
    for exe in (output, path):
        if not os.access(exe, os.X_OK) or digest(exe) != entry["executable_sha256"]:
            sys.exit("probe-at-main: driver digest mismatch")
    return path


def main() -> int:
    if sys.argv[1] == "--build":
        top, sha, rom, profile, output = sys.argv[2:]
        bundle = tools_root() / tool_key(sha)
        if not ready(bundle, sha):
            with (bundle.parent / "exports.lock").open("a") as exports:
                fcntl.flock(exports, fcntl.LOCK_EX)
                prepare(top, sha, bundle)
        return subprocess.call(field(bundle, rom, profile, Path(output), False), cwd=bundle / "src")
    top, sha, rom, profile, receipt, run, holder, *args = sys.argv[1:]
    if receipt and os.path.lexists(receipt):
        sys.exit("probe-at-main: choose a new receipt path")
    if any(arg == "--rom" or arg.startswith("--rom=") for arg in args):
        sys.exit("probe-at-main: --aot already supplies --rom")
    rom = str(Path(rom).absolute())
    with tempfile.TemporaryDirectory(dir=os.environ["TMPDIR"]) as tmp:
        output = Path(tmp) / "driver"
        path = driver(top, sha, rom, profile, receipt, output)
        if run == "1":
            # The verified private copy survives eviction during a run-slot wait.
            return subprocess.call([SLOT, "--pool", "run", *(["--holder", holder] if holder else []),
                                    "--", output, "--rom", rom, *args])
        print(path)
    return 0


if __name__ == "__main__":
    os.umask(0o077)
    try:
        sys.exit(main())
    except subprocess.CalledProcessError as exc:
        sys.exit(exc.returncode)
