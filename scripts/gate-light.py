#!/usr/bin/env python3
"""Run light gate steps away from cargo, and model diff-aware workspace runs.

    gate-light.py stream --log FILE --rc FILE --parent PID --stop-file FILE [--jobs N]
                                                     read one command per line from stdin
    gate-light.py verdict --rc FILE                  exit 0 only for a stream that passed
    gate-light.py plan-full [--base REF] [--exhaustive] [--reason TEXT] --out FILE
    gate-light.py describe-full --plan FILE
    gate-light.py filter-step --plan FILE --family FAM [--workspace-nextest-ran] [--workspace-build-planned] -- CMD
    gate-light.py filter-light --plan FILE           filter light commands from stdin (prints run/skip log to stderr)
    gate-light.py run-lanes --plan FILE [--workspace-nextest-ran] [--ran-standalone-file FILE] [--count-out FILE]
    gate-light.py --self-test

local-gate.sh starts the light stream in the background and keeps running cargo steps; a light
step is a Python check that uses almost no CPU, so it costs the gate nothing while a build holds
the slot. Each step goes through gate-timings.py like any other step. The stream stops at the
first failure and writes `<exit code> <command>` to the rc file, empty meaning every step passed.
A missing rc file means the stream never reached a verdict, which is not a pass.

What keeps the marker honest: the steps run with failing stand-ins for cargo, rustc, rustup,
sccache and the build-slot CLI first on PATH / in the environment. A light step that starts a
build exits 97 or has the violation recorded, and the stream fails with a message naming the
step, so a step that grows a cargo call cannot quietly oversubscribe the build slot.

The stream leads its own process group and is the one owner of what its steps start. It ends
that group itself, SIGTERM and then SIGKILL, when it finishes, when the gate shell (PARENT)
creates the stop file, or when PARENT is gone (a SIGKILLed shell runs no exit trap). It
survives its own group's SIGTERM, so it is still there to send the SIGKILL, and the gate
never signals the stream by pid. The stream exits only once its group is swept (its last
SIGKILL takes the stream along), and a missing rc file is a failed gate. A step that starts
a new session or process group of its own is outside this sweep.

For offline comparisons only (local-gate.sh --full is exhaustive), `plan-full` computes a fail-closed
diff-aware plan against `origin/main` (or `--base REF`):
- Fast hygiene/policy lints, `cargo clippy --workspace --all-targets`,
  `cargo nextest run --workspace`, `no-op rebuild check`, `cargo build --workspace --all-targets`,
  and the Windows MSVC cross-check ALWAYS run.
- Default-feature package-specific `nextest` / `build` passes are kept whenever
  any named package is affected (`affected_nb | affected_dev` for tests,
  `affected_nb` for production builds), because `--workspace` feature unification
  can activate transitive workspace or external dependency features (such as
  `cc/parallel` or `syn/full`) that a package-specific build does not. Untouched
  package-specific passes (already covered by `--workspace`) and exact duplicate
  standalone passes of the same root set in the same gate are skipped.
- Feature-gated suites (`motion-qualification`, `wasm-extensions`, `field-costs`,
  `tools/stage-d`, `hardware-suite`, per-crate optional feature matrices, `cargo hack`, and
  heavy Python script self-tests) run whenever ANY named package is in `affected_nb | affected_dev`
  (or `affected_nb` for strictly `--lib`-only checks), PLUS additive path triggers.
- Any workspace-wide trigger, unclassified file, empty diff, missing `origin/main`, or git/cargo
  error (including `git grep` exit codes other than 0 or 1) fails closed to `exhaustive=True`.
"""
from __future__ import annotations

import argparse
import collections
import contextlib
import importlib.util
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
STUBBED = ("cargo", "rustc", "rustup", "sccache", "cargo-nextest", "cargo-hack", "cargo-deny")
VIOLATION_EXIT = 97
# The gate holds the build slot, so pipeline-slot.sh in a light step would see these and skip the
# slot CLI and run the command inside the gate's slot. Without them it reaches the failing CLI.
HELD_ENV = ("FN64_BUILD_SLOT_HELD", "FN64_BUILD_SLOT")
GRACE_S = 3.0
POLL_S = 0.1
SCAN_TIMEOUT_S = 1.0  # a hung scan counts as failed; the trap's 8 s wait covers scan + grace + scan
HINT = "a `# local-gate: light` step started a build; remove its marker in .github/workflows/ci.yml"

# Workspace-wide triggers that force exhaustive mode (fail closed) on `local-gate.sh --full`.
EXHAUSTIVE_TRIGGERS = (
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "deny.toml",
    ".cargo/**",
    ".config/**",
    ".github/workflows/**",
    ".github/ci/feature-lanes.json",
    ".github/ci/affected-rules.json",
    "scripts/local-gate.sh",
    "scripts/gate-light.py",
    "scripts/land*.sh",
    "scripts/land*.py",
    "scripts/pipeline-*.py",
    "scripts/pipeline-*.sh",
    "scripts/ci-*.py",
    "scripts/gate-*.py",
    "scripts/gate-*.sh",
    "scripts/gate_*.py",
    "scripts/check-tool-workspaces.sh",
    "scripts/hardware-suite.py",
    "vendor/**",
    "examples/**",
    "docs/rt64/**",
    "docs/compat.toml",
)

# Known top-level non-crate path globs that do NOT force exhaustive by themselves.
# Anything outside workspace crate dirs and these globs fails closed to exhaustive.
CLASSIFIED_NON_CRATE = (
    "docs/**",
    "tools/**",
    "scripts/**",
    ".github/ci/clean-room-names-*.json",
    ".github/ci/per-rom-allowlist.json",
    ".github/ci/mbp-poll.json",
    ".github/ci/lane-watch.json",
    ".github/ci/guest-panics-baseline.json",
    ".github/ci/tracked/**",
    "*.md",
    ".gitignore",
)

# Additive non-crate / tool path triggers for optional suites (never narrow past real Cargo deps).
MOTION_ADDITIVE_PATHS = (
    "tools/motion-metal/**",
    "scripts/*motion*",
)

STAGE_D_CRATES = frozenset({
    "fn64-abi",
    "fn64-session",
    "fn64-runtime",
    "fn64-audio",
    "fn64-boot-harness",
    "fn64-cpu-runtime",
    "fn64-diag",
    "fn64-discover-core",
    "fn64-render",
    "fn64-render-wgpu",
})

# Heavy Python self-tests that are safe to gate by touched paths on `--full`
# (fast policy/hygiene lints like lint-docs.py, lint-per-rom.py, lint-clean-room-names.py,
# knob-registry.py, etc. are NEVER listed here and always run).
HEAVY_SCRIPT_TEST_RULES = (
    (
        "test_runtime_*.py",
        ("scripts/**", "docs/PIPELINE.md", "docs/FAST-LOOP.md", "docs/CI.md"),
        frozenset(),
    ),
    (
        "scripts/test-gate-self-test-timings.py",
        ("scripts/**",),
        frozenset(),
    ),
    (
        "scripts/main-watch.py --self-test",
        ("scripts/**",),
        frozenset(),
    ),
    (
        "scripts/test-probe-at-main.py",
        ("scripts/**", "tools/**", "docs/PIPELINE.md", "docs/FAST-LOOP.md"),
        frozenset(),
    ),
    (
        "scripts/test-sync-main.py",
        ("scripts/**",),
        frozenset(),
    ),
    (
        "scripts/test-gate-light-stop.py",
        ("scripts/**",),
        frozenset(),
    ),
    (
        "artifact-paths.py",
        ("scripts/**",),
        frozenset(),
    ),
    (
        "tools/corpus-ledger/test_ledger.py",
        ("tools/**", "scripts/**", "docs/CORPUS-LEDGER.md"),
        frozenset(),
    ),
    (
        "tools/corpus-ledger/test_nightly.py",
        ("tools/**", "scripts/**", "docs/CORPUS-LEDGER.md"),
        frozenset(),
    ),
    (
        "-s tools/corpus-reel",
        ("tools/**", "scripts/**"),
        frozenset(),
    ),
    (
        "-s tools/stage-d",
        ("tools/**", "scripts/**", "docs/STAGE-D.md"),
        frozenset({"fn64-abi", "fn64-session", "fn64-runtime"}),
    ),
)

