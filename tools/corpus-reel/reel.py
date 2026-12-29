#!/usr/bin/env python3
"""Corpus reel driver: select ROMs, run headless captures, build a private gallery.

Everything private (ROM paths, frames, videos, ids) stays under --out, which
lives outside git. This script holds no ROM names, paths, or hashes.

    reel.py build
    reel.py select   --sweep S.jsonl --index I.json [--n-c 6 --n-b 2 --n-crash 2]
    reel.py run      [--jobs 2] [--fields 1800]
    reel.py gallery
    reel.py pins export [--kind K] [--status S]   (the grid's pin annotations; see grid.py)
    reel.py all      --sweep S.jsonl --index I.json
"""
import argparse
import collections
import concurrent.futures
import html
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "corpus-ledger"))
import signature  # noqa: E402  (shared with tools/corpus-ledger)

os.umask(0o077)

TOOL_DIR = Path(__file__).resolve().parent
REPO = TOOL_DIR.parent.parent
_EXE = "fn64-corpus-reel.exe" if os.name == "nt" else "fn64-corpus-reel"
BIN = Path(os.environ["FN64_REEL_BIN"]) if os.environ.get("FN64_REEL_BIN") else TOOL_DIR / "target/release" / _EXE
FFMPEG = os.environ.get("FN64_REEL_FFMPEG", "ffmpeg")
FFPROBE = os.environ.get("FN64_REEL_FFPROBE", "ffprobe")
INPUT_STANDARD = TOOL_DIR / "input/standard.toml"
INPUT_ATTRACT = TOOL_DIR / "input/attract.toml"
INPUT_HUNT: Path | None = None  # the title hunt's generated script (titletrace.schedule_toml), set by `grid.py title-hunt`
DEFAULT_OUT = Path.home() / ".local/state/pm/fn64-corpus-reel/poc"
STRIP_FIELDS = (60, 420, 600, 900, 1380, 1740)
WALL_TIMEOUT_SECS = 600
# Set by full.py --diag-census: arm the capture's fn64-diag census and keep its
# entries in record.json (docs/UNMODELED-CENSUS.md).
DIAG_CENSUS = False
NICE_LEVEL = 15
CAPTURE_ENV = {"FN64_MPROTECT_BARRIER": "1", "FN64_ABSENT_N64DD": "1"}

STAGE_LABEL = {
    "A": "Stage A: no live VI",
    "B": "Stage B: live VI, no graphics",
    "C": "Stage C: rendered graphics",
}


def private_dir(path: Path) -> Path:
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(path, 0o700)
    return path


