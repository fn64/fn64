"""The corpus library: one typed entry per distinct ROM, built from existing evidence.

This is the data layer under the thumbnail grid (`grid.py`) and whatever launcher grows from it. It
holds no UI and no server. An entry carries the ROM's key (the ledger's normalized sha256), a local
display name, stage badges and the Stage D tier from the corpus ledger (opened read-only), the
frame images extracted from earlier captures, and the blocker. Human flags live beside it in an
append-only `flags.jsonl` and are joined at read time.

On disk, under the library root (default `~/.local/state/pm/fn64-corpus-audit/reel/`, dirs 0700,
files 0600):

    library.json        fn64.corpus-library.v1: the index, one entry per ROM
    thumbs/<id>/*.jpg   frame images; every entry's frame paths are relative to the root
    flags.jsonl         fn64.corpus-reel.flag.v1 events, latest per ROM wins
    captures/           frames captured for ROMs no earlier run had

Frames come only from earlier captures: corpus-reel full runs (`full-*/roms/<id>/play/video.mp4`) and
Stage D snapshots (`<run>/per/<id>/runs/<id>/driven/snap-*.png`). Display names come from the private
ROM index's file names and exist only in these local files; nothing here is for git.
"""
from __future__ import annotations

import json
import os
import re
import sqlite3
import subprocess
import sys
import threading
import time
from dataclasses import asdict, dataclass
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "corpus-ledger"))
import store  # noqa: E402
import views  # noqa: E402

PM_STATE = Path.home() / ".local/state/pm"
AUDIT = PM_STATE / "fn64-corpus-audit"
DEFAULT_ROOT = AUDIT / "reel"
DEFAULT_INDEX = AUDIT / "wave2/authorized-index-usa-full.json"
REEL_ROOT = PM_STATE / "fn64-corpus-reel"
# Newest first: a ROM takes all its Stage D snapshots from the first root that has any.
STAGE_D_ROOTS = (
    AUDIT / "wave2/stageD-f271ac31",
    AUDIT / "wave2/stageD-65f02dfb",
    AUDIT / "wave2/stageD-301-5086774e",
)

FPS = 60
REEL_SECONDS = (5, 10, 15, 20, 25)
STEADY_SECOND = 25
STAGE_D_STEADY_FIELD = 1800
ID_LEN = 12
LOAD_CEILING = 24.0

PRESET_TAGS = ("wrong-colors", "garbage", "title-ok", "not-title", "frozen")
NOTE_LIMIT = 2000
FLAG_SCHEMA = "fn64.corpus-reel.flag.v1"
LIBRARY_SCHEMA = "fn64.corpus-library.v1"

ID_RE = re.compile(r"[0-9a-f]{%d}" % ID_LEN)
SNAP_RE = re.compile(r"snap-(\d+)\.png")


def now_iso() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


# --- ROM table, from the ledger -------------------------------------------------------------------

@dataclass(frozen=True)
class RomRow:
    key: str
    title: str
    stages: dict[str, bool | None]  # A, B, C, NU
    d_tier: str | None
    blocker: str | None

    @property
    def id(self) -> str:
        return self.key[:ID_LEN]


def open_ledger_readonly(ledger_dir: Path) -> sqlite3.Connection:
    db = ledger_dir / "ledger.sqlite"
    if not db.is_file():
        raise SystemExit(f"no ledger at {db}")
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=30)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA query_only = ON")
    return conn


def blocker_of(cell: dict, d_blocker: str | None) -> str | None:
    """What stops this ROM: its latest runtime failure, else the Stage D blocker, else the Stage A refusal."""
    return cell["signature"] or d_blocker or cell["refusal"]


@dataclass(frozen=True)
class RomTable:
    rows: list[RomRow]
    # 12-hex prefix of any sha the ledger knows (a byte-order twin's raw hash too) -> its row's id
    ids: dict[str, str]
    # ROM path by row key: private, used only to hand a ROM to the capture bin, never served or stored
    paths: dict[str, str]


