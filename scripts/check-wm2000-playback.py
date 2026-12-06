#!/usr/bin/env python3
"""Record or grade sequential, actual WM2000 app windows using the linked runtime census."""
import argparse
import bisect
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
import summarize_wm2000_pump_census as census

ROUTE = ROOT / "docs/tools/wm2000-controller-match.schedule"
SCALES = ("1x", "2x", "4x", "8x")
VERIFY_SCALES = ("1x", "2x", "4x")
ENHANCED_SCALES = ("2x", "4x", "8x")
UPSCALE_STYLES = ("crisp-hd", "native-match")
MIN_PUMPS = 4300
INTRO_PUMPS = 5400
ROUTE_PUMPS = {"match": MIN_PUMPS, "intro": INTRO_PUMPS}
MATCH_START = 1260  # Held, clock-visible match pose in the native camera gate.
MATCH_END = 1500     # Controller checkpoint reached by both retained 4,300-pump runs.
LOCAL_MIN_ENHANCED_HZ = {"2x": 48, "4x": 28}
LOCAL_MAX_START_DEBT_MS = 100
BUILD_TOOLS = ("cargo", "rustc", "clippy-driver", "xcodebuild")
# Diagnostics that change what a window measures. FN64_PRESENTATION_TRACE forces
# native every-field presentation; FN64_AUDIO_UNDERRUN_SEQ leaves it selected.
DIAGNOSTIC_MODES = ("FN64_AUDIO_UNDERRUN_SEQ", "FN64_PRESENTATION_TRACE")
UNDERRUN_SEQ_RE = re.compile(
    r"^\[audio-underrun-seq\] sequence=(\d+) callback_since_origin_ns=(-?\d+) reason=(\w+) "
    r"requested_sample_slots=(\d+) delivered_sample_slots=(\d+) missing_sample_slots=(\d+) "
    r"ring_sample_slots_before=(\d+|unknown) phase=(\w+)$", re.M)
UNDERRUN_WINDOW_RE = re.compile(
    r"^\[audio-underrun-window\] schema=fn64\.audio-underrun-seq\.v1 origin=pump_census_wall_origin (.*)$", re.M)


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def run_observing_builds(cmd, timeout, summary, **launch):
    with subprocess.Popen(cmd, **launch) as game:
        started = time.monotonic()
        deadline = started + timeout
        try:
            while game.poll() is None:
                now = time.monotonic()
                if now >= deadline:
                    raise subprocess.TimeoutExpired(cmd, timeout)
                next_tick = min(now + 1, deadline)
                try:
                    ps = subprocess.run(["ps", "-Ao", "comm="], stdout=subprocess.PIPE,
                                        stderr=subprocess.DEVNULL, text=True, errors="replace",
                                        check=True, timeout=min(0.5, deadline - now))
                    names = {Path(line.lstrip()).name for line in ps.stdout.splitlines() if line.strip()}
                except (OSError, subprocess.SubprocessError):
                    names = set()
                # A snapshot that straddles game exit is outside the observation window.
                if game.poll() is not None:
                    break
                present = names.intersection(BUILD_TOOLS)
                summary["timeline"].append({"elapsed_ms": round((now - started) * 1000, 3),
                                            "tools": sorted(present) if names else None})
                if names:
                    summary["successful_samples"] += 1
                    summary["samples_with_builds"] += bool(present)
                    for tool in present:
                        summary["samples_by_basename"][tool] += 1
                else:
                    summary["sample_errors"] += 1
                try:
                    return game.wait(timeout=max(0, next_tick - time.monotonic()))
                except subprocess.TimeoutExpired:
                    pass
        except BaseException:
            game.kill()
            raise
        return game.returncode


def record(args):
    route = getattr(args, "route", "match")
    pumps = args.pumps if args.pumps is not None else ROUTE_PUMPS[route]
    if pumps < 1:
        raise ValueError("recording requires a positive number of pumps")
    app = args.app.resolve(strict=True)
    launcher = app / "Contents/MacOS/Launch"
    runtime = launcher.with_name("GameRuntime")
    if not app.name.endswith(".app") or not os.access(launcher, os.X_OK):
        raise ValueError("expected an executable fn64 .app launcher")
    initial = digest(runtime)
    out = args.out.resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    log = out / "runtime.log"
    env = {**os.environ, "FN64_PUMP_CENSUS": "1", "FN64_PUMP_CENSUS_WARMUP": "0",
           "FN64_PUMP_CENSUS_PUMPS": str(pumps), "FN64_PUMP_CENSUS_SEQUENCE": str(pumps)}
    argv = [str(launcher)]
    if route == "match":
        argv.extend(["--controller-replay", str(ROUTE), "--camera", "widescreen"])
    else:
        env.pop("FN64_INPUT_PROBE", None)
    argv.extend(["--render-scale", args.scale])
    style = getattr(args, "upscale_style", "crisp-hd")
    if style is not None:
        argv.extend(["--upscale-style", style])
    # sandbox-exec is a system executable. Hand the caller's diagnostic loader
    # variables back to the app after SIP has filtered the system process.
    protected = Path.home() / "Library/Application Support/fn64"
    policy = '(version 1)(allow default)(deny file-write* (subpath (param "FN64_DATA")))'
    cmd = ["/usr/bin/sandbox-exec", "-D", f"FN64_DATA={protected}", "-p", policy, "/usr/bin/env",
           *(f"{k}={v}" for k, v in env.items() if k.startswith("DYLD_")), *argv]
    start = time.time_ns()
    contention = None
    with log.open("xb") as output:
        launch = dict(cwd=out, env=env, stdout=output, stderr=subprocess.STDOUT)
        try:
            if getattr(args, "observe_build_contention", False):
                contention = {"timeline": [], "successful_samples": 0, "sample_errors": 0, "samples_with_builds": 0,
                              "samples_by_basename": dict.fromkeys(BUILD_TOOLS, 0)}
                result = run_observing_builds(cmd, args.timeout, contention, **launch)
            else:
                result = subprocess.run(cmd, **launch, timeout=args.timeout, check=False).returncode
        except subprocess.TimeoutExpired:
            result = 124
    finish = time.time_ns()
    receipt = {"runtime_sha256": initial, "runtime_sha256_after": digest(runtime),
               "runtime_log_sha256": digest(log), "argv": argv,
               "worker_settings": {key: env.get(key) for key in (
                   "RAYON_NUM_THREADS", "FN64_PARALLEL_RASTER", "FN64_PHASE_TIMING", "FN64_FRAME_CENSUS",
                   "FN64_RAW_DPC_SLOW_BATCH_US", "FN64_RAW_DPC_SLOW_BATCH_SKIP_MS",
                   "FN64_EXPERIMENT_EARLY_DMA_IDLE")},
               "diagnostic_modes": {key: env.get(key) for key in DIAGNOSTIC_MODES},
               "started_ns": start, "finished_ns": finish, "requested_pumps": pumps, "exit_code": result}
    if contention is not None:
        receipt["build_contention"] = contention
    if "FN64_STUDY_RAW_CUTOFF" in env:
        receipt["requested_raster_cutoff_pixels"] = env["FN64_STUDY_RAW_CUTOFF"]
    (out / "window.json").write_text(json.dumps(receipt, indent=2) + "\n")
    print(out / "window.json")
    return result


