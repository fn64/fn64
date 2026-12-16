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
    bottom_half_blank  the picture stops at about the middle of the frame over one level, or Vision's attention
                       has almost nothing in the lower half
    static             the last frames of the filmstrip are one picture (feature-print distance)
    lopsided           Vision's attention sits in one half of most frames (text prompts that fill only the top)

Logo frames (`logo_frames`): boot, publisher and studio logos and legal screens are never the tile's picture or
a title candidate. A frame is a logo when its feature print nearly matches frames of at least two other game
families (LOGO_MIN_FAMILIES counting its own) and the text or the look supports it, or when logo-ish text and a
single centred object on a plain background agree without any recurrence.

Vision (`vision.swift`, on-device, cached in `<root>/analysis/vision.json`) gives each frame a feature print,
an attention-saliency grid and aesthetics and utility scores; they also drive near-duplicate frames, the
tie-break between title candidates, the look-alike index and the changed-since-approved distance.

Title screens. Each non-uniform frame is read with Apple's Vision framework (`ocr.swift`, compiled once
with the system `swiftc`) and scored against the ROM header's internal name and a data file of common
title phrases (`title_phrases.json`). Both thresholds were set against the human labels in
`calibrate()`'s report.
"""
from __future__ import annotations

import array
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
from typing import Callable, Iterable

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
VISION_SOURCE = HERE / "vision.swift"
EMPTY_SIDE = {"top": (0.5, 0.75), "bottom": (0.5, 0.25), "left": (0.75, 0.5), "right": (0.25, 0.5)}  # the marker sits opposite the content
SAL = 16  # the attention saliency grid is SAL by SAL
FP_SAME = 0.3  # feature-print distance at or under which two frames are one screen (neighbour pairs split at 0.3 to 0.6)
FP_STATIC_MAX = 0.3  # the later strip's largest neighbour distance at or under which the picture is not moving
SALIENT_BOTTOM_MAX = 0.05  # share of attention in the lower half at or under which a frame has nothing salient down there
LOPSIDED_SHARE = 0.85  # share of attention in one half of the frame for a lopsided frame
LOPSIDED_FRAMES = 0.7  # share of the non-uniform frames that must be lopsided to the same side
LOGO_PHRASES_PATH = HERE / "logo_phrases.json"
LOGO_FP_MAX = 0.6  # feature-print distance within which a frame of another game counts as the same logo (unrelated frames are mostly past 1.0)
LOGO_NEIGHBOURS = 60  # other-family frames kept per frame when counting recurrence
LOGO_MIN_FAMILIES = 3  # distinct game families a recurring picture must span, the frame's own included
LOGO_LONE_LINES = 2  # a frame with this many text lines or fewer and little text reads as a lone studio name
LOGO_LONE_CHARS = 30
LOGO_WORDS_MAX_LINES = 6  # logo words only count on a frame with this many text lines or fewer (a legal notice, not a dialog)
LOGO_WORDS_FUZZY = 0.88
LOGO_BG_TOL = 12  # gray levels around the median that count as the plain background
LOGO_BG_SHARE = 0.55  # the background must fill at least this much of the frame
LOGO_CONTENT = (0.02, 0.45)  # the share of the frame that is not background: some object, not a blank and not a scene
LOGO_BBOX_MAX = 0.85  # the object's box spans at most this much of the width and height (a border frame spans it all)
LOGO_CENTRE = (0.2, 0.25)  # how far the object's centroid may sit from the middle, as shares of width and height
LOGO_ATTENTION_MIN = 0.5  # share of Vision's attention inside the central half of the frame
TIE_EPS = 0.03  # candidate scores within this are tied; aesthetics break the tie
SIMILAR_NEIGHBOURS, SIMILAR_MAX = 6, 0.9  # other ROMs frames kept per frame, and how far a feature print may be to count as alike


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


def bottom_half_blank(grays: list[bytes], looks: list[Look | None] | None = None) -> list[int]:
    """Indexes of the filmstrip frames showing the cut when enough of the strip does, else none. A frame shows
    it when the picture stops near the middle over a flat bottom, or when Vision's attention has almost
    nothing in the lower half of a frame that is not uniform."""
    def cut(i: int, g: bytes) -> bool:
        look = looks[i] if looks else None
        return bottom_half_blank_frame(g) or (look is not None and not is_uniform(g) and look.bottom_share <= SALIENT_BOTTOM_MAX)

    hits = [i for i, g in enumerate(grays) if cut(i, g)]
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
class Look:
    """What Vision says about one frame: its feature print, where attention falls, and how it rates."""
    fp: array.array  # float32 feature print
    attention: tuple[float, ...]  # SAL by SAL saliency, row-major from the top, summing to 1
    aesthetics: float  # -1 to 1
    utility: bool  # Vision thinks it is a utilitarian image (a document, a screenshot) and not a pleasing one

    @classmethod
    def from_record(cls, r: dict) -> Look:
        fp = array.array("f")
        fp.frombytes(base64.b64decode(r["fp"]))
        return cls(fp, tuple(r["attention"]), float(r["aesthetics"]), bool(r["utility"]))

    @property
    def bottom_share(self) -> float:
        return sum(self.attention[SAL * SAL // 2:])

    def lopsided_side(self) -> str | None:
        top = sum(self.attention[:SAL * SAL // 2])
        left = sum(sum(self.attention[r * SAL:r * SAL + SAL // 2]) for r in range(SAL))
        shares = {"top": top, "bottom": 1 - top, "left": left, "right": 1 - left}
        side = max(shares, key=shares.get)
        return side if shares[side] >= LOPSIDED_SHARE else None


def fp_distance(a: Look, b: Look) -> float:
    return math.dist(a.fp, b.fp)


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


def rank_candidates(names: list[str], grays: dict[str, bytes], text_scores: dict[str, float], looks: dict[str, Look] | None = None,
                    exclude: frozenset[str] = frozenset()) -> list[Candidate]:
    """The non-uniform frames best first, a screen that repeats counted once (its later copy). Scores within
    TIE_EPS are tied and the better-rated frame (aesthetics, a utility image counting against) goes first.
    `exclude` names frames that are never candidates (logos); they still count as neighbours for the look scores."""
    ws, wr, wl = HEURISTIC_WEIGHTS
    ranked = []
    for i, name in enumerate(names):
        if is_uniform(grays[name]) or name in exclude:
            continue
        stable, rich, late = look_scores(names, grays, i)
        text = text_scores.get(name, 0.0)
        score = TEXT_WEIGHT * text + (1 - TEXT_WEIGHT) * (ws * stable + wr * rich + wl * late)
        rated = looks[name].aesthetics - (1.0 if looks[name].utility else 0.0) if looks and name in looks else 0.0
        ranked.append((round(score / TIE_EPS), rated, score, i, Candidate(name, 0.0, text, stable, rich)))
    ranked.sort(key=lambda r: (-r[0], -r[1], -r[2], -r[3]))

    def same(a: str, b: str) -> bool:
        if looks and a in looks and b in looks:
            return fp_distance(looks[a], looks[b]) <= FP_SAME
        return diff(grays[a], grays[b]) < DUPLICATE_DIFF

    kept: list[tuple[float, Candidate]] = []
    for _, _, score, _, cand in ranked:
        if not any(same(cand.frame, k.frame) for _, k in kept):
            kept.append((score, cand))
    return [replace(c, score=round(score, 3), text=round(c.text, 3), stable=round(c.stable, 3), rich=round(c.rich, 3)) for score, c in kept]


def confidence(top: Candidate | None, threshold: float) -> str | None:
    """high: the text reads as a title, the frame has detail, and the text is strong or the frame holds
    still. medium: the text reads as a title, or weaker text with a title-like look. low: a guess.
    None: no frame to look at."""
    if top is None:
        return None
    if top.text >= threshold:
        return "high" if top.rich >= HIGH_RICH and (top.text >= STRONG_TEXT or top.stable >= HIGH_STABLE) else "medium"
    return "medium" if top.text >= SOFT_TEXT and (top.stable + top.rich) / 2 >= SOFT_LOOK else "low"


def static_prints(looks: list[Look]) -> float | None:
    """The same as static_strip, in feature-print distance: the largest neighbour distance over the later half of the strip."""
    if len(looks) < STATIC_MIN_FRAMES:
        return None
    tail = looks[-max(STATIC_MIN_FRAMES, math.ceil(len(looks) / 2)):]
    return max(fp_distance(a, b) for a, b in zip(tail, tail[1:]))


def lopsided(names: list[str], grays: dict[str, bytes], looks: dict[str, Look]) -> tuple[str, list[str]] | None:
    """(side, frames) when most non-uniform frames keep their attention in one half of the picture."""
    content = [n for n in names if n in looks and not is_uniform(grays[n])]
    sides = {n: looks[n].lopsided_side() for n in content}
    tally: dict[str, list[str]] = {}
    for n, side in sides.items():
        if side:
            tally.setdefault(side, []).append(n)
    if len(content) < 2 or not tally:
        return None
    side, hits = max(tally.items(), key=lambda kv: len(kv[1]))
    return (side, hits) if len(hits) / len(content) >= LOPSIDED_FRAMES else None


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


def name_share(lines: list[dict], name: str) -> float:
    """The share of `name` (letters and digits only) that the big lettering on the frame contains; 0 under NAME_MIN_SHARE."""
    key = compact(name)
    big = "".join(compact(line["text"]) for line in lines if line["h"] >= NAME_MIN_HEIGHT)
    if len(key) < NAME_MIN_CHARS or not big:
        return 0.0
    found = difflib.SequenceMatcher(None, key, big, autojunk=False).find_longest_match(0, len(key), 0, len(big)).size
    return found / len(key) if found / len(key) >= NAME_MIN_SHARE else 0.0


def best_name_share(lines: list[dict], names: Iterable[str]) -> float:
    return max((name_share(lines, n) for n in names), default=0.0)


def title_score(lines: list[dict], header_name: str, phrases: list[Phrase], aliases: Iterable[str] = ()) -> TitleScore:
    """Score one frame's recognized text lines (dicts with `text` and `h`, the line height as a share of the frame).
    The game's own name is the header name or any alias of it (the other names its family goes by)."""
    keys = [compact(line["text"]) for line in lines]
    if len(lines) >= WALL_LINES or sum(map(len, keys)) >= WALL_CHARS:
        return TitleScore(0.0, (), 0.0)

    def standing_alone(p: Phrase) -> bool:
        return any(fuzzy_in(p.key, k) and len(k) <= len(p.key) + STAND_ALONE_SLACK for k in keys)

    matched = tuple(p.text for p in phrases if (standing_alone(p) if p.group in ("strong", "menu") else fuzzy_in(p.key, "".join(keys))))
    by_group = {g: min(GROUP_CAPS[g], sum(p.weight for p in phrases if p.group == g and p.text in matched)) for g in GROUP_CAPS}
    phrase_score = min(1.0, by_group["strong"] + by_group["menu"])
    share = best_name_share(lines, [header_name, *aliases])
    score = max(phrase_score, 0.7 * share) + 0.3 * min(phrase_score, share)
    if score >= LEGAL_SUPPORT_FROM and by_group["legal"]:
        score += LEGAL_SUPPORT
    if by_group["negative"]:
        score = min(score, NEGATIVE_CAP)
    return TitleScore(round(min(1.0, score), 3), matched, round(share, 3))


