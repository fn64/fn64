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

import collections
import hashlib
import json
import os
import re
import sqlite3
import subprocess
import sys
import threading
import time
from dataclasses import asdict, dataclass, field
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "corpus-ledger"))
import store  # noqa: E402
import views  # noqa: E402
import families  # noqa: E402
import titletrace  # noqa: E402
import titletags  # noqa: E402

PM_STATE = Path.home() / ".local/state/pm"
AUDIT = PM_STATE / "fn64-corpus-audit"
DEFAULT_ROOT = AUDIT / "reel"
DEFAULT_INDEX = AUDIT / "wave2/authorized-index-usa-full.json"
REEL_ROOT = PM_STATE / "fn64-corpus-reel"
NIGHTLY_HOME = Path(os.environ.get("FN64_NIGHTLY_HOME", AUDIT / "nightly"))
# The wave2 Stage D runs, newest first, after every finished nightly stage-d job (default_stage_d_roots).
STAGE_D_ROOTS = (
    AUDIT / "wave2/stageD-f271ac31",
    AUDIT / "wave2/stageD-65f02dfb",
    AUDIT / "wave2/stageD-301-5086774e",
)

LEGACY_FPS = 60
STAGE_D_FIELDS_PER_SECOND = 60
REEL_SECONDS = (5, 10, 15, 20, 25)
STEADY_SECOND = 25
STAGE_D_STEADY_FIELD = 1800
ID_LEN = 12
LOAD_CEILING = 24.0

PRESET_TAGS = ("wrong-colors", "garbage", "title-ok", "not-title", "frozen")
NOTE_LIMIT = 2000
FLAG_SCHEMA = "fn64.corpus-reel.flag.v1"
LIBRARY_SCHEMA = "fn64.corpus-library.v10"  # v2 added FrameRef.field/fn64_sha and the tier-change fields; v3 the family fields; v4 the frame analysis; v5 title confidence and candidates; v6 near-duplicate frames; v7 audio and screen labels; v8 logo frames; v9 clean title, region, revision and dump status; v10 the title hunt
READABLE_SCHEMAS = ("fn64.corpus-library.v1", "fn64.corpus-library.v2", "fn64.corpus-library.v3", "fn64.corpus-library.v4", "fn64.corpus-library.v5", "fn64.corpus-library.v6", "fn64.corpus-library.v7", "fn64.corpus-library.v8", "fn64.corpus-library.v9", LIBRARY_SCHEMA)  # older files parse: the added fields have defaults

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
    d_tier_prev: str | None = None  # the tier Stage D measured before the latest measurement
    tier_changed: bool = False  # the latest Stage D measurement differs from the one before it
    newly_nu: bool = False  # non-uniform in the latest sweep, measured uniform in the one before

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
    # how many index entries (files) fold into each row key: more than one is the same ROM in another byte order or a copy
    copies: dict[str, int] = field(default_factory=dict)


