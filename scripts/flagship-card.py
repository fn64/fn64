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
import runpy
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
STATE = Path(os.getenv("XDG_STATE_HOME", Path.home() / ".local/state")) / "pm/fn64-corpus-audit/flagship"
CANONICAL = Path.home() / ".local/state/pm/fn64-corpus-audit/flagship/panel.json"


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
    return scenes, hashlib.sha256(json.dumps(inputs).encode()).hexdigest()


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
    hd = r.get("hd_picture_hashes")
    if not isinstance(hd, list) or len(hd) != 5 or not all(h is None or hex_id(h) for h in hd):
        raise Invalid("expected five HD picture slots")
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
    if now["hd_picture_hashes"] != base["hd_picture_hashes"]:
        failures.append("HD picture mismatch")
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


PROBE_FLAGS = ("--overlays", "native", "--profile", "play-native")


def build_identity(binary, artifacts):
    """The Rust --driver-cache excludes C shards. Bind the actual C probe's inputs."""
    def query(*cmd):
        return subprocess.check_output(cmd, cwd=ROOT, text=True).strip()

    flags = {k: v for k, v in os.environ.items() if k.startswith(("RUST", "CARGO_", "DYLD_"))
             or k in ("PATH", "SDKROOT", "MACOSX_DEPLOYMENT_TARGET", "DEVELOPER_DIR", "ARCHFLAGS",
                      "CPATH", "C_INCLUDE_PATH", "LIBRARY_PATH", "COMPILER_PATH", "GCC_EXEC_PREFIX",
                      "LD_LIBRARY_PATH", "LDFLAGS", "CC", "LD")}
    flags.pop("CARGO_BUILD_JOBS", None)
    if any("profile-use" in v or "profile-generate" in v for v in flags.values()):
        return None
    files = {Path(binary), Path(query("rustc", "--print", "sysroot")) / "bin/rustc"}
    files.update(Path(query("rustc", "--print", "target-libdir")).glob("*.rlib"))
    for name in ("clang", "cc", "ld"):
        files.add(Path(query("xcrun", "--find", name)))
        for directory in os.get_exec_path():
            tool = Path(directory) / name
            if tool.is_file() and os.access(tool, os.X_OK):
                files.add(tool.resolve())
    features = []
    for msg in map(json.loads, artifacts.read_bytes().splitlines()):
        if msg["reason"] == "compiler-artifact":
            features.append((msg["package_id"], msg["features"], msg["profile"]))
            files.update(map(Path, msg["filenames"]))
        elif msg["reason"] == "build-script-executed":
            for path in msg["linked_paths"]:
                directory = Path(path.split("=", 1)[-1])
                files.update(p for p in directory.iterdir() if p.suffix in (".a", ".o", ".dylib", ".tbd"))
    # xcrun --show-sdk-build-version rejects some valid command line tools SDKs.
    sdk = Path(query("xcrun", "--show-sdk-path"))
    files.update((sdk / "SDKSettings.json", sdk / "System/Library/CoreServices/SystemVersion.plist"))
    inputs = (PROBE_FLAGS, flags, query("rustc", "-vV"), str(sdk),
              sorted(features, key=lambda f: json.dumps(f, sort_keys=True)),
              [(str(p), digest(p)) for p in sorted(files)])
    return hashlib.sha256(json.dumps(inputs, sort_keys=True).encode()).hexdigest()


def restore_driver(entry, driver, inputs, policy):
    try:
        stamp = json.loads(entry.with_suffix(".json").read_bytes())
        if not isinstance(stamp, dict) or not policy.authentic(stamp) or stamp.get("inputs") != inputs:
            return False
        # A concurrent publisher can replace the cache entry between the two reads.
        # Verify the private copy we will actually execute, never the shared path.
        shutil.copyfile(entry, driver)
        if digest(driver) != stamp["driver_sha256"]:
            driver.unlink()
            return False
        driver.chmod(0o700)
        return True
    except (OSError, ValueError, KeyError):
        driver.unlink(missing_ok=True)
        return False


