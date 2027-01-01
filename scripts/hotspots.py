#!/usr/bin/env python3
"""Four quiet macOS stack samples of a running fn64 game or a cached native scene.

    python3 scripts/hotspots.py --pid PID
    python3 scripts/hotspots.py --game DIGEST_PREFIX --scene play --base HEAD
    python3 scripts/hotspots.py --samples PASS1 PASS2 PASS3 PASS4

Reports exclusive wall samples on the emulation thread, including blocked time.
These are sampled caller categories, including dispatch around native exits.
Thread samples cannot measure GPU execution or individual exit durations.
Raw samples stay in a new private directory outside git. Cached scenes run
until replay completes, which can take longer than a minute.
"""
from __future__ import annotations

import argparse
from collections import Counter
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
PASSES = 4
THREAD = re.compile(r"^    (\d+) (Thread_.*)$")
FRAME = re.compile(r"^([ +!:|]*)(\d+) (.+?)\s+\(in [^)]+\)")
# Attribute library calls to their nearest named engine caller. Keep joins separate
# from the work they wait on and worker samples out of the emulation denominator.
GROUPS = {
    "4x presentation wait/readback": r"PresentationGeometryControl.*wait_for|ResidentPresentationImage.*read_rgba8|PresentationGeometry.*rgba8",
    "1x RDP wait": r"ThreadedRenderWorkerCommand|ThreadedRawDpcBatchExecution|poll_raw_dpc_worker|ThreadedRenderBackend.*(?:poll|wait)|rdp_deadline",
    "4x host preparation": r"observe_presentation|presentation_geometry|geometry_capture|fn64_render_wgpu::hle",
    "VI output": r"present_render_backend|vi_scanout",
    "1x RDP draw/submission": r"settle_rsp_dp_submissions|raw_dpc|fn64_render_wgpu|fn64_render_ir|fn64_render::|ThreadedRenderBackend",
    "RSP": r"fn64_audio::rsp|dispatch_lle::run_segment|fn64_runtime::rsp",
    "Audio": r"fn64_audio|cpal",
    "Guest CPU in C": r"^(?:run_hot$|rom_bank_|c_bank_|fn64_shard_)|generated_runner::.*(?:bank|shard)",
    "Guest CPU exits/dispatch": r"c_turn|run_generated|CBank|c_shard|recompiled::runners|CanonicalLiveBlockProgramV1",
    "Guest CPU interpreter": r"fn64_cpu_runtime::(?:semantic|cpi|fetch)|run_predecoded|run_proven_direct_chain",
    "Runtime/devices": r"fn64_abi::|fn64_runtime::|fn64_cpu_runtime::",
    "Harness": r"k10_probe::|field_replay|boot_harness",
}
PATTERNS = [(label, re.compile(pattern)) for label, pattern in GROUPS.items()]


def quiet():
    load = os.getloadavg()[0]
    if load >= 4:
        raise ValueError(f"busy host (load {load:.1f}, need <4)")
    commands = subprocess.check_output(["ps", "-A", "-o", "comm="], text=True)
    if any(Path(c.strip()).name in {"rustc", "clang", "clang++", "swift-frontend", "ld", "cc1"}
           for c in commands.splitlines()):
        raise ValueError("compiler or linker active")


def parse(text: str, demangle=True):
    threads = {}
    stack = []
    current = None
    for line in text.splitlines():
        if line.startswith("Total number in stack"):
            break
        if m := THREAD.match(line):
            current = m[2]
            if current in threads:
                raise ValueError("duplicate sample thread")
            threads[current] = (int(m[1]), [])
            stack = []
        elif current and (m := FRAME.match(line)):
            indent, count, symbol = len(m[1]), int(m[2]), m[3]
            while stack and stack[-1][0] >= indent:
                stack.pop()
            if stack:
                stack[-1][1] -= count
            node = [indent, count, symbol, stack[-1] if stack else None]
            stack.append(node)
            threads[current][1].append(node)

    names = sorted({n[2] for _, nodes in threads.values() for n in nodes})
    if demangle:
        result = subprocess.run(["c++filt"], input="\n".join(names) + "\n", capture_output=True, text=True, check=True)
        decoded = dict(zip(names, result.stdout.splitlines(), strict=True))
    else:
        decoded = dict(zip(names, names))
    group = {s: next((k for k, p in PATTERNS if p.search(name)), None) for s, name in decoded.items()}
    emu = [t for t in threads if "fn64-emu" in t] or [t for t in threads if "main-thread" in t]
    if len(emu) != 1:
        raise ValueError("missing or ambiguous emulation thread")
    counts = Counter()
    top = {}
    for thread, (expected, nodes) in threads.items():
        functions = Counter()
        unnamed = 0
        for node in nodes:
            _, weight, symbol, _ = node
            if weight < 0:
                raise ValueError("inconsistent sample counts")
            if not weight:
                continue
            functions[decoded[symbol]] += weight
            if re.match(r"^(?:\?+|0x[0-9a-f]+|<unknown>)", symbol, re.I):
                unnamed += weight
            if thread == emu[0]:
                caller = node
                while caller and not group[caller[2]]:
                    caller = caller[3]
                counts[group[caller[2]] if caller else "Other"] += weight
        if thread == emu[0]:
            if expected <= 0 or abs(sum(counts.values()) - expected) > .03 * expected:
                raise ValueError("emulation sample total misses thread total by over 3%")
            if unnamed > .1 * expected:
                raise ValueError("under 90% of samples symbolized")
        top[thread] = functions.most_common(15)
    if counts["Other"] == sum(counts.values()):
        raise ValueError("no recognized engine frames")
    return counts, top