def rom_table(ledger_dir: Path, index_path: Path) -> RomTable:
    index = json.loads(index_path.read_text(encoding="utf-8"))["entries"]
    conn = open_ledger_readonly(ledger_dir)
    try:
        state = views.load_state(conn, [e["sha256"] for e in index])
    finally:
        conn.close()
    keys = views.index_keys(state, index)
    titles = views.key_titles(state, index)
    matrix = views.latest_matrix(state, keys)
    out = []
    for key in keys:
        cell = matrix[key]
        d_blocker = None
        if cell["d_run"] is not None:
            d_blocker = state.results[cell["d_run"]][key]["d_blocker"]
        stages = {name: (cell["stages"][name][0] if name in cell["stages"] else None) for name in ("A", "B", "C", "NU")}
        d = cell["stages"].get("D")
        out.append(RomRow(key, titles.get(key, ""), stages, d[0] if d else None, blocker_of(cell, d_blocker)))
    ids = {key[:ID_LEN]: key[:ID_LEN] for key in keys}
    ids.update({raw[:ID_LEN]: key[:ID_LEN] for raw, key in state.aliases.items() if key in matrix})
    paths: dict[str, str] = {}
    for e in sorted(index, key=lambda e: state.key_of(e["sha256"]) != e["sha256"]):
        paths.setdefault(state.key_of(e["sha256"]), e.get("path") or "")
    return RomTable(out, ids, paths)


# --- frames: reuse what earlier captures left behind ----------------------------------------------

@dataclass(frozen=True)
class Shot:
    """One image that can be made from an existing capture."""
    name: str  # r-first, r-0005, r-last (reel video); d-0030 (Stage D snapshot)
    label: str
    second: float
    source: str  # the run directory it came from
    path: Path
    video: bool
    from_end: bool = False  # seek back from the end of the video: its last frame is not at a frame count


@dataclass
class ReelRun:
    source: str
    video: Path
    first_field: int | None
    frames: int
    mtime: float


def read_capture(play: Path) -> tuple[dict, float] | None:
    """A finished capture's record and mtime: its `record.json`, else the bin's own `capture.json` (a
    capture whose driver died before writing the record still finished)."""
    for name, wrapped in (("record.json", True), ("capture.json", False)):
        path = play / name
        if path.is_file():
            try:
                data = json.loads(path.read_text(encoding="utf-8"))
                return (data["capture"] if wrapped else data), path.stat().st_mtime
            except (ValueError, KeyError):
                continue
    return None


def scan_reel(reel_root: Path, ids: dict[str, str], extra: tuple[Path, ...] | list[Path] = ()) -> dict[str, ReelRun]:
    """The best capture per ROM id across the full runs and `extra` run directories: one that rendered
    something, then the newest."""
    best: dict[str, ReelRun] = {}
    full = sorted(p for p in reel_root.iterdir() if p.name.startswith("full-")) if reel_root.is_dir() else []
    for run in [*full, *extra]:
        if not (run / "roms").is_dir():
            continue
        for rom in os.scandir(run / "roms"):
            play = Path(rom.path) / "play"
            found = read_capture(play)
            if found is None or not (play / "video.mp4").is_file() or rom.name not in ids:
                continue
            cap, mtime = found
            first = cap.get("first_non_black_field")
            cand = ReelRun(run.name, play / "video.mp4", first if isinstance(first, int) else None,
                           int(cap.get("frames_captured") or 0), mtime)
            old = best.get(ids[rom.name])
            if old is None or (cand.first_field is not None, cand.mtime) > (old.first_field is not None, old.mtime):
                best[ids[rom.name]] = cand
    return best


def scan_stage_d(roots: tuple[Path, ...] | list[Path], ids: dict[str, str]) -> dict[str, tuple[str, list[tuple[int, Path]]]]:
    """Per ROM id, the first root's driven-run snapshots as (field, path), earliest first."""
    out: dict[str, tuple[str, list[tuple[int, Path]]]] = {}
    for root in roots:
        per = root / "per"
        if not per.is_dir():
            continue
        for rom in os.scandir(per):
            if rom.name not in ids or ids[rom.name] in out:
                continue
            driven = Path(rom.path) / "runs" / rom.name / "driven"
            if not driven.is_dir():
                continue
            snaps = sorted((int(m.group(1)), p) for p in driven.iterdir() if (m := SNAP_RE.fullmatch(p.name)))
            if snaps:
                out[ids[rom.name]] = (root.name, snaps)
    return out