STANDALONE_MANIFEST_GLOBS = ("tools/*/Cargo.toml", "crates/fn64-shell/play/Cargo.toml")


def glob_match(path: str, pattern: str) -> bool:
    regex = re.escape(pattern).replace(r"\*\*", "\0").replace(r"\*", "[^/]*").replace("\0", ".*")
    return re.fullmatch(regex, path) is not None


def any_path_matches(paths: list[str], patterns: tuple[str, ...]) -> str | None:
    for path in paths:
        for pat in patterns:
            if glob_match(path, pat):
                return f"{path} matches {pat}"
    return None


# ---------------------------------------------------------------------------
# Light-stream runner (parallel-capable, process-group owned, build-stubbed)
# ---------------------------------------------------------------------------

def make_shim(directory, violations):
    """Write the failing stand-ins into `directory`; return the env that puts them first.
    Stubs read $FN64_LIGHT_VIOLATIONS so concurrent steps record violations independently."""
    for name in STUBBED:
        stub = Path(directory) / name
        stub.write_text(
            "#!/bin/sh\n"
            'vfile="${FN64_LIGHT_VIOLATIONS:-' + str(violations) + '}"\n'
            'echo "gate-light: $0 $*" >> "$vfile"\n'
            f'echo "gate-light: {HINT}: ran \'{name} $*\'" >&2\n'
            f"exit {VIOLATION_EXIT}\n"
        )
        stub.chmod(0o755)
    slot = Path(directory) / "build-slot.mjs"
    slot.write_text(
        'import fs from "node:fs";\n'
        f'const vfile = process.env.FN64_LIGHT_VIOLATIONS || {str(violations)!r};\n'
        'fs.appendFileSync(vfile, "gate-light: build-slot " + process.argv.slice(2).join(" ") + "\\n");\n'
        f'console.error({HINT!r} + ": took a build slot");\nprocess.exit({VIOLATION_EXIT});\n'
    )
    return {
        "PATH": f"{directory}{os.pathsep}{os.environ.get('PATH', '')}",
        "FN64_BUILD_SLOT_CLI": str(slot),
        "FN64_LIGHT_VIOLATIONS": str(violations),
    }


def run_one(command, env, log, launch=None, on_proc=None):
    """The step's exit code, or None when LAUNCH refused to start it."""
    timings = [sys.executable, str(ROOT / "scripts" / "gate-timings.py"), "run", "--step", command, "--", "bash", "-c", command]
    with open(log, "ab") as fh:
        fh.write(f"\n== [light] {command}\n".encode())
        fh.flush()

        def start():
            return subprocess.Popen(timings, cwd=ROOT, env=env, stdin=subprocess.DEVNULL, stdout=fh, stderr=subprocess.STDOUT)

        proc = launch(start) if launch else start()
        if proc is None:
            return None
        if on_proc is not None:
            on_proc(proc, True)
        try:
            return proc.wait()
        finally:
            if on_proc is not None:
                on_proc(proc, False)


def write_verdict(rc_file, text):
    tmp = Path(f"{rc_file}.tmp")
    tmp.write_text(text)
    tmp.replace(rc_file)


class LightGroup:
    """The stream's own process group, with the stream as the one owner that ends it."""

    def __init__(self, parent, stop_file, rc_file, log, grace=GRACE_S):
        self.parent, self.stop_file, self.rc_file, self.log, self.grace = parent, Path(stop_file), rc_file, log, grace
        self.lock = threading.Lock()
        self.stopping = False
        self.done = False

    def lead(self):
        os.setpgid(0, 0)
        # The group SIGTERM is meant for the steps; this process stays to send the SIGKILL.
        # A handler, unlike SIG_IGN, is not inherited by the steps it starts.
        signal.signal(signal.SIGTERM, lambda *_: None)
        if os.getppid() != self.parent:
            self.stop("the gate shell was gone before the stream started")
        threading.Thread(target=self.watch, daemon=True).start()

    def watch(self):
        while os.getppid() == self.parent and not self.stop_file.exists():
            time.sleep(POLL_S)
        self.stop("the gate asked it to stop" if self.stop_file.exists() else "the gate shell is gone")

    def others(self):
        out = subprocess.run(["pgrep", "-g", str(os.getpid())], capture_output=True, text=True, timeout=SCAN_TIMEOUT_S)
        if out.returncode not in (0, 1):
            raise RuntimeError(f"pgrep -g {os.getpid()} failed: {out.stderr.strip()}")
        return [int(p) for p in out.stdout.split() if int(p) != os.getpid()]

    def sweep(self):
        """SIGTERM the group, wait out the grace; True if something is still left in it."""
        if not self.others():
            return False
        os.killpg(os.getpid(), signal.SIGTERM)
        deadline = time.monotonic() + self.grace
        while time.monotonic() < deadline:
            if not self.others():
                return False
            time.sleep(POLL_S)
        return True

    def launch(self, start):
        """START a step unless a stop has begun. A stop holds the lock until the group is dead,
        so no step can start between its last scan and its SIGKILL."""
        with self.lock:
            return None if self.stopping else start()

    def stop(self, why):
        with self.lock:
            if self.done:  # the verdict is out and this process is exiting
                return
            self.stopping = True
            try:
                try:
                    with open(self.log, "ab") as fh:
                        fh.write(f"\n== [light] stopping: {why}\n".encode())
                except OSError:
                    pass
                self.sweep()
                write_verdict(self.rc_file, f"stopped: {why}\n")
            finally:
                # Also when the scan or a write failed: nothing of the group outlives its owner,
                # and a missing verdict fails the gate. This process goes with it.
                os.killpg(os.getpid(), signal.SIGKILL)

    def finish(self, verdict):
        with self.lock:
            if self.stopping:
                return
            left = True
            try:
                left = self.sweep()
                write_verdict(self.rc_file, verdict)
                self.done = True
            finally:
                if left:  # or the scan failed: SIGKILL the group, this process too
                    os.killpg(os.getpid(), signal.SIGKILL)