def stage_histories(state: views.State, keys: list[str]) -> dict[str, dict]:
    """Per ROM key, its measured Stage D tiers and sweep-60f non-uniform results across main runs, oldest first."""
    tiers: dict[str, list[str]] = {k: [] for k in keys}
    nu: dict[str, list[bool]] = {k: [] for k in keys}
    for run in state.main_runs():
        for key, row in state.results[run["run_id"]].items():
            if key not in tiers:
                continue
            if run["kind"] == "stage-d" and (tier := views.measured_tier(row)) is not None:
                tiers[key].append(tier)
            elif run["kind"] == "sweep-60f" and (value := views.metric(row, "NU", run["kind"])) is not None:
                nu[key].append(value)
    return {k: {"tiers": tiers[k], "nu": nu[k]} for k in keys}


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
    history = stage_histories(state, keys)
    out = []
    for key in keys:
        cell = matrix[key]
        d_blocker = None
        if cell["d_run"] is not None:
            d_blocker = state.results[cell["d_run"]][key]["d_blocker"]
        stages = {name: (cell["stages"][name][0] if name in cell["stages"] else None) for name in ("A", "B", "C", "NU")}
        d = cell["stages"].get("D")
        tiers, nus = history[key]["tiers"], history[key]["nu"]
        out.append(RomRow(key, titles.get(key, ""), stages, d[0] if d else None, blocker_of(cell, d_blocker),
                          tiers[-2] if len(tiers) > 1 else None, len(tiers) > 1 and tiers[-1] != tiers[-2],
                          len(nus) > 1 and nus[-1] is True and nus[-2] is False))
    ids = {key[:ID_LEN]: key[:ID_LEN] for key in keys}
    ids.update({raw[:ID_LEN]: key[:ID_LEN] for raw, key in state.aliases.items() if key in matrix})
    paths: dict[str, str] = {}
    for e in sorted(index, key=lambda e: state.key_of(e["sha256"]) != e["sha256"]):
        paths.setdefault(state.key_of(e["sha256"]), e.get("path") or "")
    copies = collections.Counter(state.key_of(e["sha256"]) for e in index)
    return RomTable(out, ids, paths, dict(copies))


# --- frames: reuse what earlier captures left behind ----------------------------------------------

@dataclass(frozen=True)
class Shot:
    """One image that can be made from an existing capture."""
    name: str  # r-first, r-0005, r-last (reel video); d-0030 (Stage D snapshot)
    label: str
    field: int
    source: str  # the run directory it came from
    path: Path
    video: bool
    from_end: bool = False  # seek back from the end of the video: its last frame is not at a frame count
    fn64_sha: str | None = None  # the fn64 commit the capture ran at, when its run says

    fps: int = LEGACY_FPS

    @property
    def second(self) -> float:
        return self.field / self.fps


@dataclass
class ReelRun:
    source: str
    video: Path
    first_field: int | None
    frames: int
    mtime: float
    fn64_sha: str | None = None
    fps: int = LEGACY_FPS


@dataclass(frozen=True)
class HuntRun:
    """A ROM's title-hunt capture: its video, the fields worth a tile frame (stable, never black) and the trace."""
    source: str
    video: Path
    fields: tuple[int, ...]
    fn64_sha: str | None
    summary: dict
    fps: int = LEGACY_FPS


def capture_fps(cap: dict) -> int:
    rate = cap.get("fps")
    return rate if type(rate) is int and rate > 0 else LEGACY_FPS


HUNT_DIR = ("roms", "{id}", "hunt")
TRACE_FILE = "trace.json"


def scan_hunts(captures: Path, ids: dict[str, str]) -> dict[str, HuntRun]:
    """Per ROM id, the title hunt `grid.py title-hunt` ran under `captures`. A trace that does not parse is loud."""
    out: dict[str, HuntRun] = {}
    for rom_id in sorted(set(ids.values())):
        hunt = captures / "roms" / rom_id / "hunt"
        path = hunt / TRACE_FILE
        if not path.is_file() or not (hunt / "video.mp4").is_file():
            continue
        doc = json.loads(path.read_text(encoding="utf-8"))
        if doc.get("schema") != titletrace.TRACE_SCHEMA:
            raise SystemExit(f"{path} has schema {doc.get('schema')!r}, not {titletrace.TRACE_SCHEMA}")
        trace = doc["trace"]
        capture = read_capture(hunt)
        out[rom_id] = HuntRun(f"hunt-{(doc.get('fn64_commit') or 'unknown')[:12]}", hunt / "video.mp4", tuple(trace["candidate_fields"]), doc.get("fn64_commit"),
                              {**{k: v for k, v in trace.items() if k not in ("answers", "candidate_fields")}, "fn64_commit": doc.get("fn64_commit"), "script_sha256": doc.get("script_sha256")},
                              capture_fps(capture[0]) if capture else LEGACY_FPS)
    return out


