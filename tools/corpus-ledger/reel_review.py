"""Read-only review of the corpus reel's pins and approvals, for the nightly report.

Pin clusters: open pins grouped by what a person saw (`group_key`), each pinned ROM joined to its
ledger row (stages, Stage D tier and blocker, signature) and to tonight's diag census (top unmodeled
ids, frozen registers), ranked by distinct ROMs. A sub-group of at least FILE_MIN_ROMS ROMs sharing a
signature is ready to file: the report writes a draft ticket and files nothing.

Approved drift: each approved frame against the library's current frame. Identical bytes are fine; a
perceptual match with other bytes is informational; a perceptual mismatch or a Stage D tier drop is a
regression candidate, attributed by the caller to the fn64 range since the approval.

Nothing here writes the reel's logs (docs/CORPUS-LEDGER.md#nightly).
"""
from __future__ import annotations

import hashlib
import os
import re
import shutil
import sys
from collections.abc import Callable
from pathlib import Path

REEL_TOOLS = Path(__file__).resolve().parent.parent / "corpus-reel"
FILE_MIN_ROMS = 3
# A 64-bit difference hash within this many bits is the same picture to a person: a common dHash
# cut-off. The reel's hash is luminance-only, so a hue-only change reads as a match.
PHASH_MATCH_BITS = 10
ROUTES = {"visual_bug": "render/runtime ticket", "press": "Stage D explorer rule", "expect": "oracle check",
          "note": "read"}
D_RANK = {"none": 0, "D0": 1, "D1": 2, "D2": 3}


def reel_modules():
    """The reel's own parsers, from the same tree as this file."""
    if str(REEL_TOOLS) not in sys.path:
        sys.path.insert(0, str(REEL_TOOLS))
    import approvals
    import library
    import pins
    return pins, approvals, library


def reel_root() -> Path:
    _, _, library = reel_modules()
    return Path(os.environ.get("FN64_NIGHTLY_REEL_ROOT") or library.DEFAULT_ROOT)


def ffmpeg() -> str | None:
    named = os.environ.get("FN64_REEL_FFMPEG")
    return named or shutil.which("ffmpeg") or next(
        (p for p in ("/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg") if Path(p).is_file()), None)


def group_key(pin, entry) -> tuple[str, ...]:
    """What a cluster's pins share: a visual bug's category; a press's button and the screen Stage D
    stopped on (its blocker); an expect pin's text, case- and space-folded; a note, nothing more."""
    p = pin.payload
    if pin.kind == "visual_bug":
        return ("visual_bug", p.category)
    if pin.kind == "press":
        return ("press", p.button, f"screen: {(entry.blocker if entry else None) or 'unknown'}")
    if pin.kind == "expect":
        return ("expect", " ".join(p.text.casefold().split()))
    return ("note",)


def shared_by(pin, entry, ledger_row: dict) -> str | None:
    """The signature a ticket would be about: the press screen for a press cluster, else the ledger's."""
    if pin.kind == "press":
        return f"screen: {(entry.blocker if entry else None) or 'unknown'}"
    return ledger_row.get("signature")


def pin_clusters(open_pins: list, entries: dict, ledger: dict[str, dict], diag: dict[str, dict]) -> list[dict]:
    """`entries`, `ledger` and `diag` are keyed by 12-hex ROM id. Clusters most-ROMs first; within
    each, `groups` split it by shared signature, and `ready` marks the ones to file."""
    clusters: dict[tuple, dict] = {}
    for pin in sorted(open_pins, key=lambda p: (p.created_at, p.id)):
        entry, row = entries.get(pin.rom_sha12), ledger.get(pin.rom_sha12, {})
        key = group_key(pin, entry)
        c = clusters.setdefault(key, {"key": key, "kind": pin.kind, "route": ROUTES[pin.kind], "pins": [], "roms": {}})
        c["pins"].append(pin)
        rom = c["roms"].setdefault(pin.rom_sha12, {
            "rom": pin.rom_sha12, "pins": [], "stages": row.get("stages"), "d_tier": entry.d_tier if entry else None,
            "blocker": entry.blocker if entry else None, "signature": row.get("signature"),
            "unmodeled": diag.get(pin.rom_sha12, {}).get("unmodeled", []),
            "frozen": diag.get(pin.rom_sha12, {}).get("frozen", []), "shared": shared_by(pin, entry, row)})
        rom["pins"].append({"pin": pin.id, "frame": pin.frame, "field": pin.field, "capture": pin.capture,
                            "fn64_sha": next((f.fn64_sha for f in (entry.frames if entry else []) if f.name == pin.frame), None)})
    out = []
    for c in clusters.values():
        groups: dict[str | None, list[str]] = {}
        for rom in c["roms"].values():
            groups.setdefault(rom["shared"], []).append(rom["rom"])
        c["groups"] = sorted(({"shared": s, "roms": r, "ready": s is not None and len(r) >= FILE_MIN_ROMS}
                              for s, r in groups.items()), key=lambda g: (-len(g["roms"]), g["shared"] or ""))
        c["roms"] = list(c["roms"].values())
        out.append(c)
    return sorted(out, key=lambda c: (-len(c["roms"]), -len(c["pins"]), c["key"]))