def shots_for(reel: ReelRun | None, stage_d: tuple[str, list[tuple[int, Path]]] | None) -> tuple[list[Shot], str | None, str | None]:
    """The shots a ROM's tile can show, in time order, with the names of its first-frame and steady-frame shots."""
    shots: list[Shot] = []
    first = steady = None
    if reel and reel.first_field is not None:
        def reel_shot(name: str, label: str, field_no: int, from_end: bool = False) -> Shot:
            return Shot(name, label, field_no / FPS, reel.source, reel.video, True, from_end)

        shots.append(reel_shot("r-first", f"first non-uniform (field {reel.first_field})", reel.first_field))
        first = "r-first"
        for sec in REEL_SECONDS:
            if sec * FPS > reel.first_field and sec * FPS < reel.frames:
                shots.append(reel_shot(f"r-{sec:04d}", f"reel {sec} s", sec * FPS))
        if reel.frames < STEADY_SECOND * FPS and reel.frames - 1 > reel.first_field:
            shots.append(reel_shot("r-last", f"reel last (field {reel.frames - 1})", reel.frames - 1, from_end=True))
        steady = next((s.name for s in shots[::-1] if s.name in (f"r-{STEADY_SECOND:04d}", "r-last")), None)
    if stage_d:
        root_name, snaps = stage_d
        for field_no, path in snaps:
            sec = field_no / FPS
            shots.append(Shot(f"d-{round(sec):04d}", f"stage D {sec:g} s", sec, root_name, path, False))
        if any(f == STAGE_D_STEADY_FIELD for f, _ in snaps):
            steady = f"d-{round(STAGE_D_STEADY_FIELD / FPS):04d}"
    shots.sort(key=lambda s: (s.second, s.name))
    return shots, first, steady


def ffmpeg_cmd(ffmpeg: str, shot: Shot, dst: Path) -> list[str]:
    seek = ["-sseof", "-0.1"] if shot.from_end else ["-ss", f"{shot.second:.3f}"] if shot.video else []
    return [ffmpeg, "-v", "error", "-y", *seek, "-i", str(shot.path), "-frames:v", "1", "-vf", "format=yuvj420p",
            "-q:v", "4", str(dst)]


def wait_for_load(ceiling: float = LOAD_CEILING) -> None:
    while os.getloadavg()[0] > ceiling:
        time.sleep(15)


def extract(ffmpeg: str, shot: Shot, dst: Path) -> bool:
    tmp = dst.with_name(f".{dst.stem}.part.jpg")
    wait_for_load()
    run = subprocess.run(["nice", "-n", "10", *ffmpeg_cmd(ffmpeg, shot, tmp)], capture_output=True, text=True, timeout=300)
    if run.returncode != 0 or not tmp.is_file() or tmp.stat().st_size == 0:
        tmp.unlink(missing_ok=True)
        return False
    os.chmod(tmp, 0o600)
    os.replace(tmp, dst)
    return True


# --- the library index ---------------------------------------------------------------------------

@dataclass(frozen=True)
class FrameRef:
    name: str  # r-first, r-0005, r-last (reel video); d-0030 (Stage D snapshot)
    label: str
    path: str  # relative to the library root
    source: str  # the run directory it was taken from


@dataclass(frozen=True)
class LibraryEntry:
    key: str  # normalized sha256
    id: str  # its 12-hex prefix
    title: str  # local display name, from the private ROM index
    stages: dict[str, bool | None]  # A, B, C, NU: True passed, False failed, None not measured
    d_tier: str | None  # none, D0, D1, D2; None when Stage D never judged it
    blocker: str | None
    frame_state: str  # frame, blank (the capture was black throughout) or none
    first: str | None  # name of the first non-uniform frame
    steady: str | None  # name of the steady-screen frame (about 20 to 30 s in)
    frames: list[FrameRef]  # every frame, in time order

    def frame(self, name: str | None) -> FrameRef | None:
        return next((f for f in self.frames if f.name == name), None)

    @classmethod
    def from_json(cls, data: dict) -> LibraryEntry:
        return cls(**{**data, "frames": [FrameRef(**f) for f in data["frames"]]})


def frame_state(frames: list[FrameRef], blank_video: bool) -> str:
    return "frame" if frames else "blank" if blank_video else "none"


def build_entries(table: RomTable, reel: dict[str, ReelRun], stage_d: dict, root: Path, ffmpeg: str,
                  limit: int | None = None, log=print) -> list[LibraryEntry]:
    """Extract every missing frame image under `root` and return one entry per ROM."""
    thumbs = store.private_dir(root / "thumbs")
    out: list[LibraryEntry] = []
    extracted = 0
    for row in table.rows:
        shots, first, steady = shots_for(reel.get(row.id), stage_d.get(row.id))
        rom_dir = store.private_dir(thumbs / row.id) if shots else thumbs / row.id
        kept: list[FrameRef] = []
        for shot in shots:
            dst = rom_dir / f"{shot.name}.jpg"
            if not dst.is_file() and not (limit is not None and extracted >= limit):
                if not extract(ffmpeg, shot, dst):
                    log(f"frame failed: {row.id} {shot.name}")
                    continue
                extracted += 1
            if dst.is_file():
                kept.append(FrameRef(shot.name, shot.label, str(dst.relative_to(root)), shot.source))
        names = {f.name for f in kept}
        blank = row.id in reel and reel[row.id].first_field is None
        out.append(LibraryEntry(row.key, row.id, row.title, row.stages, row.d_tier, row.blocker, frame_state(kept, blank),
                                first if first in names else None, steady if steady in names else None, kept))
    return out


