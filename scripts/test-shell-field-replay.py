#!/usr/bin/env python3
"""Exercise the linked shell's headless field recorder and pump on cold-link fixtures."""

import hashlib
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile
from typing import Callable

ROOT = Path(__file__).resolve().parents[1]
SHELL = ROOT / "crates/fn64-shell"
CARGO = ROOT / "scripts/cargo-slot.sh"
PLAY_CLOCK = runpy.run_path(str(ROOT / "scripts/compare-aot-fields.py"))["PLAY_CLOCK"]
COLD = runpy.run_path(str(ROOT / "scripts/test-cold-shell-link.py"))


def returning_guest(root: Path) -> None:
    COLD["fixture"](root, "field-replay")


def idle_guest(root: Path) -> None:
    COLD["child7_fixture"](root, idle=True)


def blank_guest(root: Path) -> None:
    COLD["child7_fixture"](root, idle=True, blank=True)


def build(root: Path, env: dict[str, str], fixture: Callable[[Path], None]) -> Path:
    for name in ("Cargo.toml", "Cargo.lock", "build.rs", "cold.rs"):
        shutil.copyfile(SHELL / "rs" / name, root / name)
    fixture(root)
    subprocess.run([
        CARGO, "run", "--locked", "-q", "-p", "fn64-cpu-runtime-codegen",
        "--bin", "recompile_rom", "--", "--cold-shell", "--config", root / "config.toml",
        "--rom", root / "image.z64", "--out", root / "recompiled",
    ], cwd=ROOT, env=env, check=True)
    linked = dict(env, FN64_RECOMP="rs", ROM=str(root / "image.z64"),
                  FN64_BOOT_CONTEXT=str(root / "boot.json"))
    messages = subprocess.check_output([
        CARGO, "build", "--locked", "--manifest-path", root / "Cargo.toml",
        "--features", "cold-host-lookup", "--message-format=json-render-diagnostics",
    ], cwd=ROOT, env=linked)
    binary, = [Path(m["executable"]) for m in map(json.loads, messages.splitlines())
               if m.get("executable") and m["target"]["name"] == "fn64"]
    return binary


def check(binary: Path, root: Path, env: dict[str, str], blank: bool) -> None:
    pads = root / "pads.json"
    pads.write_bytes(b"[[0,0,0],[32768,20,-10],[0,0,0]]")
    output = root / "record.json"
    command = [
        ROOT / "scripts/pipeline-slot.sh", "--pool", "run", "--", binary,
        "--rom", root / "image.z64", "--boot-context", root / "boot.json",
        "--profile-dir", root / "profile", "--render", "wgpu",
        "--field-replay", pads, "--field-record", output,
    ]
    original = pads.read_bytes()
    pads.write_text(json.dumps({"pads": json.loads(original), "timing_stamp": {
        "protocol": 0, "timing_revision": "stale", "policy_digest": "0" * 64, "raw_file_key": "0" * 12,
    }}))
    bad = subprocess.run(command, cwd=ROOT, env=env, stderr=subprocess.PIPE)
    if bad.returncode == 0 or b"timing stamp mismatch" not in bad.stderr or output.exists():
        raise RuntimeError("refused script must leave no output and allow a retry")
    pads.write_bytes(original)
    subprocess.run(command, cwd=ROOT, env=env, check=True)
    record = json.loads(output.read_bytes())
    # VI is armed with no active window. Wgpu publishes a ready, zero-size
    # field. K10 retains its initial zero hash until the first pixel change.
    if (record["schema"] != "fn64.shell-field-replay.v1"
            or record["input_provenance"] != "unstamped diagnostic input"
            or record["timing_stamp"]["raw_file_key"] != record["file_sha256"][:12]
            or record["timing_stamp"]["timing_revision"] != PLAY_CLOCK
            or record["rom_sha256"] != hashlib.sha256((root / "image.z64").read_bytes()).hexdigest()
            or record["field_replay_sha256"] != hashlib.sha256(pads.read_bytes()).hexdigest()
            or record["vi_fields"] != 3 or record["unsupported_presents"] != 0
            or record["unique_presents"] != 0 or record["frame_hashes"] != ["0" * 16] * 3
            or len(record["field_cpu_ns"]) != 3
            or not all(type(ns) is int and ns >= 0 for ns in record["field_cpu_ns"])
            or sum(record["field_cpu_ns"]) <= 0):
        raise RuntimeError("synthetic cold-shell field record mismatch")
    # Exercise the play pump as well as the recorder's independent pump.
    probe = subprocess.run([*command[:command.index("--field-replay")], "--input-probe", "KeyX"],
                           cwd=ROOT, env=env, stdout=subprocess.PIPE, text=True)
    if (probe.returncode or "INPUT PROBE OK" not in probe.stdout
            or "INPUT PROBE: 3 VI interrupts" not in probe.stdout
            or probe.stdout.count("INPUT PROBE: beam stopped") != int(blank)):
        raise RuntimeError(f"linked shell did not pump three fields of play: {probe.returncode} {probe.stdout}")


if __name__ == "__main__":
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("FN64_", "RECOMP_", "OOT_")) and k not in ("ROM", "RECOMPILED_DIR")}
    # Keep explicit slot settings on non-Studio hosts.
    env.update({k: v for k, v in os.environ.items() if k.startswith(("FN64_BUILD_", "FN64_RUN_"))})
    for guest in (returning_guest, idle_guest, blank_guest):
        with tempfile.TemporaryDirectory(dir=SHELL, prefix=".cold-fields-") as directory:
            work = Path(directory)
            check(build(work, env, guest), work, env, guest is blank_guest)
        print(f"{guest.__name__}: three VI fields, three CPU samples, three blank deliveries under {PLAY_CLOCK!r}")