def read_capture(play: Path) -> tuple[dict, float, str | None] | None:
    """A finished capture's record, mtime and fn64 commit: its `record.json`, else the bin's own
    `capture.json` (a capture whose driver died before writing the record still finished; it names no
    commit)."""
    for name, wrapped in (("record.json", True), ("capture.json", False)):
        path = play / name
        if path.is_file():
            try:
                data = json.loads(path.read_text(encoding="utf-8"))
                return (data["capture"] if wrapped else data), path.stat().st_mtime, (data.get("fn64_commit") if wrapped else None)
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
            cap, mtime, commit = found
            first = cap.get("first_non_black_field")
            cand = ReelRun(run.name, play / "video.mp4", first if isinstance(first, int) else None,
                           int(cap.get("frames_captured") or 0), mtime, commit, capture_fps(cap))
            old = best.get(ids[rom.name])
            if old is None or (cand.first_field is not None, cand.mtime) > (old.first_field is not None, old.mtime):
                best[ids[rom.name]] = cand
    return best


@dataclass(frozen=True)
class StageDRoot:
    # ends in the fn64 commit the run used: stage_d_sha reads it
    name: str
    # one directory per ROM id
    roms: Path
    # a ROM's snapshot directory under its own; "{id}" is the ROM id
    driven: str


def stage_d_root(path: Path) -> StageDRoot:
    """A Stage D directory in either layout: a nightly `stage-d` job dir (`runs/<id>/driven`, the commit
    from its night's state.json) or a wave2 `stageD-<sha>` run (`per/<id>/runs/<id>/driven`)."""
    state = path.parent / "state.json"
    if (path / "runs").is_dir() and state.is_file():
        sha = json.loads(state.read_text(encoding="utf-8")).get("sha")
        if not (isinstance(sha, str) and re.fullmatch(r"[0-9a-f]{40}", sha)):
            raise ValueError(f"{state}: no fn64 commit for the night's Stage D run")
        return StageDRoot(f"nightly-{path.parent.name}-{sha[:ID_LEN]}", path / "runs", "driven")
    return StageDRoot(path.name, path / "per", "runs/{id}/driven")


