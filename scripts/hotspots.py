#!/usr/bin/env python3
"""Four quiet macOS stack samples of a running fn64 game or a cached native scene.

    python3 scripts/hotspots.py --pid PID [--format markdown|json|text] [--json-out FILE] [--markdown-out FILE]
    python3 scripts/hotspots.py --game DIGEST_PREFIX --scene play --base HEAD [--format markdown|json|text]
    python3 scripts/hotspots.py --samples PASS1 PASS2 PASS3 PASS4 [--format markdown|json|text]
    python3 scripts/hotspots.py --self-test

Reports exclusive wall samples on the emulation thread (including blocked time)
across four quiet passes with per-pass repeatability (median and min..max spread):
  - Guest CPU (in-C vs C-exits/dispatch vs dynamic)
  - RSP
  - 1x RDP draw vs 1x RDP wait
  - 4x GPU (host preparation & presentation wait/readback)
  - Audio

Thread samples cannot measure Metal GPU device execution time or individual
native-exit durations. Raw samples stay in a private state directory outside git.
"""
from __future__ import annotations

import argparse
from collections import Counter
from contextlib import contextmanager
import hashlib
import io
import json
import math
import os
from pathlib import Path
import re
import runpy
import statistics
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
SCHEMA = "fn64.hotspots.v1"
PASSES = 4
DEFAULT_MAX_LOAD = 4.0
DEFAULT_STATE_DIR = Path(os.getenv("XDG_STATE_HOME", Path.home() / ".local/state")) / "fn64/hotspots"
COMPETING_PROCS = frozenset({
    "rustc",
    "rustdoc",
    "clippy-driver",
    "clang",
    "clang++",
    "clang-cl",
    "cc",
    "cc1",
    "c++",
    "gcc",
    "g++",
    "swift-frontend",
    "ld",
    "lld",
    "ld64",
    "mold",
    "cargo",
    "cargo-nextest",
    "ninja",
    "xcodebuild",
})
THREAD = re.compile(r"^    (\d+) (Thread_.*)$")
FRAME = re.compile(r"^([ +!:|]*)(\d+) (.+?)\s+\(in [^)]+\)")
# Attribute library calls to their nearest named engine caller. Keep joins separate
# from the work they wait on and worker samples out of the emulation denominator.
# Leave generic Metal waits (such as waitUntilCompleted) unmatched here so attribution
# walks up to the actual engine caller (4x presentation wait vs 1x RDP wait).
GROUPS = {
    "4x presentation wait/readback": (
        r"PresentationGeometryControl.*wait_for|ResidentPresentationImage.*read_rgba8"
        r"|PresentationGeometry.*rgba8|wait_for_present"
    ),
    "1x RDP wait": (
        r"ThreadedRenderWorkerCommand|ThreadedRawDpcBatchExecution|poll_raw_dpc_worker"
        r"|ThreadedRenderBackend.*(?:poll|wait)|rdp_deadline"
    ),
    "4x host preparation": (
        r"observe_presentation|presentation_geometry|geometry_capture|fn64_render_wgpu::hle"
        r"|gpu_compose|post_process|EnhancedPresentation|presentation::"
    ),
    "VI output": r"present_render_backend|vi_scanout",
    "1x RDP draw/submission": (
        r"settle_rsp_dp_submissions|raw_dpc|fn64_render_wgpu|fn64_render_ir"
        r"|fn64_render::|ThreadedRenderBackend"
    ),
    "RSP": r"fn64_audio::rsp|dispatch_lle::run_segment|fn64_runtime::rsp",
    "Audio": r"fn64_audio|cpal",
    "Guest CPU in C": r"^(?:run_hot$|rom_bank_|c_bank_|fn64_shard_)|generated_runner::.*(?:bank|shard)",
    "Guest CPU exits/dispatch": (
        r"c_turn|run_generated|CBank|c_shard|recompiled::runners|CanonicalLiveBlockProgramV1"
    ),
    "Guest CPU interpreter": (
        r"fn64_cpu_runtime::(?:semantic|cpi|fetch)|run_predecoded|run_proven_direct_chain"
        r"|dynamic_runner|DynamicRunner"
    ),
    "Runtime/devices": r"fn64_abi::|fn64_runtime::|fn64_cpu_runtime::",
    "Harness": r"k10_probe::|field_replay|boot_harness",
}
PATTERNS = [(label, re.compile(pattern)) for label, pattern in GROUPS.items()]