# --- the OCR runner ----------------------------------------------------------------------------

def compile_tool(root: Path, source: Path, name: str, swiftc: str | None = None) -> Path:
    """A Swift wrapper compiled with the system toolchain, cached by source hash under `<root>/bin`."""
    swiftc = swiftc or shutil.which("swiftc")
    if not swiftc:
        raise RuntimeError(f"no swiftc on PATH: {name} needs the macOS Swift toolchain")
    digest = hashlib.sha256(source.read_bytes()).hexdigest()[:12]
    out = library.store.private_dir(root / "bin") / f"{name}-{digest}"
    if not out.is_file():
        tmp = out.with_name(out.name + ".part")
        run = subprocess.run(["nice", "-n", "10", swiftc, "-O", str(source), "-o", str(tmp)], capture_output=True, text=True, timeout=600)
        if run.returncode != 0:
            tmp.unlink(missing_ok=True)
            raise RuntimeError(f"swiftc failed: {run.stderr.strip()[-300:]}")
        tmp.replace(out)
    return out


def compile_ocr(root: Path, swiftc: str | None = None) -> Path:
    return compile_tool(root, OCR_SOURCE, "ocr", swiftc)


def compile_vision(root: Path, swiftc: str | None = None) -> Path:
    return compile_tool(root, VISION_SOURCE, "vision", swiftc)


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