def launch_options(argv, route="match"):
    if not isinstance(argv, list) or not all(isinstance(s, str) for s in argv):
        raise ValueError("missing real app launcher argv")
    starts = [i for i, arg in enumerate(argv) if arg.endswith(".app/Contents/MacOS/Launch")]
    if len(starts) != 1:
        raise ValueError("expected one fn64 app launcher in argv")
    launcher = Path(argv[starts[0]])
    argv = argv[starts[0] + 1:]
    scales = [arg.split("=", 1)[1] for arg in argv if arg.startswith("--render-scale=")]
    scales += [argv[i + 1] for i, arg in enumerate(argv[:-1]) if arg == "--render-scale"]
    if len(scales) != 1 or scales[0] not in SCALES or argv[-1:] == ["--render-scale"]:
        raise ValueError("launch argv requires one explicit --render-scale")
    replay = any(arg == "--controller-replay" or arg.startswith("--controller-replay=") for arg in argv)
    if route == "match" and not replay:
        raise ValueError("launch argv lacks the controller replay")
    if route == "intro" and replay:
        raise ValueError("intro launch argv includes a controller replay")
    return launcher, scales[0]


def integers(row):
    return {k: int(v) for k, v in re.findall(r"\b(\w+)=(\d+)(?=\s|$)", row)}


def appkit_visible(row):
    fields = integers(row)
    shown = fields.get("visible") if row.startswith("[private-visibility] ") else fields.get("shown")
    if shown not in (0, 1) or "occlusion" not in fields:
        return None
    # AppKit can mark the window as shown while another window fully covers it.
    return bool(shown and fields["occlusion"] & 2)


def match_visibility(rows, errors):
    """Bracket optional AppKit samples by the same native read checkpoints."""
    phase = "before_match"
    probe = {part: {"samples": 0, "hidden": 0} for part in ("before_match", "match")}
    native = []
    boot_observed = 0
    boot_hidden = 0
    for row in rows:
        if row.startswith("[fn64-geometry-playback] "):
            fields = integers(row)
            if fields.get("read", -1) >= MATCH_START:
                phase = "match"
                native.append(fields)
            elif fields.get("visible") in (0, 1):
                boot_observed += 1
                boot_hidden += fields["visible"] == 0
            if " phase=final " in row:
                phase = "after_match"
        elif phase != "after_match" and row.startswith(("[private-visibility] ", "[private-window] ")):
            visible = appkit_visible(row)
            sample = probe[phase]
            sample["samples"] += 1
            if visible is None:
                if phase == "match":
                    errors.append("incomplete AppKit visibility sample during the measured match")
            elif not visible:
                sample["hidden"] += 1

    if (len(native) < 2 or native[0]["read"] >= MATCH_END or native[-1]["read"] < MATCH_END
            or phase != "after_match"):
        errors.append("native visibility does not span the match checkpoint and final read")
    observed = sum(n.get("visible") in (0, 1) and "occlusion_epoch" in n for n in native)
    if not native or observed != len(native):
        errors.append("missing native visibility or occlusion epoch for a match heartbeat or final read")
    else:
        if any(n["visible"] == 0 for n in native):
            errors.append("native window reported hidden during the measured match")
        if any(n["occlusion_epoch"] != native[0]["occlusion_epoch"] for n in native):
            errors.append("native window visibility changed between match checkpoints")
    if probe["match"]["hidden"]:
        errors.append("AppKit reported hidden or occluded during the measured match")
    return {"match_checkpoints": len(native), "native_match_samples": observed,
            "native_before_match_hidden": boot_hidden if boot_observed else None,
            "first_match_read": native[0]["read"] if native else None,
            "final_read": native[-1]["read"] if native else None,
            "first_epoch": native[0].get("occlusion_epoch") if native else None,
            "final_epoch": native[-1].get("occlusion_epoch") if native else None, "appkit": probe}


def intro_visibility(rows, errors):
    native = []
    phases = []
    appkit = []
    for row in rows:
        if row.startswith("[fn64-geometry-playback] "):
            phase = re.search(r"\bphase=(\w+)", row)
            phases.append(phase[1] if phase else None)
            native.append(integers(row))
        elif phases and "final" not in phases and row.startswith(("[private-visibility] ", "[private-window] ")):
            appkit.append(appkit_visible(row))
    if len(native) < 2 or phases != ["heartbeat"] * (len(native) - 1) + ["final"]:
        errors.append("missing or incomplete native visibility for the intro window")
    observed = [n for n in native if n.get("visible") in (0, 1) and "occlusion_epoch" in n]
    if len(observed) != len(native):
        errors.append("missing native visibility or occlusion epoch during the intro")
    if any(n["visible"] == 0 for n in observed):
        errors.append("native window reported hidden during the intro")
    if len({n["occlusion_epoch"] for n in observed}) > 1:
        errors.append("native window visibility changed during the intro")
    if None in appkit:
        errors.append("incomplete AppKit visibility sample during the intro")
    if False in appkit:
        errors.append("AppKit reported hidden or occluded during the intro")
    return {"native_intro_samples": len(observed), "appkit_samples": len(appkit),
            "appkit_hidden": appkit.count(False)}


