#!/usr/bin/env python3
"""Compare WM2000 boot field 33 across paired launches of two local macOS bundles."""

import argparse
import json
import math
import os
from pathlib import Path
import runpy
from statistics import median
import subprocess

capture = runpy.run_path(str(Path(__file__).with_name("capture-wm2000-widescreen.py")))
gate = capture["gate"]
ROUTE = capture["ROOT"] / "docs/tools/wm2000-controller-match.schedule"
FIELDS = 40
TARGET = 33
SIDES = ("baseline", "candidate")


class OccludedBootWindow(ValueError):
    def __init__(self, log, events):
        super().__init__(f"{log.name}: native-scale boot window reported visible=0 at final observation")
        self.events = events


def bundle(app):
    files = capture["bundle_inputs"](app)
    launcher = (app / "Contents/MacOS/Launch").resolve(strict=True)
    if not launcher.is_relative_to(app) or not os.access(launcher, os.X_OK):
        raise ValueError(f"invalid bundle launcher in {app}")
    if gate.file_hash(files["rom"]) != gate.NWXE_SHA256:
        raise ValueError(f"WM2000 NWXE ROM digest mismatch in {app}")
    return {"app": str(app), "launcher": str(launcher), "runtime": str(files["shell"]),
            "runtime_sha256": gate.file_hash(files["shell"]),
            "boot_context_sha256": gate.file_hash(files["boot_context"])}


def evidence(log, route_hash):
    lines = log.read_text().splitlines()
    route = f"[fn64-route] schedule={ROUTE} sha256={route_hash} "
    if not any(line.startswith(route) for line in lines):
        raise ValueError(f"{log}: missing controller schedule receipt")
    if not any(line.startswith("[fn64-shell] render backend registered (wgpu,") for line in lines):
        raise ValueError(f"{log}: missing registered wgpu backend")
    if "[fn64-shell] linked camera profile: Widescreen (WrestleMania 2000)" not in lines:
        raise ValueError(f"{log}: missing linked WM2000 widescreen camera")
    final = [line.split() for line in lines if line.startswith("[fn64-geometry-playback] phase=final ")]
    if len(final) != 1:
        raise ValueError(f"{log}: expected one final boot window observation")
    scales = [token for token in final[0] if token.startswith("stage_scale=")]
    visibility = [token for token in final[0] if token.startswith("visible=")]
    if scales != ["stage_scale=1"] or visibility not in (["visible=0"], ["visible=1"]):
        raise ValueError(f"{log}: invalid native-scale boot window observation")
    identities, wall, presented = [], [], []
    for line in lines:
        if line.startswith("[pump-seq] "):
            row = line.removeprefix("[pump-seq] ").split(",")
            if len(row) < 6 or int(row[0]) != len(wall):
                raise ValueError(f"{log}: malformed or unordered pump row")
            wall.append(float(row[1]))
            identities.append(tuple(map(int, row[2:6])))
        elif line.startswith("[present-dependency-seq] "):
            fields = dict(item.split("=", 1) for item in line.split()[1:] if "=" in item)
            digest = fields.get("sha256", "")
            if int(fields.get("pump", "-1")) != len(presented) or not gate.SHA256.fullmatch(digest):
                raise ValueError(f"{log}: invalid presentation hash or index")
            presented.append(digest)
    if len(wall) != FIELDS or len(presented) != FIELDS or identities[TARGET][0] != 10159:
        raise ValueError(f"{log}: expected 40 complete fields with 10,159 executor turns in field 33")
    if any(not math.isfinite(ms) or ms < 0 for ms in wall) or wall[TARGET] <= 0:
        raise ValueError(f"{log}: invalid pump wall time")
    events = list(zip(identities, presented))
    if visibility == ["visible=0"]:
        raise OccludedBootWindow(log, events)
    return events, wall[TARGET]