def cluster_label(c: dict) -> str:
    return " / ".join(c["key"])


def draft_ticket(c: dict, group: dict, night: str, sha: str) -> str:
    """A ticket draft for one ready group: ROMs by 12-hex id only, and no pin text, which can quote
    on-screen text or a title."""
    roms = [r for r in c["roms"] if r["rom"] in group["roms"]]
    kind = c["kind"].replace("_", " ")
    lines = [f"# {kind}: {' / '.join(c['key'][1:]) or c['kind']} on {len(roms)} ROMs", "",
             f"Route: {c['route']}. From the corpus reel's open pins, nightly {night} at main {sha[:12]}.",
             f"Shared: `{group['shared']}`.", "",
             "| ROM | pins | frames (field @ fn64) | stages | Stage D | blocker | top unmodeled | frozen |",
             "|---|---|---|---|---|---|---|---|"]
    for r in roms:
        frames = ", ".join(f"{p['frame']} ({p['field']} @ {(p['fn64_sha'] or '?')[:12]})" for p in r["pins"])
        lines.append(f"| {r['rom']} | {len(r['pins'])} | {frames} | {r['stages'] or '?'} | {r['d_tier'] or '-'} | "
                     f"{r['blocker'] or '-'} | {', '.join(r['unmodeled']) or '-'} | {', '.join(r['frozen']) or '-'} |")
    lines += ["", "Pin text is withheld here (it can quote game text); read it on the grid."]
    return "\n".join(lines) + "\n"


def approved_drift(approved: list, entries: dict, root: Path, phash: Callable[[Path], str] | None,
                   hamming: Callable[[str, str], int]) -> list[dict]:
    """Each approved frame's state: `unchanged`, `perceptual_match`, `perceptual_mismatch`, `changed`
    (bytes differ and no perceptual hash could be taken) or `missing`; `tier_drop` when the ROM's Stage
    D tier is now below the tier at approval; `candidate` when either says regression."""
    out = []
    for a in approved:
        entry = entries.get(a.rom_sha12)
        ref = entry.frame(a.frame) if entry else None
        path = root / ref.path if ref else None
        d = {"approval": a.id, "rom": a.rom_sha12, "frame": a.frame, "approved_fn64": a.fn64_sha,
             "current_fn64": ref.fn64_sha if ref else None, "distance": None,
             "tier": (a.d_tier, entry.d_tier if entry else None)}
        if path is None or not path.is_file():
            d["state"] = "missing"
        elif hashlib.sha256(path.read_bytes()).hexdigest() == a.content_sha256:
            d["state"] = "unchanged"
        elif phash is None:
            d["state"] = "changed"
        else:
            d["distance"] = hamming(phash(path), a.phash)
            d["state"] = "perceptual_match" if d["distance"] <= PHASH_MATCH_BITS else "perceptual_mismatch"
        then, now = d["tier"]
        d["tier_drop"] = then in D_RANK and now in D_RANK and D_RANK[now] < D_RANK[then]
        d["candidate"] = d["state"] == "perceptual_mismatch" or d["tier_drop"]
        out.append(d)
    return out


def ledger_rows(V, state, keys: dict[str, str]) -> dict[str, dict]:
    """Per 12-hex id, the latest-main stages and signature (`keys` maps id to the full ROM key)."""
    matrix = V.latest_matrix(state, list(keys.values()))
    out = {}
    for sha12, key in keys.items():
        cell = matrix.get(key) or {"stages": {}, "signature": None}
        passed = [s for s in ("A", "B", "C", "NU") if cell["stages"].get(s, (None,))[0] is True]
        tier = cell["stages"].get("D", (None,))[0]
        out[sha12] = {"stages": " ".join(passed + ([tier] if tier else [])) or "none", "signature": cell["signature"]}
    return out


def diag_by_rom(census_dir: Path, key_of: Callable[[str], str], work_kinds: tuple[str, ...], counter_names: dict,
                top: int = 2) -> dict[str, dict]:
    """Per 12-hex id, from one night's diag census files: its most-hit work-queue ids and its frozen
    registers (re-read only stale)."""
    import json

    out: dict[str, dict] = {}
    for path in sorted(census_dir.glob("*.json")) if census_dir.is_dir() else []:
        try:
            entries = json.loads(path.read_text())["entries"]
        except (ValueError, KeyError, TypeError):
            continue
        work = sorted((e for e in entries if e["kind"] in work_kinds), key=lambda e: (-int(e["count"]), e["id"]))
        counters: dict[str, dict[str, int]] = {}
        for e in entries:
            if e["kind"] == "counter_read":
                counters.setdefault(e["id"], {})[e["tag"]] = int(e["count"])
        frozen = [counter_names.get(i, i) for i, t in sorted(counters.items()) if t.get("stale") and not t.get("advanced")]
        out[key_of(path.stem)[:12]] = {"unmodeled": [_short(e["id"]) for e in work[:top]], "frozen": frozen}
    return out


def _short(text: str, limit: int = 60) -> str:
    text = re.sub(r"\s+", " ", text)
    return text if len(text) <= limit else text[:limit - 3] + "..."