def presentation_heartbeats(rows):
    geometry_read = None
    past_checkpoint = False
    for row in rows:
        if row.startswith("[fn64-geometry-playback] phase=heartbeat "):
            geometry_read = integers(row).get("read")
        marker = re.match(r"\[fn64-route\] consumed port=0 read=(\d+) ", row)
        if marker and int(marker[1]) >= MATCH_END:
            past_checkpoint = True
        beat = re.match(r"\[fn64-shell\] present heartbeat: VI swap #(\d+) ", row)
        if beat:
            # Current runtimes print the same checkpoint's geometry immediately before
            # the presentation heartbeat. Older logs may have only a route marker.
            stamp = re.search(r"\bread=(\d+)\b", row)
            read = int(stamp[1]) if stamp else geometry_read
            yield int(beat[1]), read, read >= MATCH_END if read is not None else past_checkpoint, row
            geometry_read = None


def submitted_match_crops(geometry, scale, errors):
    matched = []
    invalid = unexpected = 0
    for row in geometry:
        counts = integers(row)
        if " phase=heartbeat " not in row or counts.get("read", -1) < MATCH_START:
            continue
        densities = re.findall(r"\bstage_scale=(\S+)", row)
        hashes = re.findall(r"\bstage_sha256=(\S+)", row)
        if (len(densities) != 1 or densities[0] not in ("1", "2", "4", "8")
                or len(hashes) != 1 or not re.fullmatch(r"[0-9a-f]{64}", hashes[0])):
            invalid += 1
            continue
        density = densities[0] + "x"
        if density != "1x" and counts.get("distinct_" + density, 0) == 0:
            invalid += 1
        elif density == scale:
            matched.append(hashes[0])
        elif density != "1x":
            unexpected += 1
    if invalid:
        errors.append(f"missing or invalid submitted crop evidence on {invalid} match heartbeat(s)")
    if unexpected:
        errors.append(f"{unexpected} match heartbeat(s) reported an unexpected submitted crop density")
    distinct = list(dict.fromkeys(matched))
    if scale in SCALES and len(distinct) < 2:
        errors.append("need two different submitted crop hashes at the requested match density")
    return {"matching_heartbeats": len(matched), "distinct_sha256": len(distinct),
            "first_two_sha256": distinct[:2]}


def audio_loss_windows(text, final_audio, errors):
    keys = ("underrun_sample_slots", "dropped_sample_slots")
    previous_swap = 0
    previous = (0, 0)
    windows = []
    observations = [(int(m[1]), integers(m[2])) for m in census.HEARTBEAT_AUDIO_RE.finditer(text)]
    if "swap" in final_audio:
        observations.append((final_audio["swap"], final_audio))
    for swap, counts in observations:
        if not all(k in counts for k in keys):
            continue
        current = tuple(counts[k] for k in keys)
        if swap < previous_swap or any(a < b for a, b in zip(current, previous)):
            errors.append("audio loss counters moved backwards across the playback window")
            break
        if current != previous:
            windows.append({"after_swap": previous_swap, "through_swap": swap,
                            "underrun_slots": current[0] - previous[0], "dropped_slots": current[1] - previous[1]})
        previous_swap, previous = swap, current
    return windows


def audio_underrun_seq(text, final_audio, clock, errors):
    """Join census-aligned underrun rows to host pumps and close them against the final totals."""
    windows = UNDERRUN_WINDOW_RE.findall(text)
    if len(windows) != 1:
        errors.append(f"FN64_AUDIO_UNDERRUN_SEQ requested but found {len(windows)} complete underrun windows")
        return None
    window = {k: (v if v == "unmeasured" else int(v))
              for k, v in re.findall(r"(\w+)=(-?\d+|unmeasured)", windows[0])}
    rows = []
    for m in UNDERRUN_SEQ_RE.finditer(text):
        requested, delivered, missing = int(m[4]), int(m[5]), int(m[6])
        if requested - delivered != missing:
            errors.append(f"underrun row {m[1]} missing slots do not close")
        rows.append({"sequence": int(m[1]), "callback_ms": int(m[2]) / 1e6, "reason": m[3],
                     "missing_sample_slots": missing,
                     "ring_sample_slots_before": None if m[7] == "unknown" else int(m[7]), "phase": m[8]})
    if len(rows) != window.get("rows") or sum(r["missing_sample_slots"] for r in rows) != window.get("missing_sample_slots"):
        errors.append("underrun rows disagree with their window totals")
    starts = [row.pump_start_ms for row in clock]
    for row in rows:
        at = row["callback_ms"]
        index = bisect.bisect_right(starts, at) - 1
        row["pump"] = None
        if index < 0:
            row["callback_location"] = "before_census" if starts else "unmeasured"
            continue
        sample = clock[index]
        elapsed = at - sample.pump_start_ms
        if elapsed >= sample.interval_ms and index == len(clock) - 1:
            row["callback_location"] = "after_last_measured_interval"
        elif elapsed < sample.prior_pump_ms:
            row["callback_location"] = "inside_pump"
            row["pump"] = sample.index
        else:
            row["callback_location"] = "between_pumps"
    by = lambda key: {v: sum(1 for r in rows if r[key] == v) for v in sorted({r[key] for r in rows})}
    final = final_audio.get("underrun_sample_slots")
    through_cut = window.get("missing_sample_slots_through_final_cut")
    lossless = window.get("telemetry_lost") == 0 and window.get("retention_overflow") == 0
    return {"window": window, "rows": rows, "by_reason": by("reason"), "by_phase": by("phase"),
            "before_census_rows": sum(1 for r in rows if r["callback_location"] == "before_census"),
            "final_accounting": {"final_underrun_sample_slots": final,
                                 "rows_missing_sample_slots_through_final_cut": through_cut,
                                 "telemetry_lossless": lossless,
                                 "closed": lossless and final is not None and through_cut == final}}


def wall_interval(row):
    return {"pump": row.index, "interval_ms": row.interval_ms,
            "outside_residual_ms": row.outside_residual_ms,
            "pump_ms": row.prior_pump_ms, "present_ms": row.prior_present_ms,
            "intended_wait_ms": row.intended_wait_ms}


def largest_outside_interval(text, clock):
    """Attach callback evidence to the same pump as the largest unexplained wall interval."""
    row = max(clock, key=lambda sample: sample.outside_residual_ms)
    result = wall_interval(row)
    if "[wall-callback-seq]" not in text:
        return result
    header = re.findall(r"^\[wall-callback\] sequence: (.+)$", text, re.M)
    samples = re.findall(rf"^\[wall-callback-seq\] ({row.index},[^\n]+)$", text, re.M)
    if len(header) != 1 or len(samples) != 1:
        raise ValueError(f"missing or ambiguous callback attribution at pump {row.index}")
    columns = header[0].split(",")
    values = samples[0].split(",")
    if len(set(columns)) != len(columns) or len(columns) != len(values):
        raise ValueError(f"invalid callback attribution columns at pump {row.index}")
    result["callbacks"] = {key: int(value) if key.endswith("_ns") else value
                           for key, value in zip(columns[1:], values[1:])}
    return result


