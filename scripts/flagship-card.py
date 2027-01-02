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
VALID_ENGINE_MODES = ("native", "dynamic")
NATIVE_EXECUTION_LANES = ("native-resident", "native-overlays", "linked-rs", "linked-c")
# Standalone `fn64-k10-probe` does not dispatch `--flagship` yet (tools/k10-probe/src/lib.rs:365
# and tools/k10-probe/src/flagship.rs:62). Fail fast before building until that Rust seam lands.
DYNAMIC_PROBE_FLAGSHIP_SUPPORTED = False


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


def validate(r, head, sha, scene, packed, engine_mode="native"):
    if engine_mode not in VALID_ENGINE_MODES:
        raise ValueError(f"unsupported engine_mode: {engine_mode!r}")
    if (not isinstance(r, dict) or not hex_id(head, 40) or r.get("engine_sha") != head
            or r.get("dirty") != "false" or r.get("rom_sha256") != sha
            or r.get("pins") != scene["pins"] or r.get("script_sha256") != scene["script_sha256"]):
        raise Invalid("missing or mismatched engine, input or window stamp")
    if engine_mode == "dynamic":
        if r.get("engine_mode") != "dynamic":
            raise Invalid("missing or mismatched engine_mode for dynamic report")
        if r.get("execution_lane") != "dynamic":
            raise Invalid("missing or mismatched execution_lane for dynamic report")
    else:
        if "engine_mode" in r and r["engine_mode"] != "native":
            raise Invalid("mismatched engine_mode")
        if "execution_lane" in r and r["execution_lane"] not in NATIVE_EXECUTION_LANES:
            raise Invalid("mismatched execution_lane")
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
    if engine_mode == "dynamic" and (
        r["native_instructions"] != 0
        or r["play_native_instructions"] != 0
        or r["non_idle_native_share"] != 0
        or r["play_native_share"] != 0
    ):
        raise Invalid("unexpected native execution in dynamic mode")
    if not packed and r["pack_overrides"]:
        raise Invalid("unexpected texture pack")


def regressions(now, base, engine_mode="native"):
    if engine_mode not in VALID_ENGINE_MODES:
        raise ValueError(f"unsupported engine_mode: {engine_mode!r}")
    failures = []
    if engine_mode == "native":
        if not now["native_instructions"] or (base["play_native_instructions"] and not now["play_native_instructions"]):
            failures.append("zero native instructions")
    elif now["native_instructions"] or now["play_native_instructions"]:
        failures.append("unexpected native instructions")
    if now["pictures"] != base["pictures"]:
        failures.append("picture mismatch")
    if now["hd_picture_hashes"] != base["hd_picture_hashes"]:
        failures.append("HD picture mismatch")
    if engine_mode == "native" and any(now[k] + 0.01 < base[k] for k in ("non_idle_native_share", "play_native_share")):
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


def build(scratch, engine_mode="native"):
    if engine_mode not in VALID_ENGINE_MODES:
        raise ValueError(f"unsupported engine_mode: {engine_mode!r}")
    steps = (("host", ["--k10"]),) if engine_mode == "dynamic" else (("discover", []), ("host", ["--k10"]))
    for name, flags in steps:
        with (scratch / f"{name}.jsonl").open("wb") as out, (scratch.parent / "build.log").open("ab") as log:
            subprocess.run([ROOT / "scripts/build-aot-gate.sh", *flags], cwd=ROOT, stdout=out, stderr=log, check=True)
    if engine_mode == "dynamic":
        messages = map(json.loads, (scratch / "host.jsonl").read_bytes().splitlines())
        binary, = [m["executable"] for m in messages if m.get("reason") == "compiler-artifact"
                   and m["target"]["name"] == "fn64-k10-probe" and m.get("executable")]
        return binary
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
                      "LD_LIBRARY_PATH", "LDFLAGS", "CC", "LD", "FN64_SHARD_BACKEND")}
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


def measure(index, sha, scene, driver, out, head, env, started, packed, engine_mode="native"):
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
    validate(report, head, sha, scene, packed, engine_mode=engine_mode)
    failures = ["no pack overrides loaded"] if packed and not report["pack_overrides"] else []
    report["seconds"] = round(time.monotonic() - started, 3)
    print(f"scene {index}{' + pack' if packed else ''} {report['seconds']}s", flush=True)
    return report, failures