def publish_driver(entry, driver, inputs, policy):
    with tempfile.TemporaryDirectory(dir=entry.parent) as tmp:
        staged = Path(tmp) / "driver"
        shutil.copyfile(driver, staged)
        stamp = policy.sign(dict(inputs=inputs, driver_sha256=digest(staged)))
        staged.with_suffix(".json").write_text(json.dumps(stamp))
        staged.replace(entry)
        staged.with_suffix(".json").replace(entry.with_suffix(".json"))


def measure(index, sha, scene, driver, out, head, env, started, packed):
    label = str(index) + ("-pack" if packed else "")
    path = out / (label + ".json")
    cmd = [driver, "--flagship", scene["rom"], scene["script"], json.dumps(scene["pins"]), path]
    if packed:
        cmd.append(scene["pack"])
    with (out / (label + ".log")).open("ab") as log:
        try:
            rc = subprocess.run(cmd, env=env, stdout=log, stderr=log, timeout=480).returncode
        except subprocess.TimeoutExpired:
            return None, ["play timeout"]
        if rc:
            return None, [f"play exited {rc}"]
    try:
        report = json.loads(path.read_bytes())
        if not path.with_suffix(".png").stat().st_size:
            raise Invalid("empty contact sheet")
    except (OSError, ValueError) as exc:
        raise Invalid("missing or unreadable report") from exc
    validate(report, head, sha, scene, packed)
    failures = ["no pack overrides loaded"] if packed and not report["pack_overrides"] else []
    report["seconds"] = round(time.monotonic() - started, 3)
    print(f"scene {index}{' + pack' if packed else ''} {report['seconds']}s", flush=True)
    return report, failures


def play(index, sha, scene, binary, scratch, out, head, jobs, identity, policy):
    started = time.monotonic()
    driver = scratch / f"driver-{index}"
    cache = out.parent / "cache"
    cache.mkdir(mode=0o700, exist_ok=True)
    env = dict(os.environ, TMPDIR=str(cache), FN64_ABSENT_N64DD="1", FN64_RECOMPILE_JOBS=str(jobs))
    env.pop("FN64_BOOT_CAPTURE_RECEIPT", None)
    entry = cache / f"flagship-{index}"
    inputs = dict(schema="flagship-driver-v1", fn64_sha=head, dirty="false", rom_sha256=sha,
                  raw_sha256=digest(scene["rom"]), build=identity)
    with (out / f"{index}.log").open("wb") as log:
        if identity and restore_driver(entry, driver, inputs, policy):
            print(f"scene {index} verified driver cache hit", flush=True)
            log.write(json.dumps(inputs).encode() + b"\n")
        else:
            result = subprocess.run([binary, "build-aot-probe", "--rom", scene["rom"], *PROBE_FLAGS,
                                     "--probe-artifacts", scratch / "host.jsonl", "--out", driver],
                                    env=env, stdout=subprocess.PIPE, stderr=log, timeout=600)
            log.write(result.stdout)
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
            if identity and record.get("status") == "built" and record.get("shard_backend") == "c":
                publish_driver(entry, driver, inputs, policy)
    args = (index, sha, scene, driver, out, head, env, started)
    reports = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
        pack = pool.submit(measure, *args, True) if "pack" in scene else None
        stock, failures = measure(*args, False)
        if stock:
            reports[sha] = stock
        if pack:
            packed, errors = pack.result()
            failures.extend(errors)
            if packed and stock:
                reports[sha + "+pack"] = packed
    return reports, failures


def policy_for_checkout():
    return runpy.run_path(str(ROOT / "scripts/land-train.py"))["Train"](ROOT).flagship_policy()


def severity(kind, current, baseline):
    if kind in ("hd_fields", "ws_fields"):
        return baseline[kind] - current[kind]
    if kind == "HD/SD switches":
        return current["hd_sd_switches"] - baseline["hd_sd_switches"]
    if kind == "instructions/field":
        return math.ceil(100 * current["instructions_per_field"] / baseline["instructions_per_field"]) - 100
    return None