def raw_worker_at_largest_dmem_wait(text, pump_count):
    """Completed worker spans and join time can cover different batches in the same pump."""
    headers = re.findall(r"^\[raw-dpc\] sequence: (.+)$", text, re.M)
    if not headers:
        if "[raw-dpc-seq]" in text:
            raise ValueError("missing raw-DPC sequence header")
        return None
    if len(headers) != 1:
        raise ValueError("ambiguous raw-DPC sequence header")
    columns = headers[0].split(",")
    cpu_columns = {"worker_cpu_ns", "worker_cpu_missing_batches"}
    if cpu_columns.isdisjoint(columns):
        return None  # Earlier schemas only measured wall time.
    fields = ("idx", "dmem_dependency_ns", "later_graphics_and_dmem_ns", "completed_batches", "worker_wall_ns",
              "worker_cpu_ns", "worker_cpu_missing_batches")
    if len(set(columns)) != len(columns) or not set(fields).issubset(columns):
        raise ValueError("incomplete raw-DPC timing columns")
    worst = None
    count = 0
    for match in re.finditer(r"^\[raw-dpc-seq\] (.*)$", text, re.M):
        row = dict(zip(columns, map(int, match[1].split(",")), strict=True))
        if (row["idx"] != count or min(row.values()) < 0
                or row["worker_cpu_missing_batches"] > row["completed_batches"]
                or row.get("prior_interval_worker_cpu_missing_batches", 0) > row.get("prior_interval_batches", 0)):
            raise ValueError(f"invalid raw-DPC timing row at pump {count}")
        wait = row["dmem_dependency_ns"] + row["later_graphics_and_dmem_ns"]
        if wait and (worst is None or wait > worst["total_dmem_wait_ns"]):
            worst = {"total_dmem_wait_ns": wait, **{key: row[key] for key in fields}}
        count += 1
    if count != pump_count:
        raise ValueError(f"expected {pump_count} raw-DPC timing rows, found {count}")
    return worst


RAW_WINDOW_SCOPES = ("pre_window", "in_pumps", "between_pumps", "trailing", "window", "closing_cumulative")
RAW_WINDOW_SUMS = ("completed_batches", "worker_wall_ns", "worker_cpu_ns", "worker_cpu_missing_batches")
RAW_PRIOR_COLUMNS = dict(zip(RAW_WINDOW_SUMS, (
    "prior_interval_batches", "prior_interval_worker_wall_ns",
    "prior_interval_worker_cpu_ns", "prior_interval_worker_cpu_missing_batches")))


def raw_worker_window(text, pump_count):
    """Whole-window worker completions, including those outside every pump.

    Logs predating the window report return None. When the per-pump sequence
    covers every sampled pump, in_pumps and between_pumps must equal its sums.
    """
    headers = re.findall(r"^\[raw-dpc\] window: (.+)$", text, re.M)
    rows = re.findall(r"^\[raw-dpc-window\] (.+)$", text, re.M)
    if not headers:
        if rows:
            raise ValueError("missing raw-DPC window header")
        return None
    if len(headers) != 1:
        raise ValueError("ambiguous raw-DPC window header")
    columns = headers[0].split(",")
    if columns != ["scope", "intervals", *RAW_WINDOW_SUMS]:
        raise ValueError("unexpected raw-DPC window columns")
    window = {}
    for row in rows:
        scope, *values = row.split(",")
        if scope in window or scope not in RAW_WINDOW_SCOPES or len(values) != len(columns) - 1:
            raise ValueError(f"invalid raw-DPC window row {scope}")
        parsed = dict(zip(columns[1:], map(int, values)))
        if min(parsed.values()) < 0 or parsed["worker_cpu_missing_batches"] > parsed["completed_batches"]:
            raise ValueError(f"invalid raw-DPC window row {scope}")
        window[scope] = parsed
    if set(window) != set(RAW_WINDOW_SCOPES):
        raise ValueError("incomplete raw-DPC window rows")
    if window["in_pumps"]["intervals"] != pump_count:
        raise ValueError(f"raw-DPC window covers {window['in_pumps']['intervals']} pumps, expected {pump_count}")
    for key in RAW_WINDOW_SUMS:
        parts = sum(window[scope][key] for scope in ("in_pumps", "between_pumps", "trailing"))
        if parts != window["window"][key]:
            raise ValueError(f"raw-DPC window parts do not sum for {key}")
        if window["pre_window"][key] + window["window"][key] != window["closing_cumulative"][key]:
            raise ValueError(f"raw-DPC window does not close against the cumulative read for {key}")
    sequence = re.findall(r"^\[raw-dpc\] sequence: (.+)$", text, re.M)
    if len(sequence) == 1:
        seq_columns = sequence[0].split(",")
        seq_rows = [dict(zip(seq_columns, map(int, m.split(",")), strict=True))
                    for m in re.findall(r"^\[raw-dpc-seq\] (.*)$", text, re.M)]
        if len(seq_rows) == pump_count and set(RAW_PRIOR_COLUMNS.values()).issubset(seq_columns):
            for key, prior in RAW_PRIOR_COLUMNS.items():
                if sum(r[key] for r in seq_rows) != window["in_pumps"][key]:
                    raise ValueError(f"raw-DPC in_pumps disagrees with the pump sequence for {key}")
                if sum(r[prior] for r in seq_rows[1:]) != window["between_pumps"][key]:
                    raise ValueError(f"raw-DPC between_pumps disagrees with the pump sequence for {key}")
    batches = window["window"]["completed_batches"]
    window["in_pump_batch_fraction"] = window["in_pumps"]["completed_batches"] / batches if batches else None
    return window