# Rolled-up 9-row breakdown exposing the core emulation-thread budget cleanly.
BREAKDOWN_BUCKETS = (
    ("Guest CPU (in-C)", ("Guest CPU in C",)),
    ("Guest CPU (C-exits/dispatch)", ("Guest CPU exits/dispatch",)),
    ("Guest CPU (dynamic)", ("Guest CPU interpreter",)),
    ("RSP", ("RSP",)),
    ("1x RDP draw", ("1x RDP draw/submission",)),
    ("1x RDP wait", ("1x RDP wait",)),
    ("4x GPU (host prep/wait)", ("4x host preparation", "4x presentation wait/readback")),
    ("Audio", ("Audio",)),
    ("Other (VI/Runtime/Harness/Other)", ("VI output", "Runtime/devices", "Harness", "Other")),
)
CAVEAT_NOTE = (
    "4x GPU device execution time (requires Metal GPU timestamps) and individual "
    "native-exit durations are unavailable from CPU thread samples."
)


def quiet(max_load: float = DEFAULT_MAX_LOAD) -> dict:
    if (
        not isinstance(max_load, (int, float))
        or isinstance(max_load, bool)
        or not math.isfinite(max_load)
        or max_load <= 0
    ):
        raise ValueError("max_load must be finite and positive")
    load1, load5, load15 = os.getloadavg()
    if load1 >= max_load:
        raise ValueError(f"busy host (load {load1:.2f}, need <{max_load:.1f})")
    commands = subprocess.check_output(["ps", "-A", "-o", "comm="], text=True)
    active = sorted({
        Path(c.strip()).name
        for c in commands.splitlines()
        if Path(c.strip()).name in COMPETING_PROCS
    })
    if active:
        raise ValueError(f"competing build/compiler active ({', '.join(active)})")
    return {
        "load_1m": round(load1, 2),
        "load_5m": round(load5, 2),
        "load_15m": round(load15, 2),
        "cpus": os.cpu_count() or 1,
        "max_load": float(max_load),
        "quiet": True,
    }


def parse(text: str, demangle: bool = True):
    counts, top, _ = _parse_detailed(text, demangle=demangle)
    return counts, top


def _parse_detailed(text: str, demangle: bool = True):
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
    if demangle and names:
        result = subprocess.run(["c++filt"], input="\n".join(names) + "\n", capture_output=True, text=True, check=True)
        decoded = dict(zip(names, result.stdout.splitlines(), strict=True))
    else:
        decoded = dict(zip(names, names))
    group = {s: next((k for k, p in PATTERNS if p.search(name)), None) for s, name in decoded.items()}
    emu = [t for t in threads if "fn64-emu" in t] or [t for t in threads if "main-thread" in t]
    if len(emu) != 1:
        raise ValueError("missing or ambiguous emulation thread")
    emu_thread = emu[0]
    counts = Counter()
    emu_fn_groups = Counter()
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
            sym_name = decoded[symbol]
            functions[sym_name] += weight
            if re.match(r"^(?:\?+|0x[0-9a-f]+|<unknown>)", symbol, re.I):
                unnamed += weight
            if thread == emu_thread:
                caller = node
                while caller and not group[caller[2]]:
                    caller = caller[3]
                cat = group[caller[2]] if caller else "Other"
                counts[cat] += weight
                emu_fn_groups[(sym_name, cat)] += weight
        if thread == emu_thread:
            if expected <= 0 or abs(sum(counts.values()) - expected) > 0.03 * expected:
                raise ValueError("emulation sample total misses thread total by over 3%")
            if unnamed > 0.1 * expected:
                raise ValueError("under 90% of samples symbolized")
        top[thread] = functions.most_common(15)
    if counts["Other"] == sum(counts.values()):
        raise ValueError("no recognized engine frames")
    return counts, top, {"emulation_thread": emu_thread, "emu_fn_groups": emu_fn_groups}


def _bucket_stats(label: str, members: tuple[str, ...], per_pass_counts: list[Counter], total: int) -> dict:
    combined = sum(sum(c.get(m, 0) for m in members) for c in per_pass_counts)
    per_pass_pct = []
    for c in per_pass_counts:
        ptot = sum(c.values())
        pcnt = sum(c.get(m, 0) for m in members)
        per_pass_pct.append(round(100.0 * pcnt / ptot, 2) if ptot > 0 else 0.0)
    min_pct = min(per_pass_pct)
    max_pct = max(per_pass_pct)
    return {
        "category": label,
        "groups": list(members),
        "samples": combined,
        "pct": round(100.0 * combined / total, 2) if total > 0 else 0.0,
        "per_pass_pct": per_pass_pct,
        "median_pct": round(float(statistics.median(per_pass_pct)), 2),
        "min_pct": min_pct,
        "max_pct": max_pct,
        "spread_pct": round(max_pct - min_pct, 2),
    }


