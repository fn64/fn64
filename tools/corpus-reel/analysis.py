"""Local frame analysis for the grid: the best frame to show, automatic flags, and title-screen detection.

Everything here reads frames the grid already has (no capture work) and writes only under the private
reel root: `<root>/analysis/frames.json` (a 64 by 48 grayscale thumbnail per frame, keyed by the image's
size and mtime) and `<root>/analysis/ocr.json` (the text Vision read off each frame, so it is read once).
Recognized text can quote on-screen titles, so none of it is for git; the library index gets only scores,
the generic phrases that matched and frame names.

Representative frame. A frame is uniform when nearly every pixel sits within a few levels of the median;
a frame with any non-uniform sibling is never the tile's picture. The non-uniform frames are ranked as
title candidates: 70% the text score (generic phrases and the header name) and 30% a look-only heuristic,
a frame that holds still (little change against its neighbours in the strip), is rich (histogram
entropy and edge strength, so a small logo on black is not) and comes after the first frames. The top
candidate is the tile's picture; the top three, with a high, medium or low confidence, go to the grid's
title review. Near-identical frames count once.

Auto flags (shown as `auto` pins, never written to the pin log):
    bottom_half_blank  the picture stops at about the middle of the frame and everything below is one level
    static             the last frames of the filmstrip are the same picture

Title screens. Each non-uniform frame is read with Apple's Vision framework (`ocr.swift`, compiled once
with the system `swiftc`) and scored against the ROM header's internal name and a data file of common
title phrases (`title_phrases.json`). Both thresholds were set against the human labels in
`calibrate()`'s report.
"""
from __future__ import annotations

import base64
import difflib
import hashlib
import json
import math
import re
import shutil
import statistics
import subprocess
import sys
from dataclasses import asdict, dataclass, field, replace
from pathlib import Path
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import library  # noqa: E402

HERE = Path(__file__).resolve().parent
W, H = 64, 48
UNIFORM_TOL = 8  # gray levels around the median that count as "the same"
UNIFORM_SHARE = 0.97  # share of pixels inside that band for a uniform frame
BOTTOM_START = 0.62  # rows from here down must be one level for bottom_half_blank
CUT_LOW, CUT_HIGH = 0.40, 0.62  # where the last row of picture may sit
BOTTOM_TOP_STD = 15.0  # the top 40% must have this much spread to count as picture
BOTTOM_MIN_HITS, BOTTOM_MIN_SHARE = 2, 0.30  # frames of the filmstrip that must show the cut
STATIC_MIN_FRAMES = 3
STATIC_MAX_DIFF = 1.0  # mean absolute gray difference between neighbouring frames, of 255
STABLE_SCALE = 30.0  # a frame differing this much (of 255) from both neighbours does not hold still
RICH_LOW, RICH_HIGH = 2.0, 6.0  # info() at or below the first is plain, at or above the second is full
HEURISTIC_WEIGHTS = (0.3, 0.5, 0.2)  # stable, rich, late
TEXT_WEIGHT = 0.7  # share of a candidate's score that comes from the recognized text
DUPLICATE_DIFF = 6.0  # frames closer than this are one screen
CANDIDATES = 3
HIGH_RICH, HIGH_STABLE, STRONG_TEXT = 0.4, 0.5, 0.9  # high: not a bare logo, and either text this strong or a frame that holds still
SOFT_TEXT, SOFT_LOOK = 0.3, 0.7  # weaker text with a title-like look is medium
NAME_MIN_CHARS = 4
NAME_MIN_HEIGHT = 0.04  # a line this tall (of the frame height) can carry the game's name; fine print cannot
STAND_ALONE_SLACK = 6  # characters a line may have beyond the phrase it matches
WALL_LINES, WALL_CHARS = 9, 200  # a screen of this much text is a legal page or credits, not a title
LEGAL_SUPPORT_FROM, LEGAL_SUPPORT = 0.4, 0.2
NEGATIVE_CAP = 0.4
NAME_MIN_SHARE = 0.6  # share of the header name a frame's text must contain
FUZZY_MIN = 0.8
TITLE_THRESHOLD = 0.6
PHRASES_PATH = HERE / "title_phrases.json"
OCR_SOURCE = HERE / "ocr.swift"