def summarize(paths):
    totals = Counter()
    passes = []
    if len(paths) != PASSES or len({path.resolve() for path in paths}) != PASSES:
        raise ValueError("four distinct complete passes required")
    for path in paths:
        counts, functions = parse(path.read_text(errors="replace"))
        passes.append(dict(samples=dict(counts), functions=functions))
        totals.update(counts)
    return dict(passes=passes, emulation_samples=dict(totals), gpu_execution_ns=None)


def capture(pid: int, directory: Path, seconds: int):
    paths = []
    for i in range(PASSES):
        quiet()
        path = directory / f"pass-{i+1}.txt"
        subprocess.run(["sample", str(pid), str(seconds), "1", "-file", str(path)],
                       capture_output=True, timeout=seconds + 10, check=True)
        quiet()
        paths.append(path)
    return paths


@contextmanager
def native_game(args, directory: Path):
    gate = runpy.run_path(str(ROOT / "scripts/flagship-card.py"))
    panel = gate["CANONICAL"]
    scenes, stamp = gate["read_panel"](panel)
    policy = gate["policy_for_checkout"]()
    baseline = panel.parent / "baseline.json"
    baseline_bytes = baseline.read_bytes()
    if not policy.matches(policy.read(), stamp, hashlib.sha256(baseline_bytes).hexdigest()):
        raise ValueError("unrecognized panel or baseline")
    matches = [(i, sha, scene) for i, (sha, scene) in enumerate(scenes.items(), 1) if sha.startswith(args.game)]
    if len(matches) != 1:
        raise ValueError("expected a unique panel digest prefix")
    index, sha, scene = matches[0]
    head = subprocess.check_output(["git", "rev-parse", "--verify", "--end-of-options", args.base + "^{commit}"],
                                   text=True, cwd=ROOT).strip()
    entry = panel.parent / "cache" / f"flagship-{index}"
    receipt = json.loads(entry.with_suffix(".json").read_bytes())
    inputs = dict(schema="flagship-driver-v1", fn64_sha=head, dirty="false", rom_sha256=sha,
                  raw_sha256=gate["digest"](scene["rom"]), build=receipt["inputs"]["build"])
    report = directory / "report.json"
    with tempfile.TemporaryDirectory(dir=directory) as tmp, (directory / "play.log").open("wb") as log:
        driver = Path(tmp) / "driver"
        if not gate["restore_driver"](entry, driver, inputs, policy):
            raise ValueError("no matching authenticated driver, run flagship-card.py on the clean revision")
        env = dict(os.environ, FN64_ABSENT_N64DD="1")
        env.pop("FN64_BOOT_CAPTURE_RECEIPT", None)
        with subprocess.Popen([driver, "--flagship", scene["rom"], scene["script"], json.dumps(scene["pins"]), report],
                              stdout=log, stderr=log, env=env) as proc:
            try:
                yield proc
                if proc.wait(timeout=480):
                    raise ValueError("scene failed")
            finally:
                if proc.poll() is None:
                    proc.kill()
    result = json.loads(report.read_bytes())
    try:
        gate["validate"](result, head, sha, scene, False)
    except gate["Invalid"] as error:
        raise ValueError("invalid replay evidence") from error
    base = json.loads(baseline_bytes)["reports"][sha]
    if gate["regressions"](result, base):
        raise ValueError("replay failed the stock baseline checks")