def write_private(path: Path, data: str | bytes) -> None:
    mode = "wb" if isinstance(data, bytes) else "w"
    kwargs = {} if isinstance(data, bytes) else {"encoding": "utf-8"}
    tmp = path.with_name(f".{path.name}.{os.getpid()}.{threading.get_ident()}.tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, mode, **kwargs) as handle:
        handle.write(data)
    os.replace(tmp, path)


def run_text(argv, cwd=None) -> str:
    return subprocess.run(argv, cwd=cwd, capture_output=True, text=True, check=True).stdout


# --- classification -------------------------------------------------------

def classify_stage(capture: dict) -> str:
    if capture.get("non_black_frames", 0) > 0:
        return "C"
    if capture.get("vi_interrupts", 0) > 0:
        return "B"
    return "A"


normalize_location = signature.normalize_location


_PROGRESS = re.compile(r"\[corpus-reel\] field (\d+) emulation ([0-9.]+)s")


def backstop_capture(stderr: str, wall_cap: float, fields: int) -> dict:
    """Capture record for a process the driver killed at the wall backstop.

    The capture wrote nothing, so progress comes from its last stderr marker
    (every 300 fields); the stage is a lower bound because frames were lost."""
    marks = _PROGRESS.findall(stderr or "")
    field, used = (int(marks[-1][0]), float(marks[-1][1])) if marks else (0, 0.0)
    return {
        "schema": "fn64.corpus-reel.capture.v1",
        "vi_fields": field, "vi_interrupts": field, "frames_captured": 0, "non_black_frames": 0,
        "target_fields": fields, "timed_out": True, "cap_kind": "wall_backstop", "cap_secs": wall_cap,
        "emulation_secs_used": used, "backstop_kill": True,
        "stderr_tail": (stderr or "")[-400:],
    }


def crash_summary(capture: dict) -> str | None:
    crash = capture.get("crash")
    if crash:
        where = normalize_location(crash.get("location") or "") or "unknown location"
        field = crash.get("field")
        at = f" (field {field})" if field is not None else ""
        return f"{crash.get('phase', 'run')} panic at {where}{at}: {crash.get('message', '')}".strip()
    if capture.get("timed_out"):
        if capture.get("cap_kind") == "wall_backstop":
            return f"driver wall-clock backstop of {capture.get('cap_secs', '?')} s killed the capture after about field {capture.get('vi_fields', '?')} (last progress marker; no video kept)"
        kind = {"process_cpu": "process CPU", "thread_cpu": "emulation-thread CPU", "wall": "wall-clock"}.get(capture.get("cap_kind"), "time")
        return f"{kind} cap of {capture.get('cap_secs', '?')} s reached at field {capture.get('vi_fields', '?')} of {capture.get('target_fields', '?')}"
    return None


# --- selection ------------------------------------------------------------

def stride_pick(items: list, n: int) -> list:
    if n <= 0 or not items:
        return []
    if len(items) <= n:
        return list(items)
    step = len(items) / n
    return [items[int(i * step)] for i in range(n)]


def select_roms(sweep_rows: list[dict], index_entries: list[dict], n_c: int, n_b: int, n_crash: int) -> list[dict]:
    by_sha = {e["sha256"]: e for e in index_entries}
    rows = sorted((r for r in sweep_rows if r["sha256"] in by_sha), key=lambda r: r["sha256"])

    def distinct_by_cart(candidates):
        seen, out = set(), []
        for r in candidates:
            cart = by_sha[r["sha256"]].get("cart_id")
            if cart not in seen:
                seen.add(cart)
                out.append(r)
        return out

    c_pool = distinct_by_cart(r for r in rows if r["outcome"] == "live_vi_gfx_audio")
    b_pool = distinct_by_cart(
        r for r in rows if r["outcome"] == "live_vi_uniform" and r.get("vi_irqs", 0) >= 55 and r.get("gfx_tasks", 0) == 0
    )
    crash_by_loc: dict[str, dict] = {}
    for r in rows:
        if str(r["outcome"]).startswith("panic:"):
            crash_by_loc.setdefault(r["outcome"], r)
    crash_pool = list(crash_by_loc.values())

    picks = []
    for kind, pool, n in (("C", c_pool, n_c), ("B", b_pool, n_b), ("crash", crash_pool, n_crash)):
        for r in stride_pick(pool, n):
            entry = by_sha[r["sha256"]]
            picks.append(
                {
                    "rom_id": r["sha256"][:12],
                    "sha256": r["sha256"],
                    "cart_id": entry.get("cart_id"),
                    "path": entry["path"],
                    "selected_as": kind,
                    "sweep_outcome": r["outcome"],
                    "save_retry": r.get("save_retry"),
                }
            )
    return picks


# --- capture --------------------------------------------------------------

def ffprobe_media(video: Path) -> dict | None:
    if not video.is_file():
        return None
    out = run_text([FFPROBE, "-v", "error", "-show_streams", "-show_format", "-of", "json", str(video)])
    data = json.loads(out)
    media = {"duration_s": float(data["format"]["duration"]), "bytes": int(data["format"]["size"])}
    for s in data["streams"]:
        if s["codec_type"] == "video":
            media["video"] = {"codec": s["codec_name"], "width": s["width"], "height": s["height"], "frames": int(s.get("nb_frames", 0))}
        elif s["codec_type"] == "audio":
            media["audio"] = {"codec": s["codec_name"], "rate_hz": int(s["sample_rate"]), "channels": s["channels"]}
    return media


def make_strip(video: Path, out: Path, frames: int) -> None:
    picks = [f for f in STRIP_FIELDS if f < frames]
    if not picks:
        return
    expr = "+".join(f"eq(n\\,{f})" for f in picks)
    subprocess.run(
        [FFMPEG, "-y", "-hide_banner", "-loglevel", "error", "-i", str(video),
         "-vf", f"select='{expr}',scale=160:120,tile={len(picks)}x1", "-frames:v", "1", "-fps_mode", "passthrough", str(out)],
        check=True,
    )


def low_priority_prefix() -> list[str]:
    nice = shutil.which("nice")
    return [nice, "-n", str(NICE_LEVEL)] if nice and os.name == "posix" else []


ARTIFACTS = ("capture.json", "video.mp4", "video.silent.mp4", "poster.png", "strip.jpg", "frame-hashes.json", "audio.s16le", "record.json", "diag-census.json")


def clear_artifacts(out_dir: Path) -> None:
    for name in ARTIFACTS:
        (out_dir / name).unlink(missing_ok=True)


RUN_SLOT_WAIT_SECS = 6 * 3600
_RUN_SLOT_CLI: list[str | None] = []


def run_slot_cli() -> str | None:
    """The Studio run-pool slot CLI, if this host has one that knows the `run` pool.
    FN64_REEL_RUN_SLOT=off opts out (other hosts have no such pool)."""
    if os.environ.get("FN64_REEL_RUN_SLOT") == "off" or not shutil.which("node"):
        return None
    if _RUN_SLOT_CLI:
        return _RUN_SLOT_CLI[0]
    found = None
    code_root = Path(os.environ.get("FN64_CODE_ROOT") or "/Volumes/External/Code")
    for cand in (os.environ.get("FN64_BUILD_SLOT_CLI"), str(Path.home() / ".config/pm/bin/build-slot.mjs"),
                 str(code_root / "pm/scripts/build-slot.mjs")):
        if not cand or not Path(cand).is_file():
            continue
        probe = subprocess.run(["node", cand, "status", "--pool", "run"], capture_output=True, text=True)
        if probe.returncode == 0 and '"pool":"run"' in probe.stdout.replace(" ", ""):
            found = cand
            break
    _RUN_SLOT_CLI.append(found)
    return found


def run_slot_prefix(holder: str) -> list[str]:
    cli = run_slot_cli()
    if cli is None:
        return []
    return ["node", cli, "exec", "--pool", "run", "--holder", holder, "--wait-sec", str(RUN_SLOT_WAIT_SECS), "--"]


def run_capture(argv: list[str], holder: str = "corpus-reel") -> tuple[int, float, str, bool, float]:
    """Returns (returncode, wall secs, stderr, killed_by_backstop, secs waiting for a run slot).

    The wall backstop runs from the capture's first log line, not from spawn, so time
    spent queued for a run-pool slot is never counted against it."""
    env = dict(os.environ, **CAPTURE_ENV)
    spawned = time.monotonic()
    posix = os.name == "posix"
    proc = subprocess.Popen(
        [*run_slot_prefix(holder), *low_priority_prefix(), *argv], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        text=True, start_new_session=posix,
    )
    lines: list[str] = []
    began: list[float] = []

    def pump() -> None:
        for line in proc.stderr:
            lines.append(line)
            if not began and line.startswith("[corpus-reel]"):
                began.append(time.monotonic())

    reader = threading.Thread(target=pump, daemon=True)
    reader.start()
    killed = False
    while True:
        try:
            proc.wait(timeout=1)
            break
        except subprocess.TimeoutExpired:
            now = time.monotonic()
            limit = (began[0] + WALL_TIMEOUT_SECS) if began else (spawned + RUN_SLOT_WAIT_SECS + WALL_TIMEOUT_SECS)
            if now > limit:
                killed = True
                if posix:
                    os.killpg(proc.pid, signal.SIGKILL)
                else:
                    proc.kill()
                proc.wait()
                break
    reader.join(timeout=10)
    start = began[0] if began else spawned
    return proc.returncode, time.monotonic() - start, "".join(lines), killed, start - spawned


RUNNING_LOCK = threading.Lock()
RUNNING_CAPTURES = 0


def load1() -> float | None:
    try:
        return round(os.getloadavg()[0], 2)
    except (AttributeError, OSError):
        return None


def capture_one(rom: dict, variant: str, out_root: Path, fields: int, git_info: dict, cap_secs: int | None = None) -> dict:
    global RUNNING_CAPTURES
    with RUNNING_LOCK:
        RUNNING_CAPTURES += 1
        parallel_at_start = RUNNING_CAPTURES
    load_start = load1()
    try:
        record = _capture_one(rom, variant, out_root, fields, git_info, cap_secs)
    finally:
        with RUNNING_LOCK:
            RUNNING_CAPTURES -= 1
    record["load"] = {"load1_start": load_start, "load1_end": load1(), "parallel_at_start": parallel_at_start}
    write_private(out_root / "roms" / rom["rom_id"] / variant / "record.json", json.dumps(record, indent=2))
    return record


def _capture_one(rom: dict, variant: str, out_root: Path, fields: int, git_info: dict, cap_secs: int | None) -> dict:
    out_dir = private_dir(out_root / "roms" / rom["rom_id"] / variant)
    script = INPUT_STANDARD if variant == "play" else INPUT_HUNT if variant == "hunt" and INPUT_HUNT is not None else INPUT_ATTRACT
    base = [str(BIN), "--ffmpeg", FFMPEG, "--rom", rom["path"], "--out-dir", str(out_dir), "--fields", str(fields), "--input", str(script)]
    save_type = rom.get("save_retry")
    save_retry = save_type
    if cap_secs is not None:
        base += ["--timeout-secs", str(cap_secs)]
    if DIAG_CENSUS:
        base.append("--diag-census")
    argv = base + (["--save-type", save_type] if save_type else [])
    clear_artifacts(out_dir)
    rc, wall, err, killed, queued = run_capture(argv, f"corpus-reel-{rom['rom_id']}")
    capture = load_capture(out_dir)
    msg = (capture or {}).get("crash", {}) or {}
    text = msg.get("message", "")
    retry = "flash" if "osFlashInit_recomp" in text else "eeprom16k" if ("osEeprom" in text and "backing" in text) else None
    if retry and retry != save_type:
        save_retry = retry
        clear_artifacts(out_dir)
        rc, wall, err, killed, queued2 = run_capture(base + ["--save-type", retry], f"corpus-reel-{rom['rom_id']}")
        queued += queued2
        capture = load_capture(out_dir)
    if capture is None and killed:
        capture = backstop_capture(err, WALL_TIMEOUT_SECS, fields)
    elif capture is None:
        sig = -rc if rc < 0 else None
        capture = {
            "schema": "fn64.corpus-reel.capture.v1",
            "vi_fields": 0, "vi_interrupts": 0, "frames_captured": 0, "non_black_frames": 0,
            "crash": {"phase": "process", "location": "", "message": f"capture process died without writing a record (rc={rc}, signal={sig})"},
            "stderr_tail": err[-400:],
        }
    video = out_dir / "video.mp4"
    media = ffprobe_media(video)
    if media and capture.get("frames_captured"):
        make_strip(video, out_dir / "strip.jpg", capture["frames_captured"])
    stage = classify_stage(capture)
    record = {
        "schema": "fn64.corpus-reel.record.v1",
        "rom_id": rom["rom_id"],
        "rom_sha256": rom["sha256"],
        "cart_id": rom.get("cart_id"),
        "selected_as": rom["selected_as"],
        "sweep_outcome": rom["sweep_outcome"],
        "variant": variant,
        "fn64_commit": git_info["commit"],
        "tool_tree_dirty": git_info["dirty"],
        "stage": stage,
        "stage_label": STAGE_LABEL[stage],
        "has_audio": capture.get("audio_nonzero_samples", 0) > 0,
        "vi_fields": capture.get("vi_fields", 0),
        "frames_captured": capture.get("frames_captured", 0),
        "crash_reason": crash_summary(capture),
        "last_frame_before_crash": capture.get("last_frame_before_crash"),
        "save_type_used": save_retry or capture.get("save_type"),
        "driver_wall_secs": round(wall, 2),
        "run_slot_wait_secs": round(queued, 2),
        "media": media,
        "bytes": {
            name: (out_dir / name).stat().st_size
            for name in ("video.mp4", "poster.png", "strip.jpg")
            if (out_dir / name).is_file()
        },
        "capture": capture,
    }
    if DIAG_CENSUS:
        record["census_status"], record["census"] = load_census(out_dir / "diag-census.json")
    write_private(out_dir / "record.json", json.dumps(record, indent=2))
    return record


DIAG_CENSUS_SCHEMA = "fn64.diag-census.v1"


def load_census(path: Path) -> tuple[str, dict | None]:
    """A missing, unreadable or malformed census is recorded as such; it never
    costs the capture's own record."""
    if not path.is_file():
        return "missing", None
    try:
        census = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        return f"corrupt: {error}", None
    if not isinstance(census, dict) or census.get("schema") != DIAG_CENSUS_SCHEMA:
        return "corrupt: not a fn64.diag-census.v1 object", None
    if not isinstance(census.get("entries"), list):
        return "corrupt: entries is not a list", None
    return "collected", census


def load_capture(out_dir: Path) -> dict | None:
    path = out_dir / "capture.json"
    if not path.is_file():
        return None
    return json.loads(path.read_text(encoding="utf-8"))


def git_info() -> dict:
    return {
        "commit": run_text(["git", "rev-parse", "HEAD"], cwd=REPO).strip(),
        "dirty": bool(run_text(["git", "status", "--porcelain", "--", "crates", "tools/corpus-reel"], cwd=REPO).strip()),
    }


def compare_variants(out_root: Path, rom_id: str) -> dict | None:
    play = out_root / "roms" / rom_id / "play"
    attract = out_root / "roms" / rom_id / "attract"
    if not (play / "frame-hashes.json").is_file() or not (attract / "frame-hashes.json").is_file():
        return None
    a = json.loads((attract / "frame-hashes.json").read_text(encoding="utf-8"))
    p = json.loads((play / "frame-hashes.json").read_text(encoding="utf-8"))
    play_cap = json.loads((play / "capture.json").read_text(encoding="utf-8"))
    n = min(len(a), len(p))
    diff = [i for i in range(n) if a[i] != p[i]]
    return {
        "rom_id": rom_id,
        "frames_compared": n,
        "first_divergent_field": diff[0] if diff else None,
        "divergent_fields": len(diff),
        "input_first_nonneutral_field": play_cap.get("input", {}).get("first_nonneutral_field"),
    }


# --- gallery --------------------------------------------------------------

def esc(value) -> str:
    return html.escape(str(value), quote=True)


def fmt_bytes(n: int) -> str:
    return f"{n / 1_048_576:.1f} MiB" if n >= 1_048_576 else f"{n / 1024:.0f} KiB"


def render_variant(rec: dict, rom_dir_rel: str) -> str:
    base = f"{rom_dir_rel}/{rec['variant']}"
    cap = rec["capture"]
    has_video = rec["bytes"].get("video.mp4")
    if has_video:
        media = (
            f'<video controls preload="none" width="320" height="240" '
            f'poster="{esc(base)}/poster.png" src="{esc(base)}/video.mp4"></video>'
        )
    elif rec["bytes"].get("poster.png"):
        media = f'<img width="320" height="240" src="{esc(base)}/poster.png" alt="last captured field">'
    else:
        media = '<div class="noframe">no frames captured</div>'
    strip = f'<img class="strip" src="{esc(base)}/strip.jpg" alt="timeline strip">' if rec["bytes"].get("strip.jpg") else ""
    crash = f'<p class="crash">{esc(rec["crash_reason"])}</p>' if rec["crash_reason"] else ""
    last = (
        f'<p class="dim">last frame before crash: field {esc(rec["last_frame_before_crash"])}</p>'
        if rec.get("last_frame_before_crash") is not None
        else ""
    )
    sizes = " + ".join(f"{k.split('.')[0]} {fmt_bytes(v)}" for k, v in rec["bytes"].items())
    return f"""
<div class="variant">
  <h4>{esc(rec['variant'])} <span class="dim">({esc(cap.get('input', {}).get('name', 'n/a'))})</span></h4>
  {media}{strip}{crash}{last}
  <p class="dim">fields {rec['vi_fields']} · frames {rec['frames_captured']} · unique {cap.get('unique_presents', 0)} · non-black {cap.get('non_black_frames', 0)}
  · gfx tasks {cap.get('gfx_tasks', 0)} · audio {'yes' if rec['has_audio'] else 'silent'}
  · {rec['driver_wall_secs']}s wall · {esc(sizes)}</p>
</div>"""


def build_gallery(out_root: Path, summary: dict | None) -> Path:
    records: dict[str, dict[str, dict]] = collections.OrderedDict()
    for rec_path in sorted((out_root / "roms").glob("*/*/record.json")):
        rec = json.loads(rec_path.read_text(encoding="utf-8"))
        records.setdefault(rec["rom_id"], {})[rec["variant"]] = rec
    order = {"C": 0, "B": 1, "crash": 2}
    cards = []
    def head_of(variants):
        return variants.get("play") or next(iter(variants.values()))

    for rom_id, variants in sorted(records.items(), key=lambda kv: (order.get(head_of(kv[1])["selected_as"], 9), kv[0])):
        head = head_of(variants)
        stage = head["stage"]
        extra = ""
        if head["crash_reason"]:
            extra += '<span class="badge crashed">crashed</span>'
        if head["has_audio"]:
            extra += '<span class="badge audio">audio</span>'
        body = "".join(render_variant(v, f"roms/{rom_id}") for v in variants.values())
        cards.append(
            f"""
<section class="card">
  <header><span class="badge stage{stage}">{esc(head['stage_label'])}</span>{extra}
  <code>{esc(head['cart_id'])} · {esc(rom_id)}</code></header>
  <div class="variants">{body}</div>
  <p class="dim">fn64 {esc(head['fn64_commit'][:10])} · sweep outcome <code>{esc(str(head['sweep_outcome'])[:40])}</code></p>
</section>"""
        )
    summary_html = ""
    if summary:
        summary_html = (
            f"<p class='dim'>{summary['roms']} ROMs · mean {summary['mean_wall_secs']:.0f}s wall and "
            f"{fmt_bytes(int(summary['mean_bytes']))} per capture · est. 350 ROMs (class-weighted): {summary['stratified_350']['hours_serial']:.1f} h serial, "
            f"{fmt_bytes(int(summary['stratified_350']['bytes']))}</p>"
        )
    page = f"""<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><title>fn64 corpus reel (private POC)</title>
<style>
body{{font:14px/1.4 system-ui,sans-serif;background:#14161a;color:#e6e6e6;margin:1.5rem}}
h1{{font-size:1.2rem}} .grid{{display:grid;grid-template-columns:repeat(auto-fill,minmax(680px,1fr));gap:1rem}}
.card{{background:#1e2127;border:1px solid #2d323b;border-radius:8px;padding:.8rem}}
.card header{{display:flex;gap:.5rem;align-items:center;margin-bottom:.5rem}}
.variants{{display:flex;gap:1rem;flex-wrap:wrap}} video,img{{background:#000;border-radius:4px}}
.strip{{display:block;width:320px;height:auto;margin-top:.3rem}}
.badge{{padding:.1rem .5rem;border-radius:99px;font-size:.75rem;font-weight:600}}
.stageC{{background:#1f6f43}}.stageB{{background:#8a6d1a}}.stageA{{background:#8a3a3a}}.crashed{{background:#b3261e}}.audio{{background:#2d5fa8}}
.crash{{color:#ff8a80;font-family:ui-monospace,monospace;font-size:.8rem;max-width:320px;word-break:break-word}}
.dim{{color:#9aa3af;font-size:.78rem;margin:.3rem 0}} .noframe{{width:320px;height:240px;display:grid;place-items:center;background:#000;color:#777}}
code{{font-size:.8rem}}
</style></head><body>
<h1>fn64 corpus reel: private proof of concept</h1>
<p class="dim">Local viewing only. PAL runs at 50 fields per second and NTSC and M-PAL at 60. 640x480, H.264 + AAC. Not for upload.</p>
{summary_html}
<div class="grid">{''.join(cards)}</div>
</body></html>"""
    path = out_root / "index.html"
    write_private(path, page)
    return path


# --- summary --------------------------------------------------------------

# Per-class counts in the 350-ROM stage-4 sweep (live_vi_gfx + live_vi_gfx_audio, live_vi_uniform, panics + sigbus).
SWEEP_POPULATION = {"C": 96, "B": 230, "crash": 24}


def stratified_estimate(recs: list[dict], population: dict[str, int]) -> dict:
    """Weights each selection class by its population share; the unweighted mean over-represents crashes."""
    walls = collections.defaultdict(list)
    sizes = collections.defaultdict(list)
    for r in recs:
        walls[r["selected_as"]].append(r["driver_wall_secs"])
        sizes[r["selected_as"]].append(sum(r["bytes"].values()))
    total_s = total_b = 0.0
    for kind, n in population.items():
        if walls[kind]:
            total_s += n * sum(walls[kind]) / len(walls[kind])
            total_b += n * sum(sizes[kind]) / len(sizes[kind])
    return {
        "population": population,
        "samples_per_class": {k: len(v) for k, v in walls.items()},
        "hours_serial": total_s / 3600,
        "hours_2_parallel": total_s / 3600 / 2,
        "bytes": total_b,
    }


def build_summary(out_root: Path, total_roms: int = 350) -> dict:
    recs = [json.loads(p.read_text(encoding="utf-8")) for p in sorted((out_root / "roms").glob("*/play/record.json"))]
    if not recs:
        return {"roms": 0, "by_stage": {}, "per_rom": [], "mean_wall_secs": 0.0, "max_wall_secs": 0.0, "mean_bytes": 0.0,
                "stratified_350": stratified_estimate([], SWEEP_POPULATION)}
    walls = [r["driver_wall_secs"] for r in recs]
    sizes = [sum(r["bytes"].values()) for r in recs]
    mean_wall = sum(walls) / len(walls)
    mean_bytes = sum(sizes) / len(sizes)
    by_stage = collections.Counter(r["stage"] for r in recs)
    summary = {
        "roms": len(recs),
        "by_stage": dict(by_stage),
        "per_rom": [
            {"rom_id": r["rom_id"], "stage": r["stage"], "wall_secs": r["driver_wall_secs"], "bytes": sum(r["bytes"].values()),
             "frames": r["frames_captured"], "crash": bool(r["crash_reason"])}
            for r in recs
        ],
        "mean_wall_secs": mean_wall,
        "max_wall_secs": max(walls),
        "mean_bytes": mean_bytes,
        "stratified_350": stratified_estimate(recs, SWEEP_POPULATION),
        "est_350_hours_serial_unweighted": mean_wall * total_roms / 3600,
        "est_350_bytes_unweighted": mean_bytes * total_roms,
    }
    write_private(out_root / "summary.json", json.dumps(summary, indent=2))
    return summary


# --- commands -------------------------------------------------------------

def cmd_build(_args) -> None:
    subprocess.run(["cargo", "build", "--release", "--locked"], cwd=TOOL_DIR, check=True)


def cmd_select(args) -> None:
    out = private_dir(Path(args.out))
    rows = [json.loads(line) for line in Path(args.sweep).read_text(encoding="utf-8").splitlines() if line.strip()]
    index = json.loads(Path(args.index).read_text(encoding="utf-8"))["entries"]
    picks = select_roms(rows, index, args.n_c, args.n_b, args.n_crash)
    write_private(out / "selection.json", json.dumps(picks, indent=2))
    print(f"selected {len(picks)} ROMs: {dict(collections.Counter(p['selected_as'] for p in picks))}")


def cmd_run(args) -> None:
    out = Path(args.out)
    picks = json.loads((out / "selection.json").read_text(encoding="utf-8"))
    git = git_info()
    jobs = [] if args.attract_only else [(p, "play") for p in picks]
    if args.attract_for is not None:
        jobs.append((picks[args.attract_for], "attract"))
    private_dir(out / "roms")
    started = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(max_workers=min(args.jobs, 2)) as pool:
        futures = {pool.submit(capture_one, rom, variant, out, args.fields, git): (rom, variant) for rom, variant in jobs}
        for fut in concurrent.futures.as_completed(futures):
            rom, variant = futures[fut]
            rec = fut.result()
            print(f"[{rom['rom_id']}/{variant}] {rec['stage']} frames={rec['frames_captured']} wall={rec['driver_wall_secs']}s crash={bool(rec['crash_reason'])}", flush=True)
    print(f"batch wall {time.monotonic() - started:.0f}s")
    cmd_gallery(args)


def cmd_gallery(args) -> None:
    out = Path(args.out)
    summary = build_summary(out)
    comparisons = [c for c in (compare_variants(out, p.parent.parent.name) for p in sorted((out / "roms").glob("*/attract/record.json"))) if c]
    write_private(out / "attract-vs-play.json", json.dumps(comparisons, indent=2))
    print(f"gallery: {build_gallery(out, summary)}")


def cmd_all(args) -> None:
    cmd_build(args)
    cmd_select(args)
    cmd_run(args)


def main() -> None:
    if sys.argv[1:2] == ["pins"]:
        import pins  # the grid's pin annotations; see grid.py

        sys.exit(pins.main(sys.argv[2:]))
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", choices=["build", "select", "run", "gallery", "all"])
    ap.add_argument("--out", default=str(DEFAULT_OUT))
    ap.add_argument("--sweep")
    ap.add_argument("--index")
    ap.add_argument("--n-c", type=int, default=6)
    ap.add_argument("--n-b", type=int, default=2)
    ap.add_argument("--n-crash", type=int, default=2)
    ap.add_argument("--jobs", type=int, default=2)
    ap.add_argument("--fields", type=int, default=1800)
    ap.add_argument("--attract-only", action="store_true", help="run only the attract-only variant (needs --attract-for)")
    ap.add_argument("--attract-for", type=int, default=0, help="selection index that also gets an attract-only run (-1 for none)")
    args = ap.parse_args()
    if args.attract_for is not None and args.attract_for < 0:
        args.attract_for = None
    {"build": cmd_build, "select": cmd_select, "run": cmd_run, "gallery": cmd_gallery, "all": cmd_all}[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