def run(args):
    started = time.monotonic()
    root = args.panel.resolve().parent
    scenes, stamp = read_panel(args.panel)
    canonical = args.panel.resolve() == CANONICAL.resolve()
    packs = sum("pack" in s for s in scenes.values())
    signing = args.receipt or (canonical and args.write_baseline)
    if signing and (not canonical or len(scenes) != 6 or packs != 1 or os.getenv("FN64_FLAGSHIP_PANEL")):
        raise ValueError("production requires the canonical six scenes and one pack")
    if args.allow_regression and not args.receipt:
        raise ValueError("waivers require a signed run")
    policy = policy_for_checkout() if canonical else None
    if args.allow_regression:
        policy.check_request(args.allow_regression)
    baseline = root / "baseline.json"
    if args.write_baseline:
        if baseline.exists() or args.receipt:
            raise ValueError("bootstrap writes a new baseline only")
        base = None
    else:
        baseline_bytes = baseline.read_bytes()
        baseline_sha = hashlib.sha256(baseline_bytes).hexdigest()
        if policy and not policy.matches(policy.read(), stamp, baseline_sha):
            raise Invalid("canonical panel or baseline changed")
        base = json.loads(baseline_bytes, object_pairs_hook=unique_keys)
        keys = set(scenes) | {k + "+pack" for k, s in scenes.items() if "pack" in s}
        if (not isinstance(base, dict) or base.get("panel_sha256") != stamp
                or not isinstance(base.get("reports"), dict) or set(base["reports"]) != keys):
            raise ValueError("baseline and panel differ")
        for key, report in base["reports"].items():
            sha = key.split("+")[0]
            validate(report, base["engine_sha"], sha, scenes[sha], key != sha)
            if (not report["native_instructions"] or None in report["hd_picture_hashes"]
                    or (key != sha and not report["pack_overrides"])):
                raise Invalid("bad baseline")
    if sys.platform != "darwin":
        raise ValueError("requires macOS Metal and process instruction counters")
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    if not hex_id(head, 40) or subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT):
        raise Invalid("expected clean stamped checkout")
    out = Path(tempfile.mkdtemp(prefix="run-", dir=root))
    failures = []
    limits = {}
    reports = {}
    with tempfile.TemporaryDirectory(dir=out) as temp:
        scratch = Path(temp)
        binary = build(scratch)
        identity = build_identity(binary, scratch / "host.jsonl") if policy else None
        cores = os.cpu_count() or 1
        workers = min(cores, len(scenes))
        per_scene = max(1, cores // workers)
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            jobs = [pool.submit(play, i, sha, s, binary, scratch, out, head, per_scene, identity, policy)
                    for i, (sha, s) in enumerate(scenes.items(), 1)]
            for i, job in enumerate(jobs, 1):
                result, errors = job.result()
                reports.update(result)
                failures.extend(f"scene {i} {e}" for e in errors)
                for key, report in result.items():
                    label = f"scene {i}" + (" + pack" if key.endswith("+pack") else "")
                    previous = base["reports"][key] if base else report
                    if None in report["hd_picture_hashes"]:
                        failures.append(f"{label} missing HD picture")
                    if key.endswith("+pack") and report["hd_picture_hashes"] == result[key.split("+")[0]]["hd_picture_hashes"]:
                        failures.append(f"{label} no visible pack change")
                    for kind in regressions(report, previous):
                        failure = f"{label} {kind}"
                        failures.append(failure)
                        delta = severity(kind, report, previous)
                        if delta is not None:
                            limits[failure] = delta
    grants = []
    if failures and args.receipt and set(failures) == set(limits):
        grants = policy.authorize(head, limits, args.allow_regression)
    card = dict(engine_sha=head, panel_sha256=stamp, reports=reports, seconds=round(time.monotonic()-started, 3),
                failures=failures, waivers=grants, limits=limits)
    path = out / "card.json"
    path.write_text(json.dumps(card, indent=2))
    print(f"flagship: {len(scenes)} scenes in {card['seconds']}s ({out.name})")
    if failures:
        print(*failures, sep="\n", file=sys.stderr)
        if not grants:
            return 1
    if args.write_baseline:
        with baseline.open("xb") as f:
            f.write(path.read_bytes())
        if policy:
            policy.pin(stamp, digest(path))
    elif args.receipt:
        receipt = dict(engine_sha=head, panel_sha256=stamp, card_sha256=digest(path), baseline_sha256=baseline_sha,
                       run_id=os.environ["FN64_GATE_RUN_ID"], failures=failures, exit=0, scenes=len(scenes),
                       packs=packs, waivers=grants, limits=limits)
        args.receipt.write_text(json.dumps(policy.sign(receipt)))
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