def launch(bundle_info, out, tag, route_hash):
    log = out / f"{tag}.log"
    # The launcher sets ROM only if it is absent. Drop inherited game options
    # and profiling hooks so both sides exercise their packaged inputs.
    env = {k: v for k, v in os.environ.items() if k != "ROM" and not k.startswith(("FN64_", "DYLD_"))}
    env.update(FN64_PUMP_CENSUS="1", FN64_PUMP_CENSUS_WARMUP="0",
               FN64_PUMP_CENSUS_PUMPS=str(FIELDS), FN64_PUMP_CENSUS_SEQUENCE=str(FIELDS))
    data = Path.home() / "Library/Application Support/fn64"
    policy = '(version 1)(allow default)(deny file-write* (subpath (param "DATA")) (subpath (param "APP")))'
    cmd = ["/usr/bin/sandbox-exec", "-D", f"DATA={data.resolve()}", "-D", f"APP={bundle_info['app']}",
           "-p", policy, bundle_info["launcher"], "--controller-replay", str(ROUTE),
           "--camera", "widescreen", "--render-scale", "1x", "--render", "wgpu"]
    with log.open("xb") as output:
        try:
            subprocess.run(cmd, env=env, cwd=out, stdout=output, stderr=subprocess.STDOUT,
                           check=True, timeout=30)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
            raise ValueError(f"{tag} launch failed ({error}); see {log}") from error
    return evidence(log, route_hash)


def compare(args):
    if args.pairs < 1:
        raise ValueError("--pairs must be at least one")
    out = args.out.resolve()
    apps = {side: getattr(args, side).resolve(strict=True) for side in SIDES}
    if any(out.is_relative_to(app) for app in apps.values()):
        raise ValueError("output directory must be outside both app bundles")
    bundles = {side: bundle(app) for side, app in apps.items()}
    if bundles["baseline"]["boot_context_sha256"] != bundles["candidate"]["boot_context_sha256"]:
        raise ValueError("bundles have different boot contexts")
    out.mkdir(parents=True, mode=0o700, exist_ok=False)
    route_hash = gate.file_hash(ROUTE)
    reference = None
    pairs = []
    excluded = []
    for index in range(args.pairs + 1):
        order = SIDES if index == 0 or index % 2 == 1 else SIDES[::-1]
        pair_label = f"pair-{index:02d}" if index else "warmup"
        for attempt in range(2):
            logs = []
            row = {"order": list(order)}
            for side in order:
                label = f"{pair_label}{'-retry' if attempt else ''}-{side}"
                logs.append(f"{label}.log")
                try:
                    events, row[side] = launch(bundles[side], out, label, route_hash)
                except OccludedBootWindow as error:
                    events = error.events
                    excluded.append({"reason": str(error), "logs": logs})
                if reference is None:
                    reference = events
                elif events != reference:
                    field = next(i for i in range(FIELDS) if events[i] != reference[i])
                    raise ValueError(f"{label}: guest work or presentation SHA differs at field {field}")
                if side not in row:
                    if attempt:
                        raise ValueError(f"{pair_label}: native window remained occluded on retry; see {logs[-1]}")
                    break
            else:
                break
        if index:
            pairs.append(row)
    for side, info in bundles.items():
        if gate.file_hash(Path(info["runtime"])) != info["runtime_sha256"]:
            raise ValueError(f"{side} runtime changed during benchmark")
    saved = [p["baseline"] - p["candidate"] for p in pairs]
    report = {"field": TARGET, "runtime_bundles": bundles, "route_sha256": route_hash, "excluded_attempts": excluded,
              "pairs_ms": pairs, "paired_median_saving_ms": median(saved),
              "candidate_wins": sum(ms > 0 for ms in saved)}
    for side in SIDES:
        times = [p[side] for p in pairs]
        report[side + "_ms"] = {"median": median(times), "max": max(times)}
    receipt = out / "comparison.json"
    receipt.write_text(json.dumps(report, indent=2, allow_nan=False) + "\n")
    print(receipt)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in (*SIDES, "out"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--pairs", type=int, default=10, help="measured pairs following one warmup per bundle")
    try:
        compare(parser.parse_args())
    except (OSError, ValueError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")


if __name__ == "__main__":
    main()
