"""What kind of screen is it? Label each content frame with Apple's on-device language model.

`screens.swift` (Foundation Models, compiled once with the system `swiftc`; nothing leaves the machine) is
given a prompt built here from what the grid already knows about a frame: the OCR text with its sizes, the
ROM header's internal name, where the frame sits in the capture and Vision's measurements. It answers into a
typed enum (`ScreenLabel`) with a 0 to 100 confidence, greedy and with a fresh session per frame, so the same
prompt always gives the same label. Results are cached in `<root>/analysis/screens.json`, keyed by the frame's
path and signature and by hashes of the prompt text and of the Swift source (instructions included): change
either and the frame is labelled again.

The model never sees the picture, only the text and the measurements, so a frame with no text is gameplay,
a logo or unknown on the strength of the measurements alone. `calibrate()` reports how the labels line up
with the human title labels.

Per ROM: `screen_labels` maps each labelled frame to [label, confidence]; `screen_label` and
`screen_confidence` are the tile frame's. A label under SCREEN_MIN_CONFIDENCE sorts as unknown in the
review queue.
"""
from __future__ import annotations

import hashlib
import json
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import analysis  # noqa: E402
import library  # noqa: E402

HERE = Path(__file__).resolve().parent
SCREENS_SOURCE = HERE / "screens.swift"
LABELS = ("title", "menu", "pak_error", "game_pak_error", "attract_demo", "gameplay", "logo", "error_or_crash", "unknown")
SCREEN_MIN_CONFIDENCE = 50  # a label under this counts as unknown when it orders the review queue
MAX_LINES = 12
MAX_TEXT = 60
LARGE_TEXT = 0.06  # a line this tall (of the frame height) is large; under MEDIUM_TEXT it is small
MEDIUM_TEXT = 0.03
BATCH = 100  # frames per run of the tool; the cache is saved between batches


class ScreensUnavailable(RuntimeError):
    """The on-device language model cannot run here (older macOS, Apple Intelligence off, or no Swift toolchain)."""


@dataclass(frozen=True)
class ScreenLabel:
    label: str
    confidence: int
    error: str = ""

    def to_list(self) -> list:
        return [self.label, self.confidence]


def size_word(h: float) -> str:
    return "large" if h >= LARGE_TEXT else "medium" if h >= MEDIUM_TEXT else "small"


def attention_word(look: analysis.Look) -> str:
    side = look.lopsided_side()
    return f"all in the {side} of the frame" if side else "spread over the frame"


def describe(header_name: str, index: int, count: int, seconds: float, lines: list[dict], look: analysis.Look | None, held: int) -> str:
    """The prompt for one frame. `held` is how many other frames of the capture look the same."""
    out = [f"Game internal name: {header_name or 'not known'}",
           f"This is frame {index + 1} of {count} in a capture; it is {seconds:.0f} seconds in."]
    shown = sorted(lines, key=lambda line: -line["h"])[:MAX_LINES]
    if shown:
        out.append("Text read off the screen, largest first:")
        out.extend(f'- "{line["text"].strip()[:MAX_TEXT]}" ({size_word(line["h"])})' for line in shown)
    else:
        out.append("No text was read off the screen.")
    if look is not None:
        out.append(f"Where the eye goes: {attention_word(look)}. Aesthetic score {look.aesthetics:+.1f} of -1 to 1.")
    out.append(f"{held} other frames of this capture look the same as this one." if held else "No other frame of this capture looks like this one.")
    return "\n".join(out)


def prompt_hash(prompt: str) -> str:
    return hashlib.sha256(prompt.encode()).hexdigest()[:12]


def source_hash() -> str:
    return hashlib.sha256(SCREENS_SOURCE.read_bytes()).hexdigest()[:12]


def compile_screens(root: Path, swiftc: str | None = None) -> Path:
    """Compile the labeller and check the model is usable; ScreensUnavailable when it is not."""
    try:
        binary = analysis.compile_tool(root, SCREENS_SOURCE, "screens", swiftc)
    except RuntimeError as err:
        raise ScreensUnavailable(str(err)) from err
    probe = subprocess.run([str(binary)], input=json.dumps({"key": "probe", "prompt": "", "probe": "1"}) + "\n", capture_output=True, text=True, timeout=120)
    if probe.returncode != 0:
        raise ScreensUnavailable(probe.stderr.strip()[-200:] or f"the labeller exited {probe.returncode}")
    return binary


def run_screens(binary: Path, prompts: dict[str, str]) -> dict[str, ScreenLabel]:
    """Labels per key from one run of the tool; a prompt the model refuses comes back as unknown with the error."""
    request = "".join(json.dumps({"key": k, "prompt": p}) + "\n" for k, p in prompts.items())
    run = subprocess.run(["nice", "-n", "10", str(binary)], input=request, capture_output=True, text=True, timeout=3600)
    if run.returncode != 0:
        raise ScreensUnavailable(run.stderr.strip()[-200:] or f"the labeller exited {run.returncode}")
    out = {}
    for line in run.stdout.splitlines():
        record = json.loads(line)
        if "error" in record:
            out[record["key"]] = ScreenLabel("unknown", 0, record["error"][:200])
        else:
            label = record["label"]
            if label not in LABELS:
                raise RuntimeError(f"the labeller returned {label!r}, which is not one of {LABELS}")
            out[record["key"]] = ScreenLabel(label, int(record["confidence"]))
    missing = set(prompts) - set(out)
    if missing:
        raise RuntimeError(f"the labeller skipped {len(missing)} frames")
    return out


