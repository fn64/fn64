#!/usr/bin/env python3
"""compat-registry -- validate docs/compat.toml, render docs/COMPATIBILITY.md, and
optionally run cold `gate-rom-recompile` sweeps against a local ROM directory.

Usage:
  python3 scripts/compat-registry.py            # check schema + doc freshness (CI)
  python3 scripts/compat-registry.py --write    # regenerate docs/COMPATIBILITY.md
  python3 scripts/compat-registry.py --sweep /path/to/roms [--bin /path/to/fn64-discover] [--only-untested] [--update]
"""

from __future__ import annotations

import argparse
import collections
import datetime
import os
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TOML_PATH = ROOT / "docs" / "compat.toml"
DOC_PATH = ROOT / "docs" / "COMPATIBILITY.md"

VALID_PRIORITIES = ("shipped", "p0", "p1", "p2", "benchmark")
VALID_EXTERNAL = ("none", "decomp_wip", "decomp_complete", "recomp_wip", "recomp_shipped")
VALID_DISCOVER = (
    "untested",
    "pass",
    "fail_outside_mappings",
    "fail_overlay_table",
    "fail_invalid_ranges",
    "fail_resident_split",
    "timeout",
    "fail_other",
)
VALID_BOOT = ("untested", "blocked", "boot_logos", "attract_3d", "playable")
VALID_WGPU = ("untested", "blocked", "live_vi", "playable")

REQUIRED_FIELDS = (
    "id",
    "name",
    "region",
    "engine",
    "ucode",
    "priority",
    "external_status",
    "external_project",
    "fn64_discover",
    "fn64_boot",
    "fn64_wgpu",
    "blocker",
    "last_verified",
    "notes",
)

EXTERNAL_LABELS = {
    "none": "None",
    "decomp_wip": "Decomp WIP",
    "decomp_complete": "Decomp complete",
    "recomp_wip": "Recomp WIP",
    "recomp_shipped": "Recomp shipped",
}

DISCOVER_LABELS = {
    "untested": "Untested",
    "pass": "Pass",
    "fail_outside_mappings": "Fail (OutsideAllMappings)",
    "fail_overlay_table": "Fail (NoUniqueAdmittedTable)",
    "fail_invalid_ranges": "Fail (InvalidRangeRelations)",
    "fail_resident_split": "Fail (InvalidResidentSplit)",
    "timeout": "Timeout (90s debug)",
    "fail_other": "Fail (other)",
}

BOOT_LABELS = {
    "untested": "Untested",
    "blocked": "Blocked",
    "boot_logos": "Logos",
    "attract_3d": "3D Attract",
    "playable": "Playable",
}

WGPU_LABELS = {
    "untested": "Untested",
    "blocked": "Blocked",
    "live_vi": "Live VI",
    "playable": "Playable",
}

PRIORITY_HEADINGS = {
    "shipped": "Flagship Showcase",
    "p0": "Priority 0 — Immediate Queue (Fast Proofs & AKI Family)",
    "p1": "Priority 1 — High-Demand Underserved Titles",
    "p2": "Priority 2 — Complex / Later Engine Families",
    "benchmark": "Ecosystem Benchmarks (External Recomp/Decomp Exists)",
}


def load_registry() -> list[dict]:
    data = tomllib.loads(TOML_PATH.read_text(encoding="utf-8"))
    if data.get("schema_version") != 1:
        raise ValueError(f"unsupported schema_version: {data.get('schema_version')!r}")
    titles = data.get("title", [])
    seen_ids: set[str] = set()
    errors: list[str] = []
    for idx, entry in enumerate(titles):
        for field in REQUIRED_FIELDS:
            if field not in entry:
                errors.append(f"title[{idx}] missing required field {field!r}")
        cid = entry.get("id", "")
        if len(cid) != 4 or not cid.isalnum():
            errors.append(f"title[{idx}] invalid 4-char cart id {cid!r}")
        if cid in seen_ids:
            errors.append(f"duplicate cart id {cid!r}")
        seen_ids.add(cid)
        if entry.get("priority") not in VALID_PRIORITIES:
            errors.append(f"{cid}: invalid priority {entry.get('priority')!r}")
        if entry.get("external_status") not in VALID_EXTERNAL:
            errors.append(f"{cid}: invalid external_status {entry.get('external_status')!r}")
        if entry.get("fn64_discover") not in VALID_DISCOVER:
            errors.append(f"{cid}: invalid fn64_discover {entry.get('fn64_discover')!r}")
        if entry.get("fn64_boot") not in VALID_BOOT:
            errors.append(f"{cid}: invalid fn64_boot {entry.get('fn64_boot')!r}")
        if entry.get("fn64_wgpu") not in VALID_WGPU:
            errors.append(f"{cid}: invalid fn64_wgpu {entry.get('fn64_wgpu')!r}")
    if errors:
        raise ValueError("compat.toml validation failed:\n  " + "\n  ".join(errors))
    return titles


