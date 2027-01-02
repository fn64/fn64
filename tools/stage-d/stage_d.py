#!/usr/bin/env python3
"""Stage D (playable) probe driver and verdict.

  stage_d.py build
  stage_d.py select --sweep SWEEP.jsonl --index INDEX.json [--n 20] [--seed S]
  stage_d.py run      # driven, control and late-probe runs per selected ROM
  stage_d.py analyze  # verdicts.json + summary.json from the runs
  stage_d.py scoreboard --summary-json LATEST.json   # write Stage D fields only

Definitions live in docs/STAGE-D.md; thresholds in criteria.toml. Outputs go
under --out (default ~/.local/state/pm/fn64-stage-d/<label>), never into git.
`run --save-manifest` measures declared cartridge hardware in an --out of its
own and writes hardware-*.json instead (README.md, "Declared save hardware").
`run --field-scripts` plays fixed input scripts instead of the generic player, also
in an --out of its own, and writes script-*.json (README.md, "Fixed input scripts").
"""

from __future__ import annotations

import argparse
import collections
from collections.abc import Callable
import contextlib
import hashlib
import json
import math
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

import field_scripts
import save_manifest

HERE = Path(__file__).resolve().parent
FPS = 60
ROLES = ("driven", "control", "probe")
ALL_ROLES = ("driven", "control", "probe", "probe_fallback")
CRITERIA_SCHEMA = "fn64.stage-d.criteria.v1"
RUN_SCHEMA = "fn64.stage-d.run.v1"
DEFAULT_OUT = Path.home() / ".local" / "state" / "pm" / "fn64-stage-d" / "sample"
BIN = HERE / "target" / "release" / ("fn64-stage-d.exe" if os.name == "nt" else "fn64-stage-d")
DEFAULT_POLICY = HERE / "policy" / "explore.toml"
STAGE_C_OUTCOMES = {"live_vi_gfx", "live_vi_gfx_audio"}
# Every capture holds one Studio `run` slot (FIFO, shared cap, load-gated) for
# its whole life; the local Gate below only bounds this driver's own fan-out.
RUN_SLOT_WAIT_SECS = 7200
# Emulation-thread CPU seconds a capture gets when `--cap-secs` is not given.
CAP_SECS = 900
CAP_SECS_PER_GAME_SECOND = 5
STOP_GRACE_SECS = 10
ENDING_SECS = 1
# build-slot.mjs exits 75 when it gave up waiting (load admission or a slot)
# without starting the capture.
RUN_SLOT_BUSY_EXIT = 75
# fn64-stage-d's exit for a cartridge whose declared save hardware it cannot model.
SAVE_REJECTED_EXIT = 6
SAVE_REJECTED = "save_manifest_rejected"
# An --out holding this file is a declared-hardware run and never a neutral one.
SAVE_MANIFEST_PIN = "save-manifest.json"
# An --out holding this file is a scripted run: never the generic player's score.
FIELD_SCRIPTS_PIN = "field-scripts.json"
# An --out holding this file pins the generic player's --default-pak mode.
DEFAULT_PAK_PIN = "default-pak.json"
DEFAULT_PAK_SCHEMA = "fn64.stage-d.default-pak.v1"
DEFAULT_PAK_MODES = ("no-save", "none")
SCRIPT_SUMMARY_SCHEMA = "fn64.stage-d.script-summary.v1"
# fn64-stage-d's exit when it did not play the script it was given: a fault of the
# harness or its inputs, never a result for the game.
HARNESS_FAILURE_EXIT = 8
# A Rust panic before the probe's hook, so before any boot: a probe too old to know
# the option, for one. Later panics exit 3 or 4.
UNHOOKED_PANIC_EXIT = 101
# The probe's panic hook: it wrote a crash record, or tried to.
PANIC_HOOK_EXITS = (3, 4)
# What a process raises against itself. Any other signal came from outside it.
FAULT_SIGNALS = {getattr(signal, name) for name in
                 ("SIGILL", "SIGTRAP", "SIGABRT", "SIGFPE", "SIGBUS", "SIGSEGV", "SIGSYS") if hasattr(signal, name)}
