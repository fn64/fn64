#!/usr/bin/env python3
"""Portable test lanes: the one place that says what CI builds and tests.

Data lives in .github/ci/feature-lanes.json; .github/workflows/portable-tests.yml
only fans it out over runners.

    ci-feature-lanes.py matrix [--kind required|tracked]   JSON for a workflow matrix
    ci-feature-lanes.py run LANE --os OS [--shard I/N] [--tracked]
    ci-feature-lanes.py workspace --shard I/N              unified Linux workspace tests
    ci-feature-lanes.py local [--fast] [--plan FILE] [--skipped-out FILE]   run the lanes on this host (scripts/local-gate.sh)
    ci-feature-lanes.py lint                               coverage check
    ci-feature-lanes.py shadow-report [--ledger FILE]      what an affected gate would have skipped
    ci-feature-lanes.py --self-test

`oses` are the runners every push builds on. `paused_oses` do not run the full matrix
(Windows runs a separate storage job). The matrix never emits them, but the lint and tracked
entries still cover them so the data is intact when they are re-enabled.

A command may carry `tracked` entries: {"os": ..., "issue": N, "filter": "<nextest filterset>"}.
Tracked failures are known bugs with an issue each. They are never skipped and never
retried: the required job runs everything else, and the tracked job runs exactly the
tracked part and stays red until the bug is fixed. An entry with no `filter` tracks the
whole command on that OS. `os` may also be "local" (the host running local-gate.sh);
a tracked part is not run locally either, because it reproduces off-CI and would
block every landing -- the known-failing job is where it stays red.

Lane `local` is "fast" (feature-configuration lanes, cheap), "full", or "never".

Lane `affected_gate` says what an affected-scope gate (scripts/pipeline-affected.py plan mode
"affected") does with the lane: "run" (the default), "shadow" or "skip". A shadow lane still runs,
and each of its commands also appends one line to the shadow ledger, affected-shadow.jsonl beside
$FN64_GATE_TIMINGS, so `shadow-report` can show what skipping it would save and what it caught.
A skipped lane does not run; its name goes to --skipped-out, and local-gate.sh records it in the
receipt (land-train.py `skipped_lanes`), which main-watch's full gate then owes.
A lane with `affected_gate: skip` also leaves its crates out of the workspace test run
(scripts/pipeline-affected.py), unless the branch changed them.
A command may carry `affected_gate: skip` too: a feature combination that only full-scope gates
run. It is recorded as LANE:feature-combos.
A full-scope gate (--full, a full trigger, or a dead main-watch) runs every lane as before.
"""
from __future__ import annotations

import argparse
import collections
import importlib.util
import json
import re
import resource
import subprocess
import sys
import time
import os
import shutil
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DATA = ROOT / ".github" / "ci" / "feature-lanes.json"
TEST_VERB = ("nextest", "run")
# A hung test must fail loudly with its log intact, not be cancelled by the job timeout.
COMMAND_TIMEOUT_S = 25 * 60
SUMMARY_RE = re.compile(r"^\s*Summary \[.*\]\s+(.*)$")
AFFECTED_GATE = ("run", "shadow", "skip")
SHADOW_LEDGER = "affected-shadow.jsonl"
LANE_NAME = re.compile(r"[a-z0-9][a-z0-9-]*")
COMMAND_GATE = ("run", "skip")
FEATURE_FLAGS = ("--features", "-F", "--no-default-features", "--all-features")
KEPT_FEATURE = "dynamic-mapped-runtime"


def load(path: Path = DATA) -> dict:
    return json.loads(path.read_text())


def entry_tests(entry: dict) -> list[str] | None:
    """Exact test names a tracked entry covers, or None for a whole-command entry."""
    if "tests_file" in entry:
        return [n for n in (ROOT / entry["tests_file"]).read_text().split() if n]
    return entry.get("tests")


def entry_filter(entry: dict) -> str | None:
    names = entry_tests(entry)
    return " | ".join(f"test(={n})" for n in names) if names else None


def tracked_for(command: dict, os_name: str) -> list[dict]:
    return [
        t for t in command.get("tracked", [])
        if os_name in (t["os"] if isinstance(t["os"], list) else [t["os"]])
    ]


def lane_shards(lane: dict) -> int:
    return int(lane.get("shards", 1))


def effective_shards(lane: dict, os_name: str, tracked: bool) -> int:
    """Tracked cells shard only when they re-run a big part of the lane (whole
    commands or a tests_file); a handful of filtered tests must match in one
    process so a stale filter is an error, not an empty partition."""
    if not tracked:
        return lane_shards(lane)
    heavy = any(
        entry_tests(t) is None or "tests_file" in t
        for c in lane["commands"]
        for t in tracked_for(c, os_name)
    )
    return lane_shards(lane) if heavy else 1


def all_oses(data: dict) -> list[str]:
    return data["oses"] + data.get("paused_oses", [])


def matrix(data: dict, kind: str) -> list[dict]:
    """One cell per (os, lane, shard) that has something to run in this mode."""
    cells = []
    for os_name in data["oses"]:
        for lane in data["lanes"]:
            count = effective_shards(lane, os_name, kind == "tracked")
            for shard in range(1, count + 1):
                label = f"{shard}/{count}"
                if any(
                    plan_command(c, os_name, kind == "tracked", label) for c in lane["commands"]
                ):
                    cells.append({"os": os_name, "lane": lane["name"], "shard": label})
    return cells


def plan_command(command: dict, os_name: str, tracked: bool, shard: str) -> list[list[str]]:
    """Cargo argument vectors this (command, os, mode) should execute."""
    entries = tracked_for(command, os_name)
    args = list(command["args"])
    runs: list[list[str]] = []
    index, count = shard.split("/")
    if "only_shard" in command and int(count) > 1 and int(index) != command["only_shard"]:
        return []
    whole = [t for t in entries if entry_tests(t) is None]
    filters = [f for f in (entry_filter(t) for t in entries) if f]
    if tracked:
        if whole:
            runs.append(args)
        elif filters:
            runs.append(args + ["-E", " | ".join(f"({f})" for f in filters)])
    else:
        if whole:
            return []
        if filters:
            args = args + ["-E", "not (" + " | ".join(f"({f})" for f in filters) + ")"]
        runs.append(args)
    if args[0] == "hack" and command.get("sharded") and int(count) > 1:
        runs = [r + ["--partition", f"{index}/{count}"] for r in runs]
    if tuple(args[:2]) == TEST_VERB:
        # Whole commands (including small filtered suites) must never be partitioned again.
        if "only_shard" in command:
            count = "1"
        if int(count) > 1 and "dedicated_tests" in command and not tracked:
            selected = " | ".join(f"test(={name})" for name in command["dedicated_tests"])
            dedicated = index == count
            expr = f"({selected})" if dedicated else f"not ({selected})"
            runs = [r[:-1] + [f"({r[-1]}) and ({expr})"] if filters else r + ["-E", expr] for r in runs]
            count = "1" if dedicated else str(int(count) - 1)
        if int(count) > 1:
            runs = [r + ["--partition", f"hash:{index}/{count}"] for r in runs]
        runs = [r[:2] + ["--profile", "ci"] + r[2:] for r in runs]
    return runs