def render_markdown(titles: list[dict]) -> str:
    total = len(titles)
    tested_discover = [t for t in titles if t["fn64_discover"] != "untested"]
    passed_discover = [t for t in titles if t["fn64_discover"] == "pass"]
    live_wgpu = [t for t in titles if t["fn64_wgpu"] in ("live_vi", "playable")]
    no_ext_recomp = [t for t in titles if t["external_status"] not in ("recomp_shipped", "decomp_complete")]

    pass_rate = (
        f"{len(passed_discover)}/{len(tested_discover)} ({100.0 * len(passed_discover) / len(tested_discover):.0f}%)"
        if tested_discover
        else "0/0"
    )

    lines = [
        "# N64 Title Compatibility & Recompilation Tracker",
        "",
        "<!-- Generated by `python3 scripts/compat-registry.py --write` from `docs/compat.toml`. Do not edit by hand. -->",
        "",
        "Single source of truth tracking N64 titles across:",
        "- **External ecosystem status** (whether a native PC recompilation or complete decompilation already exists)",
        "- **fn64 cold discovery/recompilation** (`fn64-discover gate-rom-recompile`, zero per-game config)",
        "- **fn64 live boot & `fn64-render-wgpu` rendering**",
        "",
        "Edit [`docs/compat.toml`](compat.toml) and run `python3 scripts/compat-registry.py --write` to update this table.",
        "",
        "## Summary",
        "",
        "| Metric | Count |",
        "|---|---|",
        f"| Tracked titles | **{total}** |",
        f"| Without shipped external recomp/decomp | **{len(no_ext_recomp)}** |",
        f"| Cold `gate-rom-recompile` pass rate (of tested) | **{pass_rate}** |",
        f"| Live `fn64-render-wgpu` VI/playable | **{len(live_wgpu)}** |",
        "",
    ]

    # Blocker breakdown if any failures recorded
    fail_counts = collections.Counter(
        t["fn64_discover"]
        for t in titles
        if t["fn64_discover"].startswith("fail_") or t["fn64_discover"] == "timeout"
    )
    if fail_counts:
        lines.append("### Cold Discovery Blocker Breakdown")
        lines.append("")
        lines.append("| Blocker Class | Titles |")
        lines.append("|---|---|")
        for kind, count in fail_counts.most_common():
            lines.append(f"| `{DISCOVER_LABELS[kind]}` | {count} |")
        lines.append("")

    for prio in VALID_PRIORITIES:
        group = [t for t in titles if t["priority"] == prio]
        if not group:
            continue
        lines.append(f"## {PRIORITY_HEADINGS[prio]}")
        lines.append("")
        lines.append("| Cart | Title | Engine / uCode | External Ecosystem | fn64 Discover | fn64 Boot | fn64 wgpu | Blocker / Notes |")
        lines.append("|---|---|---|---|---|---|---|---|")
        for t in group:
            ext = EXTERNAL_LABELS[t["external_status"]]
            if t["external_project"]:
                ext = f"{ext} ({t['external_project']})"
            detail = t["blocker"] if t["blocker"] else t["notes"]
            lines.append(
                f"| `{t['id']}` | {t['name']} | {t['engine']} / `{t['ucode']}` | {ext} "
                f"| {DISCOVER_LABELS[t['fn64_discover']]} | {BOOT_LABELS[t['fn64_boot']]} "
                f"| {WGPU_LABELS[t['fn64_wgpu']]} | {detail} |"
            )
        lines.append("")

    return "\n".join(lines).rstrip() + "\n"


def normalize_rom_to_z64(src: Path, tmp_dir: Path) -> tuple[str, Path]:
    """Read header, return (4-char cart ID, path to big-endian .z64 file)."""
    raw_hdr = bytearray(src.read_bytes()[:64])
    magic = bytes(raw_hdr[:4])
    if magic == b"\x80\x37\x12\x40":
        return raw_hdr[0x3B:0x3F].decode("ascii", "replace"), src
    if magic == b"\x40\x12\x37\x80":
        for i in range(0, 64, 4):
            raw_hdr[i:i + 4] = raw_hdr[i:i + 4][::-1]
        cid = raw_hdr[0x3B:0x3F].decode("ascii", "replace")
        dst = tmp_dir / f"{cid}.z64"
        if not dst.exists():
            data = bytearray(src.read_bytes())
            for i in range(0, len(data), 4):
                data[i:i + 4] = data[i:i + 4][::-1]
            dst.write_bytes(data)
        return cid, dst
    if magic == b"\x37\x80\x40\x12":
        for i in range(0, 64, 2):
            raw_hdr[i:i + 2] = raw_hdr[i:i + 2][::-1]
        cid = raw_hdr[0x3B:0x3F].decode("ascii", "replace")
        dst = tmp_dir / f"{cid}.z64"
        if not dst.exists():
            data = bytearray(src.read_bytes())
            for i in range(0, len(data), 2):
                data[i:i + 2] = data[i:i + 2][::-1]
            dst.write_bytes(data)
        return cid, dst
    return "", src