WALL_TIMEOUT = "wall_timeout"
HARNESS_FAILURE = "harness_failure"
RUN_SLOT_CLI_DEFAULTS = (
    str(Path.home() / ".config" / "pm" / "bin" / "build-slot.mjs"),
    str(Path(os.environ.get("FN64_CODE_ROOT") or "/Volumes/External/Code") / "pm/scripts/build-slot.mjs"),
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
    replace_file(path, path.with_suffix(path.suffix + ".tmp"), json.dumps(value, indent=1, sort_keys=True).encode())


def replace_file(path: Path, tmp: Path, data: bytes) -> None:
    """Through a scratch file made here, never one that was there: that could be another name of a
    file worth keeping."""
    tmp.unlink(missing_ok=True)
    with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as f:
        f.write(data)
    tmp.replace(path)


def in_checkout(path: Path) -> bool:
    """Would `path` be in a git checkout, where game data could be committed?"""
    path = path.expanduser().resolve()
    return any((folder / ".git").exists() for folder in (path, *path.parents))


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


def delivered_presses(run: dict, start: int = 0, end: int | None = None) -> list[Delivered]:
    """Reads of a held pad within `[start, end)`; a hold spanning `start` counts
    from its first read at or after it."""
    trace = run["trace"]
    polls = trace["polls"]
    mute = run.get("mute_from")
    limit = len(polls) if end is None else min(len(polls), end)
    out = []
    for h in trace["holds"]:
        if h["reads"] == 0 or h["to"] <= start or h["from"] >= limit:
            continue
        stop = min(h["to"], limit, mute if mute is not None else h["to"])
        first = next((f for f in range(max(h["from"], start), stop) if polls[f] > 0), None)
        if first is not None:
            out.append(Delivered(first, h["buttons"], tuple(h["stick"])))
    return out


def first_divergence(a: list[str], b: list[str], start: int = 0, end: int | None = None) -> int | None:
    stop = min(len(a), len(b)) if end is None else min(len(a), len(b), end)
    for f in range(start, stop):
        if a[f] != b[f]:
            return f
    return None


def late_window(run: dict, crit: dict) -> tuple[int, int]:
    end = len(run["trace"]["frame"])
    return max(0, end - crit["late_window_s"] * FPS), end


def per_second_fraction(cumulative: list[int], lo_s: int, hi_s: int) -> float:
    """Fraction of whole seconds in [lo_s, hi_s) whose counter grew (counting second 0 against 0)."""
    secs = [s for s in range(max(lo_s, 0), hi_s) if s < len(cumulative)]
    if not secs:
        return 0.0
    return sum(cumulative[s] > (cumulative[s - 1] if s > 0 else 0) for s in secs) / len(secs)


PROBE_AUDIO_SETTLE_S = 2
PROBE_AUDIO_ALIVE_FRACTION = 0.9


def probe_audio_alive(probe: dict, p: dict, crit: dict, probe_at_s: int | None = None) -> bool:
    """Did the clean late probe stay audible after muting input settled?"""
    if p["verdict"] in ("muted_run_failed", "nondeterministic"):
        return False
    audio = (probe.get("trace") or {}).get("audio_nonzero")
    at_s = crit["probe_at_s"] if probe_at_s is None else probe_at_s
    lo_s = at_s + PROBE_AUDIO_SETTLE_S
    hi_s = at_s + crit["probe_len_s"]
    if not isinstance(audio, list) or len(audio) < hi_s or lo_s >= hi_s:
        return False
    return per_second_fraction(audio, lo_s, hi_s) >= PROBE_AUDIO_ALIVE_FRACTION


def window_motion_and_poll(run: dict, lo: int, hi: int) -> dict:
    """Polling and screen-motion fractions over field slice [lo, hi)."""
    t = run["trace"]
    all_frames = t["frame"]
    all_flags = t["flags"]
    frames = all_frames[lo:hi]
    flags = all_flags[lo:hi]
    polls = t["polls"]
    poll_secs = [any(polls[s * FPS:(s + 1) * FPS]) for s in range(lo // FPS, hi // FPS)]
    n = len(frames)
    nonblank = sum(1 for fl in flags if fl & 2)
    nb_changes = 0
    for idx in range(lo, hi):
        if not (all_flags[idx] & 2):
            continue
        changed = (all_frames[idx] != all_frames[idx - 1]) if idx > 0 else bool(all_flags[idx] & 1)
        if changed:
            nb_changes += 1
    return {
        "poll_fraction": sum(poll_secs) / len(poll_secs) if poll_secs else 0.0,
        "distinct_fraction": len(set(frames)) / n if n else 0.0,
        "change_fraction": nb_changes / n if n else 0.0,
        "nonblank_fraction": nonblank / n if n else 0.0,
    }


def driven_qualifies_for_fallback_probe(driven: dict | None, crit: dict) -> bool:
    """True when the driven run shows active polling and animation during the primary
    probe window and survived cleanly through the fallback probe window."""
    fallback_at_s = crit.get("probe_fallback_at_s")
    if fallback_at_s is None or driven is None or "trace" not in driven:
        return False
    if driven.get("crash") or driven.get("timed_out"):
        return False
    n = len(driven["trace"]["frame"])
    fallback_end = (fallback_at_s + crit["probe_len_s"]) * FPS
    lo = crit["probe_at_s"] * FPS
    hi = (crit["probe_at_s"] + crit["probe_len_s"]) * FPS
    if n < fallback_end or hi <= lo or hi > n:
        return False
    m = window_motion_and_poll(driven, lo, hi)
    return (
        m["poll_fraction"] >= crit.get("probe_fallback_min_poll_fraction", 0.5)
        and m["change_fraction"] > crit.get("probe_fallback_min_change_fraction", 0.5)
        and m["distinct_fraction"] >= crit["cyclic_distinct_fraction"]
    )


def needs_fallback_probe(
    driven: dict | None,
    primary_probe: dict | None,
    crit: dict,
    primary_result: dict | None = None,
) -> bool:
    """Trigger the fallback late probe ONLY when the primary probe completed cleanly
    with zero divergence while the driven run was actively polling and animating."""
    if primary_probe is None or not driven_qualifies_for_fallback_probe(driven, crit):
        return False
    if primary_result is None:
        probe_end = (crit["probe_at_s"] + crit["probe_len_s"]) * FPS
        primary_result = responds(driven, primary_probe, crit["probe_at_s"] * FPS, crit, required_end=probe_end)
    return primary_result["verdict"] == "no_divergence"


def late_metrics(run: dict, crit: dict) -> dict:
    t = run["trace"]
    lo, hi = late_window(run, crit)
    base = window_motion_and_poll(run, lo, hi)
    polls = t["polls"]
    lo_s, hi_s = lo // FPS, hi // FPS
    recent_fields = crit.get("poll_recent_s", 15) * FPS
    recent_lo = max(lo, hi - recent_fields)
    poll_recent = 1.0 if (recent_fields <= 0 or any(polls[recent_lo:hi])) else 0.0

    pi_dma = t.get("pi_dma")
    pi_thresh = crit.get("poll_pi_dma_loading_threshold", 50)
    polled_secs = 0
    loading_unpolled_secs = 0
    total_secs = max(0, hi_s - lo_s)
    for s in range(lo_s, hi_s):
        if any(polls[s * FPS:(s + 1) * FPS]):
            polled_secs += 1
        elif isinstance(pi_dma, list) and s < len(pi_dma):
            pi_delta = pi_dma[s] - (pi_dma[s - 1] if s > 0 else 0)
            if pi_delta > pi_thresh:
                loading_unpolled_secs += 1
    non_loading_secs = total_secs - loading_unpolled_secs
    if non_loading_secs >= max(1, (total_secs + 1) // 2):
        poll_fraction_pi_adjusted = polled_secs / non_loading_secs
    else:
        poll_fraction_pi_adjusted = 0.0

    return {
        **base,
        "poll_recent": poll_recent,
        "poll_fraction_pi_adjusted": poll_fraction_pi_adjusted,
        "audio_fraction": per_second_fraction(t["audio_nonzero"], lo_s, hi_s),
        "full_audio_fraction": per_second_fraction(t["audio_nonzero"], 0, len(t["frame"]) // FPS),
        "ai_fraction": per_second_fraction(t["ai_buffers"], lo_s, hi_s),
    }


def polling_ok(late: dict, crit: dict) -> bool:
    """True when controller polling stayed alive in the final window and met either the
    raw poll fraction or the PI-DMA-loading-adjusted poll fraction."""
    if late["poll_recent"] < 1.0:
        return False
    if late["poll_fraction"] >= crit["poll_fraction"]:
        return True
    pi_adj = crit.get("poll_fraction_pi_adjusted")
    return pi_adj is not None and late["poll_fraction_pi_adjusted"] >= pi_adj


def audio_ok(late: dict, crit: dict) -> bool:
    """True when late nonzero PCM meets the primary threshold or legitimate SFX-only criteria."""
    if late["audio_fraction"] >= crit["audio_fraction"]:
        return True
    sfx_keys = ("audio_sfx_ai_fraction", "audio_sfx_full_fraction", "audio_sfx_late_fraction")
    return (
        all(k in crit for k in sfx_keys)
        and late["ai_fraction"] >= crit["audio_sfx_ai_fraction"]
        and late["full_audio_fraction"] >= crit["audio_sfx_full_fraction"]
        and late["audio_fraction"] >= crit["audio_sfx_late_fraction"]
    )


def stall_of(run: dict, crit: dict) -> str | None:
    """`stalled` / `stalled_black` when no frame changed in the last stall_s."""
    flags = run["trace"]["flags"]
    stall_fields = crit["stall_s"] * FPS
    if stall_fields <= 0 or len(flags) < stall_fields:
        return None
    tail = flags[-stall_fields:]
    # tail[0]'s bit 0 marks the transition from the field preceding the tail
    # into the first tail frame, not movement within the terminal tail.
    if any(f & 1 for f in tail[1:]):
        return None
    return "stalled" if tail[-1] & 2 else "stalled_black"


def crash_of(run: dict | None) -> dict | None:
    if run is None or not run.get("crash"):
        return None
    c = run["crash"]
    return {"site": normalize_site(c.get("location")), "message": c.get("message", "")[:300], "field": c.get("field")}


def responds(
    driven: dict,
    muted: dict,
    mute_from: int,
    crit: dict,
    required_end: int | None = None,
) -> dict:
    """Did input delivered from `mute_from` on change the frames?

    The muted run must match the driven run on every field before
    `mute_from`; otherwise the comparison proves nothing (nondeterminism).
    When `required_end` is given (D2 late probe), the muted run must complete
    cleanly through `required_end`, and comparison is capped at `required_end`.
    """
    if "trace" not in muted:
        return {"verdict": "muted_run_failed", "crash": crash_of(muted)}
    if muted.get("mute_from") != mute_from:
        return {
            "verdict": "muted_run_failed",
            "crash": crash_of(muted),
            "mute_from": muted.get("mute_from"),
            "expected_mute_from": mute_from,
        }
    a, b = driven["trace"]["frame"], muted["trace"]["frame"]
    prefix_div = first_divergence(a, b, 0, mute_from)
    if prefix_div is not None:
        return {"verdict": "nondeterministic", "prefix_divergence": prefix_div}
    if muted.get("crash") or muted.get("timed_out") or (
        required_end is not None and (len(b) < required_end or muted.get("stopped_at_divergence") is not None)
    ):
        out = {"verdict": "muted_run_failed", "crash": crash_of(muted), "compared_to": len(b)}
        if required_end is not None:
            out["required_end"] = required_end
        return out
    compare_end = min(len(a), len(b), required_end) if required_end is not None else min(len(a), len(b))
    div = first_divergence(a, b, mute_from, compare_end)
    presses = delivered_presses(driven, mute_from, compare_end)
    if not presses:
        if div is not None:
            return {"verdict": "nondeterministic", "prefix_divergence": div}
        return {"verdict": "no_delivered_input"}
    first_in = presses[0].field
    if div is None:
        return {"verdict": "no_divergence", "first_delivered": first_in, "compared_to": compare_end}
    if div < first_in:
        # Divergence before any delivered read after the mute point cannot be
        # attributed to input; the runs differ for another reason.
        return {"verdict": "nondeterministic", "prefix_divergence": div}
    last_press = max(p.field for p in presses if p.field <= div)
    latency = div - last_press
    span = range(div, compare_end)
    divergent_fields = sum(a[f] != b[f] for f in span)
    post_fields = len(span)
    frac = divergent_fields / post_fields if post_fields else 0.0
    return {
        "verdict": "responds" if latency <= crit["response_window_s"] * FPS else "late_response",
        "first_delivered": first_in,
        "divergence": div,
        "latency_fields": latency,
        "divergent_fields": divergent_fields,
        "post_divergence_fields": post_fields,
        "divergence_fraction": round(frac, 3),
    }


def save_binding_matches(run: dict, expected: save_manifest.Expected | None) -> bool:
    """Does this record carry the save binding its launch asked for? `expected` is None for a neutral
    launch, whose records carry none. Neither does one written before or without the probe's state."""
    if SAVE_REJECTED in run:
        return (expected is not None and expected.fields is None and "trace" not in run
                and "save_binding" not in run and run.get("crash") is None and isinstance(run[SAVE_REJECTED], str))
    if expected is None or "trace" not in run:
        return "save_binding" not in run
    crashed = bool(run.get("crash"))
    if not expected.accepts(run.get("save_binding"), crashed):
        return False
    # A crash during boot is recorded before the probe knows the ROM digest.
    rom = run.get("rom_sha256")
    return rom == expected.fields["input_digest"] or (rom is None and crashed)


def field_script_matches(run: dict, expected: dict | None) -> bool:
    """Does this record name the script its launch asked for? `expected` is None for the generic
    player, whose records name none. Neither does a record `capture` wrote for a probe that left none."""
    if expected is None:
        return "field_script" not in run and HARNESS_FAILURE not in run
    if "trace" not in run and "field_script" not in run:
        return True
    # As text, because in Python True == 1 == 1.0.
    same = lambda a, b: json.dumps(a, sort_keys=True) == json.dumps(b, sort_keys=True)  # noqa: E731
    if not same(run.get("field_script"), expected):
        return False
    # A crash during boot precedes the ROM digest, the stamp and `power_on`, which are written together.
    if run.get("rom_sha256") is None:
        return bool(run.get("crash"))
    return (run["rom_sha256"] == expected["input_digest"] and same(run.get("timing_stamp"), expected["timing_stamp"])
            and field_scripts.began_as(run.get("power_on"), expected["start"]))


def booted(run: dict | None) -> bool:
    return bool(run) and (run.get("rom_sha256") is not None or bool((run.get("trace") or {}).get("frame")))


def began_with_save(run: dict) -> bool:
    """Did the cartridge save or the Controller Pak hold anything written before the run? Records
    from before `power_on` say so in `save`."""
    power_on, save = run.get("power_on") or {}, run.get("save") or {}
    return (any(isinstance(power_on.get(key), dict) for key in ("save", "accessory"))
            or bool(save.get("written_at_start")) or bool((save.get("pak") or {}).get("written_at_start")))


def check_roles(records) -> None:
    """Refuse one ROM's records unless they can be compared: all from one timing stamp, or all from
    before there were stamps, and none of the generic player's from a save. A record without a boot
    has nothing to compare."""
    runs = [r for r in records if booted(r)]
    if len({json.dumps(r.get("timing_stamp"), sort_keys=True) for r in runs}) > 1:
        raise UnknownRun("the runs of one ROM have different timing stamps, so they are never compared; use another --out")
    if any("field_script" not in r and began_with_save(r) for r in runs):
        raise UnknownRun("a run of the generic player began with a save, so it is never resumed or scored")


def harness_failure(records) -> str | None:
    return next((r[HARNESS_FAILURE] for r in records if r and HARNESS_FAILURE in r), None)


def same_save_binding(records) -> bool:
    """One ROM resolves alike in every role, including the neutral profile only the boot can tell."""
    return len({json.dumps(r.get("save_binding"), sort_keys=True) for r in records if r and "trace" in r}) <= 1


def save_resolution(driven: dict | None) -> str | None:
    """`declared`, `unresolved` or `rejected`; None without a record that says."""
    if driven and SAVE_REJECTED in driven:
        return "rejected"
    return ((driven or {}).get("save_binding") or {}).get("resolution_state")


def verdict(
    driven: dict | None,
    control: dict | None,
    probe: dict | None,
    crit_or_fallback: dict | None,
    crit: dict | None = None,
    *,
    probe_fallback: dict | None = None,
) -> dict:
    """D0/D1/D2 plus the first blocking reason, per docs/STAGE-D.md.

    Accepts either `verdict(driven, control, probe, crit, probe_fallback=...)`
    or `verdict(driven, control, probe, probe_fallback, crit)` so `*replay(...)`
    callers pass both primary and fallback probe records explicitly."""
    if crit is None:
        crit = crit_or_fallback
    else:
        if probe_fallback is not None:
            raise TypeError("probe_fallback passed both positionally and by keyword")
        probe_fallback = crit_or_fallback
    for role, record in zip(ALL_ROLES, (driven, control, probe, probe_fallback)):
        if record is not None:
            known_run(record, f"the {role} run")
    check_roles((driven, control, probe, probe_fallback))
    out: dict = {"d0": False, "d1": False, "d2": False}
    if driven is None or "trace" not in driven:
        if driven and SAVE_REJECTED in driven:
            out["blocker"] = SAVE_REJECTED
            return out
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
    probe_end = (crit["probe_at_s"] + crit["probe_len_s"]) * FPS
    p_primary = responds(driven, probe, crit["probe_at_s"] * FPS, crit, required_end=probe_end)
    if needs_fallback_probe(driven, probe, crit, primary_result=p_primary):
        out["primary_probe_detail"] = p_primary
        if probe_fallback is None:
            out["probe_detail"] = p_primary
            out["probe_fallback_required"] = True
            out["blocker"] = "probe_missing"
            return out
        fallback_at_s = crit["probe_fallback_at_s"]
        fallback_end = (fallback_at_s + crit["probe_len_s"]) * FPS
        p = responds(driven, probe_fallback, fallback_at_s * FPS, crit, required_end=fallback_end)
        out["probe_window"] = "fallback"
        scored_probe, scored_at_s = probe_fallback, fallback_at_s
    else:
        p = p_primary
        scored_probe, scored_at_s = probe, crit["probe_at_s"]
    out["probe_detail"] = p
    late_input_ok = (
        p["verdict"] == "responds"
        and p["divergent_fields"] >= crit["probe_min_divergent_fields"]
        and p["post_divergence_fields"] > 0
        and (p["divergent_fields"] / p["post_divergence_fields"]) >= crit["probe_divergence_fraction"]
    )
    screen_live = (
        stall_of(driven, crit) is None
        and late["nonblank_fraction"] >= crit["nonblank_fraction"]
        and (
            late["distinct_fraction"] >= crit["distinct_fraction"]
            or (
                late["change_fraction"] >= crit["change_fraction"]
                and late["distinct_fraction"] >= crit["cyclic_distinct_fraction"]
            )
        )
    )
    audio_live = audio_ok(late, crit)
    checks = [
        ("late_input_ignored", late_input_ok),
        ("polling_stopped", polling_ok(late, crit)),
        ("static_screen", screen_live),
        ("audio_silent", audio_live),
    ]
    if not audio_live and probe_audio_alive(scored_probe, p, crit, probe_at_s=scored_at_s):
        out["audio_silence"] = "input_dependent"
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


class UnknownRun(ValueError):
    """A record of another kind, such as one with `--diag-clock-shift`."""


def known_run(run: dict, what: str) -> dict:
    if not isinstance(run, dict) or run.get("schema") != RUN_SCHEMA:
        raise UnknownRun(f"{what} is not a {RUN_SCHEMA} record, so it is never resumed or scored")
    return run


def load_json(path: Path):
    try:
        return json.loads(path.read_text())
    except FileNotFoundError:
        return None


def load_run(path: Path) -> dict | None:
    run = load_json(path)
    return None if run is None else known_run(run, "/".join(path.parts[-3:]))


class Gate:
    """At most `max_parallel` captures; start one only while load is low."""

    def __init__(self, max_parallel: int, load_ceiling: float):
        self.sem = threading.Semaphore(max_parallel)
        self.load_ceiling = load_ceiling
        self.lock = threading.Lock()

    def acquire(self, wait_budget: Callable[[], int] | None = None,
                cancel: threading.Event | None = None) -> int:
        self.sem.acquire()
        try:
            with self.lock:
                while hasattr(os, "getloadavg") and os.getloadavg()[0] >= self.load_ceiling:
                    if wait_budget:
                        wait_budget()
                    if cancel is None:
                        time.sleep(15)
                    elif cancel.wait(15):
                        raise InterruptedError("screen stopped")
                return wait_budget() if wait_budget else RUN_SLOT_WAIT_SECS
        except BaseException:
            self.sem.release()
            raise

    def release(self) -> None:
        self.sem.release()


def default_cap_secs(seconds: float) -> int:
    """The three-minute run's allowance, kept in proportion for a longer one."""
    return max(CAP_SECS, math.ceil(CAP_SECS_PER_GAME_SECOND * seconds))


def capture_wall_secs(cap_secs: int) -> int:
    return 4 * cap_secs


def capture(args, gate: Gate, rom: Path, out_dir: Path, seconds: float, mute_from_s: float | None, snaps: bool,
            stop_on_divergence_from: Path | None = None) -> dict | None:
    record = out_dir / "run.json"
    if record.exists():
        return load_run(record)
    out_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
    table = getattr(args, "field_scripts", None)
    player = ["--policy", str(args.policy)] if table is None else ["--field-scripts", str(table)]
    cmd = [str(getattr(args, "binary", BIN)), "--rom", str(rom), "--out-dir", str(out_dir), *player,
           "--seconds", str(seconds), "--timeout-secs", str(args.cap_secs)]
    default_pak = getattr(args, "default_pak", None)
    if table is None and default_pak not in (None, "none"):
        cmd += ["--default-pak", str(default_pak)]
    if mute_from_s is not None:
        cmd += ["--mute-from-s", str(mute_from_s)]
    if stop_on_divergence_from is not None:
        cmd += ["--stop-on-divergence-from", str(stop_on_divergence_from)]
    if snaps and args.ffmpeg:
        cmd += ["--snap-every-s", "30", "--ffmpeg", args.ffmpeg]
    if snaps and getattr(args, "diag_census", True):
        cmd += ["--diag-census"]
    save_manifest_path = getattr(args, "save_manifest", None)
    if save_manifest_path is not None:
        cmd += ["--save-manifest", str(save_manifest_path)]
    if os.name == "posix" and shutil.which("nice"):
        cmd = ["nice", "-n", str(args.nice)] + cmd
    slot = args.run_slot
    # build-slot.mjs may wait --wait-sec for load admission and again for a
    # slot, so the wall backstop adds both before it can call a capture hung.
    wall_limit = capture_wall_secs(args.cap_secs) + (2 * RUN_SLOT_WAIT_SECS if slot else 0)
    cancel = getattr(args, "cancel", None)
    wait = gate.acquire(getattr(args, "wait_budget", None), cancel)
    try:
        if wait < RUN_SLOT_WAIT_SECS and "--wait-sec" in slot:
            slot = slot.copy()
            slot[slot.index("--wait-sec") + 1] = str(wait)
        cmd = slot + cmd
        with open(out_dir / "stderr.log", "wb") as err:
            proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=err, start_new_session=os.name == "posix")
            try:
                rc = wait_process(proc, cancel, wall_limit)
            except subprocess.TimeoutExpired:
                stop_capture(proc)
                rc = WALL_TIMEOUT
    finally:
        gate.release()
    if slot and rc == RUN_SLOT_BUSY_EXIT and not record.exists():
        # The pool never admitted the capture: no record, so resume retries it.
        if not getattr(args, "quiet", False):
            print(f"run pool busy; {out_dir.parent.name}/{out_dir.name} left for resume", file=sys.stderr, flush=True)
        return None
    run = load_run(record)
    if table is not None:
        settled = settle_scripted(run, rc, out_dir / "stderr.log")
        if settled is not run:
            write_json(record, settled)
        return settled
    if run is None and rc == WALL_TIMEOUT:
        run = {"schema": RUN_SCHEMA, "timed_out": True, "crash": None, "wall_timeout": True}
        write_json(record, run)
    elif run is None and save_manifest_path is not None and rc == SAVE_REJECTED_EXIT:
        tail = (out_dir / "stderr.log").read_text(errors="replace").strip().splitlines()[-1:]
        run = {"schema": RUN_SCHEMA, "crash": None, SAVE_REJECTED: "".join(tail)}
        write_json(record, run)
    elif run is None:
        # Aborted before the hook could write (e.g. SIGBUS/abort): keep the
        # tail of stderr as the crash evidence.
        tail = (out_dir / "stderr.log").read_text(errors="replace").strip().splitlines()[-3:]
        run = {"schema": RUN_SCHEMA, "crash": {"location": f"exit:{rc}", "message": " | ".join(tail), "field": None}}
        write_json(record, run)
    return run


def signal_of(rc) -> int | None:
    """The signal that ended a capture: negative without the slot wrapper, 128 + n through it."""
    if not isinstance(rc, int):
        return None
    number = -rc if rc < 0 else rc - 128
    return number if number in {int(s) for s in signal.valid_signals()} else None


def settle_scripted(run: dict | None, rc, stderr: Path) -> dict:
    """The record a scripted capture leaves. Only the probe's own record or a fault of its own says
    anything about the game; a probe that was stopped, or never ran, is a harness failure. Quotes no
    stderr but the probe's refusal, which names no path."""
    number = signal_of(rc)
    stopped = rc == WALL_TIMEOUT or (number is not None and number not in FAULT_SIGNALS)
    if run is not None and (not stopped or run.get("crash") or HARNESS_FAILURE in run):
        return run
    if not stopped and (number is not None or rc in PANIC_HOOK_EXITS):
        return {"schema": RUN_SCHEMA, "crash": {
            "location": f"exit:{rc}", "message": "the probe left no record; see stderr.log", "field": None}}
    if rc == WALL_TIMEOUT:
        why = "the runner stopped the probe at its wall-clock limit"
    elif stopped:
        why = f"the probe was stopped from outside (exit {rc})"
    elif rc == HARNESS_FAILURE_EXIT:
        why = "".join(stderr.read_text(errors="replace").strip().splitlines()[-1:])
    elif rc == UNHOOKED_PANIC_EXIT:
        why = "the probe panicked before it could record anything; see stderr.log"
    else:
        why = f"the probe left no record (exit {rc}); see stderr.log"
    kept = {k: run[k] for k in ("rom_sha256", "field_script", "power_on", "timing_stamp") if k in run} if run else {}
    return {"schema": RUN_SCHEMA, "crash": None, HARNESS_FAILURE: why} | kept


def wait_process(proc: subprocess.Popen, cancel: threading.Event | None, timeout: float | None = None) -> int:
    if cancel is None:
        return proc.wait(timeout=timeout)
    deadline = time.monotonic() + timeout if timeout is not None else None
    # A stop between admission and Popen must also reach the new session.
    while not cancel.is_set():
        try:
            return proc.wait(timeout=.25 if deadline is None else min(.25, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            if deadline is not None and time.monotonic() >= deadline:
                raise
    stop_capture(proc, drain_group=True)
    raise InterruptedError("screen stopped")


def stop_capture(proc: subprocess.Popen, *, drain_group: bool = False) -> None:
    """SIGTERM the capture's process group (build-slot.mjs forwards it to the
    capture and releases its slot), then SIGKILL whatever is left."""
    if os.name != "posix":
        proc.kill()
        proc.wait()
        return
    deadline = time.monotonic() + STOP_GRACE_SECS
    for sig, grace in ((signal.SIGTERM, STOP_GRACE_SECS), (signal.SIGKILL, None)):
        try:
            os.killpg(proc.pid, sig)
            proc.wait(timeout=grace)
            if not drain_group or sig == signal.SIGKILL:
                break
            # The wrapper can exit while a child still holds the slot or build lock.
            while time.monotonic() < deadline:
                os.killpg(proc.pid, 0)
                time.sleep(.05)
        except ProcessLookupError:
            break
        except PermissionError:
            # macOS answers EPERM, not ESRCH, for a group whose last process is
            # ending or has ended and is still to be waited for: the capture
            # ended between the caller's last look and this signal, or a child
            # did during the drain. A capture that goes on was really refused.
            with contextlib.suppress(subprocess.TimeoutExpired):
                proc.wait(timeout=ENDING_SECS)
            if proc.returncode is None:
                raise
            break
        except subprocess.TimeoutExpired:
            continue
    proc.wait()


def replay(crit: dict, run_role) -> tuple:
    """The driven, control, primary probe, and (when required) fallback probe
    records of one ROM. `run_role(role, seconds, mute_from_s)` captures or loads
    one; a role that could not decide anything is never asked for."""
    driven = run_role("driven", crit["driven_s"], None)
    check_roles([driven])
    if not driven or "trace" not in driven or not delivered_presses(driven):
        return driven, None, None
    horizon = min(crit["d1_horizon_s"], -(-len(driven["trace"]["frame"]) // FPS))
    control = run_role("control", horizon, 0)
    check_roles((driven, control))
    d1 = responds(driven, control, 0, crit) if control and "trace" in control else {"verdict": "missing"}
    probe_end = crit["probe_at_s"] + crit["probe_len_s"]
    if d1["verdict"] != "responds" or len(driven["trace"]["frame"]) < probe_end * FPS:
        return driven, control, None
    probe = run_role("probe", probe_end, crit["probe_at_s"])
    check_roles((driven, control, probe))
    if needs_fallback_probe(driven, probe, crit):
        fallback_at_s = crit["probe_fallback_at_s"]
        probe_fallback = run_role("probe_fallback", fallback_at_s + crit["probe_len_s"], fallback_at_s)
        check_roles((driven, control, probe, probe_fallback))
        return driven, control, probe, probe_fallback
    return driven, control, probe


def capture_role(args, gate: Gate, rom: Path, root: Path, role: str, seconds: float,
                 mute_from_s: float | None) -> dict | None:
    # D1 needs only the control's first divergence, so it stops there.
    stop_from = root / "driven" / "run.json" if role == "control" else None
    if args.cap_secs is None:
        args = argparse.Namespace(**vars(args) | {"cap_secs": default_cap_secs(seconds)})
    return capture(args, gate, rom, root / role, seconds, mute_from_s, role == "driven", stop_from)


def criteria_for(crit: dict, script: dict | None) -> dict:
    """The criteria one ROM is run and scored with. A scripted run is as long as its script."""
    return crit if script is None else crit | {"driven_s": script["fields"] // FPS}


def rom_pipeline(args, gate: Gate, crit: dict, entry: dict) -> None:
    root = args.out / "runs" / entry["sha256"][:12]
    replay(crit, lambda *role: capture_role(args, gate, Path(entry["path"]), root, *role))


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


def bind_out(out: Path, manifest: Path | None) -> Path | None:
    """Tie `out` to one save manifest, or to none, before anything is captured there. Captures use
    the copy, so editing the source later changes nothing."""
    return bind_pin(out, SAVE_MANIFEST_PIN, manifest, "--save-manifest", Path.read_bytes, save_manifest.validate)


def bind_scripts(out: Path, table: Path | None, sel: list[dict], crit: dict) -> Path | None:
    """The same for a field-script table, once it has a usable script for every selected ROM."""
    def validate(data: bytes) -> None:
        accepted = field_scripts.Table(data)
        check_starting_files(accepted, out, sel)
        for script in scripts_of(accepted, sel, crit).values():
            accepted.check_files(script["input_digest"])

    return bind_pin(out, FIELD_SCRIPTS_PIN, table, "--field-scripts", read_table, validate)


def check_starting_files(table: field_scripts.Table, out: Path, sel: list[dict]) -> None:
    """Refuse a starting file that writing to `out` would write over."""
    runs = [out / "runs" / e["sha256"][:12] for e in sel]
    folders = [out, *(root / role for root in runs for role in ALL_ROLES)]
    for start in table.starts.values():
        start.check_apart_from(out, folders)


def read_table(path: Path) -> bytes:
    return field_scripts.read_bounded(path, "table")


def bind_pin(out: Path, name: str, source: Path | None, flag: str, read, validate) -> Path | None:
    pin = out / name
    what = flag.removeprefix("--").replace("-", " ")
    bound = os.path.lexists(pin)
    if source is None:
        if bound:
            raise SystemExit(f"stage_d: this --out holds a {flag} run; use another")
        return None
    try:
        data = read(source)
        validate(data)
        pinned = read(pin) if bound else None
    except (OSError, save_manifest.SourceError, field_scripts.TableError) as e:
        raise SystemExit(f"stage_d: {flag}: {e}") from None
    if pinned is None:
        if (out / "runs").exists() or (flag == "--field-scripts" and os.path.lexists(out / DEFAULT_PAK_PIN)):
            raise SystemExit(f"stage_d: this --out holds neutral runs; use another for {flag}")
        replace_file(pin, pin.with_suffix(".tmp"), data)
    elif pinned != data:
        raise SystemExit(f"stage_d: this --out is bound to another {what}; use another")
    return pin


def check_save_bindings(out: Path, sel: list[dict]) -> str | None:
    """Refuse `out` if a record there is not what its save manifest, or none, binds for its ROM.
    Returns the manifest digest of a declared-hardware directory."""
    pin = out / SAVE_MANIFEST_PIN
    try:
        manifest = save_manifest.Manifest(pin.read_bytes()) if pin.exists() else None
        for e in sel:
            root = out / "runs" / e["sha256"][:12]
            records = [r for role in ALL_ROLES if (r := load_run(root / role / "run.json"))]
            if not records:
                continue
            expected = None
            if manifest is not None:
                expected = manifest.expect(save_manifest.normalize_rom(Path(e["path"]).read_bytes()))
            if not all(save_binding_matches(r, expected) for r in records) or not same_save_binding(records):
                raise SystemExit(f"stage_d: {root}: a record was made under another save binding")
    except (OSError, save_manifest.SourceError) as e:
        raise SystemExit(f"stage_d: cannot check save bindings: {e}") from None
    return manifest.digest if manifest else None


def scripts_of(table: field_scripts.Table, sel: list[dict], crit: dict) -> dict[str, dict]:
    """The `field_script` that each selected ROM's records must carry."""
    scripts = {}
    for e in sel:
        key = e["sha256"][:12]
        try:
            image = save_manifest.normalize_rom(Path(e["path"]).read_bytes())
        except OSError as error:
            raise field_scripts.TableError(f"ROM {key} is unreadable: {error.strerror}") from None
        except ValueError as error:  # not a ROM, or a path no file can have
            raise field_scripts.TableError(f"ROM {key}: {error}") from None
        scripts[e["sha256"]] = table.expect(hashlib.sha256(image).hexdigest(), crit["driven_s"] * FPS)
    return scripts


def check_field_scripts(out: Path, sel: list[dict], crit: dict) -> dict[str, dict] | None:
    """Refuse `out` if a record there does not name the script its table, or none, gives its ROM, or
    cannot be compared with the ROM's others.
    Returns what each ROM of a scripted directory plays, or None."""
    pin = out / FIELD_SCRIPTS_PIN
    scripts = None
    if os.path.lexists(pin):
        try:
            table = field_scripts.Table(read_table(pin))
            check_starting_files(table, out, sel)
            scripts = scripts_of(table, sel, crit)
        except field_scripts.TableError as e:
            raise SystemExit(f"stage_d: cannot check field scripts: {e}") from None
    for e in sel:
        key = e["sha256"][:12]
        expected = None if scripts is None else scripts[e["sha256"]]
        records = [r for role in ALL_ROLES if (r := load_run(out / "runs" / key / role / "run.json"))]
        if not all(field_script_matches(r, expected) for r in records):
            raise SystemExit(f"stage_d: runs/{key}: a record was made with other input")
        try:
            check_roles(records)
        except UnknownRun as error:
            raise UnknownRun(f"runs/{key}: {error}") from None
    return scripts


def read_default_pak_pin(out: Path) -> str | None:
    pin = out / DEFAULT_PAK_PIN
    if not os.path.lexists(pin):
        return None
    try:
        doc = json.loads(pin.read_text())
    except (OSError, ValueError) as e:
        raise SystemExit(f"stage_d: {DEFAULT_PAK_PIN}: {e}") from None
    if not isinstance(doc, dict) or doc.get("schema") != DEFAULT_PAK_SCHEMA or doc.get("mode") not in DEFAULT_PAK_MODES:
        raise SystemExit(f"stage_d: {DEFAULT_PAK_PIN}: invalid default-pak binding")
    return doc["mode"]


def check_default_pak_records(out: Path, sel: list[dict], mode: str, *, require_power_on: bool) -> bool:
    """Refuse existing generic records whose `power_on.accessory` conflicts with `mode`
    (or lacks `power_on` metadata when `require_power_on` is set). Returns True iff
    every booted record verified its `power_on` accessory against `mode`."""
    saw_booted = False
    all_verified = True
    for e in sel:
        key = e["sha256"][:12]
        for role in ALL_ROLES:
            record = load_run(out / "runs" / key / role / "run.json")
            if not record or not booted(record):
                continue
            saw_booted = True
            power_on = record.get("power_on")
            if not isinstance(power_on, dict):
                all_verified = False
                if require_power_on:
                    raise SystemExit(
                        f"stage_d: runs/{key}/{role}: booted record has no power_on metadata, "
                        f"so it cannot be reused under --default-pak {mode}; use another --out"
                    )
                continue
            save_type = power_on.get("save_type")
            accessory = power_on.get("accessory")
            expected = "blank" if (mode == "no-save" and save_type == "None") else "none"
            if not isinstance(save_type, str) or accessory != expected:
                raise SystemExit(
                    f"stage_d: runs/{key}/{role}: power_on.accessory={accessory!r} for save_type={save_type!r} "
                    f"conflicts with --default-pak {mode}; use another --out"
                )
    return saw_booted and all_verified


def bind_default_pak(out: Path, sel: list[dict], mode: str) -> str:
    """Pin `--default-pak` mode to `out` and verify any existing records match it before reuse."""
    pinned = read_default_pak_pin(out)
    if pinned is not None and pinned != mode:
        raise SystemExit(f"stage_d: this --out is bound to --default-pak {pinned}; use another")
    check_default_pak_records(out, sel, mode, require_power_on=True)
    if pinned is None:
        write_json(out / DEFAULT_PAK_PIN, {"schema": DEFAULT_PAK_SCHEMA, "mode": mode})
    return mode


def cmd_run(args) -> None:
    if args.field_scripts is not None and (
        args.policy is not None or args.save_manifest is not None or args.default_pak is not None
    ):
        raise SystemExit(
            "stage_d: --field-scripts replaces the generic player and takes no --policy, --save-manifest or --default-pak"
        )
    args.policy = args.policy or DEFAULT_POLICY
    if args.field_scripts is None:
        args.default_pak = args.default_pak or "no-save"
    crit = load_criteria()
    sel = json.loads((args.out / "selection.json").read_text())["roms"]
    # Both pins are checked before either is written.
    if args.field_scripts is None:
        bind_scripts(args.out, None, sel, crit)
        args.save_manifest = bind_out(args.out, args.save_manifest)
    else:
        bind_out(args.out, None)
        args.field_scripts = bind_scripts(args.out, args.field_scripts, sel, crit)
    # Before any capture, which could take an old record as its reference.
    scripts = check_field_scripts(args.out, sel, crit) or {}
    if args.save_manifest is not None:
        check_save_bindings(args.out, sel)
    if args.field_scripts is None:
        bind_default_pak(args.out, sel, args.default_pak)
    gate = Gate(args.max_parallel, args.load_ceiling)
    args.run_slot = run_slot_prefix()
    threads = []
    pending = list(sel)
    refused = []
    lock = threading.Lock()

    def worker():
        while True:
            with lock:
                if not pending:
                    return
                entry = pending.pop(0)
            try:
                rom_pipeline(args, gate, criteria_for(crit, scripts.get(entry["sha256"])), entry)
            except UnknownRun as e:
                refused.append(f"runs/{entry['sha256'][:12]}: {e}")
                with lock:
                    pending.clear()
                return
            print(f"done {entry['sha256'][:12]}", flush=True)

    for _ in range(args.max_parallel):
        th = threading.Thread(target=worker)
        th.start()
        threads.append(th)
    for th in threads:
        th.join()
    if refused:
        raise UnknownRun(refused[0])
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


def unfinished(records: dict[str, dict | None], crit: dict) -> str | None:
    """Why these records cannot be scored: a role was stopped by the host's clock, or `run` would
    have captured one that is not there. A probe on the CPU clock times out by its own work."""
    for role, record in records.items():
        if record and record.get("timed_out") and record.get("cap_kind") != "thread_cpu":
            return f"the {role} run was stopped by the wall clock"
    asked = []
    replay(crit, lambda role, *_: asked.append(role) or records[role])
    missing = [role for role in asked if records[role] is None]
    return f"the {missing[0]} run is missing" if missing else None


def analyze_scripted(out: Path, sel: list[dict], crit: dict, scripts: dict[str, dict]) -> None:
    """The unchanged verdict on scripted runs, under names and a shape no reader of the generic
    score accepts. A harness failure, or a run without all its records, gets no verdict and is
    counted apart. Counts are kept per run length, because a longer run asks more of the game, and
    apart for runs that began with a save, because the script did not reach that state itself."""
    rows = {}
    for e in sel:
        script = scripts[e["sha256"]]
        own = criteria_for(crit, script)
        root = out / "runs" / e["sha256"][:12]
        roles = {role: load_run(root / role / "run.json") for role in ALL_ROLES}
        records = [roles[role] for role in ALL_ROLES]
        failure = harness_failure(records)
        if failure is None:
            failure = unfinished(roles, own)
        rows[e["sha256"]] = {"field_script": script} | (
            {HARNESS_FAILURE: failure} if failure is not None else
            {"script_seconds": own["driven_s"],
             "verdict": verdict(roles["driven"], roles["control"], roles["probe"], own,
                                probe_fallback=roles["probe_fallback"])})
    write_json(out / "script-verdicts.json", rows)
    scored = {sha: row["verdict"] for sha, row in rows.items() if "verdict" in row}

    def by_seconds(from_save: bool) -> dict[str, dict]:
        groups: dict[int, dict] = {}
        for sha, scored_verdict in scored.items():
            if field_scripts.starts_from_save(scripts[sha]["start"]) == from_save:
                groups.setdefault(rows[sha]["script_seconds"], {})[sha] = scored_verdict
        return {str(seconds): summarize(group) for seconds, group in sorted(groups.items())}

    summary = {
        "schema": SCRIPT_SUMMARY_SCHEMA,
        "script_assisted_by_seconds": by_seconds(from_save=False),
        "script_assisted_from_save_by_seconds": by_seconds(from_save=True),
        "harness_failures": len(rows) - len(scored),
        "field_scripts": {sha[:12]: script for sha, script in scripts.items()},
        # Each run used these with its own length as `driven_s`.
        "criteria": {k: v for k, v in crit.items() if k != "driven_s"},
        "timing": timing_check([out / "runs" / e["sha256"][:12] / "driven" for e in sel if e["sha256"] in scored], out),
    }
    write_json(out / "script-summary.json", summary)
    print(json.dumps({k: v for k, v in summary.items() if k != "criteria"}, indent=1))


def cmd_analyze(args) -> None:
    crit = load_criteria()
    sel = json.loads((args.out / "selection.json").read_text())["roms"]
    manifest_id = check_save_bindings(args.out, sel)
    scripts = check_field_scripts(args.out, sel, crit)
    if scripts is not None:
        analyze_scripted(args.out, sel, crit, scripts)
        return
    default_pak = read_default_pak_pin(args.out)
    default_pak_verified = False
    if default_pak is not None:
        default_pak_verified = check_default_pak_records(args.out, sel, default_pak, require_power_on=False)
    # The ledger and the scoreboard read the unprefixed names, so they never see declared hardware.
    prefix = "" if manifest_id is None else "hardware-"
    verdicts = {}
    resolutions: collections.Counter = collections.Counter()
    for e in sel:
        root = args.out / "runs" / e["sha256"][:12]
        roles = {role: load_run(root / role / "run.json") for role in ALL_ROLES}
        verdicts[e["sha256"]] = verdict(
            roles["driven"], roles["control"], roles["probe"], crit, probe_fallback=roles["probe_fallback"]
        )
        resolutions[save_resolution(roles["driven"]) or "unknown"] += 1
    write_json(args.out / f"{prefix}verdicts.json", verdicts)
    timing = timing_check([args.out / "runs" / e["sha256"][:12] / "driven" for e in sel], args.out)
    summary = summarize(verdicts) | {"criteria": crit, "policy": str(args.policy.name), "timing": timing}
    if default_pak is not None and default_pak_verified:
        summary["default_pak"] = default_pak
    if manifest_id is not None:
        summary["save_manifest"] = {"manifest_digest": manifest_id, "resolution": dict(sorted(resolutions.items()))}
    write_json(args.out / f"{prefix}summary.json", summary)
    print(json.dumps({k: v for k, v in summary.items() if k != "criteria"}, indent=1))


def cmd_scoreboard(args) -> None:
    """Read-modify-write only the Stage D fields of the shared scoreboard."""
    for pin, flag in ((SAVE_MANIFEST_PIN, "--save-manifest"), (FIELD_SCRIPTS_PIN, "--field-scripts")):
        if os.path.lexists(args.out / pin):
            raise SystemExit(f"stage_d: the scoreboard takes neutral runs only, not a {flag} run")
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


class Once(argparse.Action):
    """Refuse a repeated option instead of keeping the last value."""

    def __call__(self, parser, namespace, values, option_string=None):
        if getattr(namespace, self.dest) is not None:
            parser.error(f"{option_string} given twice")
        setattr(namespace, self.dest, values)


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
    r.add_argument("--policy", type=Path, help=f"the generic player's policy (default {DEFAULT_POLICY.name})")
    r.add_argument("--max-parallel", type=int, default=6)
    r.add_argument("--load-ceiling", type=float, default=20.0)
    r.add_argument("--nice", type=int, default=10)
    r.add_argument("--cap-secs", type=int, help="emulation-thread CPU seconds per run (default "
                   f"{CAP_SECS}, or {CAP_SECS_PER_GAME_SECOND} per game second for a longer script)")
    r.add_argument("--ffmpeg", default=os.environ.get("FN64_STAGE_D_FFMPEG") or shutil.which("ffmpeg"))
    r.add_argument("--no-diag-census", dest="diag_census", action="store_false",
                   help="skip the per-second timing census on driven runs (docs/TIMING-FIDELITY.md)")
    r.add_argument("--save-manifest", type=Path, action=Once,
                   help="bind declared cartridge save hardware (save_manifest.py); needs its own --out")
    r.add_argument("--default-pak", choices=("no-save", "none"),
                   help="attach a blank in-memory Controller Pak on port 1 when save_type is None (default: no-save)")
    r.add_argument("--field-scripts", type=Path, action=Once,
                   help="play the fixed input script this table gives each ROM; needs its own --out")
    a = sub.add_parser("analyze")
    a.add_argument("--policy", type=Path, default=DEFAULT_POLICY)
    b = sub.add_parser("scoreboard")
    b.add_argument("--summary-json", required=True)
    args = ap.parse_args(argv)
    args.out = args.out.expanduser()
    command = {"build": cmd_build, "select": cmd_select, "run": cmd_run, "analyze": cmd_analyze,
               "scoreboard": cmd_scoreboard}[args.cmd]
    try:
        command(args)
    except UnknownRun as e:
        raise SystemExit(f"stage_d: {e}") from None


if __name__ == "__main__":
    sys.exit(main())