def run_lane(data: dict, lane_name: str, os_name: str, shard: str, tracked: bool) -> int:
    lane = next(l for l in data["lanes"] if l["name"] == lane_name)
    results = []
    for command in lane["commands"]:
        for argv in plan_command(command, os_name, tracked, shard):
            cmd = ["cargo", *argv]
            print(f"::group::{' '.join(cmd)}", flush=True)
            start = time.monotonic()
            summary = ""
            proc = subprocess.Popen(
                cmd, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                text=True, errors="replace",
            )
            assert proc.stdout is not None
            watchdog = threading.Timer(
                COMMAND_TIMEOUT_S,
                lambda: (
                    print(f"::error::TIMEOUT after {COMMAND_TIMEOUT_S}s: {' '.join(cmd[:6])} ...", flush=True),
                    proc.kill(),
                ),
            )
            watchdog.start()
            try:
                for line in proc.stdout:
                    print(line, end="", flush=True)
                    m = SUMMARY_RE.match(line)
                    if m:
                        summary = m.group(1).strip()
                code = proc.wait()
            finally:
                watchdog.cancel()
            print("::endgroup::", flush=True)
            results.append((" ".join(cmd[1:]), code, time.monotonic() - start, summary))
    rows = ["| result | seconds | command | nextest summary |", "|---|---|---|---|"]
    for cmd, code, secs, summary in results:
        status = "pass" if code == 0 else f"FAIL ({code})"
        rows.append(f"| {status} | {secs:.0f} | `{cmd}` | {summary} |")
    table = "\n".join(rows)
    print(table)
    out = os.environ.get("GITHUB_STEP_SUMMARY")
    if out:
        mode = "tracked" if tracked else "required"
        with open(out, "a", encoding="utf-8") as fh:
            fh.write(f"### {lane_name} {shard} ({os_name}, {mode})\n\n{table}\n\n")
    if not results:
        print(f"lane {lane_name} {shard} has nothing to run for {os_name} in this mode")
        return 0
    return 1 if any(code != 0 for _, code, _, _ in results) else 0


def children_cpu_s() -> float:
    r = resource.getrusage(resource.RUSAGE_CHILDREN)
    return r.ru_utime + r.ru_stime


