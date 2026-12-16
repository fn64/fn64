#!/usr/bin/env python3
"""Stage D (playable) probe driver and verdict.

  stage_d.py build
  stage_d.py select --sweep SWEEP.jsonl --index INDEX.json [--n 20] [--seed S]
  stage_d.py run      # driven, control and late-probe runs per selected ROM
  stage_d.py analyze  # verdicts.json + summary.json from the runs
  stage_d.py scoreboard --summary-json LATEST.json   # write Stage D fields only

Definitions live in docs/STAGE-D.md; thresholds in criteria.toml. Outputs go
under --out (default ~/.local/state/pm/fn64-stage-d/<label>), never into git.
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
import tomllib
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
FPS = 60
CRITERIA_SCHEMA = "fn64.stage-d.criteria.v1"
RUN_SCHEMA = "fn64.stage-d.run.v1"
DEFAULT_OUT = Path.home() / ".local" / "state" / "pm" / "fn64-stage-d" / "sample"
BIN = HERE / "target" / "release" / ("fn64-stage-d.exe" if os.name == "nt" else "fn64-stage-d")
STAGE_C_OUTCOMES = {"live_vi_gfx", "live_vi_gfx_audio"}
# Every capture holds one Studio `run` slot (FIFO, shared cap, load-gated) for
# its whole life; the local Gate below only bounds this driver's own fan-out.
RUN_SLOT_WAIT_SECS = 7200
# build-slot.mjs exits 75 when it gave up waiting (load admission or a slot)
# without starting the capture.
RUN_SLOT_BUSY_EXIT = 75
RUN_SLOT_CLI_DEFAULTS = (
    str(Path.home() / ".config" / "pm" / "bin" / "build-slot.mjs"),
    "/Volumes/External/Code/pm/scripts/build-slot.mjs",
)


def run_slot_prefix(candidates=None, env=os.environ) -> list[str]:
    """`node build-slot.mjs exec --pool run ... --` on hosts with the Studio
    slot pool; empty where FN64_RUN_SLOT=off opts out. A host without the CLI
    fails loudly rather than bypassing the pool. Resolve it on the main thread:
    SystemExit raised in a worker thread is swallowed."""
    if env.get("FN64_RUN_SLOT") == "off":
        return []
    if candidates is None:
        candidates = (env.get("FN64_RUN_SLOT_CLI", ""), *RUN_SLOT_CLI_DEFAULTS)
    cli = next((c for c in candidates if c and Path(c).is_file()), None)
    if cli is None:
        raise SystemExit("stage_d: build-slot.mjs not found; set FN64_RUN_SLOT_CLI or FN64_RUN_SLOT=off")
    return ["node", cli, "exec", "--pool", "run", "--holder", "stage-d",
            "--wait-sec", str(RUN_SLOT_WAIT_SECS), "--"]


def load_criteria(path: Path = HERE / "criteria.toml") -> dict:
    c = tomllib.loads(path.read_text())
    if c.get("schema") != CRITERIA_SCHEMA:
        raise SystemExit(f"{path}: schema is not {CRITERIA_SCHEMA}")
    return c


def write_json(path: Path, value) -> None:
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(value, indent=1, sort_keys=True))
    os.chmod(tmp, 0o600)
    tmp.replace(path)


def normalize_site(location: str | None) -> str | None:
    """Crash site without host prefix or column: crates/x/src/y.rs:123."""
    if not location:
        return None
    m = re.search(r"((?:crates|tools|vendor)/.*?):(\d+)(?::\d+)?$", location.replace("\\", "/"))
    return f"{m.group(1)}:{m.group(2)}" if m else location


# ---------------------------------------------------------------- analysis


@dataclass(frozen=True)
class Delivered:
    """A hold whose pad the guest actually read, starting at its first read."""

    field: int
    buttons: int
    stick: tuple[int, int]


def delivered_presses(run: dict, start: int = 0) -> list[Delivered]:
    """Reads of a held pad at or after `start`; a hold spanning `start` counts
    from its first read at or after it."""
    trace = run["trace"]
    polls = trace["polls"]
    mute = run.get("mute_from")
    out = []
    for h in trace["holds"]:
        if h["reads"] == 0 or h["to"] <= start:
            continue
        end = min(h["to"], len(polls), mute if mute is not None else h["to"])
        first = next((f for f in range(max(h["from"], start), end) if polls[f] > 0), None)
        if first is not None:
            out.append(Delivered(first, h["buttons"], tuple(h["stick"])))
    return out


def first_divergence(a: list[str], b: list[str], start: int = 0) -> int | None:
    for f in range(start, min(len(a), len(b))):
        if a[f] != b[f]:
            return f
    return None


def late_window(run: dict, crit: dict) -> tuple[int, int]:
    end = len(run["trace"]["frame"])
    return max(0, end - crit["late_window_s"] * FPS), end


def per_second_fraction(cumulative: list[int], lo_s: int, hi_s: int) -> float:
    """Fraction of whole seconds in [lo_s, hi_s) whose counter grew."""
    secs = [s for s in range(max(lo_s, 1), hi_s) if s < len(cumulative)]
    if not secs:
        return 0.0
    return sum(cumulative[s] > cumulative[s - 1] for s in secs) / len(secs)


def late_metrics(run: dict, crit: dict) -> dict:
    t = run["trace"]
    lo, hi = late_window(run, crit)
    frames = t["frame"][lo:hi]
    polls = t["polls"]
    poll_secs = [any(polls[s * FPS:(s + 1) * FPS]) for s in range(lo // FPS, hi // FPS)]
    return {
        "poll_fraction": sum(poll_secs) / len(poll_secs) if poll_secs else 0.0,
        "distinct_fraction": len(set(frames)) / len(frames) if frames else 0.0,
        "audio_fraction": per_second_fraction(t["audio_nonzero"], lo // FPS, hi // FPS),
        "ai_fraction": per_second_fraction(t["ai_buffers"], lo // FPS, hi // FPS),
    }


def stall_of(run: dict, crit: dict) -> str | None:
    """`stalled` / `stalled_black` when no frame changed in the last stall_s."""
    flags = run["trace"]["flags"]
    tail = flags[-crit["stall_s"] * FPS:]
    if len(flags) < crit["stall_s"] * FPS or any(f & 1 for f in tail):
        return None
    return "stalled" if flags[-1] & 2 else "stalled_black"


def crash_of(run: dict | None) -> dict | None:
    if run is None or not run.get("crash"):
        return None
    c = run["crash"]
    return {"site": normalize_site(c.get("location")), "message": c.get("message", "")[:300], "field": c.get("field")}


def responds(driven: dict, muted: dict, mute_from: int, crit: dict) -> dict:
    """Did input delivered from `mute_from` on change the frames?

    The muted run must match the driven run on every field before
    `mute_from`; otherwise the comparison proves nothing (nondeterminism).
    """
    if "trace" not in muted:
        return {"verdict": "muted_run_failed", "crash": crash_of(muted)}
    a, b = driven["trace"]["frame"], muted["trace"]["frame"]
    if first_divergence(a[:mute_from], b[:mute_from]) is not None:
        return {"verdict": "nondeterministic", "prefix_divergence": first_divergence(a, b)}
    presses = delivered_presses(driven, mute_from)
    if not presses:
        return {"verdict": "no_delivered_input"}
    first_in = presses[0].field
    div = first_divergence(a, b, mute_from)
    if div is None:
        if len(b) < len(a) and (muted.get("crash") or muted.get("timed_out")):
            # The muted run ended early: the comparison window is too short
            # to call the input ignored.
            return {"verdict": "muted_run_failed", "crash": crash_of(muted), "compared_to": len(b)}
        return {"verdict": "no_divergence", "first_delivered": first_in, "compared_to": min(len(a), len(b))}
    if div < first_in:
        # Divergence before any delivered read after the mute point cannot be
        # attributed to input; the runs differ for another reason.
        return {"verdict": "nondeterministic", "prefix_divergence": div}
    last_press = max(p.field for p in presses if p.field <= div)
    latency = div - last_press
    end = min(len(a), len(b))
    span = range(first_in, end)
    frac = sum(a[f] != b[f] for f in span) / len(span) if span else 0.0
    return {
        "verdict": "responds" if latency <= crit["response_window_s"] * FPS else "late_response",
        "first_delivered": first_in,
        "divergence": div,
        "latency_fields": latency,
        "divergence_fraction": round(frac, 3),
    }


POKE_FIELDS = 6  # the binary's --poke-at-s START tap


def late_responds(driven: dict, probe: dict, crit: dict) -> bool:
    p = responds(driven, probe, crit["probe_at_s"] * FPS, crit)
    return p["verdict"] == "responds" and p["divergence_fraction"] >= crit["probe_divergence_fraction"]


def poke_responds(poke: dict | None, probe: dict, crit: dict) -> str | None:
    """Did one START tap at the probe point change the muted run's frames?

    `responds`: input reaches the game, so a late probe that changed nothing
    met a game state that ignores the policy's buttons (a CPU turn, a cutscene).
    `ignored`: START was read and changed nothing either. `not_read`: the guest
    did not poll during the tap.
    """
    if poke is None or "trace" not in poke or "trace" not in probe:
        return None
    at = poke["poke_at"]
    a, b = poke["trace"]["frame"], probe["trace"]["frame"]
    if first_divergence(a[:at], b[:at]) is not None:
        return "nondeterministic"
    if not any(poke["trace"]["polls"][at:at + POKE_FIELDS]):
        return "not_read"
    div = first_divergence(a, b, at)
    return "responds" if div is not None and div - at <= crit["response_window_s"] * FPS else "ignored"


def verdict(driven: dict | None, control: dict | None, probe: dict | None, crit: dict,
            poke: dict | None = None) -> dict:
    """D0/D1/D2 plus the first blocking reason, per docs/STAGE-D.md."""
    out: dict = {"d0": False, "d1": False, "d2": False}
    if driven is None or "trace" not in driven:
        c = crash_of(driven)
        timed_out = bool(driven and driven.get("timed_out"))
        out["blocker"] = f"crash:{c['site']}" if c else ("timeout" if timed_out else "no_record")
        out["crash"] = c
        return out
    t = driven["trace"]
    fields = len(t["frame"])
    crash = crash_of(driven)
    out.update(
        fields=fields,
        crash=crash,
        timed_out=driven["timed_out"],
        reads=sum(t["polls"]),
        first_read=next((f for f, n in enumerate(t["polls"]) if n), None),
        delivered=len(delivered_presses(driven)),
        snaps=t.get("snaps", []),
    )
    out["d0"] = crash is None and not driven["timed_out"] and fields >= crit["driven_s"] * FPS
    early_end = "crash:" + crash["site"] if crash else ("timeout" if driven["timed_out"] else None)

    if out["reads"] == 0:
        out["blocker"] = early_end or "never_polled"
        return out
    if out["delivered"] == 0:
        out["blocker"] = early_end or "no_delivered_input"
        return out
    if control is None:
        out["blocker"] = "control_missing"
        return out
    ctrl_crash = crash_of(control)
    d1 = responds(driven, control, 0, crit)
    out["d1_detail"] = d1
    if ctrl_crash:
        out["control_crash"] = ctrl_crash
    out["d1"] = d1["verdict"] == "responds" and d1["divergence"] < crit["d1_horizon_s"] * FPS
    if not out["d1"]:
        if d1["verdict"] == "nondeterministic":
            out["blocker"] = "nondeterministic"
        elif d1["verdict"] == "muted_run_failed" and not early_end:
            out["blocker"] = f"crash:{ctrl_crash['site']}" if ctrl_crash else "timeout"
        else:
            ignored = stall_of(driven, crit) or "input_ignored"
            out["blocker"] = early_end or (ignored if d1["verdict"] == "no_divergence" else d1["verdict"])
        return out

    if early_end:
        out["blocker"] = "late_" + early_end if crash else early_end
        return out
    if not out["d0"]:
        out["blocker"] = "short_run"
        return out
    late = late_metrics(driven, crit)
    out["late"] = {k: round(v, 3) for k, v in late.items()}
    if probe is None:
        out["blocker"] = "probe_missing"
        return out
    p = responds(driven, probe, crit["probe_at_s"] * FPS, crit)
    out["probe_detail"] = p
    checks = [
        ("late_input_ignored", p["verdict"] == "responds" and p["divergence_fraction"] >= crit["probe_divergence_fraction"]),
        ("polling_stopped", late["poll_fraction"] >= crit["poll_fraction"]),
        ("static_screen", late["distinct_fraction"] >= crit["distinct_fraction"]),
        ("audio_silent", late["audio_fraction"] >= crit["audio_fraction"]),
    ]
    if not checks[0][1] and p["verdict"] in ("responds", "no_divergence"):
        out["poke"] = poke_responds(poke, probe, crit)
        if out["poke"] == "responds":
            checks[0] = ("late_input_unused", False)
    if p["verdict"] == "nondeterministic":
        checks[0] = ("nondeterministic", False)
    elif p["verdict"] == "muted_run_failed":
        pc = p.get("crash")
        checks[0] = (f"probe_crash:{pc['site']}" if pc else "probe_timeout", False)
    failed = [name for name, ok in checks if not ok]
    out["d2_failed"] = failed
    out["d2"] = not failed
    if failed:
        out["blocker"] = failed[0]
    return out


def summarize(verdicts: dict[str, dict]) -> dict:
    blockers = collections.Counter(v.get("blocker", "none") for v in verdicts.values() if not v["d2"])
    crash_sites = collections.Counter(
        v["crash"]["site"] for v in verdicts.values() if v.get("crash") and v["crash"].get("site")
    )
    return {
        "roms": len(verdicts),
        "d0_survived": sum(v["d0"] for v in verdicts.values()),
        "d1_input_responsive": sum(v["d1"] for v in verdicts.values()),
        "d2_sustained_play": sum(v["d2"] for v in verdicts.values()),
        "d2_except_audio": sum(
            v["d1"] and v.get("d2_failed") == ["audio_silent"] or v["d2"] for v in verdicts.values()
        ),
        "blockers": dict(blockers.most_common()),
        "crash_sites": dict(crash_sites.most_common()),
    }


# ---------------------------------------------------------------- running


def load_run(path: Path) -> dict | None:
    try:
        return json.loads(path.read_text())
    except FileNotFoundError:
        return None


class Gate:
    """At most `max_parallel` captures; start one only while load is low."""

    def __init__(self, max_parallel: int, load_ceiling: float):
        self.sem = threading.Semaphore(max_parallel)
        self.load_ceiling = load_ceiling
        self.lock = threading.Lock()

    def acquire(self) -> None:
        self.sem.acquire()
        with self.lock:
            while hasattr(os, "getloadavg") and os.getloadavg()[0] >= self.load_ceiling:
                time.sleep(15)

    def release(self) -> None:
        self.sem.release()


def capture(args, gate: Gate, rom: Path, out_dir: Path, seconds: float, mute_from_s: float | None, snaps: bool,
            stop_on_divergence_from: Path | None = None, poke_at_s: float | None = None) -> dict | None:
    record = out_dir / "run.json"
    if record.exists():
        return load_run(record)
    out_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
    cmd = [str(BIN), "--rom", str(rom), "--out-dir", str(out_dir), "--policy", str(args.policy),
           "--seconds", str(seconds), "--timeout-secs", str(args.cap_secs)]
    if mute_from_s is not None:
        cmd += ["--mute-from-s", str(mute_from_s)]
    if stop_on_divergence_from is not None:
        cmd += ["--stop-on-divergence-from", str(stop_on_divergence_from)]
    if poke_at_s is not None:
        cmd += ["--poke-at-s", str(poke_at_s)]
    if snaps and args.ffmpeg:
        cmd += ["--snap-every-s", "30", "--ffmpeg", args.ffmpeg]
    if snaps and getattr(args, "diag_census", True):
        cmd += ["--diag-census"]
    if os.name == "posix" and shutil.which("nice"):
        cmd = ["nice", "-n", str(args.nice)] + cmd
    slot = args.run_slot
    cmd = slot + cmd
    # build-slot.mjs may wait --wait-sec for load admission and again for a
    # slot, so the wall backstop adds both before it can call a capture hung.
    wall_limit = args.cap_secs * 4 + (2 * RUN_SLOT_WAIT_SECS if slot else 0)
    gate.acquire()
    try:
        with open(out_dir / "stderr.log", "wb") as err:
            proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=err, start_new_session=os.name == "posix")
            try:
                rc = proc.wait(timeout=wall_limit)
            except subprocess.TimeoutExpired:
                stop_capture(proc)
                rc = "wall_timeout"
    finally:
        gate.release()
    if slot and rc == RUN_SLOT_BUSY_EXIT and not record.exists():
        # The pool never admitted the capture: no record, so resume retries it.
        print(f"run pool busy; {out_dir} left for resume", file=sys.stderr, flush=True)
        return None
    run = load_run(record)
    if run is None and rc == "wall_timeout":
        run = {"schema": RUN_SCHEMA, "timed_out": True, "crash": None, "wall_timeout": True}
        write_json(record, run)
    elif run is None:
        # Aborted before the hook could write (e.g. SIGBUS/abort): keep the
        # tail of stderr as the crash evidence.
        tail = (out_dir / "stderr.log").read_text(errors="replace").strip().splitlines()[-3:]
        run = {"schema": RUN_SCHEMA, "crash": {"location": f"exit:{rc}", "message": " | ".join(tail), "field": None}}
        write_json(record, run)
    return run


def stop_capture(proc: subprocess.Popen) -> None:
    """SIGTERM the capture's process group (build-slot.mjs forwards it to the
    capture and releases its slot), then SIGKILL whatever is left."""
    if os.name != "posix":
        proc.kill()
        proc.wait()
        return
    for sig, grace in ((signal.SIGTERM, 10), (signal.SIGKILL, None)):
        try:
            os.killpg(proc.pid, sig)
        except ProcessLookupError:
            break
        try:
            proc.wait(timeout=grace)
            if sig == signal.SIGTERM:
                break
        except subprocess.TimeoutExpired:
            continue
    proc.wait()


def rom_pipeline(args, gate: Gate, crit: dict, entry: dict) -> None:
    root = args.out / "runs" / entry["sha256"][:12]
    rom = Path(entry["path"])
    driven = capture(args, gate, rom, root / "driven", crit["driven_s"], None, True)
    if not driven or "trace" not in driven or not delivered_presses(driven):
        return
    horizon = min(crit["d1_horizon_s"], -(-len(driven["trace"]["frame"]) // FPS))
    # D1 needs only the control's first divergence, so it stops there.
    control = capture(args, gate, rom, root / "control", horizon, 0, False, root / "driven" / "run.json")
    d1 = responds(driven, control, 0, crit) if control and "trace" in control else {"verdict": "missing"}
    probe_end = crit["probe_at_s"] + crit["probe_len_s"]
    if d1["verdict"] == "responds" and len(driven["trace"]["frame"]) >= probe_end * FPS:
        probe = capture(args, gate, rom, root / "probe", probe_end, crit["probe_at_s"], False)
        # A late probe that changed nothing gets one START tap instead: it
        # stops at the first divergence, so a responsive game costs little.
        if probe and "trace" in probe and not late_responds(driven, probe, crit):
            capture(args, gate, rom, root / "poke", probe_end, crit["probe_at_s"], False,
                    root / "probe" / "run.json", crit["probe_at_s"])


def cmd_build(_args) -> None:
    subprocess.run(["cargo", "build", "--release", "--manifest-path", str(HERE / "Cargo.toml")], check=True)


def cmd_select(args) -> None:
    rows = [json.loads(line) for line in Path(args.sweep).read_text().splitlines() if line.strip()]
    stage_c = sorted(r["sha256"] for r in rows if r.get("outcome") in STAGE_C_OUTCOMES)
    index = {e["sha256"]: e for e in json.loads(Path(args.index).read_text())["entries"]}
    pick = random.Random(args.seed).sample(stage_c, min(args.n, len(stage_c)))
    sel = [{"sha256": s, "path": index[s]["path"], "cart_id": index[s].get("cart_id")} for s in sorted(pick)]
    args.out.mkdir(parents=True, exist_ok=True, mode=0o700)
    write_json(args.out / "selection.json", {"seed": args.seed, "pool": len(stage_c), "roms": sel})
    print(f"selected {len(sel)} of {len(stage_c)} Stage C ROMs -> {args.out / 'selection.json'}")


def cmd_run(args) -> None:
    crit = load_criteria()
    sel = json.loads((args.out / "selection.json").read_text())["roms"]
    gate = Gate(args.max_parallel, args.load_ceiling)
    args.run_slot = run_slot_prefix()
    threads = []
    pending = list(sel)
    lock = threading.Lock()

    def worker():
        while True:
            with lock:
                if not pending:
                    return
                entry = pending.pop(0)
            rom_pipeline(args, gate, crit, entry)
            print(f"done {entry['sha256'][:12]}", flush=True)

    for _ in range(args.max_parallel):
        th = threading.Thread(target=worker)
        th.start()
        threads.append(th)
    for th in threads:
        th.join()
    cmd_analyze(args)


def timing_check(run_dirs: list[Path], out: Path) -> dict:
    """Score driven runs against docs/timing-invariants.toml
    (docs/TIMING-FIDELITY.md); every verdict goes to timing-verdicts.jsonl."""
    dirs = [d for d in run_dirs if (d / "diag-census.json").exists()]
    missing = len(run_dirs) - len(dirs)
    if not dirs:
        return {"roms": 0, "missing_census": missing}
    checker = HERE.parent.parent / "scripts" / "check-timing-invariants.py"
    jsonl = out / "timing-verdicts.jsonl"
    rc = subprocess.run([sys.executable, str(checker), *map(str, dirs), "--jsonl", str(jsonl)],
                        stdout=subprocess.DEVNULL).returncode
    if rc not in (0, 1):
        return {"roms": len(dirs), "missing_census": missing, "error": f"checker exit {rc}"}
    rows = [json.loads(line) for line in jsonl.read_text().splitlines() if line.strip()]
    # A record whose timing section is null (the panic hook found the
    # census mid-update) scores `no_census`: evidence missing, not passing.
    null_records = sum(1 for r in rows if r["status"] == "no_census")
    failing: dict[str, int] = {}
    for r in rows:
        if r["status"] == "fail":
            failing[r["invariant"]] = failing.get(r["invariant"], 0) + 1
    return {"roms": len(dirs) - null_records, "missing_census": missing + null_records,
            "failing_roms_by_invariant": dict(sorted(failing.items()))}


def cmd_analyze(args) -> None:
    crit = load_criteria()
    sel = json.loads((args.out / "selection.json").read_text())["roms"]
    verdicts = {}
    for e in sel:
        root = args.out / "runs" / e["sha256"][:12]
        verdicts[e["sha256"]] = verdict(
            load_run(root / "driven" / "run.json"),
            load_run(root / "control" / "run.json"),
            load_run(root / "probe" / "run.json"),
            crit,
            load_run(root / "poke" / "run.json"),
        )
    write_json(args.out / "verdicts.json", verdicts)
    timing = timing_check([args.out / "runs" / e["sha256"][:12] / "driven" for e in sel], args.out)
    summary = summarize(verdicts) | {"criteria": crit, "policy": str(args.policy.name), "timing": timing}
    write_json(args.out / "summary.json", summary)
    print(json.dumps({k: v for k, v in summary.items() if k != "criteria"}, indent=1))


def cmd_scoreboard(args) -> None:
    """Read-modify-write only the Stage D fields of the shared scoreboard."""
    summary = json.loads((args.out / "summary.json").read_text())
    path = Path(args.summary_json)
    board = json.loads(path.read_text())
    board["stage_d_playable"] = summary["d2_sustained_play"]
    board["stage_d1_input_responsive"] = summary["d1_input_responsive"]
    board["stage_d_measured"] = summary["roms"]
    board["stage_d_note"] = (
        f"Stage D measured on a {summary['roms']}-ROM Stage C sample, not the full corpus: "
        f"D1 {summary['d1_input_responsive']}, D2 {summary['d2_sustained_play']} "
        "(definition: docs/STAGE-D.md)"
    )
    tmp = path.with_suffix(".json.stage-d.tmp")
    tmp.write_text(json.dumps(board, indent=1))
    tmp.replace(path)
    print(f"wrote Stage D fields to {path}")


def main(argv: list[str] | None = None) -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", type=Path, default=DEFAULT_OUT)
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("build")
    s = sub.add_parser("select")
    s.add_argument("--sweep", required=True)
    s.add_argument("--index", required=True)
    s.add_argument("--n", type=int, default=20)
    s.add_argument("--seed", type=int, default=20261214)
    r = sub.add_parser("run")
    r.add_argument("--policy", type=Path, default=HERE / "policy" / "explore.toml")
    r.add_argument("--max-parallel", type=int, default=2)
    r.add_argument("--load-ceiling", type=float, default=14.0)
    r.add_argument("--nice", type=int, default=10)
    r.add_argument("--cap-secs", type=int, default=900, help="emulation-thread CPU seconds per run")
    r.add_argument("--ffmpeg", default=os.environ.get("FN64_STAGE_D_FFMPEG") or shutil.which("ffmpeg"))
    r.add_argument("--no-diag-census", dest="diag_census", action="store_false",
                   help="skip the per-second timing census on driven runs (docs/TIMING-FIDELITY.md)")
    a = sub.add_parser("analyze")
    a.add_argument("--policy", type=Path, default=HERE / "policy" / "explore.toml")
    b = sub.add_parser("scoreboard")
    b.add_argument("--summary-json", required=True)
    args = ap.parse_args(argv)
    args.out = args.out.expanduser()
    {"build": cmd_build, "select": cmd_select, "run": cmd_run, "analyze": cmd_analyze,
     "scoreboard": cmd_scoreboard}[args.cmd](args)


if __name__ == "__main__":
    sys.exit(main())