def run_vision(binary: Path, paths: list[Path]) -> dict[str, dict]:
    """Feature print, attention grid, objectness boxes and aesthetics per image path, from one run of `vision features`."""
    run = subprocess.run(["nice", "-n", "10", str(binary), "features"], input="\n".join(map(str, paths)) + "\n", capture_output=True, text=True, timeout=3600)
    if run.returncode != 0:
        raise RuntimeError(f"vision exited {run.returncode}: {run.stderr.strip()[-300:]}")
    out = {}
    for line in run.stdout.splitlines():
        record = json.loads(line)
        if "error" in record:
            raise RuntimeError(f"vision could not read {Path(record['path']).name}: {record['error']}")
        out[record["path"]] = record
    return out


def vision_distance(binary: Path, a: Path, b: Path) -> float:
    run = subprocess.run(["nice", "-n", "10", str(binary), "distance", str(a), str(b)], capture_output=True, text=True, timeout=120)
    if run.returncode != 0:
        raise RuntimeError(f"vision distance failed: {run.stderr.strip()[-200:]}")
    return float(run.stdout.strip())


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


# --- logo frames -------------------------------------------------------------------------------

def load_logo_phrases(path: Path = LOGO_PHRASES_PATH) -> list[str]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if data.get("schema") != "fn64.corpus-reel.logo-phrases.v1":
        raise ValueError(f"{path} has schema {data.get('schema')!r}")
    return [compact(p) for p in data["phrases"]]