def light_jobs():
    # Only the adaptive picker signals a confirmed idle single-holder slot.
    jobs = os.environ.get("CARGO_BUILD_JOBS", "")
    if os.environ.get("FN64_BUILD_JOBS_AUTO") == "1" and jobs.isdecimal() and int(jobs) > 6:
        return min(6, int(jobs) // 2)
    return 3


def stream(commands, log, rc_file, group=None, jobs=1):
    finish = group.finish if group else (lambda text: Path(rc_file).write_text(text))
    jobs = max(1, int(jobs))
    scheduled_count = len(commands)
    with tempfile.TemporaryDirectory(prefix="gate-light-") as tmp:
        violations = Path(tmp) / "violations"
        base_env = {k: v for k, v in os.environ.items() if k not in HELD_ENV}
        base_env.update(make_shim(tmp, violations))
        if jobs == 1 or scheduled_count <= 1:
            completed_ok = 0
            for command in commands:
                code = run_one(command, base_env, log, group.launch if group else None)
                if code is None:  # a stop has begun, and it ends this process
                    threading.Event().wait()
                ran_build = violations.exists() and violations.read_text().strip()
                if ran_build and code == 0:
                    code = VIOLATION_EXIT
                if code != 0:
                    finish(f"{code} {command}\n")
                    return code
                completed_ok += 1
            if completed_ok != scheduled_count:
                finish(f"1 incomplete light stream ({completed_ok}/{scheduled_count})\n")
                return 1
            finish("")
            return 0

        # Bounded parallel workers: each step buffers output into its own temp log and
        # flushes atomically under log_lock on completion so output lines never interleave.
        # Any worker exception is recorded under q_lock and terminates sibling workers;
        # a passing verdict is written ONLY when completed_ok == scheduled_count.
        queue = collections.deque(enumerate(commands))
        q_lock = threading.Lock()
        log_lock = threading.Lock()
        fail_event = threading.Event()
        first_fail: list[tuple[int, str]] = []
        stopped_event = threading.Event()
        active_procs: set[subprocess.Popen] = set()
        completed_ok = 0

        def record_failure(code: int, detail: str):
            with q_lock:
                if not first_fail:
                    first_fail.append((code, detail))
                fail_event.set()
                for other in list(active_procs):
                    with contextlib.suppress(OSError):
                        other.terminate()

        def track_proc(proc, started):
            with q_lock:
                if started:
                    active_procs.add(proc)
                    if fail_event.is_set():
                        with contextlib.suppress(OSError):
                            proc.terminate()
                else:
                    active_procs.discard(proc)

        def worker():
            nonlocal completed_ok
            current_cmd = "<light worker>"
            try:
                while not fail_event.is_set() and not stopped_event.is_set():
                    with q_lock:
                        if not queue or fail_event.is_set():
                            return
                        idx, command = queue.popleft()
                    current_cmd = command
                    step_log = Path(tmp) / f"step-{idx}.log"
                    step_viol = Path(tmp) / f"violations-{idx}"
                    step_env = dict(base_env, FN64_LIGHT_VIOLATIONS=str(step_viol))
                    code = run_one(command, step_env, step_log, group.launch if group else None, on_proc=track_proc)
                    if code is None:
                        stopped_event.set()
                        return
                    ran_build = step_viol.exists() and step_viol.read_text().strip()
                    if ran_build and code == 0:
                        code = VIOLATION_EXIT
                    data = step_log.read_bytes() if step_log.exists() else b""
                    with log_lock:
                        with open(log, "ab") as fh:
                            fh.write(data)
                    if code != 0:
                        record_failure(code, command)
                        return
                    with q_lock:
                        completed_ok += 1
            except BaseException as err:
                record_failure(1, f"{current_cmd} ({type(err).__name__}: {err})")
                return

        workers = [threading.Thread(target=worker, daemon=True) for _ in range(min(jobs, scheduled_count))]
        for t in workers:
            t.start()
        for t in workers:
            t.join()
        if stopped_event.is_set():
            threading.Event().wait()
        if first_fail:
            code, command = first_fail[0]
            finish(f"{code} {command}\n")
            return code
        if completed_ok != scheduled_count:
            finish(f"1 incomplete light stream ({completed_ok}/{scheduled_count} completed)\n")
            return 1
    finish("")
    return 0


def verdict(rc_file):
    rc = Path(rc_file)
    if not rc.exists():
        print("gate-light: the light steps ended without a verdict (the stream was killed)")
        return 1
    text = rc.read_text().strip()
    if text:
        print(f"gate-light: light steps did not pass: {text}")
        return 1
    return 0


# ---------------------------------------------------------------------------
# Diff-aware `--full` gate planner, deduplicator, and scoped lane executor
# ---------------------------------------------------------------------------

def compact_pkg_graph(meta: dict) -> dict[str, dict]:
    """Extract the compact workspace package/feature/dependency graph from `cargo metadata`."""
    names = {p["name"] for p in meta["packages"]}
    graph: dict[str, dict] = {}
    for p in meta["packages"]:
        deps = []
        for d in p["dependencies"]:
            deps.append({
                "name": d["name"],
                "rename": d.get("rename"),
                "kind": d.get("kind") or "normal",
                "optional": bool(d.get("optional", False)),
                "uses_default_features": bool(d.get("uses_default_features", True)),
                "features": sorted(set(d.get("features") or [])),
                "workspace": bool(d["name"] in names and d.get("path")),
            })
        graph[p["name"]] = {
            "features": {k: list(v) for k, v in p["features"].items()},
            "dependencies": deps,
        }
    return graph


def resolve_feature_graph(roots: set[str], pkg_graph: dict[str, dict], include_root_dev: bool = True) -> tuple[dict[str, set[str]], dict[str, set[str]]]:
    """Resolve enabled features on every reachable workspace crate and external dependency
    when Cargo builds `roots` with default features."""
    ws_enabled: dict[str, set[str]] = {r: {"default"} for r in roots if r in pkg_graph}
    ext_enabled: dict[str, set[str]] = {}
    reachable: set[str] = set(ws_enabled.keys())
    changed = True
    while changed:
        changed = False
        for p in list(reachable):
            fmap = pkg_graph[p]["features"]
            for f in list(ws_enabled[p]):
                for edge in fmap.get(f, []):
                    if edge.startswith("dep:"):
                        continue
                    if "/" in edge:
                        dep, df = edge.split("/", 1)
                        weak = dep.endswith("?")
                        dep = dep.rstrip("?")
                        if dep in pkg_graph:
                            if not weak or dep in reachable:
                                if dep not in reachable:
                                    reachable.add(dep)
                                    ws_enabled.setdefault(dep, set())
                                    changed = True
                                if df not in ws_enabled[dep]:
                                    ws_enabled[dep].add(df)
                                    changed = True
                        else:
                            if not weak or dep in ext_enabled:
                                s = ext_enabled.setdefault(dep, set())
                                if df not in s:
                                    s.add(df)
                                    changed = True
                    else:
                        if edge not in ws_enabled[p]:
                            ws_enabled[p].add(edge)
                            changed = True
        for p in list(reachable):
            for d in pkg_graph[p]["dependencies"]:
                if d["kind"] == "dev" and not (include_root_dev and p in roots):
                    continue
                if d["optional"]:
                    dep_key = d["rename"] or d["name"]
                    active = dep_key in ws_enabled[p] or any(
                        e == f"dep:{dep_key}" or e.startswith(f"{dep_key}/")
                        for f in ws_enabled[p]
                        for e in pkg_graph[p]["features"].get(f, [])
                    )
                    if not active:
                        continue
                dn = d["name"]
                if d["workspace"]:
                    if dn not in reachable:
                        reachable.add(dn)
                        ws_enabled.setdefault(dn, set())
                        changed = True
                    if d["uses_default_features"] and "default" not in ws_enabled[dn]:
                        ws_enabled[dn].add("default")
                        changed = True
                    for df in d["features"]:
                        if df not in ws_enabled[dn]:
                            ws_enabled[dn].add(df)
                            changed = True
                else:
                    s = ext_enabled.setdefault(dn, set())
                    if d["uses_default_features"] and "default" not in s:
                        s.add("default")
                        changed = True
                    for df in d["features"]:
                        if df not in s:
                            s.add(df)
                            changed = True
    return ws_enabled, ext_enabled


def matches_workspace_resolution(
    roots: set[str],
    pkg_graph: dict[str, dict],
    ws_resolved_ws: dict[str, list[str]],
    ws_resolved_ext: dict[str, list[str]],
    *,
    include_root_dev: bool,
) -> bool:
    """True ONLY when building `roots` resolves the exact same feature sets on every reachable
    workspace crate AND external dependency as `--workspace`."""
    if not pkg_graph or not roots or not roots.issubset(pkg_graph.keys()):
        return False
    sub_ws, sub_ext = resolve_feature_graph(roots, pkg_graph, include_root_dev=include_root_dev)
    for k, feats in sub_ws.items():
        if sorted(feats) != ws_resolved_ws.get(k):
            return False
    for k, feats in sub_ext.items():
        if sorted(feats) != ws_resolved_ext.get(k):
            return False
    return True


def workspace_graph_from_metadata(meta: dict, root: Path = ROOT) -> tuple[dict[str, str], dict[str, set[str]], dict[str, set[str]], dict[str, set[str]], dict[str, dict]]:
    """Return (crate_dirs, nb_deps, dev_deps, pkg_default_features, pkg_graph)."""
    pkgs = {p["name"]: p for p in meta["packages"]}
    crate_dirs: dict[str, str] = {}
    nb_deps: dict[str, set[str]] = {}
    dev_deps: dict[str, set[str]] = {}
    pkg_default_features: dict[str, set[str]] = {}

    for p in meta["packages"]:
        name = p["name"]
        try:
            rel_dir = str(Path(p["manifest_path"]).resolve().parent.relative_to(root.resolve()))
        except ValueError:
            rel_dir = str(Path(p["manifest_path"]).parent)
        crate_dirs[rel_dir] = name

        defaults: set[str] = set()
        stack = ["default"]
        while stack:
            f = stack.pop()
            if f in defaults or f not in p["features"]:
                continue
            defaults.add(f)
            for edge in p["features"][f]:
                if "/" not in edge and not edge.startswith("dep:"):
                    stack.append(edge)
        pkg_default_features[name] = defaults - {"default"}

        nb: set[str] = set()
        dv: set[str] = set()
        for d in p["dependencies"]:
            dn = d["name"]
            if dn not in pkgs or not d.get("path"):
                continue
            if d.get("kind") == "dev":
                dv.add(dn)
            else:
                nb.add(dn)
        nb_deps[name] = nb
        dev_deps[name] = dv

    return crate_dirs, nb_deps, dev_deps, pkg_default_features, compact_pkg_graph(meta)


def transitive_nb_closure(nb_deps: dict[str, set[str]], seeds: set[str]) -> set[str]:
    """Transitive reverse-dependency closure over normal + build path dependencies."""
    out = set(seeds)
    changed = True
    while changed:
        changed = False
        for name, needs in nb_deps.items():
            if name not in out and needs & out:
                out.add(name)
                changed = True
    return out


def referenced_by_crates(path: str, crate_dirs: dict[str, str], root: Path = ROOT) -> set[str]:
    """Crates whose tracked files literally name `path` (or its directory below top level).
    Any `git grep` exit code other than 0 or 1 raises so the planner fails closed."""
    parts = path.split("/")
    needles = ["/".join(parts[:n]) for n in range(2, len(parts) + 1)]
    found: set[str] = set()
    if not needles or not crate_dirs:
        return found
    for needle in needles:
        probe = subprocess.run(
            ["git", "grep", "-l", "-F", "--", needle, "--", *[d + "/" for d in crate_dirs]],
            cwd=root, capture_output=True, text=True,
        )
        if probe.returncode not in (0, 1):
            raise RuntimeError(f"git grep failed ({probe.returncode}): {probe.stderr.strip()}")
        for hit in probe.stdout.split():
            for directory, name in crate_dirs.items():
                if hit.startswith(directory + "/"):
                    found.add(name)
    return found


def extract_manifest_path_deps(doc: dict) -> list[str]:
    """Collect all relative `path` dependency strings from a parsed Cargo.toml dict."""
    paths: list[str] = []

    def scan_table(tbl: object):
        if not isinstance(tbl, dict):
            return
        for spec in tbl.values():
            if isinstance(spec, dict) and isinstance(spec.get("path"), str):
                paths.append(spec["path"])

    for section in ("dependencies", "dev-dependencies", "build-dependencies"):
        scan_table(doc.get(section))
    targets = doc.get("target")
    if isinstance(targets, dict):
        for target_cfg in targets.values():
            if isinstance(target_cfg, dict):
                for section in ("dependencies", "dev-dependencies", "build-dependencies"):
                    scan_table(target_cfg.get(section))
    return paths


def inspect_standalone_manifests(crate_dirs: dict[str, str], root: Path = ROOT) -> dict[str, list[str]]:
    """Map standalone tool manifest path (relative to root) -> workspace crates it depends on.
    Uses `tomllib` for accurate TOML parsing. A value of ['*'] means parsing failed and the
    manifest must always be checked (fail closed)."""
    result: dict[str, list[str]] = {}
    manifests: list[Path] = []
    for pat in STANDALONE_MANIFEST_GLOBS:
        manifests.extend(sorted(root.glob(pat)))
    seen: set[Path] = set()
    for m in manifests:
        if not m.is_file() or m in seen:
            continue
        seen.add(m)
        rel = str(m.relative_to(root))
        deps: set[str] = set()
        if rel == "crates/fn64-shell/play/Cargo.toml":
            deps.add("fn64-shell")
        try:
            doc = tomllib.loads(m.read_text(encoding="utf-8"))
            for raw_path in extract_manifest_path_deps(doc):
                resolved = (m.parent / raw_path).resolve()
                try:
                    rel_dep = str(resolved.relative_to(root.resolve()))
                except ValueError:
                    continue
                if rel_dep in crate_dirs:
                    deps.add(crate_dirs[rel_dep])
        except (OSError, tomllib.TOMLDecodeError):
            result[rel] = ["*"]
            continue
        result[rel] = sorted(deps)
    return result


def affected_manifests(manifests: dict[str, list[str]], files: list[str], affected: set[str]) -> list[str]:
    """Intersect direct tool inputs with the workspace reverse dependency closure."""
    return [rel for rel, deps in sorted(manifests.items())
            if "*" in deps or set(deps) & affected
            or any(f.startswith(str(Path(rel).parent) + "/") for f in files)]


def build_full_plan_from_data(
    files: list[str],
    crate_dirs: dict[str, str],
    nb_deps: dict[str, set[str]],
    dev_deps: dict[str, set[str]],
    pkg_default_features: dict[str, set[str]],
    pkg_graph: dict[str, dict],
    standalone_manifests: dict[str, list[str]],
    *,
    force_exhaustive: bool = False,
    exhaustive_reason: str = "",
    base: str = "",
    refs=None,
) -> dict:
    """Pure, testable planner for `local-gate.sh --full`."""
    ws_ws, ws_ext = resolve_feature_graph(set(pkg_graph.keys()), pkg_graph, include_root_dev=True) if pkg_graph else ({}, {})
    common = {
        "base": base,
        "changed_files": sorted(files),
        "pkg_default_features": {k: sorted(v) for k, v in sorted(pkg_default_features.items())},
        "pkg_graph": pkg_graph,
        "workspace_resolved_ws": {k: sorted(v) for k, v in sorted(ws_ws.items())},
        "workspace_resolved_ext": {k: sorted(v) for k, v in sorted(ws_ext.items())},
        "standalone_manifests": standalone_manifests,
    }
    if force_exhaustive:
        return {
            **common,
            "exhaustive": True,
            "reason": exhaustive_reason or "--exhaustive",
            "seeds": [],
            "affected_nb": [],
            "affected_dev": [],
            "flags": {},
        }
    if not files:
        return {
            **common,
            "exhaustive": True,
            "reason": "empty diff against base (fail-closed to exhaustive)",
            "seeds": [],
            "affected_nb": [],
            "affected_dev": [],
            "flags": {},
        }

    seeds: set[str] = set()
    for path in files:
        for pat in EXHAUSTIVE_TRIGGERS:
            if glob_match(path, pat):
                return {
                    **common,
                    "exhaustive": True,
                    "reason": f"workspace-wide trigger: {path} matches {pat}",
                    "seeds": [],
                    "affected_nb": [],
                    "affected_dev": [],
                    "flags": {},
                }
        matched_crate = None
        for directory, name in crate_dirs.items():
            if path.startswith(directory + "/"):
                matched_crate = name
                break
        if matched_crate is not None:
            seeds.add(matched_crate)
            continue
        if any(glob_match(path, pat) for pat in CLASSIFIED_NON_CRATE):
            if not path.endswith(".md") and refs is not None:
                seeds.update(refs(path, crate_dirs))
            continue
        return {
            **common,
            "exhaustive": True,
            "reason": f"unclassified path (fail-closed): {path}",
            "seeds": [],
            "affected_nb": [],
            "affected_dev": [],
            "flags": {},
        }

    affected_nb = transitive_nb_closure(nb_deps, seeds)
    affected_dev = {n for n, ds in dev_deps.items() if n not in affected_nb and ds & affected_nb}

    motion_additive = any_path_matches(files, MOTION_ADDITIVE_PATHS) or ""
    stage_d_hit = any_path_matches(files, ("tools/**",))
    if not stage_d_hit and (affected_nb & STAGE_D_CRATES):
        stage_d_hit = f"affected crates {sorted(affected_nb & STAGE_D_CRATES)}"

    return {
        **common,
        "exhaustive": False,
        "reason": "",
        "seeds": sorted(seeds),
        "affected_nb": sorted(affected_nb),
        "affected_dev": sorted(affected_dev),
        "flags": {
            "motion_additive": motion_additive,
            "stage_d": stage_d_hit or "",
            "scripts_touched": bool(any_path_matches(files, ("scripts/**",))),
            "tools_touched": bool(any_path_matches(files, ("tools/**",))),
        },
    }


def compute_full_plan(base: str | None = None, force_exhaustive: bool = False, exhaustive_reason: str = "", root: Path = ROOT) -> dict:
    """Compute a live diff-aware full-gate plan from git + cargo metadata. Fails closed on any error."""
    if force_exhaustive:
        return build_full_plan_from_data(
            [], {}, {}, {}, {}, {}, {},
            force_exhaustive=True, exhaustive_reason=exhaustive_reason or "--exhaustive",
        )

    try:
        if base:
            probe = subprocess.run(["git", "rev-parse", "--verify", f"{base}^{{commit}}"], cwd=root, capture_output=True, text=True)
            if probe.returncode != 0:
                return build_full_plan_from_data(
                    [], {}, {}, {}, {}, {}, {},
                    force_exhaustive=True, exhaustive_reason=f"base ref {base!r} unavailable (fail-closed)",
                )
            resolved_base = probe.stdout.strip()
        else:
            probe = subprocess.run(["git", "merge-base", "HEAD", "origin/main"], cwd=root, capture_output=True, text=True)
            if probe.returncode != 0 or not probe.stdout.strip():
                return build_full_plan_from_data(
                    [], {}, {}, {}, {}, {}, {},
                    force_exhaustive=True, exhaustive_reason="origin/main unavailable (fail-closed)",
                )
            resolved_base = probe.stdout.strip()

        diff_proc = subprocess.run(["git", "diff", "--name-only", "--no-renames", resolved_base], cwd=root, capture_output=True, text=True)
        untracked_proc = subprocess.run(["git", "ls-files", "--others", "--exclude-standard"], cwd=root, capture_output=True, text=True)
        if diff_proc.returncode != 0 or untracked_proc.returncode != 0:
            return build_full_plan_from_data(
                [], {}, {}, {}, {}, {}, {},
                force_exhaustive=True, exhaustive_reason="git diff failed (fail-closed)",
            )
        files = sorted({p for p in diff_proc.stdout.splitlines() + untracked_proc.stdout.splitlines() if p})

        meta_proc = subprocess.run(["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=root, capture_output=True, text=True)
        if meta_proc.returncode != 0:
            return build_full_plan_from_data(
                files, {}, {}, {}, {}, {}, {},
                force_exhaustive=True, exhaustive_reason="cargo metadata failed (fail-closed)", base=resolved_base,
            )
        meta = json.loads(meta_proc.stdout)
        crate_dirs, nb_deps, dev_deps, pkg_default_features, pkg_graph = workspace_graph_from_metadata(meta, root=root)
        standalone = inspect_standalone_manifests(crate_dirs, root=root)
        return build_full_plan_from_data(
            files, crate_dirs, nb_deps, dev_deps, pkg_default_features, pkg_graph, standalone,
            base=resolved_base, refs=lambda p, dirs: referenced_by_crates(p, dirs, root=root),
        )
    except Exception as err:  # noqa: BLE001 -- fail closed on any unexpected error
        return build_full_plan_from_data(
            [], {}, {}, {}, {}, {}, {},
            force_exhaustive=True, exhaustive_reason=f"plan error ({type(err).__name__}: {err}; fail-closed)",
        )


def parse_cargo_command(tokens: list[str]) -> dict:
    """Parse key flags from a cargo command token list."""
    packages: list[str] = []
    excluded: list[str] = []
    features: list[str] = []
    no_default_features = False
    all_features = False
    workspace = False
    manifest_path = None
    has_test_filter = False
    all_targets = False
    lib_only = False
    tests_flag = False

    i = 0
    while i < len(tokens):
        t = tokens[i]
        if t == "--":
            break
        if t in ("-p", "--package") and i + 1 < len(tokens):
            packages.append(tokens[i + 1]); i += 2; continue
        if t.startswith("--package="):
            packages.append(t.split("=", 1)[1]); i += 1; continue
        if t == "--exclude" and i + 1 < len(tokens):
            excluded.append(tokens[i + 1]); i += 2; continue
        if t.startswith("--exclude="):
            excluded.append(t.split("=", 1)[1]); i += 1; continue
        if t in ("--features", "-F") and i + 1 < len(tokens):
            features.extend(f for f in re.split(r"[,\s]+", tokens[i + 1]) if f); i += 2; continue
        if t.startswith("--features="):
            features.extend(f for f in re.split(r"[,\s]+", t.split("=", 1)[1]) if f); i += 1; continue
        if t == "--no-default-features":
            no_default_features = True
        elif t == "--all-features":
            all_features = True
        elif t == "--workspace":
            workspace = True
        elif t == "--manifest-path" and i + 1 < len(tokens):
            manifest_path = tokens[i + 1]; i += 2; continue
        elif t.startswith("--manifest-path="):
            manifest_path = t.split("=", 1)[1]; i += 1; continue
        elif t in ("-E", "--test"):
            has_test_filter = True
        elif t == "--all-targets":
            all_targets = True
        elif t == "--lib":
            lib_only = True
        elif t == "--tests":
            tests_flag = True
        i += 1
    return {
        "packages": packages,
        "excluded": excluded,
        "features": features,
        "no_default_features": no_default_features,
        "all_features": all_features,
        "workspace": workspace,
        "manifest_path": manifest_path,
        "has_test_filter": has_test_filter,
        "all_targets": all_targets,
        "lib_only": lib_only,
        "tests_flag": tests_flag,
    }


def has_non_default_features(parsed: dict, pkg_default_features: dict[str, list[str]]) -> bool:
    """True when the command enables/disables any feature outside each package's default features."""
    if parsed["no_default_features"] or parsed["all_features"]:
        return True
    if not parsed["features"]:
        return False
    pkgs = parsed["packages"]
    for feat in parsed["features"]:
        if "/" in feat:
            pkg, fname = feat.split("/", 1)
            if fname not in pkg_default_features.get(pkg, []):
                return True
        else:
            if not pkgs or any(feat not in pkg_default_features.get(p, []) for p in pkgs):
                return True
    return False


def standalone_default_key(parsed: dict, pkg_defaults: dict[str, list[str]]) -> str | None:
    """Canonical key for an unfiltered default-feature nextest invocation on exact package set."""
    if parsed["workspace"] or parsed["manifest_path"] or parsed["has_test_filter"]:
        return None
    if not parsed["packages"] or has_non_default_features(parsed, pkg_defaults):
        return None
    return ",".join(sorted(set(parsed["packages"])))


def decide_command(
    command: str,
    full_plan: dict,
    *,
    family: str = "",
    workspace_nextest_ran: bool = False,
    workspace_build_planned: bool = False,
    ran_standalone_defaults: set[str] | None = None,
) -> tuple[str, str | None, str]:
    """Decide what a scoped `--full` gate does with COMMAND.

    Returns (action, rewritten_command_or_None, reason) where action is 'run' or 'skip'.
    """
    if full_plan.get("exhaustive"):
        return "run", command, "exhaustive"

    tokens = shlex.split(command)
    if not tokens:
        return "run", command, "always"

    changed_files: list[str] = full_plan.get("changed_files", [])
    affected_nb: set[str] = set(full_plan.get("affected_nb", []))
    affected_dev: set[str] = set(full_plan.get("affected_dev", []))
    affected_tests: set[str] = affected_nb | affected_dev
    pkg_defaults: dict[str, list[str]] = full_plan.get("pkg_default_features", {})
    pkg_graph: dict[str, dict] = full_plan.get("pkg_graph", {})
    ws_resolved_ws: dict[str, list[str]] = full_plan.get("workspace_resolved_ws", {})
    ws_resolved_ext: dict[str, list[str]] = full_plan.get("workspace_resolved_ext", {})
    flags: dict = full_plan.get("flags", {})
    ran_standalone = ran_standalone_defaults or set()

    # 1. Non-cargo steps: check-tool-workspaces.sh, hardware-suite.py, heavy Python self-tests
    if tokens[0] != "cargo":
        if command.strip() == "scripts/check-tool-workspaces.sh":
            manifests: dict[str, list[str]] = full_plan.get("standalone_manifests", {})
            if not manifests:
                return "run", command, "standalone manifests unknown (fail-closed)"
            needed = affected_manifests(manifests, changed_files, affected_nb)
            if not needed:
                return "skip", None, "no standalone tool workspace or its crate deps changed"
            if len(needed) == len(manifests):
                return "run", command, "all standalone tool workspaces affected"
            parts = [f"cargo check --locked --manifest-path {shlex.quote(m)}" for m in needed]
            return "run", " && ".join(parts), f"scoped tool workspaces: {', '.join(needed)}"

        if "scripts/flagship-card.py" in tokens:
            return "run", command, "explicit full gate includes private play"
        if "scripts/hardware-suite.py" in command and "--self-test" not in command:
            named = {name for flag, name in zip(tokens, tokens[1:]) if flag == "--package"}
            named |= {tok.split("=", 1)[1] for tok in tokens if tok.startswith("--package=")}
            if any_path_matches(changed_files, ("scripts/hardware-suite*", "docs/HARDWARE*")):
                return "run", command, "hardware-suite script/docs changed"
            if named and not (named & affected_tests):
                return "skip", None, f"hardware-suite packages {sorted(named)} untouched"
            return "run", command, f"affected packages {sorted(named & affected_tests)}"

        if "scripts/test-qualify-motion.py" in command:
            if "fn64-shell" in affected_tests or flags.get("motion_additive") or flags.get("scripts_touched"):
                why = flags.get("motion_additive") or ("fn64-shell affected" if "fn64-shell" in affected_tests else "scripts changed")
                return "run", command, why
            return "skip", None, "motion-qualification crates and paths untouched"

        for needle, path_pats, crate_triggers in HEAVY_SCRIPT_TEST_RULES:
            if needle in command:
                hit = any_path_matches(changed_files, path_pats)
                if hit:
                    return "run", command, hit
                if crate_triggers and (affected_tests & crate_triggers):
                    return "run", command, f"affected crates {sorted(affected_tests & crate_triggers)}"
                return "skip", None, "heavy script/tool self-test paths untouched"

        # Fast hygiene/policy lints ALWAYS run!
        return "run", command, "always-run hygiene/policy lint"

    # 2. Cargo steps
    sub = tokens[1] if len(tokens) > 1 else ""
    parsed = parse_cargo_command(tokens)
    pkgs = set(parsed["packages"])
    # Production-only checks (--lib without --all-targets/--tests) depend only on affected_nb;
    # test/all-targets checks depend on affected_tests = affected_nb | affected_dev.
    target_scope = affected_nb if (parsed["lib_only"] and not parsed["all_targets"] and not parsed["tests_flag"]) else affected_tests

    if sub == "deny":
        return "run", command, "always-run policy lint"

    if sub == "clippy":
        if parsed["workspace"]:
            return "run", command, "always-run workspace clippy"
        if pkgs and not (pkgs & target_scope):
            return "skip", None, f"crate-scoped clippy packages {sorted(pkgs)} untouched"
        return "run", command, f"affected crates {sorted(pkgs & target_scope)}"

    if sub == "build":
        if parsed["workspace"]:
            return "run", command, "always-run workspace build"
        build_scope = affected_tests if (parsed["all_targets"] or parsed["tests_flag"]) else affected_nb
        if pkgs and not (pkgs & build_scope):
            return "skip", None, f"packages {sorted(pkgs)} untouched"
        # Conservatively keep affected package-specific builds: `--workspace --all-targets`
        # unifies transitive workspace + external dependency features that `-p` builds do not.
        return "run", command, f"affected build packages {sorted(pkgs & build_scope)}"

    if sub == "check":
        if parsed["workspace"]:
            return "run", command, "always-run workspace check"
        if pkgs and not (pkgs & target_scope):
            return "skip", None, f"packages {sorted(pkgs)} untouched"
        return "run", command, f"check target affected {sorted(pkgs & target_scope)}"

    if sub == "hack":
        if parsed["workspace"]:
            excluded = set(parsed["excluded"])
            targets = sorted(target_scope - excluded)
            if not targets:
                return "skip", None, "no affected workspace crates for cargo hack"
            rest: list[str] = []
            i = 0
            while i < len(tokens):
                if tokens[i] == "--exclude" and i + 1 < len(tokens):
                    i += 2; continue
                if tokens[i].startswith("--exclude="):
                    i += 1; continue
                rest.append(tokens[i]); i += 1
            at = rest.index("--workspace")
            rewritten = rest[:at] + [x for name in targets for x in ("-p", name)] + rest[at + 1:]
            return "run", shlex.join(rewritten), f"scoped cargo hack to affected crates: {', '.join(targets)}"
        if pkgs:
            targets = sorted(pkgs & target_scope)
            if not targets:
                return "skip", None, f"cargo hack packages {sorted(pkgs)} untouched"
            return "run", command, f"cargo hack for affected crates: {', '.join(targets)}"
        return "run", command, "cargo hack"

    if sub == "nextest":
        if parsed["workspace"]:
            return "run", command, "always-run workspace nextest"

        # External standalone tool workspaces (`--manifest-path tools/...`)
        if parsed["manifest_path"]:
            mp = parsed["manifest_path"]
            if mp == "tools/stage-d/Cargo.toml":
                if flags.get("stage_d"):
                    return "run", command, f"stage-d triggered ({flags['stage_d']})"
                return "skip", None, "tools/stage-d and its crate deps untouched"
            if mp == "tools/motion-metal/Cargo.toml":
                if "fn64-shell" in affected_tests or flags.get("motion_additive"):
                    why = flags.get("motion_additive") or "fn64-shell affected"
                    return "run", command, f"motion-metal triggered ({why})"
                return "skip", None, "tools/motion-metal and motion crates untouched"
            # Unknown manifest path -> fail closed!
            return "run", command, f"unknown standalone manifest {mp} (fail-closed)"

        # Feature-gated optional suites: ALWAYS run whenever ANY selected package is in
        # `affected_tests`, PLUS additive path triggers (never narrower than real Cargo deps).
        feat_set = set(parsed["features"])
        if "fn64-shell/motion-qualification" in feat_set or "motion-qualification" in feat_set:
            if pkgs & affected_tests:
                return "run", command, f"motion-qualification packages affected: {sorted(pkgs & affected_tests)}"
            if flags.get("motion_additive"):
                return "run", command, f"motion-qualification additive path trigger ({flags['motion_additive']})"
            return "skip", None, "motion-qualification packages and additive paths untouched"

        # Default-feature package-specific nextest passes
        if workspace_nextest_ran and pkgs and not has_non_default_features(parsed, pkg_defaults):
            # Exact duplicate of an unfiltered standalone default-feature pass already executed
            # earlier in this same gate (e.g. `desktop` `-p fn64-ui` followed by `shell-ui` `-p fn64-ui`).
            skey = standalone_default_key(parsed, pkg_defaults)
            if skey is not None and skey in ran_standalone:
                return "skip", None, f"exact duplicate standalone default-feature pass ({skey})"
            # Skip ONLY when untouched (`pkgs & affected_tests` is empty). Affected packages
            # conservatively keep their standalone pass because `--workspace` can unify
            # transitive workspace or external dependency features (e.g. `cc/parallel`, `syn/full`).
            if not (pkgs & affected_tests):
                return "skip", None, f"default-feature nextest packages {sorted(pkgs)} untouched (ran in --workspace)"
            return "run", command, f"non-unified default-feature pass for affected {sorted(pkgs & affected_tests)}"

        # Feature-gated crate nextest pass (`--features`, `--no-default-features`, `--all-features`)
        if pkgs and not (pkgs & affected_tests):
            return "skip", None, f"feature-gated nextest packages {sorted(pkgs)} untouched"
        return "run", command, f"feature-gated nextest for affected {sorted(pkgs & affected_tests)}"

    return "run", command, "default run"


def describe_full_plan(full_plan: dict) -> str:
    if full_plan.get("exhaustive"):
        return f"full (exhaustive: {full_plan.get('reason') or 'all steps'})"
    seeds = full_plan.get("seeds", [])
    nb = full_plan.get("affected_nb", [])
    dev = full_plan.get("affected_dev", [])
    changed = len(full_plan.get("changed_files", []))
    seed_str = ", ".join(seeds) if seeds else "no crates"
    return f"full (diff-scoped: {changed} changed files -> seeds [{seed_str}], {len(nb)} nb + {len(dev)} dev rdeps)"


def refresh_jobs_env(env: dict[str, str], nextest_default: str = "6", trial_flag: Path | None = None) -> dict[str, str]:
    """Mirror local-gate.sh's refresh_jobs before each cargo command inside run-lanes."""
    if env.get("FN64_BUILD_JOBS_AUTO") != "1" or not env.get("FN64_BUILD_JOBS_CLI"):
        return env
    out = dict(env)
    out["NEXTEST_TEST_THREADS"] = nextest_default
    picked = subprocess.run(
        [str(ROOT / "scripts" / "pipeline-slot-jobs.sh"), env["FN64_BUILD_JOBS_CLI"], "--pick"],
        cwd=ROOT, capture_output=True, text=True,
    )
    if picked.returncode == 0 and picked.stdout.strip().isdigit():
        val = picked.stdout.strip()
        out["CARGO_BUILD_JOBS"] = val
        if trial_flag is not None and trial_flag.is_file():
            out["NEXTEST_TEST_THREADS"] = val
    return out


def run_scoped_lanes(
    plan_path: str,
    workspace_nextest_ran: bool = True,
    count_out: str | None = None,
    ran_standalone_file: str | None = None,
    cover_shell: bool = False,
) -> int:
    """Execute `.github/ci/feature-lanes.json` under a scoped `--full` plan with clear run/skip logging."""
    full_plan = json.loads(Path(plan_path).read_text())
    spec = importlib.util.spec_from_file_location("ci_feature_lanes", ROOT / "scripts" / "ci-feature-lanes.py")
    lanes_mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(lanes_mod)

    ran_standalone: set[str] = set()
    if ran_standalone_file and Path(ran_standalone_file).is_file():
        ran_standalone = {line.strip() for line in Path(ran_standalone_file).read_text().splitlines() if line.strip()}

    pkg_defaults = full_plan.get("pkg_default_features", {})
    data = lanes_mod.load()
    failed: list[str] = []
    ran_count = 0
    completed = []
    skipped_log: list[tuple[str, str]] = []
    nextest_default = os.environ.get("NEXTEST_TEST_THREADS", "6")
    common_dir = subprocess.run(
        ["git", "rev-parse", "--path-format=absolute", "--git-common-dir"],
        cwd=ROOT, capture_output=True, text=True,
    )
    trial_flag = Path(common_dir.stdout.strip()) / "fn64-gate-runs" / "trial-nextest-match" if common_dir.returncode == 0 else None

    for lane in data["lanes"]:
        if lane.get("local", "full") == "never":
            continue
        for command in lane["commands"]:
            for argv in lanes_mod.plan_command(command, "local", False, "1/1"):
                cmd_str = shlex.join(["cargo", *argv])
                action, rewritten, reason = decide_command(
                    cmd_str,
                    full_plan,
                    family="lane",
                    workspace_nextest_ran=workspace_nextest_ran,
                    workspace_build_planned=True,
                    ran_standalone_defaults=ran_standalone,
                )
                if action == "skip" or not rewritten:
                    print(f"\n== skipped ({reason}): {cmd_str}", flush=True)
                    skipped_log.append((lane["name"], f"{cmd_str} [{reason}]"))
                    continue
                run_argv = shlex.split(rewritten)
                if run_argv[1:2] == ["hack"] and shutil.which("cargo-hack") is None:
                    failed.append(f"{lane['name']}: cargo-hack is not installed (cargo install cargo-hack --locked): {rewritten}")
                    continue
                print(f"\n== [lane {lane['name']}: {reason}] {rewritten}", flush=True)
                env = refresh_jobs_env(dict(os.environ), nextest_default=nextest_default, trial_flag=trial_flag)
                start = time.monotonic()
                cpu0 = lanes_mod.children_cpu_s()
                code = subprocess.run(run_argv, cwd=ROOT, env=env).returncode
                wall = time.monotonic() - start
                lanes_mod.record_timing(" ".join(run_argv), wall, code, run_argv, lanes_mod.children_cpu_s() - cpu0)
                ran_count += 1
                if code == 0 and run_argv[1:2] == ["nextest"]:
                    completed.append(run_argv[1:])
                    skey = standalone_default_key(parse_cargo_command(run_argv), pkg_defaults)
                    if skey is not None:
                        ran_standalone.add(skey)
                if code != 0:
                    failed.append(f"{lane['name']}: {rewritten}")

    if cover_shell and lanes_mod.finish_shell(completed):
        failed.append("standalone shell tests")
    if skipped_log:
        print(f"\n== scoped full-gate lane summary: ran {ran_count} commands, skipped {len(skipped_log)} untouched/redundant commands", flush=True)
    if count_out:
        Path(count_out).write_text(f"{ran_count}\n")
    for f in failed:
        print(f"gate-light run-lanes: FAILED {f}", file=sys.stderr)
    return 1 if failed else 0


# ---------------------------------------------------------------------------
# Self-test (never touches live FN64_GATE_TIMINGS / FN64_GATE_EVENTS!)
# ---------------------------------------------------------------------------

def self_test():
    # The gate runs this with its own timings/events files in the environment; the fixture steps
    # below, two of them failing on purpose, must not land there as the gate's own records.
    for name in ("FN64_GATE_TIMINGS", "FN64_GATE_RUN_ID", "FN64_GATE_MODE", "FN64_GATE_EVENTS", "FN64_GATE_KEY"):
        os.environ.pop(name, None)
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        log, rc = tmp / "log", tmp / "rc"
        assert stream(["python3 -c 'print(1)'", "true"], log, rc) == 0 and rc.read_text() == ""
        assert stream(["true", "python3 -c 'import sys; sys.exit(4)'", "echo not-reached"], log, rc) == 4
        assert rc.read_text().startswith("4 python3 -c") and "not-reached" not in log.read_text()
        # parallel --jobs 3 succeeds, catches cargo violations independently, and fails fast
        plog, prc = tmp / "plog", tmp / "prc"
        assert stream(["python3 -c 'print(\"a\")'", "python3 -c 'print(\"b\")'", "python3 -c 'print(\"c\")'"], plog, prc, jobs=3) == 0
        assert prc.read_text() == ""
        # a worker exception (e.g. unwritable log dir) MUST fail non-zero and never write empty pass verdict
        bad_log_dir = tmp / "unwritable-dir"
        bad_log_dir.mkdir()
        bad_rc = tmp / "bad.rc"
        assert stream(["true", "true"], bad_log_dir, bad_rc, jobs=2) != 0
        assert bad_rc.read_text().strip() != ""
        # a step that starts cargo fails the stream, even when it swallows the exit status
        swallow = "python3 -c \"import subprocess; subprocess.run(['cargo', '--version'])\""
        assert stream([swallow], log, rc) == VIOLATION_EXIT, rc.read_text()
        assert "started a build" in log.read_text()
        assert stream(["true", swallow, "true"], plog, prc, jobs=3) == VIOLATION_EXIT, prc.read_text()
        # ... and so does one that goes through the build-slot wrapper
        slotted = f"bash {ROOT}/scripts/pipeline-slot.sh -- true"
        os.environ["FN64_BUILD_SLOT_HELD"] = "1"  # as inside a gate
        assert stream([slotted], log, rc) == VIOLATION_EXIT, rc.read_text()
        # the steps get a real timing record
        timings = tmp / "t.jsonl"
        os.environ.update(FN64_GATE_TIMINGS=str(timings), FN64_GATE_RUN_ID="r", FN64_GATE_MODE="full")
        assert stream(["true"], log, rc) == 0 and '"step": "true"' in timings.read_text()
        os.environ.pop("FN64_GATE_TIMINGS", None)

    # Pure unit checks for diff-aware full-gate scoping
    dirs = {"crates/fn64-ui": "fn64-ui", "crates/fn64-shell": "fn64-shell", "crates/fn64-abi": "fn64-abi"}
    nb = {"fn64-ui": set(), "fn64-shell": {"fn64-ui", "fn64-abi"}, "fn64-abi": set()}
    dev = {"fn64-ui": set(), "fn64-shell": set(), "fn64-abi": {"fn64-ui"}}
    defaults = {"fn64-ui": {"winit", "wgpu-renderer"}, "fn64-shell": {"runtime-rom"}, "fn64-abi": set()}
    pkg_graph = {
        "fn64-ui": {"features": {"default": ["winit", "wgpu-renderer"], "winit": [], "wgpu-renderer": []}, "dependencies": []},
        "fn64-abi": {
            "features": {"default": [], "recomp-rs": []},
            "dependencies": [{"name": "fn64-ui", "rename": None, "kind": "dev", "optional": False, "uses_default_features": False, "features": [], "workspace": True}],
        },
        "fn64-shell": {
            "features": {"default": ["runtime-rom"], "runtime-rom": []},
            "dependencies": [
                {"name": "fn64-ui", "rename": None, "kind": "normal", "optional": False, "uses_default_features": True, "features": [], "workspace": True},
                {"name": "fn64-abi", "rename": None, "kind": "normal", "optional": False, "uses_default_features": True, "features": ["recomp-rs"], "workspace": True},
            ],
        },
    }
    manifests = {"tools/stage-d/Cargo.toml": ["fn64-abi"], "crates/fn64-shell/play/Cargo.toml": ["fn64-shell", "fn64-ui"]}

    ui_plan = build_full_plan_from_data(["crates/fn64-ui/src/lib.rs"], dirs, nb, dev, defaults, pkg_graph, manifests)
    assert not ui_plan["exhaustive"]
    assert ui_plan["affected_nb"] == ["fn64-shell", "fn64-ui"]
    assert ui_plan["affected_dev"] == ["fn64-abi"]
    assert decide_command("cargo nextest run --workspace", ui_plan)[0] == "run"
    assert decide_command("cargo nextest run --locked --manifest-path tools/stage-d/Cargo.toml", ui_plan)[0] == "skip"
    # affected_dev (`fn64-abi`) IS included for --all-targets cargo hack and clippy
    act, rew, _ = decide_command("cargo hack check --each-feature --all-targets --workspace", ui_plan)
    assert act == "run" and rew == "cargo hack check --each-feature --all-targets -p fn64-abi -p fn64-shell -p fn64-ui", (act, rew)
    # non-unified default-feature pass on affected `fn64-abi` is KEPT (recomp-rs differs vs --workspace)
    assert decide_command("cargo nextest run -p fn64-abi", ui_plan, workspace_nextest_ran=True)[0] == "run"

    trig_plan = build_full_plan_from_data(["Cargo.toml"], dirs, nb, dev, defaults, pkg_graph, manifests)
    assert trig_plan["exhaustive"]
    empty_plan = build_full_plan_from_data([], dirs, nb, dev, defaults, pkg_graph, manifests)
    assert empty_plan["exhaustive"]

    print("gate-light self-test ok")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--self-test", action="store_true")
    sub = parser.add_subparsers(dest="cmd")

    sub.add_parser("light-jobs")
    s = sub.add_parser("stream")
    s.add_argument("--log", required=True)
    s.add_argument("--rc", required=True)
    s.add_argument("--parent", type=int, required=True)
    s.add_argument("--stop-file", required=True)
    s.add_argument("--jobs", type=int, default=1)

    v = sub.add_parser("verdict")
    v.add_argument("--rc", required=True)

    pf = sub.add_parser("plan-full")
    pf.add_argument("--base", default=None)
    pf.add_argument("--exhaustive", action="store_true")
    pf.add_argument("--reason", default="")
    pf.add_argument("--out", required=True)

    df = sub.add_parser("describe-full")
    df.add_argument("--plan", required=True)

    fs = sub.add_parser("filter-step")
    fs.add_argument("--plan", required=True)
    fs.add_argument("--family", default="")
    fs.add_argument("--workspace-nextest-ran", action="store_true")
    fs.add_argument("--workspace-build-planned", action="store_true")
    fs.add_argument("--ran-standalone-file", default=None)
    fs.add_argument("--record-standalone-out", default=None)
    fs.add_argument("--reason-out", default=None)
    fs.add_argument("command", nargs="+")

    fl = sub.add_parser("filter-light")
    fl.add_argument("--plan", required=True)

    rl = sub.add_parser("run-lanes")
    rl.add_argument("--plan", required=True)
    rl.add_argument("--cover-shell", action="store_true")
    rl.add_argument("--workspace-nextest-ran", action="store_true")
    rl.add_argument("--ran-standalone-file", default=None)
    rl.add_argument("--count-out", default=None)

    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if args.cmd == "light-jobs":
        print(light_jobs())
        return 0
    if args.cmd == "verdict":
        return verdict(args.rc)
    if args.cmd == "plan-full":
        pl = compute_full_plan(base=args.base, force_exhaustive=args.exhaustive, exhaustive_reason=args.reason)
        Path(args.out).write_text(json.dumps(pl, indent=1) + "\n")
        return 0
    if args.cmd == "describe-full":
        pl = json.loads(Path(args.plan).read_text())
        print(describe_full_plan(pl))
        return 0
    if args.cmd == "filter-step":
        pl = json.loads(Path(args.plan).read_text())
        ran_standalone: set[str] = set()
        if args.ran_standalone_file and Path(args.ran_standalone_file).is_file():
            ran_standalone = {line.strip() for line in Path(args.ran_standalone_file).read_text().splitlines() if line.strip()}
        cmd_str = shlex.join(args.command) if len(args.command) > 1 else args.command[0]
        action, rewritten, reason = decide_command(
            cmd_str,
            pl,
            family=args.family,
            workspace_nextest_ran=args.workspace_nextest_ran,
            workspace_build_planned=args.workspace_build_planned,
            ran_standalone_defaults=ran_standalone,
        )
        if args.reason_out:
            Path(args.reason_out).write_text(reason)
        if args.record_standalone_out:
            skey = None
            if action == "run" and rewritten:
                toks = shlex.split(rewritten)
                if toks[:2] == ["cargo", "nextest"]:
                    skey = standalone_default_key(parse_cargo_command(toks), pl.get("pkg_default_features", {}))
            Path(args.record_standalone_out).write_text((skey + "\n") if skey else "")
        if action == "run" and rewritten:
            print(rewritten)
        return 0
    if args.cmd == "filter-light":
        pl = json.loads(Path(args.plan).read_text())
        skipped = []
        for raw in sys.stdin:
            line = raw.strip()
            if not line:
                continue
            action, rewritten, reason = decide_command(line, pl, family="light")
            if action == "run" and rewritten:
                print(rewritten)
            else:
                skipped.append((line, reason))
        if skipped:
            print(f"== skipped {len(skipped)} heavy light self-tests (untouched paths):", file=sys.stderr)
            for cmd, reason in skipped:
                print(f"   - {cmd} ({reason})", file=sys.stderr)
        return 0
    if args.cmd == "run-lanes":
        return run_scoped_lanes(
            args.plan,
            workspace_nextest_ran=args.workspace_nextest_ran,
            count_out=args.count_out,
            ran_standalone_file=args.ran_standalone_file,
            cover_shell=args.cover_shell,
        )
    if args.cmd == "stream":
        if args.parent <= 1:
            parser.error("stream needs --parent > 1 (the gate shell's pid)")
        commands = [line.strip() for line in sys.stdin if line.strip()]
        group = LightGroup(args.parent, args.stop_file, args.rc, args.log)
        group.lead()
        try:
            return stream(commands, args.log, args.rc, group, jobs=args.jobs)
        except BaseException as err:  # a failure between steps still ends what the steps started
            group.stop(f"the stream failed: {type(err).__name__}: {err}")
            raise
    parser.print_help()
    return 2


if __name__ == "__main__":
    sys.exit(main())