def record_timing(step: str, wall_s: float, code: int, argv: list[str], cpu_s: float | None = None) -> None:
    """One scripts/gate-timings.py record (a no-op unless local-gate.sh set FN64_GATE_TIMINGS)."""
    spec = importlib.util.spec_from_file_location("gate_timings", ROOT / "scripts" / "gate-timings.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    mod.append(step, wall_s, code, argv=argv, cpu_s=cpu_s)


def affected_policy(lane: dict, plan: dict | None, env=os.environ) -> str:
    """What this gate does with LANE (or one command of it): "run", or its shadow/skip in an
    affected-scope gate.
    A replay of a saved plan (FN64_GATE_PLAN) times a past scope and records no receipt, so it
    runs every lane rather than skip one nothing would owe."""
    if plan is None or plan.get("mode") != "affected":
        return "run"
    policy = lane.get("affected_gate", "run")
    return "run" if policy == "skip" and env.get("FN64_GATE_PLAN") else policy


def shadowed(lane: dict, plan: dict | None) -> bool:
    """True when an affected-scope gate runs LANE only to measure skipping it."""
    return affected_policy(lane, plan) == "shadow"


def shadow_ledger(env=os.environ) -> Path | None:
    """None outside a gate, and in a replay of a saved plan (FN64_GATE_PLAN), which times a past
    commit's scope on another tree and so says nothing about what skipping would have missed."""
    timings = env.get("FN64_GATE_TIMINGS")
    return Path(timings).parent / SHADOW_LEDGER if timings and not env.get("FN64_GATE_PLAN") else None


def record_shadow(ledger: Path | None, rec: dict) -> None:
    """Best effort, like a timing record: one O_APPEND write per line, so concurrent gates
    sharing the ledger never interleave inside a line."""
    if ledger is None:
        return
    line = (json.dumps(rec, sort_keys=True) + "\n").encode()
    try:
        fd = os.open(ledger, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
        try:
            os.write(fd, line)
        finally:
            os.close(fd)
    except OSError as e:
        print(f"ci-feature-lanes: shadow record not written to {ledger}: {e}", file=sys.stderr, flush=True)


def shadow_summary(lines: list[str]) -> dict:
    """Per gate run: the seconds the shadow lanes took and any command that failed."""
    runs: dict[str, dict] = {}
    for line in lines:
        try:
            rec = json.loads(line)
            run = runs.setdefault(str(rec["run"]), {"wall_s": 0.0, "failed": [], "head": rec.get("head", "")})
            run["wall_s"] += float(rec["wall_s"])
            if int(rec["exit"]) != 0:
                run["failed"].append(" ".join(rec["argv"]))
        except (ValueError, KeyError, TypeError):
            continue
    walls = sorted(r["wall_s"] for r in runs.values())
    pick = lambda q: walls[min(len(walls) - 1, int(q * len(walls)))] if walls else 0.0
    return {
        "gates": len(runs), "total_s": round(sum(walls), 1), "p50_s": round(pick(0.5), 1), "p90_s": round(pick(0.9), 1),
        "caught": [{"run": k, "head": v["head"], "failed": v["failed"]} for k, v in runs.items() if v["failed"]],
    }


def load_affected():
    spec = importlib.util.spec_from_file_location("pipeline_affected", ROOT / "scripts" / "pipeline-affected.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


ALLOWED_NEXTEST_PROFILES = frozenset({"default", "ci"})

NextestSignature = collections.namedtuple(
    "NextestSignature",
    ["roots", "tree_flags", "build_flags", "target", "cargo_profile", "nextest_profile"],
)


def parse_nextest_signature(argv: list[str]) -> NextestSignature | None:
    """Parse an unfiltered `cargo nextest run` invocation for exact equivalence checks.

    Returns None (fail closed) on any filter expression, test/target selector,
    partitioning flag, unknown nextest profile, or unrecognized option so only a
    provably unfiltered run can discharge another package's tests.
    """
    if argv[:2] != ["nextest", "run"]:
        return None
    roots: set[str] = set()
    tree_flags: list[str] = []
    build_flags: list[str] = []
    target: str | None = None
    cargo_profile = "dev"
    nextest_profile = "default"
    rest = list(argv[2:])
    i = 0
    while i < len(rest):
        tok = rest[i]
        if tok in ("--profile", "-P"):
            if i + 1 >= len(rest):
                return None
            nextest_profile = rest[i + 1]
            if nextest_profile not in ALLOWED_NEXTEST_PROFILES:
                return None
            i += 2
        elif tok.startswith("--profile="):
            nextest_profile = tok.split("=", 1)[1]
            if nextest_profile not in ALLOWED_NEXTEST_PROFILES:
                return None
            i += 1
        elif tok in ("-p", "--package"):
            if i + 1 >= len(rest):
                return None
            pkg = rest[i + 1]
            roots.add(pkg)
            tree_flags.extend(["-p", pkg])
            i += 2
        elif tok.startswith("--package="):
            pkg = tok.split("=", 1)[1]
            if not pkg:
                return None
            roots.add(pkg)
            tree_flags.extend(["-p", pkg])
            i += 1
        elif tok in ("--features", "-F"):
            if i + 1 >= len(rest):
                return None
            tree_flags.extend(["--features", rest[i + 1]])
            i += 2
        elif tok.startswith("--features="):
            tree_flags.extend(["--features", tok.split("=", 1)[1]])
            i += 1
        elif tok in ("--no-default-features", "--all-features"):
            tree_flags.append(tok)
            build_flags.append(tok)
            i += 1
        elif tok == "--target":
            if i + 1 >= len(rest):
                return None
            target = rest[i + 1]
            tree_flags.extend(["--target", target])
            build_flags.extend(["--target", target])
            i += 2
        elif tok.startswith("--target="):
            target = tok.split("=", 1)[1]
            if not target:
                return None
            tree_flags.extend(["--target", target])
            build_flags.extend(["--target", target])
            i += 1
        elif tok in ("--release", "-r"):
            cargo_profile = "release"
            build_flags.append("--release")
            i += 1
        elif tok == "--cargo-profile":
            if i + 1 >= len(rest):
                return None
            cargo_profile = rest[i + 1]
            build_flags.extend(["--cargo-profile", cargo_profile])
            i += 2
        elif tok.startswith("--cargo-profile="):
            cargo_profile = tok.split("=", 1)[1]
            if not cargo_profile:
                return None
            build_flags.extend(["--cargo-profile", cargo_profile])
            i += 1
        elif tok in ("--locked", "--offline", "--frozen"):
            build_flags.append(tok)
            i += 1
        else:
            return None
    if not roots:
        return None
    return NextestSignature(
        roots=frozenset(roots),
        tree_flags=tuple(tree_flags),
        build_flags=tuple(sorted(build_flags)),
        target=target,
        cargo_profile=cargo_profile,
        nextest_profile=nextest_profile,
    )


def selection(argv: list[str]) -> tuple[set[str], list[str]]:
    """Only an unfiltered nextest run can discharge another package's tests."""
    sig = parse_nextest_signature(argv)
    if sig is None or sig.target is not None or sig.cargo_profile != "dev" or sig.build_flags:
        return set(), []
    return set(sig.roots), list(sig.tree_flags)


def feature_sets(flags: list[str]) -> dict[str, dict[str, set[str]]]:
    tree = subprocess.check_output(
        ["cargo", "tree", "--locked", "--prefix", "depth", "--format", "|{p}|{f}", *flags],
        cwd=ROOT, text=True,
    )
    return root_features(tree)


def listed_test_ids(argv: list[str], package: str) -> frozenset[tuple[str, str]]:
    """Return the exact set of unfiltered `(binary_id, test_name)` IDs nextest will run for `package`."""
    if argv[:2] != ["nextest", "run"]:
        raise ValueError(f"not a nextest run invocation: {argv!r}")
    out = subprocess.check_output(
        ["cargo", "nextest", "list", "--message-format", "json", *argv[2:]],
        cwd=ROOT, text=True,
    )
    data = json.loads(out)
    suites = data.get("rust-suites")
    if not isinstance(suites, dict):
        raise ValueError("nextest list JSON missing `rust-suites`")
    ids: set[tuple[str, str]] = set()
    for binary_id, suite in suites.items():
        if not isinstance(suite, dict) or suite.get("package-name") != package:
            continue
        cases = suite.get("testcases")
        if not isinstance(cases, dict):
            raise ValueError(f"nextest list suite {binary_id!r} missing `testcases`")
        for test_name, meta in cases.items():
            if not isinstance(meta, dict):
                continue
            if meta.get("ignored", False):
                continue
            fmatch = meta.get("filter-match")
            if isinstance(fmatch, dict) and fmatch.get("status") != "matches":
                continue
            ids.add((str(binary_id), str(test_name)))
    return frozenset(ids)


def equivalent_coverage(target_argv: list[str], completed: list[list[str]]) -> bool:
    """True iff an already-completed unfiltered nextest run proved identical coverage
    for every root package in `target_argv`: same nextest profile, target, Cargo profile,
    build flags, resolved package+dependency feature graph, AND identical non-empty test IDs."""
    target_sig = parse_nextest_signature(target_argv)
    if target_sig is None:
        return False
    target_features: dict[str, dict[str, set[str]]] | None = None
    target_ids_by_pkg: dict[str, frozenset[tuple[str, str]]] = {}

    for cand_argv in completed:
        cand_sig = parse_nextest_signature(cand_argv)
        if cand_sig is None:
            continue
        if not target_sig.roots.issubset(cand_sig.roots):
            continue
        if (
            cand_sig.nextest_profile != target_sig.nextest_profile
            or cand_sig.target != target_sig.target
            or cand_sig.cargo_profile != target_sig.cargo_profile
            or cand_sig.build_flags != target_sig.build_flags
        ):
            continue
        try:
            if target_features is None:
                target_features = feature_sets(list(target_sig.tree_flags))
            cand_features = feature_sets(list(cand_sig.tree_flags))
            if not all(
                covers(target_features.get(pkg, {}), cand_features.get(pkg, {}))
                for pkg in sorted(target_sig.roots)
            ):
                continue
            all_ids_match = True
            for pkg in sorted(target_sig.roots):
                if pkg not in target_ids_by_pkg:
                    target_ids_by_pkg[pkg] = listed_test_ids(target_argv, pkg)
                expected_ids = target_ids_by_pkg[pkg]
                if not expected_ids:
                    all_ids_match = False
                    break
                if listed_test_ids(cand_argv, pkg) != expected_ids:
                    all_ids_match = False
                    break
            if all_ids_match:
                return True
        except (OSError, ValueError, subprocess.CalledProcessError):
            continue
    return False


def root_features(tree: str) -> dict[str, dict[str, set[str]]]:
    # A (*) references a subtree printed under another root. Collect edges first,
    # retaining separate host, build and target feature sets and all dev deps.
    roots, dependencies, stack = {}, {}, []
    for line in tree.splitlines():
        if not line:
            continue
        level, package, features = line.removesuffix(" (*)").split("|")
        depth = int(level)
        if depth < 0 or depth > len(stack) or not package.strip():
            raise ValueError("invalid Cargo dependency tree")
        node = package, features
        dependencies.setdefault(node, set())
        del stack[depth:]
        if stack:
            dependencies[stack[-1]].add(node)
        else:
            roots[package.split()[0]] = node
        stack.append(node)

    def reachable(root):
        result, pending = {}, [root]
        while pending:
            package, features = pending.pop()
            seen = result.setdefault(package, set())
            if features not in seen:
                seen.add(features)
                pending.extend(dependencies[package, features])
        return result

    return {name: reachable(root) for name, root in roots.items()}


def covers(original: dict[str, set[str]], group: dict[str, set[str]]) -> bool:
    return bool(original) and all(group.get(pkg) == features for pkg, features in original.items())


def finish_shell(completed: list[list[str]], nextest_profile: str = "ci") -> int:
    target = "fn64-shell"
    if nextest_profile == "default":
        target_argv = ["nextest", "run", "-p", target]
    else:
        target_argv = ["nextest", "run", "--profile", nextest_profile, "-p", target]
    if equivalent_coverage(target_argv, completed):
        print("== standalone shell covered by successful unfiltered lane with identical features, build flags, target, profile, and test IDs")
        return 0
    cmd = ["cargo", *target_argv]
    print("== no equivalent shell lane verified, running", *cmd, flush=True)
    start, cpu = time.monotonic(), children_cpu_s()
    code = subprocess.run(cmd, cwd=ROOT).returncode
    record_timing(" ".join(cmd), time.monotonic() - start, code, cmd, children_cpu_s() - cpu)
    return code


def workspace_filter(data: dict) -> list[str]:
    """Leave unified configurations to CI whenever portable jobs test a different graph."""
    if "ubuntu-latest" not in data["oses"]:
        return []
    workspace = feature_sets(["--workspace"])
    covered = set()
    for lane in data["lanes"]:
        for command in lane["commands"]:
            if tracked_for(command, "ubuntu-latest"):
                continue
            roots, flags = selection(command["args"])
            if roots:
                portable = feature_sets(flags)
                covered.update(name for name in roots if portable.get(name) and portable[name] == workspace.get(name))
    if not covered:
        return []
    print("Equivalent portable packages:", *sorted(covered), flush=True)
    return ["-E", "not (" + " | ".join(f"package(={name})" for name in sorted(covered)) + ")"]


def _load_completed_file(path: str | None) -> list[list[str]]:
    if not path:
        return []
    p = Path(path)
    if not p.is_file():
        return []
    out: list[list[str]] = []
    for line in p.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        try:
            item = json.loads(line)
        except ValueError:
            continue
        if isinstance(item, list) and all(isinstance(x, str) for x in item):
            out.append(item)
    return out


def run_local(data: dict, fast: bool, plan_path: str | None = None, skipped_out: str | None = None,
              cover_shell: bool = False, completed_file: str | None = None) -> int:
    """Run the lanes on this host. With a scripts/pipeline-affected.py plan, only the commands
    whose crates the plan covers run; the others are listed as skipped."""
    pa = load_affected() if plan_path else None
    plan = json.loads(Path(plan_path).read_text()) if plan_path else None
    failed: list[str] = []
    skipped: list[str] = []
    completed = _load_completed_file(completed_file)
    ledger = shadow_ledger()
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True).stdout.strip()
    for lane in data["lanes"]:
        scope = lane.get("local", "full")
        if scope == "never" or (fast and scope != "fast"):
            continue
        shadow = shadowed(lane, plan)
        if affected_policy(lane, plan) == "skip":
            print(f"\n== skipped (affected_gate skip; main-watch's full gate owes it): lane {lane['name']}", flush=True)
            skipped.append(lane["name"])
            continue
        for command in lane["commands"]:
            if affected_policy(command, plan) == "skip":
                # Recorded only when this gate would otherwise have run it.
                for argv in plan_command(command, "local", False, "1/1"):
                    cmd = ["cargo", *argv]
                    if pa.rewrite_tokens(cmd, plan) is None:
                        print(f"\n== skipped (no affected crate): {' '.join(cmd)}", flush=True)
                        continue
                    print(f"\n== skipped (affected_gate skip; main-watch's full gate owes it): {' '.join(cmd)}", flush=True)
                    label = f"{lane['name']}:feature-combos"
                    if label not in skipped:
                        skipped.append(label)
                continue
            if command["args"][0] == "hack" and shutil.which("cargo-hack") is None:
                failed.append(f"{lane['name']}: cargo-hack is not installed (cargo install cargo-hack --locked): cargo {' '.join(command['args'])}")
                continue
            for argv in plan_command(command, "local", False, "1/1"):
                cmd = ["cargo", *argv]
                if pa is not None:
                    scoped = pa.rewrite_tokens(cmd, plan)
                    if scoped is None:
                        print(f"\n== skipped (no affected crate): {' '.join(cmd)}", flush=True)
                        continue
                    cmd = scoped
                if not shadow and equivalent_coverage(cmd[1:], completed):
                    print(f"\n== skipped (covered by earlier equivalent unfiltered run): {' '.join(cmd)}", flush=True)
                    continue
                print(f"\n== {' '.join(cmd)}", flush=True)
                start, cpu0 = time.monotonic(), children_cpu_s()
                code = subprocess.run(cmd, cwd=ROOT).returncode
                wall = time.monotonic() - start
                record_timing(" ".join(cmd), wall, code, cmd, children_cpu_s() - cpu0)
                if shadow:
                    record_shadow(ledger, {
                        "run": os.environ.get("FN64_GATE_RUN_ID", ""), "head": head, "lane": lane["name"],
                        "argv": cmd, "wall_s": round(wall, 1), "exit": code, "at": int(time.time()),
                    })
                if code != 0:
                    failed.append(f"{lane['name']}: {' '.join(cmd)}")
                else:
                    completed.append(cmd[1:])
    if cover_shell and finish_shell(completed):
        failed.append("standalone shell tests")
    for f in failed:
        print(f"ci-feature-lanes: FAILED {f}", file=sys.stderr)
    if skipped_out:
        Path(skipped_out).write_text(",".join(skipped))
    elif skipped:
        raise SystemExit(f"ci-feature-lanes: skipped lanes {skipped} with no --skipped-out to record them in the receipt")
    return 1 if failed else 0


def cargo_metadata() -> dict:
    out = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=ROOT, check=True, capture_output=True, text=True,
    ).stdout
    return json.loads(out)


def feature_closure(package: dict, enabled: set[str]) -> set[str]:
    """Features of `package` switched on, following same-package feature edges."""
    seen: set[str] = set()
    stack = list(enabled)
    while stack:
        f = stack.pop()
        if f in seen or f not in package["features"]:
            continue
        seen.add(f)
        stack.extend(
            dep for dep in package["features"][f] if "/" not in dep and not dep.startswith("dep:")
        )
    return seen


def parse_test_args(args: list[str]) -> tuple[set[str], set[str], bool, bool]:
    """(packages, features as 'pkg/feat' or bare 'feat', all_features, whole workspace)."""
    packages: set[str] = set()
    features: set[str] = set()
    all_features = False
    workspace = False
    i = 0
    while i < len(args):
        a = args[i]
        if a in ("-p", "--package") and i + 1 < len(args):
            packages.add(args[i + 1])
            i += 1
        elif a == "--workspace":
            workspace = True
        elif a == "--all-features":
            all_features = True
        elif a in ("--features", "-F") and i + 1 < len(args):
            features.update(f for f in re.split(r"[,\s]+", args[i + 1]) if f)
            i += 1
        i += 1
    return packages, features, all_features, workspace


def turns_on_kept(members: dict, package: str, feature: str, seen: set | None = None) -> bool:
    """True when enabling package/feature enables KEPT_FEATURE, following feature edges into
    other workspace crates."""
    seen = set() if seen is None else seen
    if feature == KEPT_FEATURE:
        return True
    if (package, feature) in seen or package not in members:
        return False
    seen.add((package, feature))
    for edge in members[package]["features"].get(feature, []):
        if edge.startswith("dep:"):
            continue
        other, _, name = edge.rpartition("/")
        if turns_on_kept(members, other.removesuffix("?") or package, name, seen):
            return True
    return False


def lint_command_gates(lane: dict, members: dict) -> list[str]:
    """An affected-scope gate may leave out a feature combination, never a crate's default
    configuration or the dynamic-mapped-runtime one."""
    problems: list[str] = []
    default_kept: set[str] = set()
    for command in lane["commands"]:
        if command.get("affected_gate", "run") == "run" and not set(command["args"]) & set(FEATURE_FLAGS):
            default_kept |= parse_test_args(command["args"])[0]
    for command in lane["commands"]:
        gate = command.get("affected_gate", "run")
        args = command["args"]
        where = f"{lane['name']}: cargo {' '.join(args)}"
        if gate not in COMMAND_GATE:
            problems.append(f"{where}: command affected_gate {gate!r} is not one of {', '.join(COMMAND_GATE)}")
        if gate != "skip":
            continue
        packages, features, all_features, _ = parse_test_args(args)
        enabled = {(p, f.split("/")[-1]) for p in packages for f in features if "/" not in f or f.split("/")[0] == p}
        if all_features:
            enabled |= {(p, f) for p in packages & set(members) for f in members[p]["features"]}
        if lane.get("local", "full") == "fast":
            problems.append(f"{where}: a fast lane's command cannot skip: the train's --fast gate would land without it")
        if tuple(args[:2]) != TEST_VERB or not set(args) & set(FEATURE_FLAGS):
            problems.append(f"{where}: only a feature combination's test command can skip")
        if any(turns_on_kept(members, p, f) for p, f in sorted(enabled)):
            problems.append(f"{where}: {KEPT_FEATURE} stays on the affected gate")
        for package in sorted(packages - default_kept):
            problems.append(f"{where}: {package} has no default configuration left on the affected gate in this lane")
    return problems


def lint(data: dict, metadata: dict) -> list[str]:
    problems: list[str] = []
    members = {p["name"]: p for p in metadata["packages"]}
    tested_pkgs: set[str] = set()
    tested_features: set[tuple[str, str]] = set()
    built_exclusions: set[str] = set()
    hack_each_feature = False

    for lane in data["lanes"]:
        if lane.get("affected_gate", "run") not in AFFECTED_GATE:
            problems.append(f"{lane['name']}: affected_gate {lane['affected_gate']!r} is not one of {', '.join(AFFECTED_GATE)}")
        if lane.get("affected_gate") == "skip" and lane.get("local", "full") == "fast":
            problems.append(f"{lane['name']}: a fast lane cannot skip: the train's --fast gate would land without it")
        if not LANE_NAME.fullmatch(str(lane.get("name", ""))):
            problems.append(f"lane name {lane.get('name')!r} is not lower-case letters, digits and dashes (receipts list it)")
    names = [lane.get("name") for lane in data["lanes"]]
    for dup in sorted({n for n in names if names.count(n) > 1}):
        problems.append(f"lane name {dup!r} is used twice")
    for lane in data["lanes"]:
        for command in lane["commands"]:
            args = command["args"]
            if "only_shard" in command and not 1 <= command["only_shard"] <= lane_shards(lane):
                problems.append(f"{lane['name']}: only_shard is outside the matrix")
            if "dedicated_tests" in command and (not command["dedicated_tests"] or lane_shards(lane) < 2
                                                or "only_shard" in command or "-E" in args):
                problems.append(f"{lane['name']}: invalid dedicated test partition")
            for t in command.get("tracked", []):
                if not isinstance(t.get("issue"), int):
                    problems.append(f"{lane['name']}: tracked entry without an issue number: {t}")
                if "filter" in t:
                    problems.append(f"{lane['name']}: tracked entry for #{t.get('issue')} uses a free-form filter; list exact `tests`")
                if "tests" in t and "tests_file" in t:
                    problems.append(f"{lane['name']}: tracked entry for #{t.get('issue')} has both tests and tests_file")
                if "tests_file" in t and not (ROOT / t["tests_file"]).is_file():
                    problems.append(f"{lane['name']}: tracked tests_file {t['tests_file']} is missing")
                elif ("tests" in t or "tests_file" in t) and not entry_tests(t):
                    problems.append(f"{lane['name']}: tracked entry for #{t.get('issue')} lists no tests (would silently track nothing)")
                for o in t["os"] if isinstance(t["os"], list) else [t["os"]]:
                    if o not in all_oses(data) + ["local"]:
                        problems.append(f"{lane['name']}: tracked entry for unknown os {o}")
            if args[0] == "hack":
                hack_each_feature = hack_each_feature or "--each-feature" in args
                if "--exclude-features" in args:
                    built_exclusions.update(args[args.index("--exclude-features") + 1].split(","))
                continue
            if tuple(args[:2]) != TEST_VERB:
                continue
            pkgs, feats, all_feats, workspace = parse_test_args(args)
            if "--manifest-path" in args:
                continue
            selected = set(members) if workspace else pkgs
            for p in pkgs - set(members):
                problems.append(f"{lane['name']}: unknown package {p}")
            tested_pkgs |= selected
            enabled: dict[str, set[str]] = {p: set() for p in selected & set(members)}
            for p in enabled:
                if all_feats:
                    enabled[p] |= set(members[p]["features"])
                elif "--no-default-features" not in args:
                    enabled[p].add("default")
            for f in feats:
                if "/" in f:
                    p, name = f.split("/", 1)
                    if p in enabled:
                        enabled[p].add(name)
                else:
                    for p in enabled:
                        enabled[p].add(f)
            for p, on in enabled.items():
                tested_features |= {(p, f) for f in feature_closure(members[p], on)}

    for lane in data["lanes"]:
        problems += lint_command_gates(lane, members)
    for lane in data["lanes"]:
        for command in lane["commands"]:
            for os_name in all_oses(data):
                for tracked in (False, True):
                    for argv in plan_command(command, os_name, tracked, "1/1"):
                        if sum(len(a) + 1 for a in ["cargo", *argv]) > 28000:
                            problems.append(f"{lane['name']}: command line exceeds 28000 chars on {os_name} (Windows limit is 32767); move tests into a smaller tracked group")
    excluded = {(e["package"], f): e for e in data["excluded"] for f in e["features"]}
    for e in data["excluded"]:
        if not e.get("reason"):
            problems.append(f"excluded entry for {e['package']} has no reason")
    for name in sorted(members):
        if name not in tested_pkgs:
            problems.append(f"crate {name} is not in any test command")
        for feat in sorted(members[name]["features"]):
            if feat == "default":
                continue
            key = (name, feat)
            if key in excluded:
                if key in tested_features:
                    problems.append(f"{name}/{feat} is excluded but also tested; drop the exclusion")
                if feat not in built_exclusions:
                    problems.append(f"{name}/{feat} is excluded from tests but cargo-hack still builds it; add it to --exclude-features")
            elif key not in tested_features:
                problems.append(f"{name}/{feat} is neither tested nor excluded with a reason")
    for (name, feat) in excluded:
        if name not in members or feat not in members[name]["features"]:
            problems.append(f"excluded {name}/{feat} does not exist")
    stale = built_exclusions - {f for _, f in excluded}
    for feat in sorted(stale):
        problems.append(f"cargo-hack excludes {feat} but it is not in `excluded`")
    if not hack_each_feature:
        problems.append("no cargo-hack --each-feature build command")
    return problems


def self_test() -> int:
    data = {
        "oses": ["a", "b"],
        "lanes": [
            {
                "name": "x",
                "shards": 2,
                "commands": [
                    {"args": ["nextest", "run", "-p", "p"]},
                    {
                        "args": ["nextest", "run", "-p", "q"],
                        "tracked": [
                            {"os": "b", "issue": 1, "tests": ["t1"]},
                        ],
                    },
                    {
                        "args": ["nextest", "run", "-p", "r"],
                        "tracked": [{"os": "b", "issue": 2}],
                    },
                ],
            }
        ],
    }
    req = [m for m in matrix(data, "required")]
    assert len(req) == 4 and req[0]["shard"] == "1/2", req
    trk = matrix(data, "tracked")
    assert trk == [
        {"os": "b", "lane": "x", "shard": "1/2"},
        {"os": "b", "lane": "x", "shard": "2/2"},
    ], trk
    cmds = data["lanes"][0]["commands"]
    assert plan_command(cmds[0], "b", False, "2/2") == [
        ["nextest", "run", "--profile", "ci", "-p", "p", "--partition", "hash:2/2"]
    ]
    assert plan_command(cmds[0], "b", True, "1/1") == []
    required_q = plan_command(cmds[1], "b", False, "1/1")
    assert required_q == [["nextest", "run", "--profile", "ci", "-p", "q", "-E", "not ((test(=t1)))"]], required_q
    tracked_q = plan_command(cmds[1], "b", True, "1/1")
    assert tracked_q == [["nextest", "run", "--profile", "ci", "-p", "q", "-E", "(test(=t1))"]], tracked_q
    assert plan_command(cmds[1], "a", False, "1/1")[0][-1] == "q"
    assert plan_command(cmds[2], "b", False, "1/1") == []
    assert plan_command(cmds[2], "b", True, "1/1") == [["nextest", "run", "--profile", "ci", "-p", "r"]]
    paused = dict(data, oses=["a"], paused_oses=["b"])
    assert [m["os"] for m in matrix(paused, "required")] == ["a", "a"], matrix(paused, "required")
    assert matrix(paused, "tracked") == []
    meta = {"packages": [{"name": "p", "features": {"default": [], "f": [], "g": []}}]}
    data2 = {
        "oses": ["a"],
        "lanes": [
            {"name": "l", "commands": [
                {"args": ["nextest", "run", "-p", "p", "--features", "f"]},
                {"args": ["hack", "check", "--each-feature", "--exclude-features", "g"]},
            ]}
        ],
        "excluded": [{"package": "p", "features": ["g"], "reason": "x"}],
    }
    assert lint(data2, meta) == [], lint(data2, meta)
    data2["excluded"] = []
    assert any("p/g" in p for p in lint(data2, meta)), lint(data2, meta)
    data2["excluded"] = [{"package": "p", "features": ["g"], "reason": "x"}]
    data2["lanes"][0]["affected_gate"] = "skip"
    assert lint(data2, meta) == [], lint(data2, meta)
    data2["lanes"][0]["local"] = "fast"
    assert any("fast lane cannot skip" in p for p in lint(data2, meta)), "a fast lane may skip"
    del data2["lanes"][0]["local"]
    for bad in ("a,b", "", "--x", "Up"):
        assert any("lane name" in p for p in lint(dict(data2, lanes=[dict(data2["lanes"][0], name=bad)]), meta)), bad
    assert any("used twice" in p for p in lint(dict(data2, lanes=data2["lanes"] * 2), meta))
    default = {"args": ["nextest", "run", "-p", "p"]}
    combo = {"args": ["nextest", "run", "-p", "p", "--features", "f"], "affected_gate": "skip"}
    assert lint_command_gates({"name": "l", "commands": [default, combo]}, {}) == []
    for commands, want in (
        ([combo], "no default configuration"),
        ([dict(default, affected_gate="skip")], "only a feature combination"),
        ([default, dict(combo, args=[*default["args"], "--features", KEPT_FEATURE])], "stays on the affected gate"),
        ([default, dict(combo, affected_gate="shadow")], "command affected_gate 'shadow'"),
    ):
        got = lint_command_gates({"name": "l", "commands": commands}, {})
        assert any(want in p for p in got), (want, got)
    assert any("fast lane" in p for p in lint_command_gates({"name": "l", "local": "fast", "commands": [default, combo]}, {}))
    forwards = {"p": {"features": {"f": ["q/g"]}}, "q": {"features": {"g": [f"r/{KEPT_FEATURE}"]}}}
    every = dict(combo, args=[*default["args"], "--all-features"])
    got = lint_command_gates({"name": "l", "commands": [default, every]}, forwards)
    assert any("stays on the affected gate" in p for p in got), ("--all-features reaching it through other crates", got)
    plan_a = {"mode": "affected", "crates": ["a"]}
    assert affected_policy({"name": "s", "affected_gate": "skip"}, plan_a, {}) == "skip"
    assert affected_policy({"name": "s", "affected_gate": "skip"}, plan_a, {"FN64_GATE_PLAN": "/p"}) == "run", "a replay skipped a lane"
    assert affected_policy({"name": "s", "affected_gate": "shadow"}, plan_a, {"FN64_GATE_PLAN": "/p"}) == "shadow"
    data2["lanes"][0]["affected_gate"] = "sometimes"
    assert any("affected_gate 'sometimes'" in p for p in lint(data2, meta)), "an unknown affected_gate passed the lint"
    lane = {"name": "h", "affected_gate": "shadow"}
    assert shadowed(lane, {"mode": "affected", "crates": ["a"]})
    assert shadowed(lane, {"mode": "affected", "crates": []})
    assert not shadowed(lane, {"mode": "full", "crates": []}), "a full-scope gate must run the lane as a normal step"
    assert not shadowed(lane, None), "no plan (CI, a manual run) is never a shadow run"
    assert not shadowed({"name": "h"}, {"mode": "affected", "crates": ["a"]}), "lanes default to run"
    assert shadow_ledger({}) is None, "outside a gate nothing is recorded"
    assert shadow_ledger({"FN64_GATE_TIMINGS": "/x/t.jsonl", "FN64_GATE_PLAN": "/x/p"}) is None, "a plan replay is not a shadow run"
    import contextlib, io, tempfile
    with tempfile.TemporaryDirectory() as td:
        ledger = shadow_ledger({"FN64_GATE_TIMINGS": f"{td}/x.timings.jsonl"})
        assert ledger == Path(td) / SHADOW_LEDGER
        record_shadow(ledger, {"run": "r1", "head": "h1", "argv": ["cargo", "hack"], "wall_s": 100.0, "exit": 0})
        record_shadow(ledger, {"run": "r1", "head": "h1", "argv": ["cargo", "hack", "b"], "wall_s": 50.0, "exit": 0})
        record_shadow(ledger, {"run": "r2", "head": "h2", "argv": ["cargo", "hack", "c"], "wall_s": 20.0, "exit": 101})
        assert ledger.stat().st_mode & 0o777 == 0o600
        got = shadow_summary(ledger.read_text().splitlines() + ["not json", "{}"])
        assert got == {"gates": 2, "total_s": 170.0, "p50_s": 150.0, "p90_s": 150.0,
                       "caught": [{"run": "r2", "head": "h2", "failed": ["cargo hack c"]}]}, got
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            record_shadow(Path(td) / "missing" / SHADOW_LEDGER, {"run": "r"})
        assert "shadow record not written" in err.getvalue(), "a lost shadow record must say so"
    assert shadow_summary([]) == {"gates": 0, "total_s": 0.0, "p50_s": 0.0, "p90_s": 0.0, "caught": []}
    with tempfile.TemporaryDirectory() as td:
        fake = Path(td) / "bin"
        fake.mkdir()
        for name in ("cargo", "cargo-hack"):
            (fake / name).write_text(f'#!/bin/sh\necho "$*" >> {td}/calls\ncase "$*" in *broken*) exit 3;; esac\n')
            (fake / name).chmod(0o755)
        lanes = {"lanes": [
            {"name": "matrix", "affected_gate": "shadow", "commands": [
                {"args": ["hack", "check", "-p", "fn64-abi"]},
                {"args": ["hack", "check", "-p", "fn64-abi", "--features", "broken"]},
                {"args": ["hack", "check", "-p", "fn64-diag"]},
            ]},
            {"name": "tests", "commands": [{"args": ["nextest", "run", "-p", "fn64-abi"]}]},
        ]}
        ledger = Path(td) / SHADOW_LEDGER
        env = {"PATH": f"{fake}:{os.environ['PATH']}", "FN64_GATE_TIMINGS": f"{td}/g.timings.jsonl", "FN64_GATE_RUN_ID": "run1"}
        from unittest import mock
        replay = os.environ.pop("FN64_GATE_PLAN", None)
        for mode, crates in (("affected", ["fn64-abi"]), ("full", [])):
            plan = Path(td) / f"{mode}.json"
            plan.write_text(json.dumps({"mode": mode, "crates": crates}))
            with mock.patch.dict(os.environ, env), contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                assert run_local(lanes, False, str(plan)) == 1, f"a failing shadow command must still fail the {mode} gate"
        recs = [json.loads(line) for line in ledger.read_text().splitlines()]
        assert [(r["lane"], r["argv"][-1], r["exit"], r["run"]) for r in recs] == [
            ("matrix", "fn64-abi", 0, "run1"), ("matrix", "broken", 3, "run1"),
        ], ("only the affected gate's shadow-lane commands that ran are recorded", recs)
        lanes["lanes"][0]["affected_gate"] = "skip"
        out = Path(td) / "skipped"
        calls = Path(td) / "calls"
        for mode, crates, want in (("affected", ["fn64-abi"], "matrix"), ("full", [], "")):
            plan = Path(td) / f"{mode}.json"
            plan.write_text(json.dumps({"mode": mode, "crates": crates}))
            calls.write_text("")
            with mock.patch.dict(os.environ, env), contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                code = run_local(lanes, False, str(plan), str(out))
            ran_matrix = any(line.startswith("hack") for line in calls.read_text().splitlines())
            assert ran_matrix == (mode == "full"), (mode, calls.read_text())
            assert out.read_text() == want, (mode, out.read_text())
            assert code == (0 if mode == "affected" else 1), f"{mode}: a skipped lane ran, or a full gate skipped it"
        with mock.patch.dict(os.environ, env), contextlib.redirect_stdout(io.StringIO()):
            try:
                run_local(lanes, False, str(Path(td) / "affected.json"))
                raise AssertionError("a lane was skipped with nowhere to record it")
            except SystemExit as e:
                assert "no --skipped-out" in str(e)
        assert len(ledger.read_text().splitlines()) == 2, "a skipped lane wrote shadow records"
        combos = {"lanes": [{"name": "abi", "commands": [
            {"args": ["nextest", "run", "-p", "fn64-abi"]},
            {"args": ["nextest", "run", "-p", "fn64-abi", "--features", "recomp-rs"], "affected_gate": "skip"},
        ]}]}
        for mode, crates, ran, want in (("affected", ["fn64-abi"], False, "abi:feature-combos"),
                                        ("affected", ["fn64-diag"], False, ""), ("full", [], True, "")):
            plan = Path(td) / f"{mode}.json"
            plan.write_text(json.dumps({"mode": mode, "crates": crates}))
            calls.write_text("")
            with mock.patch.dict(os.environ, env), contextlib.redirect_stdout(io.StringIO()):
                assert run_local(combos, False, str(plan), str(out)) == 0
            assert ("recomp-rs" in calls.read_text()) == ran, (mode, crates, calls.read_text())
            assert out.read_text() == want, (mode, crates, out.read_text())
        if replay is not None:
            os.environ["FN64_GATE_PLAN"] = replay
    pinned = {"args": ["nextest", "run", "-p", "x", "-E", "test(one)"], "only_shard": 2}
    assert not plan_command(pinned, "a", False, "1/2")
    assert plan_command(pinned, "a", False, "2/2") == plan_command(pinned, "local", False, "1/1")
    heavy = {"args": ["nextest", "run", "-p", "x"], "dedicated_tests": ["slow"]}
    assert plan_command(heavy, "a", False, "1/3")[0][-4:] == ["-E", "not (test(=slow))", "--partition", "hash:1/2"]
    assert plan_command(heavy, "a", False, "3/3")[0][-2:] == ["-E", "(test(=slow))"]
    assert not selection(pinned["args"])[0]
    assert not selection(["nextest", "run", "-p", "x", "--test", "one"])[0]
    assert selection(["nextest", "run", "--profile", "ci", "-p", "x", "-p", "y"])[0] == {"x", "y"}
    assert covers({"x": {"default"}}, {"x": {"default"}, "y": set()})
    assert not covers({"x": {"default"}}, {"x": {"default", "extra"}})
    assert not covers({}, {})
    print("self-test ok")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--self-test", action="store_true")
    sub = parser.add_subparsers(dest="cmd")
    m = sub.add_parser("matrix")
    m.add_argument("--kind", choices=["required", "tracked"], required=True)
    r = sub.add_parser("run")
    r.add_argument("lane")
    r.add_argument("--os", required=True)
    r.add_argument("--shard", default="1/1")
    r.add_argument("--tracked", action="store_true")
    loc = sub.add_parser("local")
    loc.add_argument("--fast", action="store_true")
    loc.add_argument("--cover-shell", action="store_true")
    loc.add_argument("--completed-file", help="JSONL file of already-completed unfiltered nextest argv lists from earlier gate steps")
    ws = sub.add_parser("workspace")
    ws.add_argument("--shard", required=True)
    loc.add_argument("--plan", help="scripts/pipeline-affected.py plan file: run only the commands it covers")
    loc.add_argument("--skipped-out", help="write the comma-separated lanes this run skipped here")
    sub.add_parser("lint")
    sr = sub.add_parser("shadow-report")
    sr.add_argument("--ledger", help=f"default: {SHADOW_LEDGER} in <git-common-dir>/fn64-gate-runs")
    ns = parser.parse_args()
    if ns.self_test:
        return self_test()
    data = load()
    if ns.cmd == "matrix":
        print(json.dumps(matrix(data, ns.kind)))
        return 0
    if ns.cmd == "run":
        return run_lane(data, ns.lane, ns.os, ns.shard, ns.tracked)
    if ns.cmd == "workspace":
        return subprocess.run(["cargo", "nextest", "run", "--workspace", "--partition", f"hash:{ns.shard}",
                               *workspace_filter(data)], cwd=ROOT).returncode
    if ns.cmd == "local":
        return run_local(data, ns.fast, ns.plan, ns.skipped_out, ns.cover_shell, ns.completed_file)
    if ns.cmd == "shadow-report":
        ledger = Path(ns.ledger) if ns.ledger else Path(subprocess.run(
            ["git", "rev-parse", "--path-format=absolute", "--git-common-dir"], cwd=ROOT, check=True,
            capture_output=True, text=True).stdout.strip()) / "fn64-gate-runs" / SHADOW_LEDGER
        lines = ledger.read_text().splitlines() if ledger.is_file() else []
        print(json.dumps(shadow_summary(lines), indent=1))
        return 0
    if ns.cmd == "lint":
        problems = lint(data, cargo_metadata())
        for p in problems:
            print(f"ci-feature-lanes: {p}", file=sys.stderr)
        if not problems:
            print("ci-feature-lanes: every crate and feature is tested or excluded with a reason")
        return 1 if problems else 0
    parser.print_help()
    return 2


if __name__ == "__main__":
    sys.exit(main())