def classify_failure(stderr: str) -> tuple[str, str]:
    for line in stderr.splitlines():
        if "OutsideAllMappings" in line:
            return "fail_outside_mappings", line.strip()[:140]
        if "NoUniqueAdmittedTable" in line:
            return "fail_overlay_table", line.strip()[:140]
        if "InvalidRangeRelations" in line:
            return "fail_invalid_ranges", line.strip()[:140]
        if "InvalidResidentSplit" in line:
            return "fail_resident_split", line.strip()[:140]
    last = next((l.strip() for l in reversed(stderr.splitlines()) if l.strip()), "unknown failure")
    return "fail_other", last[:140]


def run_sweep(titles: list[dict], rom_dir: Path, discover_bin: Path, only_untested: bool, timeout_s: int) -> dict[str, tuple[str, str]]:
    if not discover_bin.exists():
        raise FileNotFoundError(f"fn64-discover binary not found at {discover_bin}; build it first")

    # Index local ROMs by cart ID (preferring .z64 and non-"copy"/"Unlocked" files)
    rom_by_id: dict[str, Path] = {}
    candidates = sorted(
        p for p in rom_dir.iterdir()
        if p.is_file() and p.suffix.lower() in (".z64", ".n64", ".v64")
        and "copy" not in p.name.lower()
        and "unlocked" not in p.name.lower()
        and "starrcade" not in p.name.lower()
    )
    for p in candidates:
        raw = bytearray(p.read_bytes()[:64])
        if len(raw) < 64:
            continue
        magic = bytes(raw[:4])
        if magic == b"\x40\x12\x37\x80":
            for i in range(0, 64, 4):
                raw[i:i + 4] = raw[i:i + 4][::-1]
        elif magic == b"\x37\x80\x40\x12":
            for i in range(0, 64, 2):
                raw[i:i + 2] = raw[i:i + 2][::-1]
        elif magic != b"\x80\x37\x12\x40":
            continue
        cid = raw[0x3B:0x3F].decode("ascii", "replace")
        # Prefer .z64 over .n64/.v64
        if cid not in rom_by_id or (p.suffix.lower() == ".z64" and rom_by_id[cid].suffix.lower() != ".z64"):
            rom_by_id[cid] = p

    results: dict[str, tuple[str, str]] = {}
    with tempfile.TemporaryDirectory(prefix="fn64-compat-sweep-") as td:
        tmp_dir = Path(td)
        for t in titles:
            cid = t["id"]
            if only_untested and t["fn64_discover"] != "untested":
                continue
            src = rom_by_id.get(cid)
            if src is None:
                print(f"[SKIP] {cid} ({t['name']}): not in {rom_dir}")
                continue
            _, z64_path = normalize_rom_to_z64(src, tmp_dir)
            env = os.environ.copy()
            env["FN64_DISCOVER_ROM"] = str(z64_path)
            env["RUSTC_WRAPPER"] = ""
            try:
                proc = subprocess.run(
                    [str(discover_bin), "gate-rom-recompile"],
                    cwd=ROOT,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=timeout_s,
                )
            except subprocess.TimeoutExpired:
                results[cid] = ("fail_other", f"timed out after {timeout_s}s")
                print(f"[TIME] {cid} ({t['name']}): timeout {timeout_s}s")
                continue
            if proc.returncode == 0:
                results[cid] = ("pass", "")
                print(f"[PASS] {cid} ({t['name']})")
            else:
                cls, msg = classify_failure(proc.stderr + "\n" + proc.stdout)
                results[cid] = (cls, msg)
                print(f"[FAIL] {cid} ({t['name']}): {cls} -- {msg}")
    return results


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--write", action="store_true", help="Regenerate docs/COMPATIBILITY.md")
    parser.add_argument("--sweep", type=Path, help="Run cold gate-rom-recompile over matching ROMs in DIR")
    parser.add_argument("--bin", type=Path, default=ROOT / "target" / "debug" / "fn64-discover")
    parser.add_argument("--only-untested", action="store_true")
    parser.add_argument("--timeout", type=int, default=60)
    args = parser.parse_args()

    titles = load_registry()
    if args.sweep:
        run_sweep(titles, args.sweep, args.bin, args.only_untested, args.timeout)
        return 0

    rendered = render_markdown(titles)
    if args.write:
        DOC_PATH.write_text(rendered, encoding="utf-8")
        print(f"compat-registry: wrote {DOC_PATH.relative_to(ROOT)} ({len(titles)} titles)")
        return 0

    if not DOC_PATH.exists() or DOC_PATH.read_text(encoding="utf-8") != rendered:
        print(
            "compat-registry: docs/COMPATIBILITY.md is stale -- run `python3 scripts/compat-registry.py --write`",
            file=sys.stderr,
        )
        return 1
    print(f"compat-registry: clean ({len(titles)} titles)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