def raster_settings(text, worker_settings, requested_cutoff):
    if not isinstance(worker_settings, dict):
        raise ValueError("invalid worker settings in launch receipt")
    requested_parallel = worker_settings.get("FN64_PARALLEL_RASTER")
    if "FN64_STUDY_RAW_CUTOFF" in worker_settings:
        worker_cutoff = worker_settings["FN64_STUDY_RAW_CUTOFF"]
        if requested_cutoff is not None and requested_cutoff != worker_cutoff:
            raise ValueError("conflicting raster cutoffs in launch receipt")
        requested_cutoff = worker_cutoff
    prefix = "[fn64-render-wgpu] FN64_PARALLEL_RASTER="
    rows = re.findall(r"^" + re.escape(prefix) + r"(.*)$", text, re.M)
    if not rows:
        if requested_parallel is not None or requested_cutoff is not None:
            raise ValueError("missing raster settings for requested experiment")
        return None
    if len(rows) != 1:
        raise ValueError("ambiguous raster settings in runtime log")
    match = re.fullmatch(r"([01]) \(scanline threshold ([1-9][0-9]*) covered-range pixels\)", rows[0])
    if not match:
        raise ValueError("malformed renderer raster settings")
    parallel, cutoff = match.groups()
    if requested_parallel is not None and requested_parallel != parallel:
        raise ValueError(f"requested parallel raster {requested_parallel}, renderer reported {parallel}")
    if requested_cutoff is not None and requested_cutoff != cutoff:
        raise ValueError(f"requested {requested_cutoff} covered-range pixels, renderer reported {cutoff}")
    return {"parallel": parallel == "1", "cutoff_pixels": int(cutoff)}