def captured_ids(captures: Path) -> set[str]:
    """ROM ids a capture pass has already finished under `captures` (a record or the bin's own capture.json)."""
    return {p.parent.parent.name for name in ("record.json", "capture.json") for p in (captures / "roms").glob(f"*/play/{name}")}


def missing_captures(entries: list[LibraryEntry], done: set[str]) -> list[LibraryEntry]:
    """ROMs the ledger says reach live VI that no capture has a frame or black video for, and that a
    capture pass has not already handled."""
    return [e for e in entries if e.stages["B"] is True and e.id not in done and e.frame_state == "none"]


def write_library(root: Path, entries: list[LibraryEntry]) -> None:
    doc = {"schema": LIBRARY_SCHEMA, "built_at": now_iso(), "roms": [asdict(e) for e in entries]}
    store.write_private(root / "library.json", json.dumps(doc, sort_keys=True))


def read_library(root: Path) -> list[LibraryEntry]:
    path = root / "library.json"
    if not path.is_file():
        raise SystemExit(f"no {path}; run `grid.py build` first")
    data = json.loads(path.read_text(encoding="utf-8"))
    if data.get("schema") != LIBRARY_SCHEMA:
        raise SystemExit(f"{path} has schema {data.get('schema')!r}, expected {LIBRARY_SCHEMA}")
    return [LibraryEntry.from_json(e) for e in data["roms"]]


# --- flags ----------------------------------------------------------------------------------------

class FlagError(ValueError):
    pass


class FlagStore:
    """Append-only `flags.jsonl`; the latest event per ROM is its flag, `clear` withdraws it."""

    def __init__(self, path: Path):
        self.path = path
        self.lock = threading.Lock()

    def current(self) -> dict[str, dict]:
        out: dict[str, dict] = {}
        if not self.path.is_file():
            return out
        with self.lock:
            lines = self.path.read_text(encoding="utf-8").splitlines()
        for line in lines:
            if not line.strip():
                continue
            event = json.loads(line)
            if event["action"] == "set":
                out[event["rom"]] = event
            else:
                out.pop(event["rom"], None)
        return out

    def record(self, known: set[str], payload: dict, context: dict) -> dict:
        rom, action = payload.get("rom"), payload.get("action", "set")
        tags, note = payload.get("tags", []), payload.get("note", "")
        if rom not in known:
            raise FlagError("unknown ROM")
        if action not in ("set", "clear"):
            raise FlagError("action must be set or clear")
        if not isinstance(tags, list) or any(t not in PRESET_TAGS for t in tags):
            raise FlagError(f"tags must come from {', '.join(PRESET_TAGS)}")
        if not isinstance(note, str) or len(note) > NOTE_LIMIT:
            raise FlagError(f"note must be text of at most {NOTE_LIMIT} characters")
        event = {"schema": FLAG_SCHEMA, "ts": now_iso(), "rom": rom, "action": action,
                 "tags": sorted(set(tags)) if action == "set" else [], "note": note.strip() if action == "set" else "",
                 "context": context}
        store.private_dir(self.path.parent)
        with self.lock:
            store.append_private(self.path, json.dumps(event, sort_keys=True))
        return event


def flag_context(entry: LibraryEntry) -> dict:
    """What the labeller saw, so a label can be scored against the stage data of that moment."""
    return {"stages": entry.stages, "d_tier": entry.d_tier, "blocker": entry.blocker,
            "frames": [f.name for f in entry.frames], "sources": sorted({f.source for f in entry.frames})}


def with_flags(entries: list[LibraryEntry], flags: dict[str, dict]) -> list[dict]:
    """Entries as plain dicts with each ROM's current flag (tags, note, ts) or None."""
    out = []
    for e in entries:
        f = flags.get(e.key)
        out.append({**asdict(e), "flag": {"tags": f["tags"], "note": f["note"], "ts": f["ts"]} if f else None})
    return out