def summarize(paths, *, demangle: bool = True, host: dict | None = None) -> dict:
    totals = Counter()
    all_emu_fns = Counter()
    per_pass_counts = []
    passes = []
    emu_threads = []
    if len(paths) != PASSES or len({Path(path).resolve() for path in paths}) != PASSES:
        raise ValueError("four distinct complete passes required")
    for path in paths:
        counts, functions, meta = _parse_detailed(Path(path).read_text(errors="replace"), demangle=demangle)
        pass_total = sum(counts.values())
        passes.append(dict(
            samples=dict(counts),
            total_samples=pass_total,
            emulation_thread=meta["emulation_thread"],
            functions=functions,
        ))
        per_pass_counts.append(counts)
        totals.update(counts)
        all_emu_fns.update(meta["emu_fn_groups"])
        emu_threads.append(meta["emulation_thread"])
    total = sum(totals.values())
    breakdown = [_bucket_stats(label, members, per_pass_counts, total) for label, members in BREAKDOWN_BUCKETS]
    detailed = [_bucket_stats(label, (label,), per_pass_counts, total) for label in (*GROUPS, "Other")]
    top_emu = [
        {
            "symbol": sym,
            "group": grp,
            "samples": cnt,
            "pct": round(100.0 * cnt / total, 2) if total > 0 else 0.0,
        }
        for (sym, grp), cnt in all_emu_fns.most_common(15)
    ]
    return {
        "schema": SCHEMA,
        "recorded_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "passes_count": PASSES,
        "total_samples": total,
        "emulation_thread": emu_threads[-1],
        "host": host,
        "breakdown": breakdown,
        "detailed": detailed,
        "emulation_samples": dict(totals),
        "top_emulation_functions": top_emu,
        "passes": passes,
        "gpu_execution_ns": None,
        "caveats": CAVEAT_NOTE,
    }


def format_markdown(result: dict) -> str:
    total = int(result.get("total_samples") or sum(result["emulation_samples"].values()))
    lines = [
        f"### Emulation-Thread Hotspots ({total} exclusive wall samples, {result.get('passes_count', PASSES)} quiet passes)",
        "",
    ]
    host = result.get("host")
    if isinstance(host, dict):
        lines.append(
            f"- Host check: quiet (`load_1m` max {host.get('max_load_1m_observed', host.get('load_1m'))}"
            f" < {host.get('max_load')}, {host.get('cpus')} CPUs)"
        )
    replay = result.get("replay")
    if isinstance(replay, dict):
        lines.append(
            f"- Replay: `engine_sha={str(replay.get('engine_sha', ''))[:12]}`, "
            f"`play_native_share={100.0 * float(replay.get('play_native_share', 0.0)):.2f}%`, "
            f"`instructions/field={float(replay.get('instructions_per_field', 0.0)):.1f}`"
        )
    if result.get("window"):
        lines.append(f"- Window: {result['window']}")
    if lines[-1] != "":
        lines.append("")

    lines.extend([
        "| Category | Samples | Share | Median (4p) | Spread (min..max) |",
        "|---|---:|---:|---:|---:|",
    ])
    for row in result["breakdown"]:
        lines.append(
            f"| {row['category']} | {row['samples']} | {row['pct']:.2f}% | "
            f"{row['median_pct']:.2f}% | {row['spread_pct']:.2f}pp ({row['min_pct']:.2f}..{row['max_pct']:.2f}%) |"
        )

    lines.extend([
        "",
        "#### Detailed Engine Groups",
        "",
        "| Group | Samples | Share | Per-Pass % |",
        "|---|---:|---:|---|",
    ])
    for row in result["detailed"]:
        if row["samples"] == 0:
            continue
        per_pass = ", ".join(f"{p:.1f}%" for p in row["per_pass_pct"])
        lines.append(f"| {row['category']} | {row['samples']} | {row['pct']:.2f}% | {per_pass} |")

    top_fns = result.get("top_emulation_functions") or []
    if top_fns:
        lines.extend([
            "",
            "#### Top Emulation-Thread Functions (Exclusive)",
            "",
            "| Function | Group | Samples | Share |",
            "|---|---|---:|---:|",
        ])
        for fn in top_fns[:10]:
            sym = fn["symbol"].replace("|", "\\|")
            lines.append(f"| `{sym}` | {fn['group']} | {fn['samples']} | {fn['pct']:.2f}% |")

    lines.extend(["", f"> Note: {result.get('caveats', CAVEAT_NOTE)}"])
    return "\n".join(lines)


