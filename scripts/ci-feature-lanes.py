#!/usr/bin/env python3
"""Portable test lanes: the one place that says what CI builds and tests.

Data lives in .github/ci/feature-lanes.json; .github/workflows/portable-tests.yml
only fans it out over runners.

    ci-feature-lanes.py matrix [--kind required|tracked]   JSON for a workflow matrix
    ci-feature-lanes.py run LANE --os OS [--shard I/N] [--tracked]
    ci-feature-lanes.py local [--fast] [--plan FILE]        run the lanes on this host (scripts/local-gate.sh)
    ci-feature-lanes.py lint                               coverage check
    ci-feature-lanes.py --self-test

`oses` are the runners every push builds on. `paused_oses` run nowhere on GitHub
(Windows, see docs/CI.md); the matrix never emits them, but the lint and tracked
entries still cover them so the data is intact when they are re-enabled.

A command may carry `tracked` entries: {"os": ..., "issue": N, "filter": "<nextest filterset>"}.
Tracked failures are known bugs with an issue each. They are never skipped and never
retried: the required job runs everything else, and the tracked job runs exactly the
tracked part and stays red until the bug is fixed. An entry with no `filter` tracks the
whole command on that OS. `os` may also be "local" (the host running local-gate.sh);
a tracked part is not run locally either, because it reproduces off-CI and would
block every landing -- the known-failing job is where it stays red.

Lane `local` is "fast" (feature-configuration lanes, cheap), "full", or "never".
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import re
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


def record_timing(step: str, wall_s: float, code: int, argv: list[str]) -> None:
    """One scripts/gate-timings.py record (a no-op unless local-gate.sh set FN64_GATE_TIMINGS)."""
    spec = importlib.util.spec_from_file_location("gate_timings", ROOT / "scripts" / "gate-timings.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    mod.append(step, wall_s, code, argv=argv)


def load_affected():
    spec = importlib.util.spec_from_file_location("pipeline_affected", ROOT / "scripts" / "pipeline-affected.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def run_local(data: dict, fast: bool, plan_path: str | None = None) -> int:
    """Run the lanes on this host. With a scripts/pipeline-affected.py plan, only the commands
    whose crates the plan covers run; the others are listed as skipped."""
    pa = load_affected() if plan_path else None
    plan = json.loads(Path(plan_path).read_text()) if plan_path else None
    failed: list[str] = []
    for lane in data["lanes"]:
        scope = lane.get("local", "full")
        if scope == "never" or (fast and scope != "fast"):
            continue
        for command in lane["commands"]:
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
                print(f"\n== {' '.join(cmd)}", flush=True)
                start = time.monotonic()
                code = subprocess.run(cmd, cwd=ROOT).returncode
                record_timing(" ".join(cmd), time.monotonic() - start, code, cmd)
                if code != 0:
                    failed.append(f"{lane['name']}: {' '.join(cmd)}")
    for f in failed:
        print(f"ci-feature-lanes: FAILED {f}", file=sys.stderr)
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


def lint(data: dict, metadata: dict) -> list[str]:
    problems: list[str] = []
    members = {p["name"]: p for p in metadata["packages"]}
    tested_pkgs: set[str] = set()
    tested_features: set[tuple[str, str]] = set()
    built_exclusions: set[str] = set()
    hack_each_feature = False

    for lane in data["lanes"]:
        for command in lane["commands"]:
            args = command["args"]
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
    loc.add_argument("--plan", help="scripts/pipeline-affected.py plan file: run only the commands it covers")
    sub.add_parser("lint")
    ns = parser.parse_args()
    if ns.self_test:
        return self_test()
    data = load()
    if ns.cmd == "matrix":
        print(json.dumps(matrix(data, ns.kind)))
        return 0
    if ns.cmd == "run":
        return run_lane(data, ns.lane, ns.os, ns.shard, ns.tracked)
    if ns.cmd == "local":
        return run_local(data, ns.fast, ns.plan)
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