def window_metrics(text, scale, errors, diagnostic_modes=None, route="match"):
    def require(condition, message):
        if not condition:
            errors.append(message)

    def unique(pattern):
        found = re.findall(pattern, text, re.MULTILINE)
        tag = pattern.split("\\[", 1)[-1].split("\\]", 1)[0]
        require(len(found) == 1, f"expected one {tag} record for this session, found {len(found)}")
        return found[0] if len(found) == 1 else ""

    is_match = route == "match"
    require(census.RENDERER_RE.findall(text) == ["wgpu"]
            and re.search(r"^\[fn64-stack\] recompiler\s+: rs \(fn64-cpu-runtime\)$", text, re.M)
            and re.search(r"^\[fn64-stack\] game\s+: linked$", text, re.M)
            and re.search(r"^\[fn64-shell\] presentation surface format: \S+", text, re.M),
            "missing linked game or wgpu surface")
    unique(r"^\[fn64-exit-diagnostic\] path=pump-census-window-complete\b.*$")
    reads = None
    if is_match:
        require(re.search(r"^\[fn64-shell\] linked camera profile: Widescreen \(WrestleMania 2000\)$", text, re.M),
                "missing native WM2000 widescreen camera")
        require(unique(r"^\[fn64-route\] schedule=.* sha256=([0-9a-f]{64}) .*?$") == digest(ROUTE),
                "controller schedule differs from the verified match route")
        reads = int(unique(r"^\[fn64-route\] final reads=\[(\d+), 0, 0, 0\] .*?$") or 0)
        require(reads >= MATCH_END, "route ended before match read 1500")
    else:
        require(not re.search(r"^\[fn64-route\]", text, re.M), "intro runtime consumed a controller replay")

    pumps = census.parse_pumps(text)
    clock = census.parse_wall_cadence(text, pumps)
    swaps = [p.index for p in pumps if p.swapped]
    vi = census.parse_wall_swaps(text, pumps)
    if is_match:
        require(len(pumps) >= MIN_PUMPS, f"short window, need at least {MIN_PUMPS} pumps")
    require([v.index for v in clock] == list(range(len(pumps) - 1)), "incomplete host pump intervals")
    require(len(swaps) >= 2 and [i for i, _ in vi] == swaps[1:], "incomplete guest swap intervals")
    durations = [r.interval_ms for r in clock]
    if not durations or not all(math.isfinite(d) and d > 0 for d in durations + [d for _, d in vi]):
        raise ValueError("missing or invalid measured wall intervals")
    for row in clock:
        if not math.isfinite(row.start_debt_ms) or row.start_debt_ms < 0:
            raise ValueError(f"invalid start debt at pump {row.index}")
        components = (row.prior_pump_ms, row.prior_present_ms, row.intended_wait_ms, row.outside_residual_ms)
        if not all(math.isfinite(value) and value >= 0 for value in components):
            raise ValueError(f"invalid interval component at pump {row.index}")
    peak_debt = max(clock, key=lambda row: row.start_debt_ms)
    longest = max(clock, key=lambda row: row.interval_ms)
    gaps = census.swap_gap_schedule(vi, swaps, clock)

    present = integers(unique(r"^\[fn64-present-cache\] phase=final path=pump-census-window-complete .*?$"))
    successful = present.get("successful_presents", 0)
    require(present.get("requests") == len(pumps), "final present window does not cover all pumps")
    require(successful > 0 and present.get("failed_presents") == 0, "missing or failed surface submissions")

    rows = text.splitlines()
    beats = sorted(presentation_heartbeats(rows), key=lambda beat: beat[0])
    heartbeat = [(past, row) for _, _, past, row in beats if "(non-uniform, rgba_hash=" in row]
    first_match_swap = None
    if is_match:
        first_match_swap = next((swap for swap, read, _, _ in beats if read is not None and read >= MATCH_START), None)
        late = [row for past, row in heartbeat if past]
        early = [row for past, row in heartbeat if not past]
        require(bool(early and late), "no nonuniform heartbeat spanning match controller read 1500")
        if early and late:
            hashes = [re.search(r"rgba_hash=([0-9a-f]{16})", row) for row in [early[-1], *late]]
            require(all(hashes) and len({h[1] for h in hashes if h}) > 1,
                    "match field remained uniform or frozen through the controller checkpoint")
            counts = [integers(row) for row in (early[-1], late[-1])]
            for key in ("successful_presents", "callbacks", "nonzero"):
                require(all(key in c for c in counts) and counts[1][key] > counts[0][key],
                        f"{key} did not advance across the match checkpoint")
    else:
        hashes = {h[1] for _, row in heartbeat if (h := re.search(r"rgba_hash=([0-9a-f]{16})", row))}
        require(len(hashes) >= 2, "intro frames remained uniform or frozen")
    audio = census.summarize_audio(text)
    observed = audio["last_observed_heartbeat"] or {}
    require(audio["backend"] == "active" and audio["stream_hz"] and observed.get("callbacks", 0)
            and observed.get("guest_signal") == "nonzero" and observed.get("underrun_equivalent_ms") is not None
            and observed.get("dropped_sample_slots") is not None, "missing live stereo output/callback or signal evidence")
    final_audio = integers(unique(r"^\[fn64-audio-playback\] phase=final .*?$"))
    audio_keys = ("swap", "callbacks", "underrun_sample_slots", "dropped_sample_slots", "stream_hz")
    if all(k in final_audio for k in audio_keys) and final_audio["stream_hz"] > 0:
        # `len(swaps)` counts pumps that swapped (>=1 swap); `vi_swap_count()`
        # counts total `osViSwapBuffer` calls, which can exceed `len(swaps)` by
        # a few when two swaps occur within one pump during boot/transitions.
        require(final_audio["swap"] >= len(swaps), "audio report does not cover the final guest swap")
        require(0 <= final_audio["swap"] - observed.get("vi_swap", -1000) < 60,
                "final observed audio heartbeat is stale relative to the guest swap count")
        require(final_audio["stream_hz"] == audio["stream_hz"]
                and final_audio["swap"] >= observed.get("vi_swap", 0)
                and all(observed.get(k) is not None and final_audio[k] >= observed[k]
                        for k in ("callbacks", "underrun_sample_slots", "dropped_sample_slots")),
                "final audio stream counters disagree with their last heartbeat")
        final_audio["underrun_equivalent_ms"] = 1000 * final_audio["underrun_sample_slots"] / (2 * final_audio["stream_hz"])
    else:
        require(False, "missing exact final host audio counters")
    geometry = [row for row in rows if row.startswith("[fn64-geometry-playback] ")]
    geo = [integers(row) for row in geometry]
    has_8x = bool(geo) and all("submitted_8x" in g and "distinct_8x" in g for g in geo)
    active_enhanced = ENHANCED_SCALES if (has_8x or scale == "8x") else ("2x", "4x")
    keys = ("read", "eligible", "enhanced", "native", "held", *(f"submitted_{s}" for s in active_enhanced))
    distinct_keys = tuple(f"distinct_{s}" for s in active_enhanced)
    has_distinct = bool(geo) and all(k in g for g in geo for k in distinct_keys)
    if is_match:
        require(has_distinct, "missing per-density distinct enhanced field submission counters")
    if has_distinct:
        keys += distinct_keys
    crops = submitted_match_crops(geometry, scale, errors) if is_match else None
    phases = [re.search(r"\bphase=(\w+)", row) for row in geometry]
    valid = bool(geo) and all(k in g for k in keys for g in geo) and all(phases)
    if is_match:
        require(valid, "missing per-density geometry heartbeat and final submission counters")
    match_delta = None
    checkpoint_delta = None
    distinct_enhanced_hz = None
    stage_extents = sorted(set(re.findall(
        r"^\[fn64-shell\] presenting ([248]x) GPU geometry at (\d+)x(\d+)$", text, re.M)))
    if is_match and scale in ENHANCED_SCALES:
        require(any(s == scale and int(w) > 0 and int(h) > 0
                    and not int(w) % int(s[0]) and not int(h) % int(s[0]) for s, w, h in stage_extents),
                "no staged geometry extent for requested density")
    visibility = match_visibility(rows, errors) if is_match else intro_visibility(rows, errors)
    if is_match and valid:
        require(len(geo) == sum(row.startswith("[fn64-shell] present heartbeat:") for row in rows) + 1,
                "each presentation heartbeat requires geometry telemetry")
        require([p[1] for p in phases] == ["heartbeat"] * (len(geo) - 1) + ["final"],
                "duplicated or incomplete geometry session")
        require(all(a[k] <= b[k] for a, b in zip(geo, geo[1:]) for k in keys),
                "geometry counters or controller reads moved backwards")
        final = geo[-1]
        require(all(g["enhanced"] <= g["eligible"] for g in geo),
                "enhanced field selections exceed eligible fields")
        if has_distinct:
            totals = [sum(g["distinct_" + s] for s in active_enhanced) for g in geo]
            require(all(n <= g["enhanced"] for n, g in zip(totals, geo)),
                    "distinct submissions exceed enhanced selections")
            require(all(after - before <= b["enhanced"] - a["enhanced"] + 1
                        for before, after, a, b in zip(totals, totals[1:], geo, geo[1:])),
                    "distinct submissions exceed new selections plus the staged field")
            require(all(g["distinct_" + s] <= g["submitted_" + s] for g in geo for s in active_enhanced),
                    "distinct fields exceed successful surface submissions")
            require(all(b["distinct_" + s] - a["distinct_" + s] <= b["submitted_" + s] - a["submitted_" + s]
                        for a, b in zip(geo, geo[1:]) for s in active_enhanced),
                    "distinct fields exceed successful surface submissions in a heartbeat interval")
        require(final["read"] == reads, "geometry and controller checkpoints disagree")
        require(sum(final["submitted_" + s] for s in active_enhanced) <= successful,
                "geometry submissions exceed successful host submissions")
        match = [g for g in geo[:-1] if g["read"] >= MATCH_START]
        if scale in SCALES:
            require(all(final["submitted_" + s] == 0 for s in active_enhanced if s != scale),
                    "surface submitted an unexpected render density")
        if scale in ENHANCED_SCALES:
            require(bool(match), "missing geometry heartbeat in the match")
            if match:
                match_delta = {k: final[k] - match[0][k] for k in keys}
                if has_distinct and first_match_swap is not None and 0 < first_match_swap <= len(swaps):
                    remaining_ms = sum(durations[swaps[first_match_swap - 1]:])
                    if remaining_ms > 0:
                        distinct_enhanced_hz = 1000 * match_delta["distinct_" + scale] / remaining_ms
                require(match_delta["read"] > 0 and match_delta["enhanced"] > 0
                        and match_delta["submitted_" + scale] > 0,
                        "no newly selected and submitted enhanced fields during the match")
                require(len(match) >= 2 and all(
                    b["enhanced"] > a["enhanced"] and b["submitted_" + scale] > a["submitted_" + scale]
                    for a, b in zip(match, match[1:])),
                    "enhanced selection or submission stalled between match heartbeats")
                if has_distinct:
                    require(all(b["distinct_" + scale] > a["distinct_" + scale] for a, b in zip(match, match[1:])),
                            "distinct enhanced field submissions stalled between match heartbeats")
                before = [g for g in match if g["read"] < MATCH_END]
                after = [g for g in [*match, final] if g["read"] >= MATCH_END]
                require(bool(before and after), "missing geometry samples spanning the match checkpoint")
                if before and after:
                    checkpoint_delta = {k: after[0][k] - before[-1][k] for k in keys}
                    require(checkpoint_delta["enhanced"] > 0 and checkpoint_delta["submitted_" + scale] > 0,
                            "enhanced selection or submission stalled across match read 1500")
                    if has_distinct:
                        require(checkpoint_delta["distinct_" + scale] > 0,
                                "distinct enhanced field submissions stalled across match read 1500")
    return {"pumps": len(pumps), "controller_reads": reads, "successful_presents": successful,
            "host_pump_elapsed_ms": sum(durations), "host_pump_hz": len(durations) * 1000 / sum(durations),
            "host_max_pump_gap_ms": longest.interval_ms, "host_pump_gaps_over_100_ms": sum(d > 100 for d in durations),
            "longest_host_interval": wall_interval(longest),
            "largest_outside_interval": largest_outside_interval(text, clock),
            "raw_worker_at_largest_dmem_wait": raw_worker_at_largest_dmem_wait(text, len(pumps)),
            "raw_worker_window": raw_worker_window(text, len(pumps)),
            "host_max_start_debt_ms": peak_debt.start_debt_ms, "host_max_start_debt_pump": peak_debt.index,
            "guest_swaps": len(swaps), "guest_swap_gaps_over_100_ms": gaps,
            "audio": audio, "audio_final": final_audio, "audio_loss_windows": audio_loss_windows(text, final_audio, errors),
            "geometry_final": geo[-1] if geo else None, "match_geometry_delta": match_delta,
            "distinct_enhanced_hz": distinct_enhanced_hz,
            "audio_underrun_seq": (audio_underrun_seq(text, final_audio, clock, errors)
                                   if (diagnostic_modes or {}).get("FN64_AUDIO_UNDERRUN_SEQ") == "1" else None),
            "checkpoint_geometry_delta": checkpoint_delta, "staged_extents": stage_extents,
            "visibility": visibility, "submitted_match_crops": crops}


