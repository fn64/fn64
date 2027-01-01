#!/usr/bin/env python3
"""Play the private flagship panel and compare it to a pinned scorecard."""
from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
STATE = Path(os.getenv("XDG_STATE_HOME", Path.home() / ".local/state")) / "pm/fn64-corpus-audit/flagship"
WEEK = 7 * 86400


class Invalid(Exception):
    """Evidence cannot be used for comparison."""


def digest(path):
    with path.open("rb") as f:
        h = hashlib.sha256()
        for block in iter(lambda: f.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def hex_id(value, length=64):
    return isinstance(value, str) and len(value) == length and re.fullmatch("[a-f0-9]+", value) is not None


def unique_keys(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate panel key")
    return obj


def read_panel(path):
    panel = json.loads(path.read_bytes(), object_pairs_hook=unique_keys)
    if not isinstance(panel, dict) or panel.get("schema") != "fn64.flagship.v1":
        raise ValueError("bad panel schema")
    scenes = panel.get("scenes")
    if not isinstance(scenes, dict) or not 1 <= len(scenes) <= 6:
        raise ValueError("expected one to six scenes")
    inputs = {}
    for sha, s in scenes.items():
        if not hex_id(sha) or not isinstance(s, dict):
            raise ValueError("expected normalized ROM digest and scene")
        pins = s["pins"]
        if (not isinstance(pins, list) or len(pins) != 5 or any(type(p) is not int or p < 1 for p in pins)
                or pins != sorted(set(pins))):
            raise ValueError("expected five increasing field numbers")
        for key in ("rom", "script", "pack"):
            if key == "pack" and key not in s:
                continue
            s[key] = (path.parent / s[key]).resolve()
            if not s[key].is_file():
                raise ValueError(f"missing {key}")
        pads = json.loads(s["script"].read_bytes())
        if (not isinstance(pads, list) or len(pads) != pins[-1]
                or any(not isinstance(row, list) or len(row) != 3
                       or any(type(v) is not int for v in row)
                       or not (0 <= row[0] <= 65535 and -128 <= row[1] <= 127 and -128 <= row[2] <= 127)
                       for row in pads)):
            raise ValueError("bad controller script")
        s["script_sha256"] = digest(s["script"])
        inputs[sha] = [pins, s["script_sha256"], digest(s["pack"]) if "pack" in s else None]
    return scenes, hashlib.sha256(json.dumps(inputs, sort_keys=True).encode()).hexdigest()


def validate(r, head, sha, scene, packed):
    if (not isinstance(r, dict) or not hex_id(head, 40) or r.get("engine_sha") != head
            or r.get("dirty") != "false" or r.get("rom_sha256") != sha
            or r.get("pins") != scene["pins"] or r.get("script_sha256") != scene["script_sha256"]):
        raise Invalid("missing or mismatched engine, input or window stamp")
    for k in ("hd_fields", "ws_fields", "hd_sd_switches", "native_instructions", "play_native_instructions", "pack_overrides"):
        if type(r.get(k)) is not int or r[k] < 0:
            raise Invalid(k)
    for k in ("non_idle_native_share", "play_native_share", "instructions_per_field"):
        if type(r.get(k)) not in (int, float) or not math.isfinite(r[k]):
            raise Invalid(k)
    if (not 0 <= r["non_idle_native_share"] <= 1 or not 0 <= r["play_native_share"] <= 1
            or r["instructions_per_field"] <= 0):
        raise Invalid("invalid instruction counters")
    if not r["ws_fields"] <= r["hd_fields"] <= scene["pins"][-1] - scene["pins"][0] + 1:
        raise Invalid("impossible geometry counts")
    if (not isinstance(r.get("pictures"), list) or len(r["pictures"]) != 5
            or not all(hex_id(h) for h in r["pictures"])):
        raise Invalid("expected five picture digests")
    reasons = r.get("refusal_reasons")
    if not isinstance(reasons, dict) or any(not k or type(v) is not int or v <= 0 for k, v in reasons.items()):
        raise Invalid("invalid refusal reasons")
    if r["play_native_instructions"] > r["native_instructions"] and r["native_instructions"]:
        raise Invalid("impossible native counts")
    if not packed and r["pack_overrides"]:
        raise Invalid("unexpected texture pack")


def regressions(now, base):
    failures = []
    if not now["native_instructions"] or (base["play_native_instructions"] and not now["play_native_instructions"]):
        failures.append("zero native instructions")
    if now["pictures"] != base["pictures"]:
        failures.append("picture mismatch")
    if any(now[k] + 0.01 < base[k] for k in ("non_idle_native_share", "play_native_share")):
        failures.append("native share")
    for key in ("hd_fields", "ws_fields"):
        if now[key] < base[key]:
            failures.append(key)
    if now["hd_sd_switches"] > base["hd_sd_switches"]:
        failures.append("HD/SD switches")
    if now["refusal_reasons"].keys() - base["refusal_reasons"].keys():
        failures.append("new refusal")
    if now["instructions_per_field"] > base["instructions_per_field"] * 1.02:
        failures.append("instructions/field")
    return failures


def build(scratch):
    for name, flags in (("discover", []), ("host", ["--k10"])):
        with (scratch / f"{name}.jsonl").open("wb") as out, (scratch.parent / "build.log").open("ab") as log:
            subprocess.run([ROOT / "scripts/build-aot-gate.sh", *flags], cwd=ROOT, stdout=out, stderr=log, check=True)
    messages = map(json.loads, (scratch / "discover.jsonl").read_bytes().splitlines())
    binary, = [m["executable"] for m in messages if m.get("reason") == "compiler-artifact"
               and m["target"]["name"] == "fn64-discover" and m.get("executable")]
    return binary


def play(index, sha, scene, binary, scratch, out, head):
    started = time.monotonic()
    driver = scratch / f"driver-{index}"
    cache = out.parent / "cache"
    cache.mkdir(mode=0o700, exist_ok=True)
    env = dict(os.environ, TMPDIR=str(cache), FN64_ABSENT_N64DD="1", FN64_RECOMPILE_JOBS="2")
    env.pop("FN64_BOOT_CAPTURE_RECEIPT", None)
    with (out / f"{index}.log").open("wb") as log:
        result = subprocess.run([binary, "build-aot-probe", "--rom", scene["rom"], "--overlays", "native",
                                 "--profile", "play-native", "--probe-artifacts", scratch / "host.jsonl",
                                 "--out", driver], env=env, stdout=subprocess.PIPE, stderr=log, timeout=600)
        log.write(result.stdout)
        log.flush()
        try:
            record = json.loads(result.stdout)
        except ValueError as exc:
            raise Invalid("missing native build record") from exc
        if not isinstance(record, dict) or record.get("fn64_sha") != head or record.get("dirty") != "false":
            raise Invalid("unstamped or stale native build")
        if result.returncode:
            if record.get("status") == "refused":
                return {}, ["native build refused"]
            raise ValueError("native build failed")
        if record.get("rom_sha256") != sha:
            raise ValueError("panel ROM digest mismatch")
        reports = {}
        failures = []
        for packed in ([False, True] if "pack" in scene else [False]):
            name = sha + ("+pack" if packed else "")
            path = out / (str(index) + ("-pack" if packed else "") + ".json")
            cmd = [driver, "--flagship", scene["rom"], scene["script"], json.dumps(scene["pins"]), path]
            if packed:
                cmd.append(scene["pack"])
            try:
                rc = subprocess.run(cmd, env=env, stdout=log, stderr=log, timeout=480).returncode
            except subprocess.TimeoutExpired:
                return reports, ["play timeout"]
            if rc:
                return reports, [f"play exited {rc}"]
            try:
                report = json.loads(path.read_bytes())
                if not path.with_suffix(".png").stat().st_size:
                    raise Invalid("empty contact sheet")
            except (OSError, ValueError) as exc:
                raise Invalid("missing or unreadable report") from exc
            validate(report, head, sha, scene, packed)
            if packed and not report["pack_overrides"]:
                failures.append("no pack overrides loaded")
            report["seconds"] = round(time.monotonic() - started, 3)
            print(f"scene {index}{' + pack' if packed else ''} {report['seconds']}s", flush=True)
            reports[name] = report
        return reports, failures


def waiver(root, args, now):
    card, reason = args
    if not re.fullmatch(r"#?[A-Za-z0-9][A-Za-z0-9_-]{0,79}", card) or not reason.strip():
        raise ValueError("expected card id and reason")
    path = root / f"waiver-{card}.json"
    try:
        with path.open("x") as f:
            json.dump(dict(card=card, reason=reason, issued=now, expires=now + WEEK), f)
    except FileExistsError:
        pass
    w = json.loads(path.read_bytes())
    if (w["card"] != card or w["reason"] != reason or w["expires"] != w["issued"] + WEEK
            or not w["issued"] <= now < w["expires"]):
        raise ValueError("expired or conflicting waiver")
    return w


def run(args):
    started = time.monotonic()
    root = args.panel.resolve().parent
    scenes, stamp = read_panel(args.panel)
    baseline = root / "baseline.json"
    if args.write_baseline:
        if baseline.exists() or args.receipt or args.allow_regression:
            raise ValueError("bootstrap writes a new baseline only")
        base = None
    else:
        baseline_bytes = baseline.read_bytes()
        base = json.loads(baseline_bytes, object_pairs_hook=unique_keys)
        keys = set(scenes) | {k + "+pack" for k, s in scenes.items() if "pack" in s}
        if (not isinstance(base, dict) or base.get("panel_sha256") != stamp
                or set(base["reports"]) != keys or not isinstance(base["reports"], dict)):
            raise ValueError("baseline and panel differ")
        for key, report in base["reports"].items():
            sha = key.split("+")[0]
            validate(report, base["engine_sha"], sha, scenes[sha], key != sha)
            if not report["native_instructions"] or (key != sha and not report["pack_overrides"]):
                raise Invalid("bad baseline")
    if sys.platform != "darwin":
        raise ValueError("requires macOS Metal and process instruction counters")
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    if not hex_id(head, 40) or subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT):
        raise Invalid("expected clean stamped checkout")
    out = Path(tempfile.mkdtemp(prefix="run-", dir=root))
    failures = []
    reports = {}
    with tempfile.TemporaryDirectory(dir=out) as temp:
        scratch = Path(temp)
        binary = build(scratch)
        with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
            jobs = [pool.submit(play, i, sha, s, binary, scratch, out, head)
                    for i, (sha, s) in enumerate(scenes.items(), 1)]
            for i, job in enumerate(jobs, 1):
                result, errors = job.result()
                reports.update(result)
                for key, report in result.items():
                    errors.extend(regressions(report, base["reports"][key] if base else report))
                failures.extend(f"scene {i} {e}" for e in errors)
    card = dict(engine_sha=head, panel_sha256=stamp, reports=reports, seconds=round(time.monotonic()-started, 3),
                failures=failures)
    if args.allow_regression:
        card["waiver"] = waiver(root, args.allow_regression, int(time.time()))
    path = out / "card.json"
    path.write_text(json.dumps(card, indent=2))
    print(f"flagship: {len(scenes)} scenes in {card['seconds']}s ({out.name})")
    receipt = dict(engine_sha=head, panel_sha256=stamp, card_sha256=digest(path),
                   run_id=os.getenv("FN64_GATE_RUN_ID"), failures=failures)
    if failures:
        print(*failures, sep="\n", file=sys.stderr)
        if not args.allow_regression:
            return 1
        receipt["waiver"] = card["waiver"]
    if args.write_baseline:
        with baseline.open("x") as f:
            json.dump(card, f, indent=2)
    elif args.receipt:
        receipt.update(exit=0, baseline_sha256=hashlib.sha256(baseline_bytes).hexdigest())
        args.receipt.write_text(json.dumps(receipt))
    return 0


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--panel", type=Path, default=os.getenv("FN64_FLAGSHIP_PANEL", STATE / "panel.json"))
    p.add_argument("--write-baseline", action="store_true")
    p.add_argument("--receipt", type=Path)
    p.add_argument("--allow-regression", nargs=2, metavar=("CARD", "REASON"))
    args = p.parse_args(argv)
    if os.getenv("GITHUB_ACTIONS") == "true" and not args.receipt and not args.write_baseline:
        print("::notice::Skipping private flagship scenes on GitHub Actions")
        return 0
    try:
        return run(args)
    except Invalid as error:
        print(f"flagship: invalid evidence ({error})", file=sys.stderr)
        return 3
    except (OSError, ValueError, KeyError, TypeError, OverflowError, subprocess.SubprocessError) as error:
        print(f"flagship: setup failed ({type(error).__name__})", file=sys.stderr)
        return 2


if __name__ == "__main__":
    os.umask(0o077)
    sys.exit(main())