def format_text(result: dict) -> str:
    totals = result["emulation_samples"]
    total = int(result.get("total_samples") or sum(totals.values()))
    lines = [f"{total} exclusive emulation-thread wall samples, {result.get('passes_count', PASSES)} passes"]
    for row in result["breakdown"]:
        lines.append(
            f"  {row['category']:<34} {row['samples']:6d} {row['pct']:6.2f}%  "
            f"(median {row['median_pct']:5.2f}%, spread {row['spread_pct']:4.2f}pp)"
        )
    lines.append(result.get("caveats", CAVEAT_NOTE))
    return "\n".join(lines)


def capture(pid: int, directory: Path, seconds: int, max_load: float = DEFAULT_MAX_LOAD):
    paths = []
    checks = []
    for i in range(PASSES):
        checks.append(quiet(max_load))
        path = directory / f"pass-{i+1}.txt"
        subprocess.run(["sample", str(pid), str(seconds), "1", "-file", str(path)],
                       capture_output=True, timeout=seconds + 10, check=True)
        checks.append(quiet(max_load))
        paths.append(path)
    host = {
        "pre": checks[0],
        "post": checks[-1],
        "max_load_1m_observed": max(c["load_1m"] for c in checks),
        "cpus": checks[0]["cpus"],
        "max_load": float(max_load),
        "quiet_verified": True,
    }
    return paths, host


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

    full_sample = """    200 Thread_1 main-thread
    + 200 window  (in test)
    200 Thread_2 fn64-emu
    + 200 fn64_abi::pump  (in test)
    + ! 50 run_hot  (in test)
    + ! 20 c_turn_dispatch  (in test)
    + ! 15 fn64_cpu_runtime::semantic::step  (in test)
    + ! 25 fn64_runtime::rsp::run  (in test)
    + ! 30 settle_rsp_dp_submissions  (in test)
    + ! 25 ThreadedRenderBackend::wait  (in test)
    + ! 10 observe_presentation_frame  (in test)
    + ! 10 PresentationGeometryControl::wait_for  (in test)
    + ! 10 fn64_audio::mix_output  (in test)
    + ! 5 vi_scanout_frame  (in test)
Total number in stack"""

    def test_exclusive(self):
        counts, _ = parse(self.sample, False)
        self.assertEqual(counts, {"Guest CPU in C": 60, "1x RDP wait": 25, "RSP": 15})

    def test_all_core_categories_and_breakdown_conservation(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            paths = []
            for idx, wait_delta in enumerate((0, 4, -2, 2), 1):
                c_count = 50 - wait_delta
                w_count = 25 + wait_delta
                text = (
                    self.full_sample
                    .replace("50 run_hot", f"{c_count} run_hot")
                    .replace("25 ThreadedRenderBackend::wait", f"{w_count} ThreadedRenderBackend::wait")
                )
                p = root / f"pass-{idx}.txt"
                p.write_text(text)
                paths.append(p)
            result = summarize(paths, demangle=False, host={"load_1m": 1.2, "cpus": 16, "max_load": 4.0, "quiet_verified": True})
            self.assertEqual(result["schema"], SCHEMA)
            self.assertEqual(result["total_samples"], 800)
            self.assertIsNone(result["gpu_execution_ns"])
            by_cat = {r["category"]: r for r in result["breakdown"]}
            self.assertEqual(sum(r["samples"] for r in result["breakdown"]), 800)
            self.assertEqual(by_cat["Guest CPU (in-C)"]["samples"], 196)
            self.assertEqual(by_cat["Guest CPU (C-exits/dispatch)"]["samples"], 80)
            self.assertEqual(by_cat["Guest CPU (dynamic)"]["samples"], 60)
            self.assertEqual(by_cat["RSP"]["samples"], 100)
            self.assertEqual(by_cat["1x RDP draw"]["samples"], 120)
            self.assertEqual(by_cat["1x RDP wait"]["samples"], 104)
            self.assertEqual(by_cat["4x GPU (host prep/wait)"]["samples"], 80)
            self.assertEqual(by_cat["Audio"]["samples"], 40)
            self.assertEqual(by_cat["Other (VI/Runtime/Harness/Other)"]["samples"], 20)
            self.assertAlmostEqual(by_cat["1x RDP wait"]["spread_pct"], 3.0, places=2)
            self.assertEqual(len(by_cat["1x RDP wait"]["per_pass_pct"]), PASSES)
            md = format_markdown(result)
            for heading in (
                "Guest CPU (in-C)",
                "Guest CPU (C-exits/dispatch)",
                "Guest CPU (dynamic)",
                "RSP",
                "1x RDP draw",
                "1x RDP wait",
                "4x GPU (host prep/wait)",
                "Audio",
                "Top Emulation-Thread Functions",
            ):
                self.assertIn(heading, md)

    def test_cli_json_and_markdown_outputs(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            paths = []
            for idx in range(1, PASSES + 1):
                p = root / f"p{idx}.txt"
                p.write_text(self.full_sample)
                paths.append(p)
            json_out = root / "out.json"
            md_out = root / "out.md"
            buf = io.StringIO()
            with patch.object(sys, "stdout", buf):
                rc = main([
                    "--samples", *map(str, paths),
                    "--no-demangle",
                    "--format", "json",
                    "--json-out", str(json_out),
                    "--markdown-out", str(md_out),
                ])
            self.assertEqual(rc, 0)
            parsed = json.loads(buf.getvalue())
            self.assertEqual(parsed["schema"], SCHEMA)
            self.assertEqual(json.loads(json_out.read_text())["total_samples"], 800)
            self.assertIn("| Category | Samples | Share |", md_out.read_text())

    def test_invalid(self):
        for text in (
            "",
            self.sample.replace("100 fn64", "99 fn64"),
            self.sample.replace("100 Thread_2", "125 Thread_2"),
            self.sample.replace("run_hot", "???"),
            self.sample.replace("Total number in stack", "    100 Thread_2 fn64-emu\nTotal number in stack"),
            "    100 Thread_1 fn64-emu\n    + 100 unknown_other  (in test)\n",
        ):
            with self.subTest(text=text[:40]), self.assertRaises(ValueError):
                parse(text, False)

    def test_quiet(self):
        with patch.object(os, "getloadavg", return_value=(4.0, 2.0, 1.0)), self.assertRaises(ValueError):
            quiet()
        for bad_load in (0, -1.0, float("nan"), float("inf"), float("-inf"), True):
            with patch.object(os, "getloadavg", return_value=(0.5, 0.5, 0.5)), self.assertRaises(ValueError):
                quiet(max_load=bad_load)
        for proc in (
            "/bin/rustc\n",
            "/usr/bin/clang\n",
            "/usr/bin/gcc\n",
            "/usr/bin/c++\n",
            "/opt/homebrew/bin/ninja\n",
            "/usr/bin/xcodebuild\n",
            "/opt/homebrew/bin/clippy-driver\n",
            "/opt/homebrew/bin/rustdoc\n",
            "/opt/homebrew/bin/cargo-nextest\n",
            "/usr/bin/ld\n",
        ):
            with (patch.object(os, "getloadavg", return_value=(1.0, 1.0, 1.0)),
                  patch.object(subprocess, "check_output", return_value=proc),
                  self.assertRaises(ValueError)):
                quiet()
        with (patch.object(os, "getloadavg", return_value=(1.25, 1.1, 0.9)),
              patch.object(subprocess, "check_output", return_value="/bin/zsh\n/usr/bin/python3\n")):
            info = quiet()
            self.assertTrue(info["quiet"])
            self.assertEqual(info["load_1m"], 1.25)

    def test_wait_until_completed_attributes_to_nearest_engine_caller(self):
        sample = """    100 Thread_2 fn64-emu
    + 100 fn64_abi::pump  (in test)
    + ! 60 ThreadedRenderBackend::wait  (in test)
    + !   60 -[MTLCommandBuffer waitUntilCompleted]  (in Metal)
    + ! 40 PresentationGeometryControl::wait_for  (in test)
    + !   40 -[MTLCommandBuffer waitUntilCompleted]  (in Metal)
Total number in stack"""
        counts, _ = parse(sample, False)
        self.assertEqual(counts, {"1x RDP wait": 60, "4x presentation wait/readback": 40})

    def test_incomplete_passes(self):
        for paths in ([], [Path("duplicate")] * PASSES):
            with self.assertRaises(ValueError):
                summarize(paths)

    def test_no_private_literals(self):
        src = Path(__file__).read_text()
        forbidden = re.compile(
            "/" + "Users/" + "|" + "C:\\\\" + "Users\\\\" + r"|[0-9a-f]{64}|\.(z64|n64|v64|rtz)\b"
        )
        self.assertIsNone(forbidden.search(src))


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    src = p.add_mutually_exclusive_group(required=True)
    src.add_argument("--self-test", action="store_true")
    src.add_argument("--samples", type=Path, nargs=PASSES)
    src.add_argument("--pid", type=int)
    src.add_argument("--game", help="unique prefix of a private panel identity")
    p.add_argument("--scene", choices=["play"], default="play")
    p.add_argument("--base", default="HEAD")
    p.add_argument("--seconds", type=int, choices=range(1, 11), default=3)
    p.add_argument("--max-load", type=float, default=DEFAULT_MAX_LOAD,
                   help="maximum 1-minute load average allowed for a quiet host (default: 4.0)")
    p.add_argument("--state-dir", type=Path, default=DEFAULT_STATE_DIR,
                   help="private output root for raw sample passes (outside git)")
    p.add_argument("--format", choices=["markdown", "json", "text"], default="markdown")
    p.add_argument("--json-out", type=Path, help="optional path to write structured JSON breakdown")
    p.add_argument("--markdown-out", type=Path, help="optional path to write markdown table report")
    p.add_argument("--no-demangle", action="store_true", help="skip c++filt demangling (useful for offline samples)")
    args = p.parse_args(argv)
    if args.self_test:
        return int(not unittest.TextTestRunner().run(unittest.defaultTestLoader.loadTestsFromTestCase(Tests)).wasSuccessful())
    if args.samples:
        result = summarize(args.samples, demangle=not args.no_demangle)
    else:
        if sys.platform != "darwin" or (args.pid is not None and args.pid <= 0):
            p.error("live sampling requires macOS and a positive process id")
        pre_host = quiet(args.max_load)
        root = args.state_dir.expanduser()
        root.mkdir(parents=True, exist_ok=True, mode=0o700)
        directory = Path(tempfile.mkdtemp(prefix="run-", dir=root))
        print(f"Raw evidence in {directory}", file=sys.stderr, flush=True)
        if args.game is not None:
            checks = [pre_host]
            with native_game(args, directory) as proc:
                # Sample until exit, retaining the last four complete windows. Never
                # infer a field boundary from a prior machine's playback speed.
                paths = []
                deadline = time.monotonic() + 480
                while proc.poll() is None:
                    if time.monotonic() >= deadline:
                        raise ValueError("replay timed out")
                    checks.append(quiet(args.max_load))
                    path = directory / f"sample-{len(paths)}.txt"
                    r = subprocess.run(["sample", str(proc.pid), str(args.seconds), "1", "-mayDie", "-file", path],
                                       capture_output=True, timeout=args.seconds + 10)
                    checks.append(quiet(args.max_load))
                    if proc.poll() is not None:
                        break
                    r.check_returncode()
                    paths.append(path)
                host = {
                    "pre": checks[0],
                    "post": checks[-1],
                    "max_load_1m_observed": max(c["load_1m"] for c in checks),
                    "cpus": checks[0]["cpus"],
                    "max_load": float(args.max_load),
                    "quiet_verified": True,
                }
                result = summarize(paths[-PASSES:], demangle=not args.no_demangle, host=host)
                result["window"] = "last four complete samples before end of verified replay"
            replay = json.loads((directory / "report.json").read_bytes())
            result["replay"] = {k: replay[k] for k in (
                "engine_sha", "play_native_instructions", "play_native_share", "instructions_per_field")}
        else:
            paths, host = capture(args.pid, directory, args.seconds, max_load=args.max_load)
            result = summarize(paths, demangle=not args.no_demangle, host=host)
        (directory / "samples.json").write_text(json.dumps(result, indent=2) + "\n")
        (directory / "report.md").write_text(format_markdown(result) + "\n")
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(result, indent=2) + "\n")
    if args.markdown_out:
        args.markdown_out.parent.mkdir(parents=True, exist_ok=True)
        args.markdown_out.write_text(format_markdown(result) + "\n")
    if args.format == "json":
        print(json.dumps(result, indent=2))
    elif args.format == "text":
        print(format_text(result))
    else:
        print(format_markdown(result))
    return 0


if __name__ == "__main__":
    os.umask(0o077)
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, subprocess.SubprocessError, RuntimeError) as error:
        print("hotspots:", error if isinstance(error, ValueError) else type(error).__name__, file=sys.stderr)
        sys.exit(2)