def check(directories, expected_hash, scales, min_hz, max_gap, max_empty, max_drop,
          min_pumps=None, min_enhanced_hz=None, max_start_debt_ms=None, route="match"):
    if min_pumps is None:
        min_pumps = ROUTE_PUMPS[route]
    if route == "intro" and max_start_debt_ms is None:
        max_start_debt_ms = LOCAL_MAX_START_DEBT_MS
    if max_start_debt_ms is not None and not (math.isfinite(max_start_debt_ms) and max_start_debt_ms > 0):
        raise ValueError("--max-start-debt-ms must be finite and positive")
    min_enhanced_hz = min_enhanced_hz or {}
    result = {"runtime_sha256": expected_hash, "scales": list(scales),
              "budgets": {"min_pump_hz": min_hz, "max_pump_gap_ms": max_gap, "min_pumps": min_pumps,
                          "max_start_debt_ms": max_start_debt_ms,
                          "max_underrun_ms": max_empty, "max_dropped_slots": max_drop, "min_enhanced_hz": min_enhanced_hz},
              "errors": [], "windows": []}
    if route == "intro":
        result["route"] = route
    spans = []
    seen = []
    for directory in directories:
        errors = []
        report = {"directory": str(directory), "errors": errors}
        result["windows"].append(report)
        log = directory / "runtime.log"
        launcher = None
        requested_pumps = None
        requested_cutoff = None
        try:
            receipt = json.loads((directory / "window.json").read_text())
            if not isinstance(receipt, dict):
                raise ValueError("invalid window receipt")
            if "build_contention" in receipt:
                report["build_contention"] = receipt["build_contention"]
            if "requested_pumps" in receipt:
                requested_pumps = receipt["requested_pumps"]
                if type(requested_pumps) is not int or requested_pumps < 1:
                    raise ValueError("invalid requested pump count in launch receipt")
                if route == "match" and requested_pumps < MIN_PUMPS:
                    raise ValueError(f"recorded window is shorter than the match gate ({MIN_PUMPS} pumps)")
            if (receipt.get("runtime_sha256"), receipt.get("runtime_sha256_after")) != (expected_hash, expected_hash):
                errors.append("launched GameRuntime hash differs or changed")
            if receipt.get("runtime_log_sha256") != digest(log):
                errors.append("runtime.log does not match launch receipt")
            if type(receipt.get("exit_code")) is not int or receipt["exit_code"] != 0:
                errors.append("app failed or exit status missing")
            launcher, scale = launch_options(receipt.get("argv"), route)
            report["render_scale"] = scale
            if "worker_settings" in receipt:
                report["worker_settings"] = receipt["worker_settings"]
            if "diagnostic_modes" in receipt:
                report["diagnostic_modes"] = receipt["diagnostic_modes"]
            requested_cutoff = receipt.get("requested_raster_cutoff_pixels")
            seen.append(scale)
            start, end = receipt.get("started_ns"), receipt.get("finished_ns")
            if type(start) is not int or type(end) is not int or not 0 < start < end:
                raise ValueError("invalid launch timestamps")
            spans.append((start, end, str(directory)))
            report["elapsed_ms"] = (end - start) / 1e6
        except (OSError, ValueError) as error:
            errors.append(str(error))
        try:
            text = log.read_text()
            if launcher is not None:
                roms = re.findall(r"^\[fn64-shell\] loading ROM from (.+)$", text, re.M)
                if len(roms) != 1 or Path(roms[0]).parent != launcher.parent.parent / "Resources/rom":
                    errors.append("runtime did not load the ROM from the launched app")
            metrics = window_metrics(text, report.get("render_scale"), errors, report.get("diagnostic_modes"), route)
            report.update(metrics)
            try:
                report["observed_raster_settings"] = raster_settings(
                    text, report.get("worker_settings", {}), requested_cutoff)
            except ValueError as error:
                errors.append(str(error))
            if requested_pumps is not None and metrics["pumps"] != requested_pumps:
                errors.append(f"requested {requested_pumps} pumps, measured {metrics['pumps']}")
            if metrics["pumps"] < min_pumps:
                errors.append(f"need at least {min_pumps} measured pumps")
            # Each recorded interval is rounded to four decimal places in ms.
            if (report.get("elapsed_ms", math.inf) + 0.00005 * metrics["pumps"]
                    < metrics["host_pump_elapsed_ms"]):
                errors.append("launch timestamps cannot contain the measured host window")
            if metrics["host_pump_hz"] < min_hz or metrics["host_max_pump_gap_ms"] > max_gap:
                errors.append("host pump cadence exceeds the declared playback budget")
            if max_start_debt_ms is not None and metrics["host_max_start_debt_ms"] > max_start_debt_ms:
                errors.append(f"start debt {metrics['host_max_start_debt_ms']} ms at pump "
                              f"{metrics['host_max_start_debt_pump']} exceeds {max_start_debt_ms} ms")
            minimum = min_enhanced_hz.get(report.get("render_scale"))
            if route == "match" and minimum is not None and (
                    metrics["distinct_enhanced_hz"] is None or metrics["distinct_enhanced_hz"] < minimum):
                errors.append(f"need at least {minimum} distinct enhanced fields per second in the match")
            audio = metrics["audio_final"] or metrics["audio"]["last_observed_heartbeat"] or {}
            underrun, dropped = audio.get("underrun_equivalent_ms"), audio.get("dropped_sample_slots")
            if (underrun is not None and underrun > max_empty) or (dropped is not None and dropped > max_drop):
                errors.append("audio loss exceeds the declared playback budget")
        except (OSError, ValueError) as error:
            errors.append(str(error))
    if sorted(scales) != sorted(seen):
        result["errors"].append("launches do not cover the requested scales exactly once")
    spans.sort()
    for a, b in zip(spans, spans[1:]):
        if a[1] > b[0]:
            result["errors"].append(f"overlapping app playback windows: {a[2]} and {b[2]}")
    result["passed"] = not result["errors"] and not any(w["errors"] for w in result["windows"])
    return result