def play(index, sha, scene, binary, scratch, out, head, jobs, identity, policy, engine_mode="native"):
    started = time.monotonic()
    cache = out.parent / "cache"
    cache.mkdir(mode=0o700, exist_ok=True)
    env = dict(os.environ, TMPDIR=str(cache), FN64_ABSENT_N64DD="1", FN64_RECOMPILE_JOBS=str(jobs))
    env.pop("FN64_BOOT_CAPTURE_RECEIPT", None)
    if engine_mode == "dynamic":
        driver = binary
    else:
        driver = scratch / f"driver-{index}"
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
        pack = pool.submit(measure, *args, True, engine_mode) if "pack" in scene else None
        stock, failures = measure(*args, False, engine_mode)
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


SIM_PICTURE_CHANGE = re.compile(r"^(scene [1-6](?: \+ pack)?) picture mismatch$")
HD_PICTURE_CHANGE = re.compile(r"^(scene [1-6](?: \+ pack)?) HD picture mismatch$")


def commit_on_origin_main(head):
    return (
        hex_id(head, 40)
        and subprocess.run(
            ["git", "merge-base", "--is-ancestor", head, "refs/remotes/origin/main"],
            cwd=ROOT,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).returncode == 0
    )


def append_baseline_audit(root, entry):
    audit = root / "baseline-updates.jsonl"
    fd = os.open(audit, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    with os.fdopen(fd, "a") as fh:
        fh.write(json.dumps(entry, sort_keys=True) + "\n")
        fh.flush()
        os.fsync(fh.fileno())


def archive_baseline(root, baseline):
    archive_dir = root / "baseline-archive"
    archive_dir.mkdir(mode=0o700, exist_ok=True)
    os.chmod(archive_dir, 0o700)
    raw = baseline.read_bytes()
    prev_sha = hashlib.sha256(raw).hexdigest()
    prev_engine = None
    try:
        parsed = json.loads(raw)
        if isinstance(parsed, dict) and hex_id(parsed.get("engine_sha"), 40):
            prev_engine = parsed["engine_sha"]
    except ValueError:
        pass
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    name = f"baseline-{stamp}-{prev_engine[:12] if prev_engine else 'unknown'}-{prev_sha[:12]}.json"
    dest = archive_dir / name
    seq = 1
    while dest.exists():
        dest = archive_dir / f"{name[:-5]}-{seq}.json"
        seq += 1
    fd = os.open(dest, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as fh:
        fh.write(raw)
        fh.flush()
        os.fsync(fh.fileno())
    return dest.name, prev_sha, prev_engine


def run(args):
    started = time.monotonic()
    engine_mode = getattr(args, "engine_mode", "native")
    if engine_mode not in VALID_ENGINE_MODES:
        raise ValueError(f"unsupported engine_mode: {engine_mode!r}")
    if engine_mode == "dynamic" and not DYNAMIC_PROBE_FLAGSHIP_SUPPORTED:
        raise ValueError(
            "dynamic flagship mode is not yet wired in tools/k10-probe "
            "(requires --flagship dispatch in tools/k10-probe/src/lib.rs::run and Option<GeneratedProbe> "
            "support in tools/k10-probe/src/flagship.rs::run)"
        )
    root = args.panel.resolve().parent
    scenes, stamp = read_panel(args.panel)
    canonical = args.panel.resolve() == CANONICAL.resolve()
    packs = sum("pack" in s for s in scenes.values())
    signing = args.receipt or (canonical and args.write_baseline)
    if signing and (not canonical or len(scenes) != 6 or packs != 1 or os.getenv("FN64_FLAGSHIP_PANEL")):
        raise ValueError("production requires the canonical six scenes and one pack")
    run_id = None
    if args.receipt:
        run_id = os.environ.get("FN64_GATE_RUN_ID", "")
        if not run_id:
            raise ValueError("signed runs require non-empty FN64_GATE_RUN_ID")
    if args.allow_regression and not args.receipt:
        raise ValueError("waivers require a signed run")
    if args.allow_hd_picture_change and not args.receipt:
        raise ValueError("HD picture change grants require a signed run")
    if args.allow_simulation_picture_change and not args.receipt:
        raise ValueError("simulation picture change grants require a signed run")
    if args.advance is not None and not args.write_baseline:
        raise ValueError("--advance requires --write-baseline")
    if args.bootstrap and not args.write_baseline:
        raise ValueError("--bootstrap requires --write-baseline")
    if args.advance is not None and args.bootstrap:
        raise ValueError("cannot combine --advance and --bootstrap")
    policy = policy_for_checkout() if canonical else None
    if args.allow_regression:
        policy.check_request(args.allow_regression)
    if args.allow_hd_picture_change:
        policy.check_request(args.allow_hd_picture_change)
    if args.allow_simulation_picture_change:
        policy.check_request(args.allow_simulation_picture_change)
    baseline = root / "baseline.json"
    existing_baseline = baseline.exists()
    already_pinned = bool(policy and policy.is_pinned())
    is_repin = existing_baseline or already_pinned
    advance_reason = None
    if args.write_baseline:
        if args.receipt or args.allow_regression or args.allow_hd_picture_change or args.allow_simulation_picture_change:
            raise ValueError("baseline writes cannot carry receipts, waivers, or picture change grants")
        if args.advance is not None:
            advance_reason = args.advance.strip()
            if not advance_reason:
                raise ValueError("expected non-empty --advance reason")
            if not is_repin:
                raise ValueError("--advance requires an existing baseline or policy pin")
        if is_repin and advance_reason is None:
            raise ValueError("baseline or policy pin already exists; pass --advance REASON from a commit on origin/main")
        if is_repin and args.bootstrap:
            raise ValueError("--bootstrap is only valid when no baseline or policy pin exists")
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
        base_engine_mode = base.get("engine_mode", "native")
        if base_engine_mode not in VALID_ENGINE_MODES:
            raise Invalid("bad baseline engine_mode")
        if base_engine_mode != engine_mode:
            raise Invalid(f"baseline engine_mode {base_engine_mode!r} != {engine_mode!r}")
        for key, report in base["reports"].items():
            sha = key.split("+")[0]
            validate(report, base["engine_sha"], sha, scenes[sha], key != sha, engine_mode=engine_mode)
            bad_native = (
                (not report["native_instructions"])
                if engine_mode == "native"
                else (report["native_instructions"] != 0 or report["play_native_instructions"] != 0)
            )
            if (bad_native or None in report["hd_picture_hashes"]
                    or (key != sha and not report["pack_overrides"])):
                raise Invalid("bad baseline")
    if sys.platform != "darwin":
        raise ValueError("requires macOS Metal and process instruction counters")
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    if not hex_id(head, 40) or subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT):
        raise Invalid("expected clean stamped checkout")
    on_origin_main = False
    if args.write_baseline:
        if is_repin:
            on_origin_main = policy.commit_on_origin_main(head) if policy else commit_on_origin_main(head)
            if not on_origin_main:
                raise ValueError("advancing or re-pinning an existing baseline requires a commit reachable from origin/main")
        elif not args.bootstrap:
            on_origin_main = policy.commit_on_origin_main(head) if policy else commit_on_origin_main(head)
            if not on_origin_main:
                raise ValueError("initial baseline requires a commit reachable from origin/main (or --bootstrap when absent)")
    out = Path(tempfile.mkdtemp(prefix="run-", dir=root))
    failures = []
    limits = {}
    hd_hashes = {}
    scene_sim_hashes = {}
    reports = {}
    with tempfile.TemporaryDirectory(dir=out) as temp:
        scratch = Path(temp)
        binary = build(scratch, engine_mode=engine_mode)
        identity = build_identity(binary, scratch / "host.jsonl") if (policy and engine_mode == "native") else None
        cores = os.cpu_count() or 1
        workers = min(cores, len(scenes))
        per_scene = max(1, cores // workers)
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            jobs = [pool.submit(play, i, sha, s, binary, scratch, out, head, per_scene, identity, policy, engine_mode)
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
                    scene_pic_changed = False
                    for kind in regressions(report, previous, engine_mode=engine_mode):
                        failure = f"{label} {kind}"
                        failures.append(failure)
                        delta = severity(kind, report, previous)
                        if delta is not None:
                            limits[failure] = delta
                        elif kind == "HD picture mismatch" and None not in report["hd_picture_hashes"]:
                            hd_hashes[failure] = list(report["hd_picture_hashes"])
                            scene_pic_changed = True
                        elif kind == "picture mismatch":
                            scene_pic_changed = True
                    if scene_pic_changed and None not in report["hd_picture_hashes"]:
                        scene_sim_hashes[label] = {
                            "picture_hashes": list(report["pictures"]),
                            "hd_picture_hashes": list(report["hd_picture_hashes"]),
                        }
    grants = []
    hd_grants = []
    sim_grants = []
    used_hd_hashes = {}
    sim_hashes = {}
    sim_1x_scenes = {m.group(1) for f in failures if (m := SIM_PICTURE_CHANGE.fullmatch(f))}
    hd_by_scene = {m.group(1): f for f in failures if (m := HD_PICTURE_CHANGE.fullmatch(f))}
    hd_only_by_scene = {s: f for s, f in hd_by_scene.items() if s not in sim_1x_scenes}
    unwaivable = [
        f for f in failures
        if f not in limits and not HD_PICTURE_CHANGE.fullmatch(f) and not SIM_PICTURE_CHANGE.fullmatch(f)
    ]
    hd_target_failures = []
    sim_target_scenes = set(sim_1x_scenes)
    path = out / "card.json"
    card = None
    receipt_written = False

    def build_card(w_grants, h_grants, s_grants):
        doc = dict(engine_sha=head, engine_mode=engine_mode, panel_sha256=stamp, reports=reports,
                   seconds=round(time.monotonic()-started, 3), failures=failures, waivers=w_grants, limits=limits)
        if h_grants:
            doc["hd_picture_changes"] = h_grants
            doc["hd_picture_hashes"] = used_hd_hashes
        if s_grants:
            doc["simulation_picture_changes"] = s_grants
            doc["simulation_picture_hashes"] = sim_hashes
        return doc

    def publish_receipt(w_grants, h_grants, s_grants):
        nonlocal card, receipt_written
        card = build_card(w_grants, h_grants, s_grants)
        path.write_text(json.dumps(card, indent=2))
        receipt = dict(engine_sha=head, engine_mode=engine_mode, panel_sha256=stamp, card_sha256=digest(path),
                       baseline_sha256=baseline_sha, run_id=run_id, failures=failures, exit=0, scenes=len(scenes),
                       packs=packs, waivers=w_grants, limits=limits)
        if h_grants:
            receipt["hd_picture_changes"] = h_grants
            receipt["hd_picture_hashes"] = used_hd_hashes
        if s_grants:
            receipt["simulation_picture_changes"] = s_grants
            receipt["simulation_picture_hashes"] = sim_hashes
        args.receipt.write_text(json.dumps(policy.sign(receipt)))
        receipt_written = True

    if failures and args.receipt and not unwaivable:
        if args.allow_hd_picture_change:
            hd_target_failures = list(hd_only_by_scene.values())
        else:
            hd_target_failures, sim_target_scenes = policy.partition_hd_only_scenes(
                head,
                hd_only_by_scene,
                hd_hashes,
                scene_sim_hashes,
                sim_1x_scenes,
                sim_request=args.allow_simulation_picture_change,
            )
        used_hd_hashes = {f: hd_hashes[f] for f in hd_target_failures if f in hd_hashes}
        sim_hashes = {s: scene_sim_hashes[s] for s in sorted(sim_target_scenes) if s in scene_sim_hashes}
        if set(used_hd_hashes) == set(hd_target_failures) and set(sim_hashes) == sim_target_scenes:
            try:
                grants, hd_grants, sim_grants = policy.authorize_all(
                    head,
                    limits=limits or None,
                    regression_request=args.allow_regression,
                    hd_hashes=used_hd_hashes or None,
                    hd_request=args.allow_hd_picture_change,
                    sim_hashes=sim_hashes or None,
                    sim_request=args.allow_simulation_picture_change,
                    panel_sha256=stamp,
                    baseline_sha256=baseline_sha,
                    on_commit=publish_receipt,
                )
            except ValueError as err:
                if type(err).__name__ == "PolicyMismatch":
                    raise Invalid(str(err)) from err
                raise
    all_authorized = (
        bool(args.receipt)
        and (not unwaivable)
        and (not limits or bool(grants))
        and (not hd_target_failures or bool(hd_grants))
        and (not sim_target_scenes or bool(sim_grants))
        and (not (sim_1x_scenes or hd_by_scene) or bool(hd_grants) or bool(sim_grants))
    )
    if card is None:
        card = build_card(grants, hd_grants, sim_grants)
        path.write_text(json.dumps(card, indent=2))
    print(f"flagship: {len(scenes)} scenes in {card['seconds']}s ({out.name})")
    if failures:
        print(*failures, sep="\n", file=sys.stderr)
        if not all_authorized:
            return 1
    if args.write_baseline:
        new_bytes = path.read_bytes()
        new_baseline_sha = hashlib.sha256(new_bytes).hexdigest()
        audit_meta = {
            "archived_name": None,
            "prev_baseline_sha": None,
            "prev_engine_sha": None,
            "prev_panel_sha": None,
            "action": "advance" if is_repin else "bootstrap",
        }

        def commit_baseline(prev_state, was_pinned):
            if was_pinned:
                audit_meta["action"] = "advance"
                audit_meta["prev_panel_sha"] = prev_state.get("panel_sha256")
                audit_meta["prev_baseline_sha"] = prev_state.get("baseline_sha256")
                audit_meta["prev_engine_sha"] = prev_state.get("baseline_head")
            if baseline.exists():
                if advance_reason is None:
                    raise ValueError("baseline already exists; pass --advance REASON from a commit on origin/main")
                archived_name, file_prev_sha, file_prev_engine = archive_baseline(root, baseline)
                audit_meta["archived_name"] = archived_name
                audit_meta["prev_baseline_sha"] = audit_meta["prev_baseline_sha"] or file_prev_sha
                audit_meta["prev_engine_sha"] = file_prev_engine or audit_meta["prev_engine_sha"]
                tmp = root / f".baseline.{os.getpid()}.tmp"
                fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
                with os.fdopen(fd, "wb") as f:
                    f.write(new_bytes)
                    f.flush()
                    os.fsync(f.fileno())
                os.replace(tmp, baseline)
            else:
                fd = os.open(baseline, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
                with os.fdopen(fd, "wb") as f:
                    f.write(new_bytes)
                    f.flush()
                    os.fsync(f.fileno())

        if policy:
            policy.pin(
                stamp,
                new_baseline_sha,
                head=head,
                allow_bootstrap=bool(args.bootstrap),
                reason=advance_reason or ("bootstrap" if args.bootstrap else "initial"),
                on_commit=commit_baseline,
            )
        else:
            commit_baseline({}, existing_baseline)
        append_baseline_audit(root, {
            "schema": "fn64.flagship-baseline-audit.v1",
            "at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "action": audit_meta["action"],
            "engine_sha": head,
            "engine_mode": engine_mode,
            "on_origin_main": bool(on_origin_main),
            "bootstrap_override": bool(args.bootstrap),
            "previous_engine_sha": audit_meta["prev_engine_sha"],
            "previous_panel_sha256": audit_meta["prev_panel_sha"],
            "panel_sha256": stamp,
            "previous_baseline_sha256": audit_meta["prev_baseline_sha"],
            "baseline_sha256": new_baseline_sha,
            "archived_baseline": audit_meta["archived_name"],
            "scenes": len(scenes),
            "packs": packs,
            "run_dir": out.name,
            "reason": advance_reason,
        })
    elif args.receipt and not receipt_written:
        if policy and not policy.matches(policy.read(), stamp, baseline_sha):
            raise Invalid("canonical panel or baseline changed")
        publish_receipt(grants, hd_grants, sim_grants)
    return 0


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--panel", type=Path, default=os.getenv("FN64_FLAGSHIP_PANEL", STATE / "panel.json"))
    p.add_argument(
        "--engine-mode",
        choices=VALID_ENGINE_MODES,
        default="native",
        help=(
            "execution mode ('native' builds per-ROM C drivers via fn64-discover; "
            "'dynamic' runs standalone stamped fn64-k10-probe --flagship directly with zero per-ROM C builds "
            "once tools/k10-probe exposes --flagship on run())"
        ),
    )
    p.add_argument("--write-baseline", action="store_true")
    p.add_argument("--advance", metavar="REASON",
                   help="advance an existing baseline from a clean commit already on origin/main (archives prior baseline)")
    p.add_argument("--bootstrap", action="store_true",
                   help="allow initial baseline creation off origin/main only when no baseline or policy pin exists")
    p.add_argument("--receipt", type=Path)
    p.add_argument("--allow-regression", nargs=2, metavar=("CARD", "REASON"))
    p.add_argument("--allow-hd-picture-change", nargs=2, metavar=("CARD", "REASON"),
                   help="admit intentional 4x HD picture changes only (never waives 1x pictures, pack effect, native, or crashes)")
    p.add_argument("--allow-simulation-picture-change", nargs=2, metavar=("CARD", "REASON"),
                   help="admit intentional 1x+4x simulation picture changes with exact pinned hashes (never waives crashes, pack effect, native, refusals, or unwaived metrics)")
    args = p.parse_args(argv)
    if args.engine_mode == "dynamic" and not DYNAMIC_PROBE_FLAGSHIP_SUPPORTED:
        print(
            "flagship: setup failed (dynamic flagship mode is not yet wired in tools/k10-probe)",
            file=sys.stderr,
        )
        return 2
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