class Tests(unittest.TestCase):
    sample = """    100 Thread_1 main-thread
    + 100 window  (in test)
    100 Thread_2 fn64-emu
    + 100 fn64_abi::pump  (in test)
    + ! 60 run_hot  (in test)
    + !   10 memcpy  (in test)
    + ! 25 ThreadedRenderBackend::wait  (in test)
    + ! 15 fn64_audio::rsp  (in test)
Total number in stack"""

    def test_exclusive(self):
        counts, _ = parse(self.sample, False)
        self.assertEqual(counts, {"Guest CPU in C": 60, "1x RDP wait": 25, "RSP": 15})

    def test_invalid(self):
        for text in ("", self.sample.replace("100 fn64", "99 fn64"), self.sample.replace("100 Thread_2", "125 Thread_2"),
                     self.sample.replace("run_hot", "???")):
            with self.assertRaises(ValueError):
                parse(text, False)

    def test_quiet(self):
        with patch.object(os, "getloadavg", return_value=(4, 0, 0)), self.assertRaises(ValueError):
            quiet()
        with patch.object(os, "getloadavg", return_value=(1, 0, 0)), \
                patch.object(subprocess, "check_output", return_value="/bin/rustc\n"), self.assertRaises(ValueError):
            quiet()

    def test_incomplete_passes(self):
        for paths in ([], [Path("duplicate")] * PASSES):
            with self.assertRaises(ValueError):
                summarize(paths)


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    src = p.add_mutually_exclusive_group(required=True)
    src.add_argument("--self-test", action="store_true")
    src.add_argument("--samples", type=Path, nargs=PASSES)
    src.add_argument("--pid", type=int)
    src.add_argument("--game", help="unique prefix of a private panel identity")
    p.add_argument("--scene", choices=["play"], default="play")
    p.add_argument("--base", default="HEAD")
    p.add_argument("--seconds", type=int, choices=range(1, 11), default=3)
    args = p.parse_args()
    if args.self_test:
        return int(not unittest.TextTestRunner().run(unittest.defaultTestLoader.loadTestsFromTestCase(Tests)).wasSuccessful())
    if args.samples:
        result = summarize(args.samples)
    else:
        if sys.platform != "darwin" or (args.pid is not None and args.pid <= 0):
            p.error("live sampling requires macOS and a positive process id")
        quiet()
        root = Path.home() / ".local/state/fn64/hotspots"
        root.mkdir(parents=True, exist_ok=True)
        directory = Path(tempfile.mkdtemp(prefix="run-", dir=root))
        print(f"Raw evidence in {directory}", flush=True)
        if args.game is not None:
            with native_game(args, directory) as proc:
                # Sample until exit, retaining the last four complete windows. Never
                # infer a field boundary from a prior machine's playback speed.
                paths = []
                deadline = time.monotonic() + 480
                while proc.poll() is None:
                    if time.monotonic() >= deadline:
                        raise ValueError("replay timed out")
                    quiet()
                    path = directory / f"sample-{len(paths)}.txt"
                    r = subprocess.run(["sample", str(proc.pid), str(args.seconds), "1", "-mayDie", "-file", path],
                                       capture_output=True, timeout=args.seconds + 10)
                    quiet()
                    if proc.poll() is not None:
                        break
                    r.check_returncode()
                    paths.append(path)
                result = summarize(paths[-PASSES:])
                result["window"] = "last four complete samples before end of verified replay"
            replay = json.loads((directory / "report.json").read_bytes())
            result["replay"] = {k: replay[k] for k in (
                "engine_sha", "play_native_instructions", "play_native_share", "instructions_per_field")}
        else:
            result = summarize(capture(args.pid, directory, args.seconds))
        (directory / "samples.json").write_text(json.dumps(result, indent=2))
    totals = result["emulation_samples"]
    total = sum(totals.values())
    print(f"{total} exclusive emulation-thread wall samples, {PASSES} passes")
    for label in (*GROUPS, "Other"):
        count = totals.get(label, 0)
        print(f"  {label:<32} {count:6d} {100*count/total:6.2f}%")
    print("4x GPU execution time and individual native-exit durations unavailable from thread samples")
    return 0


if __name__ == "__main__":
    os.umask(0o077)
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, subprocess.SubprocessError, RuntimeError) as error:
        print("hotspots:", error if isinstance(error, ValueError) else type(error).__name__, file=sys.stderr)
        sys.exit(2)