def verify(app, out):
    runtime_hash = digest(app / "Contents/MacOS/GameRuntime")
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    directories = []
    budgets = (58, 100, 0, 0)
    for scale in VERIFY_SCALES:
        directory = out / scale
        pumps = 7400 if scale == "4x" else MIN_PUMPS
        record(argparse.Namespace(app=app, out=directory, scale=scale, pumps=pumps, timeout=300))
        directories.append(directory)
        result = check([directory], runtime_hash, [scale], *budgets, pumps, LOCAL_MIN_ENHANCED_HZ,
                       max_start_debt_ms=LOCAL_MAX_START_DEBT_MS)
        if not result["passed"]:
            break
    else:
        result = check(directories, runtime_hash, VERIFY_SCALES, *budgets, MIN_PUMPS, LOCAL_MIN_ENHANCED_HZ,
                       max_start_debt_ms=LOCAL_MAX_START_DEBT_MS)
    receipt = out / "verified.json"
    receipt.write_text(json.dumps(result, indent=2, allow_nan=False) + "\n")
    print(receipt)
    return int(not result["passed"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    matrix = commands.add_parser("verify", help="run and grade the local widescreen playback matrix")
    matrix.add_argument("--app", type=Path, required=True)
    matrix.add_argument("--out", type=Path, required=True, help="new private evidence directory")
    run = commands.add_parser("record", help="record one actual macOS .app window into a new directory")
    run.add_argument("--app", type=Path, required=True)
    run.add_argument("--out", type=Path, required=True)
    run.add_argument("--scale", choices=SCALES, required=True)
    run.add_argument("--upscale-style", choices=UPSCALE_STYLES, default="crisp-hd")
    run.add_argument("--route", choices=ROUTE_PUMPS, default="match")
    run.add_argument("--pumps", type=int,
                     help=f"capture length (default {MIN_PUMPS} for match, {INTRO_PUMPS} for intro)")
    run.add_argument("--timeout", type=float, default=300)
    run.add_argument("--observe-build-contention", action="store_true",
                     help="sample active build tools once per second during playback")
    grade = commands.add_parser("check", help="grade saved windows against explicit local budgets")
    grade.add_argument("directories", type=Path, nargs="+")
    grade.add_argument("--route", choices=ROUTE_PUMPS, default="match")
    grade.add_argument("--runtime-sha256", required=True)
    grade.add_argument("--scales", nargs="+", choices=SCALES, required=True)
    grade.add_argument("--min-pump-hz", required=True, type=float)
    grade.add_argument("--max-pump-gap-ms", required=True, type=float)
    grade.add_argument("--max-start-debt-ms", type=float,
                       help=f"maximum pump start lateness in ms (default {LOCAL_MAX_START_DEBT_MS} for intro)")
    grade.add_argument("--max-underrun-ms", required=True, type=float)
    grade.add_argument("--max-dropped-slots", type=int, default=0)
    grade.add_argument("--min-pumps", type=int,
                       help=f"minimum window length (default {MIN_PUMPS} for match, {INTRO_PUMPS} for intro)")
    grade.add_argument("--min-enhanced-hz", type=float, help="minimum enhanced submissions per second with a changed native field identity or render scale during the match")
    args = parser.parse_args()
    if args.command == "record":
        return record(args)
    if args.command == "verify":
        return verify(args.app, args.out)
    if not re.fullmatch(r"[0-9a-f]{64}", args.runtime_sha256):
        parser.error("expected a lowercase SHA-256 for the intended GameRuntime")
    if (len(set(args.scales)) != len(args.scales) or not all(math.isfinite(i) and i >= 0
            for i in (args.min_pump_hz, args.max_pump_gap_ms, args.max_underrun_ms))
            or not args.min_pump_hz or not args.max_pump_gap_ms or args.max_dropped_slots < 0
            or args.min_pumps is not None and args.min_pumps < (MIN_PUMPS if args.route == "match" else 1)
            or args.min_enhanced_hz is not None and not (math.isfinite(args.min_enhanced_hz) and args.min_enhanced_hz > 0)):
        parser.error("supply distinct scales and finite playback budgets")
    if args.route == "intro" and args.min_enhanced_hz is not None:
        parser.error("--min-enhanced-hz applies to the match route")
    result = check(args.directories, args.runtime_sha256, args.scales, args.min_pump_hz,
                   args.max_pump_gap_ms, args.max_underrun_ms, args.max_dropped_slots, args.min_pumps,
                   {s: args.min_enhanced_hz for s in args.scales if s != "1x" and args.min_enhanced_hz is not None},
                   max_start_debt_ms=args.max_start_debt_ms, route=args.route)
    print(json.dumps(result, indent=2, allow_nan=False))
    return int(not result["passed"])


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError) as error:
        sys.exit(str(error))