# --- gray thumbnails and per-frame statistics ---------------------------------------------------

def gray_cmd(ffmpeg: str, src: Path) -> list[str]:
    return [ffmpeg, "-v", "error", "-i", str(src), "-frames:v", "1", "-vf", f"scale={W}:{H}:flags=area,format=gray", "-f", "rawvideo", "-"]


def decode_gray(ffmpeg: str, src: Path) -> bytes:
    run = subprocess.run(["nice", "-n", "10", *gray_cmd(ffmpeg, src)], capture_output=True, timeout=60)
    if run.returncode != 0 or len(run.stdout) != W * H:
        raise ValueError(f"could not decode {src.name}: {run.stderr.decode(errors='replace').strip()[-120:]}")
    return run.stdout


def rows(gray: bytes, start: float = 0.0, stop: float = 1.0) -> bytes:
    return gray[int(start * H) * W:int(stop * H) * W]


def share_within(pixels: bytes, level: float, tol: int = UNIFORM_TOL) -> float:
    return sum(1 for v in pixels if abs(v - level) <= tol) / len(pixels) if pixels else 1.0


def is_uniform(gray: bytes) -> bool:
    return share_within(gray, statistics.median(gray)) >= UNIFORM_SHARE


def entropy(gray: bytes, bins: int = 32) -> float:
    counts = [0] * bins
    for v in gray:
        counts[v * bins // 256] += 1
    return -sum(c / len(gray) * math.log2(c / len(gray)) for c in counts if c)


def gradient(gray: bytes) -> float:
    total = 0
    for y in range(H - 1):
        base = y * W
        for x in range(W - 1):
            total += abs(gray[base + x] - gray[base + x + 1]) + abs(gray[base + x] - gray[base + W + x])
    return total / (2 * (W - 1) * (H - 1))


def info(gray: bytes) -> float:
    """How much there is to look at: histogram entropy (bits, of 5) plus edge strength, capped."""
    return entropy(gray) + min(gradient(gray), 30.0) / 10.0


def diff(a: bytes, b: bytes) -> float:
    return sum(abs(x - y) for x, y in zip(a, b)) / len(a)


def cut_profile(gray: bytes) -> tuple[float, float]:
    """(share of the frame's height where the picture ends, share of the lower rows at the background level)."""
    background = statistics.median(rows(gray, 0.5, 1.0))
    last = -1
    for y in range(H):
        if sum(1 for v in gray[y * W:(y + 1) * W] if abs(v - background) > 10) >= 2:
            last = y
    return (last + 1) / H, share_within(rows(gray, BOTTOM_START), background, 10)


def bottom_half_blank_frame(gray: bytes) -> bool:
    """The picture ends near the middle of the frame, below it is one level, and above it there is something to see."""
    ends, lower_flat = cut_profile(gray)
    return CUT_LOW <= ends <= CUT_HIGH and lower_flat >= UNIFORM_SHARE and statistics.pstdev(rows(gray, 0, 0.4)) >= BOTTOM_TOP_STD


def bottom_half_blank(grays: list[bytes]) -> list[int]:
    """Indexes of the filmstrip frames showing the cut when enough of the strip does, else none."""
    hits = [i for i, g in enumerate(grays) if bottom_half_blank_frame(g)]
    if grays and len(hits) >= min(2, len(grays)) and len(hits) / len(grays) >= BOTTOM_MIN_SHARE:
        return hits
    return []


def static_strip(grays: list[bytes]) -> float | None:
    """The largest difference between neighbouring frames of the strip's later half (at least three
    frames), or None when the strip is too short to say."""
    if len(grays) < STATIC_MIN_FRAMES:
        return None
    tail = grays[-max(STATIC_MIN_FRAMES, math.ceil(len(grays) / 2)):]
    return max(diff(a, b) for a, b in zip(tail, tail[1:]))


@dataclass(frozen=True)
class Candidate:
    frame: str
    score: float  # the combined text and look score, 0 to 1
    text: float  # the recognized-text score alone
    stable: float  # 1: the frame is the same as a neighbour in the strip
    rich: float  # 1: full of detail, 0: plain or a small logo on black

    def to_dict(self) -> dict:
        return {"frame": self.frame, "score": self.score, "text": self.text, "stable": self.stable, "rich": self.rich}


def clamp01(x: float) -> float:
    return min(1.0, max(0.0, x))


def look_scores(names: list[str], grays: dict[str, bytes], index: int) -> tuple[float, float, float]:
    """(stable, rich, late) of the frame at `index` of the strip, each 0 to 1."""
    gray = grays[names[index]]
    neighbours = [grays[names[j]] for j in (index - 1, index + 1) if 0 <= j < len(names)]
    stable = clamp01(1 - min(diff(gray, g) for g in neighbours) / STABLE_SCALE) if neighbours else 0.5
    rich = clamp01((info(gray) - RICH_LOW) / (RICH_HIGH - RICH_LOW))
    late = index / (len(names) - 1) if len(names) > 1 else 1.0
    return stable, rich, late


def rank_candidates(names: list[str], grays: dict[str, bytes], text_scores: dict[str, float]) -> list[Candidate]:
    """The non-uniform frames best first, a screen that repeats counted once (its later copy)."""
    ws, wr, wl = HEURISTIC_WEIGHTS
    ranked = []
    for i, name in enumerate(names):
        if is_uniform(grays[name]):
            continue
        stable, rich, late = look_scores(names, grays, i)
        text = text_scores.get(name, 0.0)
        ranked.append((TEXT_WEIGHT * text + (1 - TEXT_WEIGHT) * (ws * stable + wr * rich + wl * late), i, Candidate(name, 0.0, text, stable, rich)))
    ranked.sort(key=lambda r: (-r[0], -r[1]))
    kept: list[tuple[float, int, Candidate]] = []
    for item in ranked:
        if all(diff(grays[item[2].frame], grays[k[2].frame]) >= DUPLICATE_DIFF for k in kept):
            kept.append(item)
    return [replace(c, score=round(score, 3), text=round(c.text, 3), stable=round(c.stable, 3), rich=round(c.rich, 3)) for score, _, c in kept]


def confidence(top: Candidate | None, threshold: float) -> str | None:
    """high: the text reads as a title, the frame has detail, and the text is strong or the frame holds
    still. medium: the text reads as a title, or weaker text with a title-like look. low: a guess.
    None: no frame to look at."""
    if top is None:
        return None
    if top.text >= threshold:
        return "high" if top.rich >= HIGH_RICH and (top.text >= STRONG_TEXT or top.stable >= HIGH_STABLE) else "medium"
    return "medium" if top.text >= SOFT_TEXT and (top.stable + top.rich) / 2 >= SOFT_LOOK else "low"


# --- title text --------------------------------------------------------------------------------

def compact(text: str) -> str:
    """Lowercase letters, digits and the copyright sign, nothing else: OCR spacing and punctuation are noise."""
    return "".join(c for c in text.lower() if c.isalnum() or c == "©")


GROUP_CAPS = {"strong": 1.0, "menu": 0.8, "legal": 0.4, "negative": 1.0}


@dataclass(frozen=True)
class Phrase:
    text: str
    weight: float
    group: str

    @property
    def key(self) -> str:
        return compact(self.text)


def load_phrases(path: Path = PHRASES_PATH) -> list[Phrase]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if data.get("schema") != "fn64.corpus-reel.title-phrases.v1":
        raise ValueError(f"{path} has schema {data.get('schema')!r}")
    phrases = [Phrase(p["text"], float(p["weight"]), p["group"]) for p in data["phrases"]]
    unknown = sorted({p.group for p in phrases} - set(GROUP_CAPS))
    if unknown:
        raise ValueError(f"{path} has unknown phrase group {unknown[0]!r}")
    return phrases


def fuzzy_in(needle: str, haystack: str, minimum: float = FUZZY_MIN) -> bool:
    """`needle` appears in `haystack`, allowing OCR slips: a window of about its length matches closely."""
    if len(needle) < 2:
        return needle in haystack
    if needle in haystack:
        return True
    if len(needle) < 5:
        return False
    for width in (len(needle) - 1, len(needle), len(needle) + 1):
        for start in range(0, max(len(haystack) - width, 0) + 1):
            if difflib.SequenceMatcher(None, needle, haystack[start:start + width]).ratio() >= minimum:
                return True
    return False


@dataclass(frozen=True)
class TitleScore:
    score: float
    phrases: tuple[str, ...]  # the generic phrases that matched
    name_share: float  # share of the header name the frame's text contains

    @property
    def why(self) -> str:
        parts = ([f"name {self.name_share:.0%}"] if self.name_share else []) + list(self.phrases)
        return ", ".join(parts)


def title_score(lines: list[dict], header_name: str, phrases: list[Phrase]) -> TitleScore:
    """Score one frame's recognized text lines (dicts with `text` and `h`, the line height as a share of the frame)."""
    keys = [compact(line["text"]) for line in lines]
    if len(lines) >= WALL_LINES or sum(map(len, keys)) >= WALL_CHARS:
        return TitleScore(0.0, (), 0.0)

    def standing_alone(p: Phrase) -> bool:
        return any(fuzzy_in(p.key, k) and len(k) <= len(p.key) + STAND_ALONE_SLACK for k in keys)

    matched = tuple(p.text for p in phrases if (standing_alone(p) if p.group in ("strong", "menu") else fuzzy_in(p.key, "".join(keys))))
    by_group = {g: min(GROUP_CAPS[g], sum(p.weight for p in phrases if p.group == g and p.text in matched)) for g in GROUP_CAPS}
    phrase_score = min(1.0, by_group["strong"] + by_group["menu"])
    big = "".join(k for k, line in zip(keys, lines) if line["h"] >= NAME_MIN_HEIGHT)
    name = compact(header_name)
    share = 0.0
    if len(name) >= NAME_MIN_CHARS and big:
        found = difflib.SequenceMatcher(None, name, big, autojunk=False).find_longest_match(0, len(name), 0, len(big)).size
        share = found / len(name) if found / len(name) >= NAME_MIN_SHARE else 0.0
    score = max(phrase_score, 0.7 * share) + 0.3 * min(phrase_score, share)
    if score >= LEGAL_SUPPORT_FROM and by_group["legal"]:
        score += LEGAL_SUPPORT
    if by_group["negative"]:
        score = min(score, NEGATIVE_CAP)
    return TitleScore(round(min(1.0, score), 3), matched, round(share, 3))


# --- the OCR runner ----------------------------------------------------------------------------

def compile_ocr(root: Path, swiftc: str | None = None) -> Path:
    """The Vision wrapper compiled with the system Swift toolchain, cached by source hash under `<root>/bin`."""
    swiftc = swiftc or shutil.which("swiftc")
    if not swiftc:
        raise RuntimeError("no swiftc on PATH: title-screen detection needs the macOS Swift toolchain")
    digest = hashlib.sha256(OCR_SOURCE.read_bytes()).hexdigest()[:12]
    out = library.store.private_dir(root / "bin") / f"ocr-{digest}"
    if not out.is_file():
        tmp = out.with_name(out.name + ".part")
        run = subprocess.run(["nice", "-n", "10", swiftc, "-O", str(OCR_SOURCE), "-o", str(tmp)], capture_output=True, text=True, timeout=600)
        if run.returncode != 0:
            tmp.unlink(missing_ok=True)
            raise RuntimeError(f"swiftc failed: {run.stderr.strip()[-300:]}")
        tmp.replace(out)
    return out


def run_ocr(binary: Path, paths: list[Path]) -> dict[str, list[dict]]:
    """Text lines per image path, from one run of the compiled wrapper."""
    run = subprocess.run(["nice", "-n", "10", str(binary)], input="\n".join(map(str, paths)) + "\n", capture_output=True, text=True, timeout=3600)
    if run.returncode != 0:
        raise RuntimeError(f"ocr exited {run.returncode}: {run.stderr.strip()[-300:]}")
    out = {}
    for line in run.stdout.splitlines():
        record = json.loads(line)
        if "error" in record:
            raise RuntimeError(f"ocr could not read {Path(record['path']).name}: {record['error']}")
        out[record["path"]] = record["lines"]
    return out


# --- the cache ---------------------------------------------------------------------------------

def signature(path: Path) -> list[int]:
    st = path.stat()
    return [st.st_mtime_ns, st.st_size]


class Cache:
    """A JSON file of per-frame results keyed by the frame's path under the root and the image's signature."""

    def __init__(self, path: Path):
        self.path = path
        self.data: dict[str, dict] = json.loads(path.read_text()) if path.is_file() else {}

    def get(self, rel: str, sig: list[int]) -> dict | None:
        item = self.data.get(rel)
        return item if item and item["sig"] == sig else None

    def put(self, rel: str, sig: list[int], **value) -> None:
        self.data[rel] = {"sig": sig, **value}

    def save(self) -> None:
        library.store.private_dir(self.path.parent)
        library.store.write_private(self.path, json.dumps(self.data, sort_keys=True))


# --- the analysis pass -------------------------------------------------------------------------

@dataclass(frozen=True)
class AutoFlag:
    flag: str  # bottom_half_blank or static
    frame: str
    score: float
    note: str

    def to_dict(self) -> dict:
        return {"flag": self.flag, "frame": self.frame, "score": self.score, "note": self.note}


@dataclass(frozen=True)
class RomAnalysis:
    rep_frame: str | None
    rep_reason: str
    title_detected: bool | None  # None: not analysed (no OCR available)
    title_frame: str | None
    title_score: float
    title_why: str
    auto_flags: list[AutoFlag]
    title_confidence: str | None = None  # high, medium or low; None when there is no content frame
    title_candidates: list[dict] = field(default_factory=list)  # the top Candidate dicts, best first


def analyze_rom(frames: list[tuple[str, bytes]], header_name: str, ocr: dict[str, list[dict]] | None, phrases: list[Phrase],
                threshold: float = TITLE_THRESHOLD) -> RomAnalysis:
    """`frames` in time order as (name, gray); `ocr` maps frame name to its text lines, or None when OCR did not run."""
    if not frames:
        return RomAnalysis(None, "no frame", None, None, 0.0, "", [], None, [])
    names = [n for n, _ in frames]
    grays = dict(frames)
    scores: dict[str, TitleScore] = {}
    if ocr is not None:
        scores = {n: title_score(ocr[n], header_name, phrases) for n in names if n in ocr and not is_uniform(grays[n])}
    best = max(scores, key=lambda n: (scores[n].score, names.index(n)), default=None)
    detected = None if ocr is None else bool(best and scores[best].score >= threshold)
    ranked = rank_candidates(names, grays, {n: sc.score for n, sc in scores.items()})
    top = ranked[0] if ranked else None
    level = confidence(top, threshold)
    rep = top.frame if top else None
    reason = "no content frame" if top is None else "title screen" if level in ("high", "medium") else "best guess"
    flags: list[AutoFlag] = []
    strip = [g for _, g in frames]
    hits = bottom_half_blank(strip)
    if hits:
        flags.append(AutoFlag("bottom_half_blank", names[hits[-1]], round(len(hits) / len(strip), 2),
                              f"{len(hits)} of {len(strip)} frames end near the middle with a flat bottom"))
    largest = static_strip(strip)
    if largest is not None and largest <= STATIC_MAX_DIFF:
        flags.append(AutoFlag("static", names[-1], round(largest, 2), f"the last {max(STATIC_MIN_FRAMES, math.ceil(len(strip) / 2))} frames differ by at most {largest:.2f} of 255"))
    title = top.frame if detected and top else None
    return RomAnalysis(rep, reason, detected, title, scores[title].score if title in scores else 0.0,
                       scores[title].why if title in scores else "", flags, level, [c.to_dict() for c in ranked[:CANDIDATES]])


def frame_order(entry: library.LibraryEntry) -> list[library.FrameRef]:
    """The filmstrip in time order: by VI field, then by name for frames of one field."""
    return sorted(entry.frames, key=lambda f: (f.field, f.name))


def analyze_library(entries: list[library.LibraryEntry], root: Path, ffmpeg: str, header_names: dict[str, str], log: Callable[[str], None] = print,
                    ocr_binary: Path | None = None) -> dict[str, RomAnalysis]:
    """Analysis per ROM key. Gray thumbnails and OCR text are cached; only frames not seen before are read."""
    phrases = load_phrases()
    gray_cache = Cache(root / "analysis" / "frames.json")
    ocr_cache = Cache(root / "analysis" / "ocr.json")
    grays: dict[tuple[str, str], bytes] = {}
    fresh = 0
    for entry in entries:
        for ref in entry.frames:
            sig = signature(root / ref.path)
            cached = gray_cache.get(ref.path, sig)
            if cached is None:
                library.wait_for_load()
                gray_cache.put(ref.path, sig, gray=base64.b64encode(decode_gray(ffmpeg, root / ref.path)).decode())
                fresh += 1
                cached = gray_cache.data[ref.path]
            grays[(entry.key, ref.name)] = base64.b64decode(cached["gray"])
    gray_cache.save()
    log(f"frame thumbnails: {fresh} new of {len(grays)}")
    ocr_ready = ocr_binary is not None
    todo = [(entry, ref) for entry in entries for ref in entry.frames
            if not is_uniform(grays[(entry.key, ref.name)]) and ocr_cache.get(ref.path, signature(root / ref.path)) is None]
    if todo and ocr_ready:
        log(f"reading text off {len(todo)} frames")
        read = run_ocr(ocr_binary, [root / ref.path for _, ref in todo])
        for _, ref in todo:
            ocr_cache.put(ref.path, signature(root / ref.path), lines=[{"text": line["text"], "h": round(line["h"], 3)} for line in read[str(root / ref.path)]])
        ocr_cache.save()
    out: dict[str, RomAnalysis] = {}
    for entry in entries:
        order = frame_order(entry)
        ocr = None
        if ocr_ready:
            ocr = {ref.name: ocr_cache.data[ref.path]["lines"] for ref in order if ref.path in ocr_cache.data}
        out[entry.key] = analyze_rom([(ref.name, grays[(entry.key, ref.name)]) for ref in order], header_names.get(entry.key, ""), ocr, phrases)
    return out


# --- calibration against human labels ----------------------------------------------------------

def mentions(payload: dict, *words: str) -> bool:
    text = " ".join(str(v) for v in payload.values() if isinstance(v, str)).lower()
    return any(w in text for w in words)


def pr(truth: set[str], predicted: set[str], universe: set[str]) -> dict:
    tp = truth & predicted
    return {"truth": len(truth), "predicted": len(predicted), "true_positive": len(tp),
            "recall": round(len(tp) / len(truth), 3) if truth else None,
            "precision_on_labelled": round(len(tp) / len(predicted & (truth | universe)), 3) if predicted & (truth | universe) else None,
            "missed": sorted(truth - predicted), "not_labelled_hits": sorted(predicted - truth - universe)}


def title_frame_report(entries: list[library.LibraryEntry], pins: list, labels: list) -> dict:
    """How the ranked candidates and their confidence fare against the person's frames: a pin note saying "title"
    and the review's labels (a label overrides a pin on the same ROM; `none` means no candidate was the title)."""
    truth: dict[str, str | None] = {p.rom_sha12: p.frame for p in pins if p.kind == "note" and mentions(vars_of(p), "title")}
    truth.update({label.rom_sha12: label.frame for label in labels})
    buckets: dict[str, dict[str, int]] = {}
    for e in entries:
        if e.id not in truth or not e.title_candidates:
            continue
        frames = [c["frame"] for c in e.title_candidates]
        b = buckets.setdefault(e.title_confidence or "none", {"labelled": 0, "top1": 0, "top3": 0, "no_title_among_candidates": 0})
        b["labelled"] += 1
        b["top1"] += bool(frames and frames[0] == truth[e.id])
        b["top3"] += truth[e.id] in frames
        b["no_title_among_candidates"] += truth[e.id] is None
    total = {k: sum(b[k] for b in buckets.values()) for k in ("labelled", "top1", "top3", "no_title_among_candidates")}
    return {"labelled": total, "by_confidence": buckets,
            "labels": {r: sum(1 for label in labels if label.result == r) for r in ("confirmed", "picked", "none")}}


def calibrate(entries: list[library.LibraryEntry], pins: list, approved: set[str], labels: list | None = None) -> dict:
    """Precision and recall of the automatic results against the human labels: pins saying "bottom half" for
    bottom_half_blank, pins saying "title" for title_detected; ROMs approved as shown count as negatives
    for bottom_half_blank (a person looked and signed off)."""
    positives_bh = {p.rom_sha12 for p in pins if p.kind in ("visual_bug", "note") and mentions(vars_of(p), "bottom half")}
    positives_title = {p.rom_sha12 for p in pins if p.kind == "note" and mentions(vars_of(p), "title")}
    flagged = {e.id for e in entries if any(f["flag"] == "bottom_half_blank" for f in e.auto_flags)}
    static = {e.id for e in entries if any(f["flag"] == "static" for f in e.auto_flags)}
    titled = {e.id for e in entries if e.title_detected}
    negatives = approved - positives_bh
    report = {"bottom_half_blank": pr(positives_bh, flagged, negatives), "title_detected": pr(positives_title, titled, set()),
              "static": {"flagged": len(static)}, "approved_flagged_bottom_half": sorted(approved & flagged),
              "title_frames": title_frame_report(entries, pins, labels or []),
              "title_confidence": {c: sum(1 for e in entries if e.title_confidence == c) for c in ("high", "medium", "low")}}
    report["title_frame_matches_label"] = sorted(
        p.rom_sha12 for p in pins if p.kind == "note" and mentions(vars_of(p), "title")
        and any(e.id == p.rom_sha12 and e.title_frame == p.frame for e in entries))
    return report


def vars_of(pin) -> dict:
    return asdict(pin.payload)


def apply_analysis(entries: list[library.LibraryEntry], results: dict[str, RomAnalysis]) -> list[library.LibraryEntry]:
    """The entries with the analysis fields filled in. A ROM with no frames keeps the defaults."""
    out = []
    for e in entries:
        r = results.get(e.key)
        out.append(e if r is None else replace(
            e, rep_frame=r.rep_frame, rep_reason=r.rep_reason, title_detected=r.title_detected, title_frame=r.title_frame,
            title_score=r.title_score, title_why=r.title_why, auto_flags=[f.to_dict() for f in r.auto_flags],
            title_confidence=r.title_confidence, title_candidates=r.title_candidates))
    return out