def logo_text(lines: list[dict], names: Iterable[str], logo_phrases: list[str], phrases: list[Phrase]) -> str | None:
    """Why the recognized text supports a logo, or None. A frame that reads as a title (a title phrase standing
    alone, or the game's own name or an alias of it in big letters) never does. Logo words, or one or two short
    lines (a lone studio name), support it."""
    if not lines:
        return None
    names = list(names)
    scored = title_score(lines, names[0] if names else "", phrases, names[1:])
    if scored.score >= TITLE_THRESHOLD or scored.name_share:
        return None
    if any(p.text in scored.phrases and p.group in ("strong", "menu", "negative") for p in phrases):
        return None
    joined = "".join(compact(line["text"]) for line in lines)
    if len(lines) <= LOGO_WORDS_MAX_LINES:
        for phrase in logo_phrases:
            if fuzzy_in(phrase, joined, LOGO_WORDS_FUZZY):
                return f"logo words ({phrase})"
    if len(lines) <= LOGO_LONE_LINES and len(joined) <= LOGO_LONE_CHARS:
        return "a lone name"
    return None


def centred_object(gray: bytes, look: Look | None) -> bool:
    """One compact object near the middle of a mostly plain frame: the logo layout."""
    ordered = sorted(gray)
    median = ordered[len(ordered) // 2]
    xs, ys = [], []
    for i, v in enumerate(gray):
        if abs(v - median) > LOGO_BG_TOL:
            xs.append(i % W)
            ys.append(i // W)
    share = len(xs) / len(gray)
    if not LOGO_CONTENT[0] <= share <= LOGO_CONTENT[1] or 1 - share < LOGO_BG_SHARE:
        return False
    if (max(xs) - min(xs) + 1) / W > LOGO_BBOX_MAX or (max(ys) - min(ys) + 1) / H > LOGO_BBOX_MAX:
        return False
    cx, cy = (sum(xs) / len(xs) + 0.5) / W, (sum(ys) / len(ys) + 0.5) / H
    if abs(cx - 0.5) > LOGO_CENTRE[0] or abs(cy - 0.5) > LOGO_CENTRE[1]:
        return False
    if look is not None:
        grid = look.attention
        inner = sum(grid[r * SAL + c] for r in range(SAL // 4, SAL - SAL // 4) for c in range(SAL // 4, SAL - SAL // 4))
        if inner < LOGO_ATTENTION_MIN:
            return False
    return True


@dataclass(frozen=True)
class LogoFrame:
    frame: str
    games: int  # distinct game families that show nearly this picture, its own included
    why: str
    cluster: int | None = None  # an index into the cluster list the grid-wide pass returns; None for a frame no other game shows

    def to_dict(self) -> dict:
        return {"frame": self.frame, "games": self.games, "why": self.why, "cluster": self.cluster}


def logo_verdict(games: int, text: str | None, centred: bool) -> str | None:
    """The reason a frame is a logo, or None. Recurrence across games needs one supporting signal; without it the
    text and the layout must agree."""
    recurs = games >= LOGO_MIN_FAMILIES
    if recurs and (text or centred):
        return f"in {games} games" + (f"; {text}" if text else "") + ("; centred object on a plain background" if centred else "")
    if text and centred:
        return f"{text}; centred object on a plain background"
    return None


def clean_title(title: str) -> list[str]:
    """The names a display title goes by: without its region and language tags, and without a subtitle."""
    bare = re.sub(r"\([^)]*\)|\[[^\]]*\]", " ", title).strip()
    return [n for n in dict.fromkeys([bare, re.split(r"\s+-\s+|:", bare)[0].strip()]) if len(compact(n)) >= NAME_MIN_CHARS]


def game_names(entries: list[library.LibraryEntry]) -> tuple[dict[str, str], dict[str, list[str]]]:
    """(game group per ROM id, names per ROM id). ROMs are one game when they share a family (the header game code, so
    region and revision variants) or a name (header name or display title without its tags); every ROM of a game
    answers to all of the game's names."""
    parent = {e.id: e.id for e in entries}

    def find(x: str) -> str:
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        return x

    owner: dict[str, str] = {}
    own_names = {e.id: [n for n in [e.header_name, *clean_title(e.title)] if len(compact(n)) >= NAME_MIN_CHARS] for e in entries}
    for e in entries:
        for tag in [f"family:{e.family}", *(f"name:{compact(n)}" for n in own_names[e.id])]:
            if tag in owner:
                parent[find(e.id)] = find(owner[tag])
            else:
                owner[tag] = e.id
    group = {e.id: find(e.id) for e in entries}
    pooled: dict[str, dict[str, str]] = {}
    for e in entries:
        for n in own_names[e.id]:
            pooled.setdefault(group[e.id], {}).setdefault(compact(n), n)
    return group, {e.id: list(pooled.get(group[e.id], {}).values()) for e in entries}


@dataclass(frozen=True)
class Recurrence:
    games: dict[str, int]  # "<id>/<frame>" -> distinct games showing nearly this picture, its own included
    near: dict[str, list[str]]  # the frames of other ROMs it matches
    own_variants: frozenset[str]  # frames that match a frame of another ROM of the same game


def recurrence(entries: list[library.LibraryEntry], root: Path, vision_binary: Path | None, group: dict[str, str]) -> Recurrence:
    """How widely each non-uniform frame's picture recurs. Games are counted, never ROMs: the region and revision
    variants of one game share their title logo and count once (`group` maps ROM id to game). Empty without Vision."""
    if vision_binary is None:
        return Recurrence({}, {}, frozenset())
    gray_cache, vision_cache = Cache(root / "analysis" / "frames.json"), Cache(root / "analysis" / "vision.json")
    game: dict[str, str] = {}
    lines = []
    for e in entries:
        for ref in e.frames:
            gray, look = gray_cache.data.get(ref.path), vision_cache.data.get(ref.path)
            if gray and look and not is_uniform(base64.b64decode(gray["gray"])):
                game[f"{e.id}/{ref.name}"] = group[e.id]
                lines.append(json.dumps({"id": f"{e.id}/{ref.name}", "group": e.id, "fp": look["fp"]}))
    if not lines:
        return Recurrence({}, {}, frozenset())
    run = subprocess.run(["nice", "-n", "10", str(vision_binary), "neighbours", str(LOGO_NEIGHBOURS), str(LOGO_FP_MAX)],
                         input="\n".join(lines) + "\n", capture_output=True, text=True, timeout=3600)
    if run.returncode != 0:
        raise RuntimeError(f"vision neighbours exited {run.returncode}: {run.stderr.strip()[-300:]}")
    games, near, variants = {}, {}, set()
    for r in map(json.loads, run.stdout.splitlines()):
        near[r["id"]] = [o for o, _ in r["near"]]
        games[r["id"]] = len({game[r["id"]], *(game[o] for o in near[r["id"]])})
        if any(game[o] == game[r["id"]] for o in near[r["id"]]):
            variants.add(r["id"])
    return Recurrence(games, near, frozenset(variants))


def logo_frames(entries: list[library.LibraryEntry], root: Path, vision_binary: Path | None) -> tuple[dict[str, dict[str, LogoFrame]], list[dict]]:
    """Logo frames per ROM key and frame name, and the clusters they form (frames that nearly match one another across
    games, listed by size). Reads the caches analyze_library filled."""
    gray_cache, ocr_cache, vision_cache = (Cache(root / "analysis" / n) for n in ("frames.json", "ocr.json", "vision.json"))
    phrases, logo_phrases = load_phrases(), load_logo_phrases()
    group, names = game_names(entries)
    seen = recurrence(entries, root, vision_binary, group)
    games, near = seen.games, seen.near
    found: dict[str, tuple[LogoFrame, str]] = {}
    for e in entries:
        for ref in e.frames:
            key = f"{e.id}/{ref.name}"
            gray = gray_cache.data.get(ref.path)
            if not gray or is_uniform(base64.b64decode(gray["gray"])):
                continue
            ocr = ocr_cache.data.get(ref.path)
            look = Look.from_record(vision_cache.data[ref.path]) if ref.path in vision_cache.data else None
            if ocr and best_name_share(ocr["lines"], names[e.id]):
                continue  # the game's own name in big letters: a title candidate, whatever else the frame looks like
            if key in seen.own_variants and games.get(key, 1) < LOGO_MIN_FAMILIES:
                continue  # shared only with its own game's other releases: the game's own picture, not a logo
            text = logo_text(ocr["lines"], names[e.id], logo_phrases, phrases) if ocr else None
            why = logo_verdict(games.get(key, 1), text, centred_object(base64.b64decode(gray["gray"]), look))
            if why:
                found[key] = (LogoFrame(ref.name, games.get(key, 1), why), e.key)
    parent = {k: k for k in found}

    def find(x: str) -> str:
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        return x

    for key in found:
        for other in near.get(key, []):
            if other in found:
                parent[find(key)] = find(other)
    members: dict[str, list[str]] = {}
    for key in found:
        members.setdefault(find(key), []).append(key)
    clusters = []
    for ms in sorted((m for m in members.values() if len(m) > 1 and len({group[k.split("/")[0]] for k in m}) >= LOGO_MIN_FAMILIES),
                     key=lambda m: (-len(m), sorted(m)[0])):
        clusters.append({"frames": sorted(ms), "roms": sorted({k.split("/")[0] for k in ms}), "games": len({group[k.split("/")[0]] for k in ms})})
    index = {k: i for i, c in enumerate(clusters) for k in c["frames"]}
    out: dict[str, dict[str, LogoFrame]] = {}
    for key, (lf, rom_key) in found.items():
        out.setdefault(rom_key, {})[lf.frame] = replace(lf, cluster=index.get(key))
    return out, clusters


def logo_clusters(entries: list[library.LibraryEntry]) -> list[dict]:
    """The logo clusters in a built library, largest first: ROM ids, "<id>/<frame>" names and how many game families show them."""
    members: dict[int, list[tuple[str, str]]] = {}
    for e in entries:
        for lf in e.logo_frames:
            if lf["cluster"] is not None:
                members.setdefault(lf["cluster"], []).append((e.id, lf["frame"]))
    family = {e.id: e.family for e in entries}
    return [{"cluster": i, "games": len({family[r] for r, _ in ms}), "roms": sorted({r for r, _ in ms}), "frames": sorted(f"{r}/{f}" for r, f in ms)}
            for i, ms in sorted(members.items())]


# --- the analysis pass -------------------------------------------------------------------------

@dataclass(frozen=True)
class AutoFlag:
    flag: str  # bottom_half_blank, static or lopsided
    frame: str
    score: float
    note: str
    at: tuple[float, float] = (0.5, 0.5)  # where the grid draws the marker: the empty part of the frame

    def to_dict(self) -> dict:
        return {"flag": self.flag, "frame": self.frame, "score": self.score, "note": self.note, "at": list(self.at)}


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
    near_duplicates: list[list] = field(default_factory=list)  # [frame, later frame, feature-print distance] pairs that are one screen
    logo_frames: list[dict] = field(default_factory=list)  # LogoFrame dicts: boot, publisher and legal screens, never candidates


def analyze_rom(frames: list[tuple[str, bytes]], header_name: str, ocr: dict[str, list[dict]] | None, phrases: list[Phrase],
                threshold: float = TITLE_THRESHOLD, looks: dict[str, Look] | None = None, logos: dict[str, LogoFrame] | None = None,
                aliases: Iterable[str] = ()) -> RomAnalysis:
    """`frames` in time order as (name, gray); `ocr` maps frame name to its text lines, or None when OCR did not run;
    `looks` is what Vision said about each frame, or None when it did not run (the pixel rules stand in);
    `aliases` are the other names the game goes by, which count like the header name; `logos` are the frames found to be logos, which are never the tile's picture or a title candidate unless
    nothing else is left to show."""
    if not frames:
        return RomAnalysis(None, "no frame", None, None, 0.0, "", [], None, [], [])
    names = [n for n, _ in frames]
    grays = dict(frames)
    logos = logos or {}
    scores: dict[str, TitleScore] = {}
    if ocr is not None:
        scores = {n: title_score(ocr[n], header_name, phrases, aliases) for n in names if n in ocr and not is_uniform(grays[n]) and n not in logos}
    best = max(scores, key=lambda n: (scores[n].score, names.index(n)), default=None)
    detected = None if ocr is None else bool(best and scores[best].score >= threshold)
    ranked = rank_candidates(names, grays, {n: sc.score for n, sc in scores.items()}, looks, frozenset(logos))
    top = ranked[0] if ranked else None
    level = confidence(top, threshold)
    rep = top.frame if top else None
    reason = "no content frame" if top is None else "title screen" if level in ("high", "medium") else "best guess"
    if top is None and logos:
        rep, reason = max(logos, key=names.index), "logo only"
    flags: list[AutoFlag] = []
    strip = [g for _, g in frames]
    seen = [looks.get(n) for n in names] if looks else None
    hits = bottom_half_blank(strip, seen)
    if hits:
        flags.append(AutoFlag("bottom_half_blank", names[hits[-1]], round(len(hits) / len(strip), 2),
                              f"{len(hits)} of {len(strip)} frames show nothing in the lower half", (0.5, 0.75)))
    tail = max(STATIC_MIN_FRAMES, math.ceil(len(strip) / 2))
    if looks and all(n in looks for n in names):
        moved = static_prints([looks[n] for n in names])
        if moved is not None and moved <= FP_STATIC_MAX:
            flags.append(AutoFlag("static", names[-1], round(moved, 2), f"the last {tail} frames are one picture (feature-print distance at most {moved:.2f})"))
    else:
        largest = static_strip(strip)
        if largest is not None and largest <= STATIC_MAX_DIFF:
            flags.append(AutoFlag("static", names[-1], round(largest, 2), f"the last {tail} frames differ by at most {largest:.2f} of 255"))
    skew = lopsided(names, grays, looks) if looks and not hits else None
    if skew:
        side, frames_hit = skew
        flags.append(AutoFlag("lopsided", frames_hit[-1], round(len(frames_hit) / sum(1 for n in names if not is_uniform(grays[n])), 2),
                              f"the attention sits in the {side} of the frame on {len(frames_hit)} frames", EMPTY_SIDE[side]))
    content = [n for n in names if not is_uniform(grays[n]) and looks and n in looks]
    twins = [[a, b, round(fp_distance(looks[a], looks[b]), 3)] for i, a in enumerate(content) for b in content[i + 1:]
             if fp_distance(looks[a], looks[b]) <= FP_SAME]
    title = top.frame if detected and top else None
    return RomAnalysis(rep, reason, detected, title, scores[title].score if title in scores else 0.0,
                       scores[title].why if title in scores else "", flags, level, [c.to_dict() for c in ranked[:CANDIDATES]], twins,
                       [logos[n].to_dict() for n in names if n in logos])


def frame_order(entry: library.LibraryEntry) -> list[library.FrameRef]:
    """The filmstrip in time order: by VI field, then by name for frames of one field."""
    return sorted(entry.frames, key=lambda f: (f.field, f.name))


def analyze_library(entries: list[library.LibraryEntry], root: Path, ffmpeg: str, header_names: dict[str, str], log: Callable[[str], None] = print,
                    ocr_binary: Path | None = None, vision_binary: Path | None = None) -> dict[str, RomAnalysis]:
    """Analysis per ROM key. Gray thumbnails, OCR text and Vision results are cached; only frames not seen before are read."""
    phrases = load_phrases()
    gray_cache = Cache(root / "analysis" / "frames.json")
    ocr_cache = Cache(root / "analysis" / "ocr.json")
    vision_cache = Cache(root / "analysis" / "vision.json")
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
    if vision_binary is not None:
        seen: set[str] = set()
        pending = []
        for entry in entries:
            for ref in entry.frames:
                if ref.path not in seen and vision_cache.get(ref.path, signature(root / ref.path)) is None:
                    seen.add(ref.path)
                    pending.append(ref)
        if pending:
            log(f"running Vision on {len(pending)} frames")
            read = run_vision(vision_binary, [root / ref.path for ref in pending])
            for ref in pending:
                r = read[str(root / ref.path)]
                vision_cache.put(ref.path, signature(root / ref.path), fp=r["fp"], attention=[round(x, 4) for x in r["attention"]],
                                 aesthetics=round(r["aesthetics"], 3), utility=r["utility"])
            vision_cache.save()
    logos, _ = logo_frames(entries, root, vision_binary)
    _, aliases = game_names(entries)
    out: dict[str, RomAnalysis] = {}
    for entry in entries:
        order = frame_order(entry)
        ocr = None
        if ocr_ready:
            ocr = {ref.name: ocr_cache.data[ref.path]["lines"] for ref in order if ref.path in ocr_cache.data}
        looks = {ref.name: Look.from_record(vision_cache.data[ref.path]) for ref in order if ref.path in vision_cache.data} if vision_binary is not None else None
        out[entry.key] = analyze_rom([(ref.name, grays[(entry.key, ref.name)]) for ref in order], header_names.get(entry.key, ""), ocr, phrases, looks=looks,
                                  logos=logos.get(entry.key), aliases=aliases[entry.id])
    return out


def similar_frames(entries: list[library.LibraryEntry], root: Path, vision_binary: Path) -> dict[str, list[list]]:
    """For each non-uniform frame "<id>/<frame>", the nearest frames of other game families by feature print:
    [["<id>/<frame>", distance], ...] at most SIMILAR_NEIGHBOURS and within SIMILAR_MAX. Reads the caches
    analyze_library filled."""
    gray_cache, vision_cache = Cache(root / "analysis" / "frames.json"), Cache(root / "analysis" / "vision.json")
    lines = []
    for e in entries:
        for ref in e.frames:
            gray, look = gray_cache.data.get(ref.path), vision_cache.data.get(ref.path)
            if gray and look and not is_uniform(base64.b64decode(gray["gray"])):
                lines.append(json.dumps({"id": f"{e.id}/{ref.name}", "group": e.family, "fp": look["fp"]}))
    run = subprocess.run(["nice", "-n", "10", str(vision_binary), "neighbours", str(SIMILAR_NEIGHBOURS), str(SIMILAR_MAX)],
                         input="\n".join(lines) + "\n", capture_output=True, text=True, timeout=3600)
    if run.returncode != 0:
        raise RuntimeError(f"vision neighbours exited {run.returncode}: {run.stderr.strip()[-300:]}")
    return {r["id"]: r["near"] for r in map(json.loads, run.stdout.splitlines()) if r["near"]}


BUG_GROUP_MAX = 0.9  # feature-print distance within which two bug frames of different games are the same kind of picture (unrelated frames are mostly past 1.0)


def bug_groups(items: list[dict], vision_binary: Path, max_distance: float = BUG_GROUP_MAX) -> list[dict]:
    """Groups of visually similar frames across game families. `items` are {"id": "<rom>/<frame>", "group": family,
    "fp": base64 feature print, "source": why it is a bug frame}; a group is a connected set of two or more
    frames, each within `max_distance` of another."""
    lines = [json.dumps({"id": i["id"], "group": i["group"], "fp": i["fp"]}) for i in items]
    run = subprocess.run(["nice", "-n", "10", str(vision_binary), "neighbours", str(max(len(items), 1)), str(max_distance)],
                         input="\n".join(lines) + "\n", capture_output=True, text=True, timeout=3600)
    if run.returncode != 0:
        raise RuntimeError(f"vision neighbours exited {run.returncode}: {run.stderr.strip()[-300:]}")
    parent = {i["id"]: i["id"] for i in items}

    def find(x: str) -> str:
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        return x

    for record in map(json.loads, run.stdout.splitlines()):
        for other, _ in record["near"]:
            parent[find(record["id"])] = find(other)
    members: dict[str, list[dict]] = {}
    for i in items:
        members.setdefault(find(i["id"]), []).append(i)
    return sorted(({"frames": [{"frame": m["id"], "source": m["source"]} for m in ms], "families": len({m["group"] for m in ms})}
                   for ms in members.values() if len(ms) > 1), key=lambda g: -len(g["frames"]))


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


def logo_report(entries: list[library.LibraryEntry], pins: list, labels: list, model_logos: set[tuple[str, str]]) -> dict:
    """The logo detector against what people said and against the on-device model. `model_logos` is every
    (rom id, frame) the screen labeller called a logo with enough confidence. People have to say so: a pin note
    mentioning "logo" is a positive, and a frame a person called the title screen must never be a logo."""
    mine = {(e.id, lf["frame"]) for e in entries for lf in e.logo_frames}
    positives = {(p.rom_sha12, p.frame) for p in pins if mentions(vars_of(p), "logo")}
    titles = {(p.rom_sha12, p.frame) for p in pins if p.kind == "note" and mentions(vars_of(p), "title")} | {(lab.rom_sha12, lab.frame) for lab in labels if lab.frame}
    both = mine & model_logos
    clusters = logo_clusters(entries)
    return {"logo_frames": len(mine), "roms": len({r for r, _ in mine}), "clusters": [{"frames": len(c["frames"]), "roms": len(c["roms"]), "games": c["games"]} for c in clusters],
            "human_logo_frames": {"labelled": len(positives), "found": len(positives & mine), "missed": sorted(f"{r}/{f}" for r, f in positives - mine)},
            "human_title_frames_flagged_as_logo": sorted(f"{r}/{f}" for r, f in titles & mine),
            "model_logo_frames": len(model_logos), "both": len(both), "detector_only": len(mine - model_logos), "model_only": len(model_logos - mine),
            "rep_logo_only": sum(1 for e in entries if e.rep_reason == "logo only")}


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
            title_confidence=r.title_confidence, title_candidates=r.title_candidates, near_duplicates=r.near_duplicates, logo_frames=r.logo_frames))
    return out