def held_count(entry: library.LibraryEntry, frame: str) -> int:
    return sum(1 for a, b, _ in entry.near_duplicates if frame in (a, b))


def label_library(entries: list[library.LibraryEntry], root: Path, binary: Path, log: Callable[[str], None] = print) -> dict[str, dict[str, ScreenLabel]]:
    """Labels per ROM key and frame name, for the frames that have OCR text or are not uniform. Reads the OCR and Vision caches."""
    cache = analysis.Cache(root / "analysis" / "screens.json")
    ocr = analysis.Cache(root / "analysis" / "ocr.json")
    vision = analysis.Cache(root / "analysis" / "vision.json")
    tool = source_hash()
    wanted: dict[tuple[str, str], tuple[library.FrameRef, str]] = {}
    for entry in entries:
        order = analysis.frame_order(entry)
        for i, ref in enumerate(order):
            if ref.path not in ocr.data:
                continue
            look = analysis.Look.from_record(vision.data[ref.path]) if ref.path in vision.data else None
            wanted[(entry.key, ref.name)] = (ref, describe(entry.header_name, i, len(order), ref.field / library.FPS, ocr.data[ref.path]["lines"], look, held_count(entry, ref.name)))
    todo = {}
    for (key, name), (ref, prompt) in wanted.items():
        item = cache.get(ref.path, analysis.signature(root / ref.path))
        if item is None or item["prompt"] != prompt_hash(prompt) or item["tool"] != tool:
            todo[f"{key}/{name}"] = prompt
    if todo:
        log(f"labelling {len(todo)} screens of {len(wanted)}")
        keys = list(todo)
        for start in range(0, len(keys), BATCH):
            library.wait_for_load()
            chunk = {k: todo[k] for k in keys[start:start + BATCH]}
            for k, result in run_screens(binary, chunk).items():
                rom, name = k.rsplit("/", 1)
                ref = wanted[(rom, name)][0]
                cache.put(ref.path, analysis.signature(root / ref.path), prompt=prompt_hash(chunk[k]), tool=tool,
                          label=result.label, confidence=result.confidence, error=result.error)
            cache.save()
            log(f"  {min(start + BATCH, len(keys))} of {len(keys)}")
    return {entry.key: {name: ScreenLabel(cache.data[ref.path]["label"], cache.data[ref.path]["confidence"], cache.data[ref.path]["error"])
                        for (key, name), (ref, _) in wanted.items() if key == entry.key} for entry in entries}


def effective(label: str | None, confidence: int | None) -> str:
    """The label the review queue sorts by: unknown when there is none or the model was unsure."""
    return label if label and (confidence or 0) >= SCREEN_MIN_CONFIDENCE else "unknown"


def apply_screens(entries: list[library.LibraryEntry], labels: dict[str, dict[str, ScreenLabel]]) -> list[library.LibraryEntry]:
    from dataclasses import replace
    out = []
    for e in entries:
        mine = labels.get(e.key) or {}
        rep = mine.get(e.rep_frame) if e.rep_frame else None
        out.append(e if not mine else replace(e, screen_label=rep.label if rep else None, screen_confidence=rep.confidence if rep else None,
                                                screen_labels={name: r.to_list() for name, r in sorted(mine.items())}))
    return out


def report(entries: list[library.LibraryEntry], pins: list, labels: list) -> dict:
    """How the labels line up with what people said: the label of each frame a person called the title screen
    (a pin note saying "title", or a confirmed title label), the label of each frame pinned as a visual bug,
    and how many tile frames and frames got each label. No frame is labelled by a person as gameplay or a menu,
    so those two have no precision to report."""
    by_id = {e.id: e for e in entries}

    def label_of(rom: str, frame: str | None) -> str | None:
        e = by_id.get(rom)
        got = e.screen_labels.get(frame) if e and frame else None
        return effective(got[0], got[1]) if got else None

    title = {(p.rom_sha12, p.frame) for p in pins if p.kind == "note" and analysis.mentions(analysis.vars_of(p), "title")}
    title |= {(lab.rom_sha12, lab.frame) for lab in labels if lab.frame}
    bugs = {(p.rom_sha12, p.frame) for p in pins if p.kind == "visual_bug"}

    def tally(pairs: set[tuple[str, str]]) -> dict[str, int]:
        counts: dict[str, int] = {}
        for rom, frame in sorted(pairs):
            got = label_of(rom, frame)
            if got:
                counts[got] = counts.get(got, 0) + 1
        return dict(sorted(counts.items(), key=lambda kv: -kv[1]))

    tiles: dict[str, int] = {}
    frames: dict[str, int] = {}
    for e in entries:
        if e.screen_label:
            tiles[effective(e.screen_label, e.screen_confidence)] = tiles.get(effective(e.screen_label, e.screen_confidence), 0) + 1
        for label, confidence in e.screen_labels.values():
            frames[effective(label, confidence)] = frames.get(effective(label, confidence), 0) + 1
    labelled_title = tally(title)
    return {"human_title_frames": {"labelled": sum(labelled_title.values()), "model_says": labelled_title,
                                   "agree": labelled_title.get("title", 0)},
            "human_bug_frames": {"labelled": sum(tally(bugs).values()), "model_says": tally(bugs)},
            "tile_frames": dict(sorted(tiles.items(), key=lambda kv: -kv[1])), "all_frames": dict(sorted(frames.items(), key=lambda kv: -kv[1]))}