def nightly_stage_d_roots(home: Path = NIGHTLY_HOME) -> list[StageDRoot]:
    """Every night whose stage-d job finished, newest first. A night still running it, or one that
    never reached it, is skipped: its snapshots are partial."""
    nights = sorted((d for d in home.iterdir() if re.fullmatch(r"\d{4}-\d{2}-\d{2}", d.name)), reverse=True) if home.is_dir() else []
    out = []
    for night in nights:
        try:
            state = json.loads((night / "state.json").read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if ((state.get("jobs") or {}).get("stage-d") or {}).get("status") == "done" and (night / "stage-d" / "runs").is_dir():
            out.append(stage_d_root(night / "stage-d"))
    return out


def default_stage_d_roots() -> list[StageDRoot]:
    return [*nightly_stage_d_roots(), *(stage_d_root(p) for p in STAGE_D_ROOTS)]


def scan_stage_d(roots: list[StageDRoot], ids: dict[str, str]) -> dict[str, tuple[str, list[tuple[int, Path]]]]:
    """Per ROM id, the snapshots of the first root that has any, as (field, path), earliest first."""
    out: dict[str, tuple[str, list[tuple[int, Path]]]] = {}
    for root in roots:
        if not root.roms.is_dir():
            continue
        for rom in os.scandir(root.roms):
            if rom.name not in ids or ids[rom.name] in out:
                continue
            driven = Path(rom.path) / root.driven.format(id=rom.name)
            if not driven.is_dir():
                continue
            snaps = sorted((int(m.group(1)), p) for p in driven.iterdir() if (m := SNAP_RE.fullmatch(p.name)))
            if snaps:
                out[ids[rom.name]] = (root.name, snaps)
    return out


def stage_d_sha(run_name: str) -> str | None:
    """The fn64 commit prefix a Stage D run directory is named for (`stageD-f271ac31`)."""
    tail = run_name.rsplit("-", 1)[-1]
    return tail if re.fullmatch(r"[0-9a-f]{7,40}", tail) else None


def shots_for(reel: ReelRun | None, stage_d: tuple[str, list[tuple[int, Path]]] | None,
              hunt: HuntRun | None = None) -> tuple[list[Shot], str | None, str | None]:
    """The shots a ROM's tile can show, in time order, with the names of its first-frame and steady-frame shots. A title
    hunt adds one `h-` shot per stable picture its 120 s run showed."""
    shots: list[Shot] = []
    for field_no in (hunt.fields if hunt else ()):
        sec = field_no / hunt.fps
        shots.append(Shot(f"h-{round(sec):04d}", f"title hunt {sec:.0f} s", field_no,
                          hunt.source, hunt.video, True, False, hunt.fn64_sha, hunt.fps))
    first = steady = None
    if reel and reel.first_field is not None:
        def reel_shot(name: str, label: str, field_no: int, from_end: bool = False) -> Shot:
            return Shot(name, label, field_no, reel.source, reel.video, True, from_end, reel.fn64_sha, reel.fps)

        shots.append(reel_shot("r-first", f"first non-uniform (field {reel.first_field})", reel.first_field))
        first = "r-first"
        for sec in REEL_SECONDS:
            if sec * reel.fps > reel.first_field and sec * reel.fps < reel.frames:
                shots.append(reel_shot(f"r-{sec:04d}", f"reel {sec} s", sec * reel.fps))
        if reel.frames < STEADY_SECOND * reel.fps and reel.frames - 1 > reel.first_field:
            shots.append(reel_shot("r-last", f"reel last (field {reel.frames - 1})", reel.frames - 1, from_end=True))
        steady = next((s.name for s in shots[::-1] if s.name in (f"r-{STEADY_SECOND:04d}", "r-last")), None)
    if stage_d:
        root_name, snaps = stage_d
        for field_no, path in snaps:
            sec = field_no / STAGE_D_FIELDS_PER_SECOND
            shots.append(Shot(f"d-{round(sec):04d}", f"stage D {sec:g} s", field_no, root_name, path, False, False, stage_d_sha(root_name), STAGE_D_FIELDS_PER_SECOND))
        if any(f == STAGE_D_STEADY_FIELD for f, _ in snaps):
            steady = f"d-{round(STAGE_D_STEADY_FIELD / STAGE_D_FIELDS_PER_SECOND):04d}"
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
    source: str  # the run directory it was taken from: the capture key
    field: int = -1  # VI field the frame is from
    fn64_sha: str | None = None  # fn64 commit of that capture, when its run names one
    fps: int = LEGACY_FPS


@dataclass(frozen=True)
class LibraryEntry:
    key: str  # normalized sha256
    id: str  # its 12-hex prefix
    title: str  # local display name from the private ROM index, without region, revision and dump tags (titletags.parse)
    stages: dict[str, bool | None]  # A, B, C, NU: True passed, False failed, None not measured
    d_tier: str | None  # none, D0, D1, D2; None when Stage D never judged it
    blocker: str | None
    frame_state: str  # frame, blank (the capture was black throughout) or none
    first: str | None  # name of the first non-uniform frame
    steady: str | None  # name of the steady-screen frame (about 20 to 30 s in)
    frames: list[FrameRef]  # every frame, in time order
    d_tier_prev: str | None = None
    tier_changed: bool = False
    newly_nu: bool = False
    game_code: str = ""  # header game code: the family key; empty when the ROM could not be read
    country: str = ""
    revision: int = 0
    rom_size: int = 0
    variant_role: str = "primary"  # see families.ROLES
    variant_of: str | None = None  # key of the ROM this one is a variant of
    variant_note: str = ""  # why, in bytes and header fields; other ROMs by 12-hex id
    header_name: str = ""  # the ROM header's internal name; local
    rep_frame: str | None = None  # the frame the tile shows: never uniform when any frame is not
    rep_reason: str = ""  # title screen, best guess, no content frame or no frame
    title_detected: bool | None = None  # a frame reads as a title screen; None: not analysed
    title_frame: str | None = None
    title_score: float = 0.0
    title_why: str = ""  # the header-name share and the generic phrases that matched
    auto_flags: list[dict] = field(default_factory=list)  # analysis.AutoFlag as dicts: flag, frame, score, note
    title_confidence: str | None = None  # high, medium or low for the top title candidate; None: no content frame
    title_candidates: list[dict] = field(default_factory=list)  # analysis.Candidate dicts, best first, at most three
    near_duplicates: list[list] = field(default_factory=list)  # [frame, later frame, feature-print distance]: pairs that are one screen
    hunt: dict = field(default_factory=dict)  # the title hunt's trace summary (titletrace.Trace without its per-press answers) and fn64_commit; empty when none ran
    audio_alive: bool | None = None  # the capture's audio is audible for at least audio.ALIVE_SECONDS; None: no capture or no audio track
    audio_class: str | None = None  # silence, music, sfx or speech (the most common audible class); None as above
    audio_detail: dict = field(default_factory=dict)  # seconds, audible_seconds, mix per class
    screen_label: str | None = None  # screens.LABELS: what kind of screen the tile frame is; None: not labelled
    screen_confidence: int | None = None  # 0 to 100, the model's own
    screen_labels: dict[str, list] = field(default_factory=dict)  # frame name -> [label, confidence], every labelled frame
    logo_frames: list[dict] = field(default_factory=list)  # analysis.LogoFrame dicts: frame, games, why, cluster (an index shared by the matching frames); never title candidates
    title_raw: str = ""  # the index name as written, tags and all; local
    region: str = ""  # titletags region code (US, JP, EU, ...); the header country byte, else the name's tag; empty when neither says
    region_source: str = ""  # header, name or empty
    region_tag: str = ""  # the name's own region codes, "JP/US" for several; kept so a header that disagrees shows
    revision_tag: str = ""  # the name's revision, "Rev A" or "v1.1"
    revision_label: str = ""  # what the grid shows: the name's tag, else v1.N from the header version byte when it is above 0
    dump_status: str = "unknown"  # titletags.DUMP_STATUSES, from the name's dump flags
    dump_tags: list[str] = field(default_factory=list)  # those flags as written

    @property
    def family(self) -> str:
        """The grid's family key: the game code, or the ROM's own id when it has none."""
        return self.game_code or self.id

    def frame(self, name: str | None) -> FrameRef | None:
        return next((f for f in self.frames if f.name == name), None)

    @classmethod
    def from_json(cls, data: dict) -> LibraryEntry:
        return cls(**{**data, "frames": [FrameRef(**f) for f in data["frames"]]})


def frame_state(frames: list[FrameRef], blank_video: bool) -> str:
    return "frame" if frames else "blank" if blank_video else "none"


def family_fields(table: RomTable, log=print) -> dict[str, dict]:
    """Per ROM key, the header fields and the family role `families.classify` gives it. A ROM whose file cannot
    be read gets no fields and is its own family; ROMs of a family are compared byte for byte."""
    members = []
    for row in table.rows:
        path = table.paths.get(row.key, "")
        try:
            members.append(families.Member(row.key, families.read_header(Path(path)), path, families.is_verified_name(path)))
        except (OSError, families.FamilyError) as err:
            log(f"no header for {row.id}: {err}")
    roles = families.classify(members, lambda p: Path(p).read_bytes())
    return {m.key: {"game_code": m.header.game_code if families.GAME_CODE_RE.fullmatch(m.header.game_code) else "",
                    "country": m.header.country, "revision": m.header.revision, "rom_size": m.header.size, "header_name": m.header.name,
                    "variant_role": roles[m.key].role, "variant_of": roles[m.key].of, "variant_note": roles[m.key].note}
            for m in members}


def normalized_hashes(table: RomTable, log=print) -> dict[str, str]:
    """Per ROM key, the sha256 of its file normalized to big-endian: what the ledger's key should be."""
    out = {}
    for row in table.rows:
        try:
            out[row.key] = hashlib.sha256(families.normalize(Path(table.paths.get(row.key, "")).read_bytes())).hexdigest()
        except (OSError, families.FamilyError) as err:
            log(f"cannot hash {row.id}: {err}")
    return out


def family_report(table: RomTable, family: dict[str, dict], hashes: dict[str, str] | None = None) -> dict:
    """The corpus broken down by family role, for a person to read: counts, every family with more than
    one ROM, the ROMs the ledger already folded together from several index entries (a byte-order twin or a copy) and, when
    `hashes` is given, the ROMs whose normalized hash collides or does not equal the ledger key."""
    members: dict[str, list[dict]] = {}
    for row in table.rows:
        f = family.get(row.key)
        members.setdefault((f or {}).get("game_code") or row.id, []).append({
            "id": row.id, "role": (f or {}).get("variant_role", "primary"), "of": ((f or {}).get("variant_of") or "")[:12] or None,
            "country": (f or {}).get("country", ""), "revision": (f or {}).get("revision", 0), "size": (f or {}).get("rom_size", 0),
            "note": (f or {}).get("variant_note", "")})
    report = {
        "roms": len(table.rows), "families": len(members),
        "roles": dict(sorted(collections.Counter(m["role"] for ms in members.values() for m in ms).items())),
        "index_entries": sum(table.copies.values()),
        "same_rom_in_several_index_entries": sorted([key[:12], n] for key, n in table.copies.items() if n > 1),
        "multi_rom_families": {code: ms for code, ms in sorted(members.items()) if len(ms) > 1},
    }
    if hashes is not None:
        by_hash: dict[str, list[str]] = {}
        for key, h in hashes.items():
            by_hash.setdefault(h, []).append(key[:12])
        report["normalized_hash_collisions"] = sorted(sorted(ids) for ids in by_hash.values() if len(ids) > 1)
        report["key_is_not_the_normalized_hash"] = sorted(k[:12] for k, h in hashes.items() if k != h)
        report["unhashed"] = sorted(r.id for r in table.rows if r.key not in hashes)
    return report


def build_entries(table: RomTable, reel: dict[str, ReelRun], stage_d: dict, root: Path, ffmpeg: str,
                  limit: int | None = None, log=print, family: dict[str, dict] | None = None,
                  hunts: dict[str, HuntRun] | None = None) -> list[LibraryEntry]:
    """Extract every missing frame image under `root` and return one entry per ROM."""
    thumbs = store.private_dir(root / "thumbs")
    out: list[LibraryEntry] = []
    extracted = 0
    for row in table.rows:
        hunt = (hunts or {}).get(row.id)
        shots, first, steady = shots_for(reel.get(row.id), stage_d.get(row.id), hunt)
        rom_dir = store.private_dir(thumbs / row.id) if shots else thumbs / row.id
        if hunt:
            retire_stale_hunt_frames(rom_dir, hunt)
        kept: list[FrameRef] = []
        for shot in shots:
            # A legacy thumbnail with this name may have been sought at 60 Hz.
            suffix = f"-{shot.fps}hz" if shot.video and shot.fps != LEGACY_FPS else ""
            dst = rom_dir / f"{shot.name}{suffix}.jpg"
            if not dst.is_file() and not (limit is not None and extracted >= limit):
                if not extract(ffmpeg, shot, dst):
                    log(f"frame failed: {row.id} {shot.name}")
                    continue
                extracted += 1
            if dst.is_file():
                kept.append(FrameRef(shot.name, shot.label, str(dst.relative_to(root)), shot.source, shot.field, shot.fn64_sha, shot.fps))
        names = {f.name for f in kept}
        blank = row.id in reel and reel[row.id].first_field is None
        header = (family or {}).get(row.key, {})
        typed = titletags.typed_fields(row.title, header.get("country", ""), header.get("revision", 0))
        out.append(LibraryEntry(row.key, row.id, typed.pop("title"), row.stages, row.d_tier, row.blocker, frame_state(kept, blank),
                                first if first in names else None, steady if steady in names else None, kept,
                                row.d_tier_prev, row.tier_changed, row.newly_nu, hunt=hunt.summary if hunt else {}, **header, **typed))
    return out


def retire_stale_hunt_frames(rom_dir: Path, hunt: HuntRun) -> None:
    """Hunt frames are named by second, so a later hunt (another commit) would otherwise keep the earlier one's pictures."""
    marker = rom_dir / ".hunt-source"
    if marker.is_file() and marker.read_text() == hunt.source:
        return
    for stale in rom_dir.glob("h-*.jpg"):
        stale.unlink()
    store.write_private(marker, hunt.source)


def captured_ids(captures: Path) -> set[str]:
    """ROM ids a capture pass has already finished under `captures` (a record or the bin's own capture.json)."""
    return {p.parent.parent.name for name in ("record.json", "capture.json") for p in (captures / "roms").glob(f"*/play/{name}")}


def capture_records(captures: Path) -> dict[str, tuple[str | None, float]]:
    """Per ROM id captured under `captures`: the fn64 commit the capture ran (None when only the bin's
    own capture.json is there) and when it finished."""
    out = {}
    for play in (captures / "roms").glob("*/play"):
        if (found := read_capture(play)) is not None:
            out[play.parent.name] = (found[2], found[1])
    return out


RENDER_FLAGS = ("bottom_half_blank", "static", "lopsided")  # auto flags that blame the renderer: a later binary can clear them


def refresh_captures(entries: list[LibraryEntry], records: dict[str, tuple[str | None, float]], commit: str) -> list[LibraryEntry]:
    """ROMs the ledger says reach live VI and have no capture at `commit` yet, that either have no usable frame
    (none, or only black ones) or carry a render-blaming auto flag (RENDER_FLAGS): a flag measured on an older
    binary is stale once a renderer fix lands, and only a new capture can say. The least recently captured first,
    so a pass the window cuts short starts the next night where it stopped."""
    def due(e: LibraryEntry) -> bool:
        return e.frame_state != "frame" or any(f["flag"] in RENDER_FLAGS for f in e.auto_flags)
    todo = [e for e in entries if e.stages["B"] is True and due(e) and records.get(e.id, (None, 0.0))[0] != commit]
    return sorted(todo, key=lambda e: (records.get(e.id, (None, 0.0))[1], e.id))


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
    if data.get("schema") not in READABLE_SCHEMAS:
        raise SystemExit(f"{path} has schema {data.get('schema')!r}; this code reads {', '.join(READABLE_SCHEMAS)}. "
                         "Restart the server from current code, or rerun `grid.py build`")
    try:
        return [LibraryEntry.from_json(e) for e in data["roms"]]
    except (TypeError, KeyError) as err:
        raise SystemExit(f"{path} does not match this code ({type(err).__name__}: {err}). "
                         "Restart the server from current code, or rerun `grid.py build`") from err


# --- flags ----------------------------------------------------------------------------------------

def write_bytes_private(path: Path, data: bytes) -> None:
    """Write a 0600 file in one step, through a temp file in the same private directory."""
    store.private_dir(path.parent)
    tmp = path.with_name(f".{path.name}.part")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "wb") as handle:
        handle.write(data)
    os.replace(tmp, path)


class EventLog:
    """An append-only JSONL file of events: one write per event, private files, never edited in place."""

    def __init__(self, path: Path):
        self.path = path
        self.lock = threading.Lock()

    def append(self, event: dict) -> None:
        store.private_dir(self.path.parent)
        with self.lock:
            store.append_private(self.path, json.dumps(event, sort_keys=True))

    def read(self) -> list[dict]:
        if not self.path.is_file():
            return []
        with self.lock:
            lines = self.path.read_text(encoding="utf-8").splitlines()
        return [json.loads(line) for line in lines if line.strip()]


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
