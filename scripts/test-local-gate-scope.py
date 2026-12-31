#!/usr/bin/env python3
"""Unit and integration tests for diff-aware `--full` gating, deduplication,
fail-closed triggers, `--exhaustive`, parallel light steps, and HMAC receipt
compatibility in `scripts/local-gate.sh` + `scripts/gate-light.py`."""
from __future__ import annotations

import importlib.util
import json
import os
import shlex
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GATE_LIGHT = ROOT / "scripts" / "gate-light.py"
LOCAL_GATE = ROOT / "scripts" / "local-gate.sh"
CI_STEPS = ROOT / "scripts" / "pipeline-ci-steps.py"
FEATURE_LANES = ROOT / "scripts" / "ci-feature-lanes.py"
LAND_TRAIN = ROOT / "scripts" / "land-train.py"

GATE_ENV_KEYS = (
    "FN64_GATE_TIMINGS",
    "FN64_GATE_RUN_ID",
    "FN64_GATE_MODE",
    "FN64_GATE_EVENTS",
    "FN64_GATE_KEY",
)


def load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


gl = load_module("gate_light_mod", GATE_LIGHT)
lanes_mod = load_module("ci_feature_lanes_mod", FEATURE_LANES)


def load_real_workspace_graph():
    meta = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            cwd=ROOT,
            text=True,
        )
    )
    crate_dirs, nb_deps, dev_deps, pkg_defaults, unified = gl.workspace_graph_from_metadata(meta, root=ROOT)
    manifests = gl.inspect_standalone_manifests(crate_dirs, root=ROOT)
    return crate_dirs, nb_deps, dev_deps, pkg_defaults, unified, manifests


def load_all_real_steps():
    """Return (nonlight_ci_steps, light_ci_steps, lane_commands) from real ci.yml + feature-lanes.json."""
    nonlight_raw = subprocess.check_output(
        [sys.executable, str(CI_STEPS), "--with-family", "--skip", "light", "--skip", "lightfull"],
        cwd=ROOT,
        text=True,
    ).splitlines()
    nonlight = [tuple(line.split("\t", 1)) for line in nonlight_raw]
    light = subprocess.check_output(
        [sys.executable, str(CI_STEPS), "--only", "light", "--only", "lightfull"],
        cwd=ROOT,
        text=True,
    ).splitlines()
    data = lanes_mod.load()
    lane_cmds = []
    for lane in data["lanes"]:
        if lane.get("local", "full") == "never":
            continue
        for command in lane["commands"]:
            for argv in lanes_mod.plan_command(command, "local", False, "1/1"):
                lane_cmds.append((lane["name"], shlex.join(["cargo", *argv])))
    return nonlight, light, lane_cmds


def simulate_full_gate(plan: dict, nonlight, light, lane_cmds):
    """Simulate `local-gate.sh --full` decisions against real CI + feature-lane commands."""
    ran_ci = []
    skipped_ci = []
    ws_nextest_ran = False
    for fam, cmd in nonlight:
        act, rew, reason = gl.decide_command(
            cmd,
            plan,
            family=fam,
            workspace_nextest_ran=ws_nextest_ran,
            workspace_build_planned=True,
        )
        if act == "run" and rew:
            ran_ci.append((fam, rew, reason))
            if rew == "cargo nextest run --workspace":
                ws_nextest_ran = True
        else:
            skipped_ci.append((fam, cmd, reason))

    ran_light = []
    skipped_light = []
    for cmd in light:
        act, rew, reason = gl.decide_command(cmd, plan, family="light")
        if act == "run" and rew:
            ran_light.append((rew, reason))
        else:
            skipped_light.append((cmd, reason))

    ran_lanes = []
    skipped_lanes = []
    for lname, cmd in lane_cmds:
        act, rew, reason = gl.decide_command(
            cmd,
            plan,
            family="lane",
            workspace_nextest_ran=ws_nextest_ran,
            workspace_build_planned=True,
        )
        if act == "run" and rew:
            ran_lanes.append((lname, rew, reason))
        else:
            skipped_lanes.append((lname, cmd, reason))

    return {
        "ran_ci": ran_ci,
        "skipped_ci": skipped_ci,
        "ran_light": ran_light,
        "skipped_light": skipped_light,
        "ran_lanes": ran_lanes,
        "skipped_lanes": skipped_lanes,
    }


class RealWorkspaceScopeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        for k in GATE_ENV_KEYS:
            os.environ.pop(k, None)
        (
            cls.crate_dirs,
            cls.nb_deps,
            cls.dev_deps,
            cls.pkg_defaults,
            cls.unified,
            cls.manifests,
        ) = load_real_workspace_graph()
        cls.nonlight, cls.light, cls.lane_cmds = load_all_real_steps()

    def plan_for(self, files, **kw):
        return gl.build_full_plan_from_data(
            list(files),
            self.crate_dirs,
            self.nb_deps,
            self.dev_deps,
            self.pkg_defaults,
            self.unified,
            self.manifests,
            **kw,
        )

    def test_ui_only_change_skips_heavy_unrelated_suites_and_scopes_hack(self):
        plan = self.plan_for(["crates/fn64-ui/src/lib.rs"])
        self.assertFalse(plan["exhaustive"])
        self.assertEqual(plan["seeds"], ["fn64-ui"])
        self.assertEqual(plan["affected_nb"], ["fn64-shell", "fn64-ui"])

        sim = simulate_full_gate(plan, self.nonlight, self.light, self.lane_cmds)
        ran_ci_cmds = [c for _, c, _ in sim["ran_ci"]]
        skipped_ci_cmds = [c for _, c, _ in sim["skipped_ci"]]
        ran_light_cmds = [c for c, _ in sim["ran_light"]]
        skipped_light_cmds = [c for c, _ in sim["skipped_light"]]
        ran_lane_cmds = [c for _, c, _ in sim["ran_lanes"]]
        skipped_lane_cmds = [c for _, c, _ in sim["skipped_lanes"]]

        # Always-run core checks MUST run
        self.assertIn("python3 scripts/lint-docs.py", ran_ci_cmds)
        self.assertIn("cargo deny check", ran_ci_cmds)
        self.assertIn("cargo clippy --workspace --all-targets -- -D warnings -A clippy::all", ran_ci_cmds)
        self.assertIn("cargo nextest run --workspace", ran_ci_cmds)
        self.assertIn("python3 scripts/lint-per-rom.py", ran_light_cmds)
        self.assertIn("python3 scripts/lint-clean-room-names.py", ran_light_cmds)
        self.assertIn("python3 scripts/knob-registry.py", ran_light_cmds)
        self.assertIn("cargo build --workspace --all-targets", ran_lane_cmds)

        # Tool workspace check scoped strictly to crates/fn64-shell/play/Cargo.toml (not tools/stage-d etc.)
        self.assertTrue(
            any("crates/fn64-shell/play/Cargo.toml" in c and "stage-d" not in c for c in ran_ci_cmds),
            ran_ci_cmds,
        )

        # Untouched heavy suites MUST be skipped
        self.assertTrue(any("tools/stage-d/Cargo.toml" in c for c in skipped_ci_cmds))
        self.assertTrue(any("hardware-suite.py" in c for c in skipped_ci_cmds))
        self.assertTrue(any("wasm-extensions" in c for c in skipped_lane_cmds))
        self.assertTrue(any("motion-qualification" in c for c in skipped_lane_cmds))
        self.assertTrue(any("field-costs" in c for c in skipped_lane_cmds))
        self.assertTrue(any("test_runtime_*.py" in c for c in skipped_light_cmds))
        self.assertTrue(any("test-gate-self-test-timings.py" in c for c in skipped_light_cmds))
        self.assertTrue(any("land-train.py --self-test" in c for c in skipped_light_cmds))

        # Strictly redundant default-feature nextest reruns MUST be deduplicated
        self.assertIn("cargo nextest run -p fn64-shell", skipped_ci_cmds)
        self.assertIn("cargo nextest run -p fn64-ui", skipped_ci_cmds)
        self.assertIn("cargo build -p fn64-shell -p fn64-app", skipped_ci_cmds)
        self.assertTrue(any("fn64-shell/runtime-rom" in c for c in skipped_lane_cmds))

        # fn64-ui feature combinations MUST still run
        self.assertTrue(any("-p fn64-ui --no-default-features" in c for c in ran_lane_cmds))
        self.assertTrue(any("-p fn64-ui --no-default-features --features winit" in c for c in ran_lane_cmds))
        self.assertTrue(any("-p fn64-ui --no-default-features --features wgpu-renderer" in c for c in ran_lane_cmds))

        # cargo hack MUST be scoped strictly to fn64-shell + fn64-ui (NOT --workspace, NOT fn64-abi/fn64-cpu-runtime)
        hack_cmds = [c for c in ran_lane_cmds if c.startswith("cargo hack ")]
        self.assertEqual(len(hack_cmds), 1, hack_cmds)
        self.assertNotIn("--workspace", hack_cmds[0])
        self.assertIn("-p fn64-shell -p fn64-ui", hack_cmds[0])
        self.assertNotIn("fn64-abi", hack_cmds[0])
        self.assertNotIn("fn64-cpu-runtime", hack_cmds[0])

    def test_abi_change_keeps_stage_d_recomp_rs_dynamic_mapped_and_rdeps(self):
        plan = self.plan_for(["crates/fn64-abi/src/lib.rs"])
        self.assertFalse(plan["exhaustive"])
        self.assertEqual(plan["seeds"], ["fn64-abi"])
        for expected in (
            "fn64-abi",
            "fn64-boot-harness",
            "fn64-release-harness",
            "fn64-discover-core",
            "fn64-discover",
            "fn64-session",
            "fn64-shell",
        ):
            self.assertIn(expected, plan["affected_nb"])

        sim = simulate_full_gate(plan, self.nonlight, self.light, self.lane_cmds)
        ran_ci_cmds = [c for _, c, _ in sim["ran_ci"]]
        ran_lane_cmds = [c for _, c, _ in sim["ran_lanes"]]
        skipped_lane_cmds = [c for _, c, _ in sim["skipped_lanes"]]

        # Core ABI downstream suites MUST run
        self.assertTrue(any("tools/stage-d/Cargo.toml" in c for c in ran_ci_cmds))
        self.assertTrue(any("hardware-suite.py" in c for c in ran_ci_cmds))
        self.assertTrue(any("fn64-abi" in c and "recomp-rs" in c for c in ran_ci_cmds))
        self.assertTrue(any("fn64-abi" in c and "dynamic-mapped-runtime" in c for c in ran_ci_cmds))
        self.assertTrue(any("fn64-abi" in c and "recomp-rs" in c for c in ran_lane_cmds))
        self.assertTrue(any("fn64-abi" in c and "dynamic-mapped-runtime,issue-clock-test" in c for c in ran_lane_cmds))
        self.assertTrue(any("fn64-abi" in c and "turn-check" in c for c in ran_lane_cmds))
        self.assertTrue(any("fn64-boot-harness" in c and "recomp-rs" in c for c in ran_lane_cmds))
        self.assertTrue(any("fn64-discover" in c and "--all-features" in c for c in ran_lane_cmds))
        self.assertTrue(any("motion-qualification" in c for c in ran_lane_cmds))
        self.assertTrue(any("field-costs" in c for c in ran_lane_cmds))

        # cargo hack runs for fn64-abi and its reverse deps, NOT fn64-cpu-runtime or fn64-ui
        hack_cmds = [c for c in ran_lane_cmds if c.startswith("cargo hack ")]
        self.assertEqual(len(hack_cmds), 2, hack_cmds)
        self.assertTrue(any("-p fn64-abi " in c for c in hack_cmds))
        self.assertTrue(any("-p fn64-boot-harness" in c and "-p fn64-shell" in c for c in hack_cmds))
        self.assertFalse(any("fn64-ui" in c for c in hack_cmds))
        self.assertFalse(any("-p fn64-cpu-runtime " in c for c in hack_cmds))

        # Unrelated suites still skipped
        self.assertTrue(any("wasm-extensions" in c for c in skipped_lane_cmds))
        self.assertTrue(any("-p fn64-ui --no-default-features" in c for c in skipped_lane_cmds))

    def test_targeted_extension_and_motion_triggers(self):
        ext_plan = self.plan_for(["crates/fn64-extension-host/src/lib.rs"])
        ext_sim = simulate_full_gate(ext_plan, self.nonlight, self.light, self.lane_cmds)
        ext_ran = [c for _, c, _ in ext_sim["ran_lanes"]]
        ext_skip = [c for _, c, _ in ext_sim["skipped_lanes"]]
        self.assertTrue(any("wasm-extensions" in c for c in ext_ran))
        self.assertTrue(any("motion-qualification" in c for c in ext_skip))

        mod_plan = self.plan_for(["crates/fn64-shell/src/mod_profile/extension.rs"])
        mod_sim = simulate_full_gate(mod_plan, self.nonlight, self.light, self.lane_cmds)
        self.assertTrue(any("wasm-extensions" in c for _, c, _ in mod_sim["ran_lanes"]))

        mot_plan = self.plan_for(["crates/fn64-shell/src/game/motion_qualification.rs"])
        mot_sim = simulate_full_gate(mot_plan, self.nonlight, self.light, self.lane_cmds)
        self.assertTrue(any("motion-qualification" in c for _, c, _ in mot_sim["ran_lanes"]))
        self.assertTrue(any("test-qualify-motion.py" in c for _, c, _ in mot_sim["ran_ci"]))
        self.assertTrue(any("wasm-extensions" in c for _, c, _ in mot_sim["skipped_lanes"]))

    def test_scripts_change_runs_heavy_python_self_tests(self):
        plan = self.plan_for(["scripts/runtime_receipt.py"])
        self.assertFalse(plan["exhaustive"])
        sim = simulate_full_gate(plan, self.nonlight, self.light, self.lane_cmds)
        ran_light = [c for c, _ in sim["ran_light"]]
        ran_ci = [c for _, c, _ in sim["ran_ci"]]
        self.assertTrue(any("test_runtime_*.py" in c for c in ran_light))
        self.assertTrue(any("test-gate-self-test-timings.py" in c for c in ran_light))
        self.assertTrue(any("land-train.py --self-test" in c for c in ran_light))
        self.assertTrue(any("main-watch.py --self-test" in c for c in ran_light))
        self.assertTrue(any("test-probe-at-main.py" in c for c in ran_ci))

    def test_workspace_wide_triggers_fail_closed_to_exhaustive(self):
        triggers = (
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            ".github/workflows/ci.yml",
            "scripts/local-gate.sh",
            "scripts/gate-light.py",
            "scripts/land.sh",
            "scripts/land-train.py",
            "vendor/something/lib.rs",
            "unclassified-top/file.txt",
        )
        for trig in triggers:
            with self.subTest(trigger=trig):
                plan = self.plan_for(["crates/fn64-ui/src/lib.rs", trig])
                self.assertTrue(plan["exhaustive"], f"{trig} must force exhaustive")
                sim = simulate_full_gate(plan, self.nonlight, self.light, self.lane_cmds)
                self.assertEqual(sim["skipped_ci"], [])
                self.assertEqual(sim["skipped_light"], [])
                self.assertEqual(sim["skipped_lanes"], [])

    def test_exhaustive_flag_runs_every_step_unconditionally(self):
        plan = self.plan_for(["crates/fn64-ui/src/lib.rs"], force_exhaustive=True, exhaustive_reason="--exhaustive")
        self.assertTrue(plan["exhaustive"])
        sim = simulate_full_gate(plan, self.nonlight, self.light, self.lane_cmds)
        self.assertEqual(len(sim["ran_ci"]), len(self.nonlight))
        self.assertEqual(len(sim["ran_light"]), len(self.light))
        self.assertEqual(len(sim["ran_lanes"]), len(self.lane_cmds))
        self.assertEqual(sim["skipped_ci"], [])
        self.assertEqual(sim["skipped_light"], [])
        self.assertEqual(sim["skipped_lanes"], [])

    def test_empty_diff_fails_closed_to_exhaustive(self):
        plan = self.plan_for([])
        self.assertTrue(plan["exhaustive"])
        self.assertIn("empty diff", plan["reason"])


class GitFailClosedAndReceiptTests(unittest.TestCase):
    def setUp(self):
        for k in GATE_ENV_KEYS:
            os.environ.pop(k, None)
        self.tmp = Path(tempfile.mkdtemp(prefix="fn64-gate-scope-"))
        self.git_env = {
            **os.environ,
            "GIT_AUTHOR_NAME": "t",
            "GIT_AUTHOR_EMAIL": "t@t",
            "GIT_COMMITTER_NAME": "t",
            "GIT_COMMITTER_EMAIL": "t@t",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
        }

    def tearDown(self):
        import shutil
        shutil.rmtree(self.tmp, ignore_errors=True)

    def git(self, cwd: Path, *args: str) -> str:
        r = subprocess.run(["git", *args], cwd=cwd, env=self.git_env, capture_output=True, text=True, check=True)
        return r.stdout.strip()

    def test_missing_origin_main_fails_closed_to_exhaustive(self):
        repo = self.tmp / "no-origin"
        repo.mkdir()
        self.git(repo, "init", "-q", "-b", "main")
        (repo / "README.md").write_text("hi\n")
        self.git(repo, "add", "README.md")
        self.git(repo, "commit", "-qm", "init")

        plan = gl.compute_full_plan(base=None, root=repo)
        self.assertTrue(plan["exhaustive"])
        self.assertIn("origin/main unavailable", plan["reason"])

    def test_staged_unstaged_and_untracked_files_included_in_diff(self):
        bare = self.tmp / "origin.git"
        self.git(self.tmp, "init", "-q", "--bare", "-b", "main", str(bare))
        repo = self.tmp / "work"
        self.git(self.tmp, "clone", "-q", str(bare), str(repo))
        (repo / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/a"]\nresolver = "2"\n')
        (repo / "crates" / "a" / "src").mkdir(parents=True)
        (repo / "crates" / "a" / "Cargo.toml").write_text('[package]\nname = "a"\nversion = "0.1.0"\nedition = "2021"\n')
        (repo / "crates" / "a" / "src" / "lib.rs").write_text("pub fn f() {}\n")
        (repo / "docs").mkdir()
        (repo / "docs" / "a.md").write_text("a\n")
        self.git(repo, "add", ".")
        self.git(repo, "commit", "-qm", "base")
        self.git(repo, "push", "-q", "origin", "main")

        # Empty diff right on origin/main fails closed
        clean_plan = gl.compute_full_plan(base=None, root=repo)
        self.assertTrue(clean_plan["exhaustive"])

        # Committed + staged + unstaged + untracked changes are ALL collected
        (repo / "crates" / "a" / "src" / "lib.rs").write_text("pub fn f() -> u32 { 1 }\n")
        self.git(repo, "add", "crates/a/src/lib.rs")
        self.git(repo, "commit", "-qm", "committed")
        (repo / "docs" / "a.md").write_text("b\n")  # unstaged
        (repo / "docs" / "staged.md").write_text("s\n")
        self.git(repo, "add", "docs/staged.md")
        (repo / "docs" / "untracked.md").write_text("u\n")

        plan = gl.compute_full_plan(base=None, root=repo)
        self.assertFalse(plan["exhaustive"], plan)
        self.assertEqual(
            plan["changed_files"],
            ["crates/a/src/lib.rs", "docs/a.md", "docs/staged.md", "docs/untracked.md"],
        )
        self.assertEqual(plan["seeds"], ["a"])

    def test_scoped_full_receipt_accepted_by_land_train_with_and_without_full_flag(self):
        bare = self.tmp / "receipt-origin.git"
        self.git(self.tmp, "init", "-q", "--bare", "-b", "main", str(bare))
        repo = self.tmp / "receipt-work"
        self.git(self.tmp, "clone", "-q", str(bare), str(repo))
        (repo / "file.txt").write_text("base\n")
        self.git(repo, "add", "file.txt")
        self.git(repo, "commit", "-qm", "base")
        self.git(repo, "push", "-q", "origin", "main")
        (repo / "file.txt").write_text("change\n")
        self.git(repo, "commit", "-qam", "change")

        head = self.git(repo, "rev-parse", "HEAD")
        tree = self.git(repo, "rev-parse", "HEAD^{tree}")
        log_file = self.tmp / "gate.log"
        log_file.write_text("== local gate PASS\n")

        rec = subprocess.run(
            [
                sys.executable,
                str(LAND_TRAIN),
                "record-receipt",
                "--tree",
                tree,
                "--head",
                head,
                "--steps",
                "42",
                "--holder",
                "test-holder",
                "--run-id",
                "20261231T000000-1",
                "--log",
                str(log_file),
                "--scope",
                "full",
                "--crates",
                "",
                "--skipped-lanes=",
            ],
            cwd=repo,
            env=self.git_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(rec.returncode, 0, rec.stderr)

        # Accepted by both normal `has-receipt` and `has-receipt --full`
        for extra in ([], ["--full"]):
            chk = subprocess.run(
                [sys.executable, str(LAND_TRAIN), "has-receipt", "--sha", head, *extra],
                cwd=repo,
                env=self.git_env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(chk.returncode, 0, (extra, chk.stderr))

        # Verify v3 HMAC schema on disk
        receipt_path = repo / ".git" / "fn64-gate-receipts" / tree
        doc = json.loads(receipt_path.read_text())
        self.assertEqual(doc["schema"], "fn64.gate-receipt.v3")
        self.assertEqual(doc["mode"], "full")
        self.assertEqual(doc["exit"], 0)
        self.assertEqual(len(doc["mac"]), 64)
        self.assertNotIn("skipped_lanes", doc)

    def test_local_gate_cli_validation(self):
        # --fast + --exhaustive must fail loudly with exit 2
        r = subprocess.run(
            ["bash", str(LOCAL_GATE), "--fast", "--exhaustive"],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r.returncode, 2)
        self.assertIn("cannot be combined", r.stderr)

        # Invalid FN64_GATE_EXHAUSTIVE must fail loudly with exit 2
        r2 = subprocess.run(
            ["bash", str(LOCAL_GATE), "--full"],
            cwd=ROOT,
            env={**os.environ, "FN64_GATE_EXHAUSTIVE": "maybe"},
            capture_output=True,
            text=True,
        )
        self.assertEqual(r2.returncode, 2)
        self.assertIn("invalid FN64_GATE_EXHAUSTIVE", r2.stderr)

    def test_parallel_light_stream_speed_and_isolation(self):
        log = self.tmp / "parallel.log"
        rc = self.tmp / "parallel.rc"
        cmds = [f"python3 -c 'import time; time.sleep(0.4); print(\"done-{i}\")'" for i in range(3)]
        t0 = time.monotonic()
        code = gl.stream(cmds, log, rc, jobs=3)
        elapsed = time.monotonic() - t0
        self.assertEqual(code, 0)
        self.assertEqual(rc.read_text(), "")
        self.assertLess(elapsed, 1.0, f"3x 0.4s parallel steps should finish well under 1.0s (took {elapsed:.2f}s)")
        text = log.read_text()
        for i in range(3):
            self.assertIn(f"done-{i}", text)

        # Fail-fast stops sibling slow worker promptly
        log2 = self.tmp / "failfast.log"
        rc2 = self.tmp / "failfast.rc"
        cmds2 = [
            "python3 -c 'import time; time.sleep(10)'",
            "python3 -c 'import sys; sys.exit(7)'",
            "echo should-not-run",
        ]
        t0 = time.monotonic()
        code2 = gl.stream(cmds2, log2, rc2, jobs=2)
        elapsed2 = time.monotonic() - t0
        self.assertEqual(code2, 7)
        self.assertLess(elapsed2, 3.0, f"fail-fast did not terminate sibling slow worker (took {elapsed2:.2f}s)")
        self.assertIn("7 python3 -c", rc2.read_text())

    def test_run_lanes_cli_executes_only_scoped_commands_and_records_timings(self):
        fake_bin = self.tmp / "fakebin"
        fake_bin.mkdir()
        calls_file = self.tmp / "cargo-calls.txt"
        for tool in ("cargo", "cargo-hack"):
            p = fake_bin / tool
            p.write_text(
                "#!/bin/sh\n"
                f'echo "$0 $*" >> "{calls_file}"\n'
                'case "$*" in *fail-sentinel*) exit 9 ;; esac\n'
                "exit 0\n"
            )
            p.chmod(0o755)

        crate_dirs, nb_deps, dev_deps, pkg_defaults, unified, manifests = load_real_workspace_graph()
        ui_plan = gl.build_full_plan_from_data(
            ["crates/fn64-ui/src/lib.rs"], crate_dirs, nb_deps, dev_deps, pkg_defaults, unified, manifests
        )
        plan_file = self.tmp / "ui-plan.json"
        plan_file.write_text(json.dumps(ui_plan))
        timings_file = self.tmp / "timings.jsonl"
        count_file = self.tmp / "count.txt"
        env = {
            **os.environ,
            "PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}",
            "FN64_GATE_TIMINGS": str(timings_file),
            "FN64_GATE_RUN_ID": "test-run-1",
            "FN64_GATE_MODE": "full",
        }
        r = subprocess.run(
            [
                sys.executable,
                str(GATE_LIGHT),
                "run-lanes",
                "--plan",
                str(plan_file),
                "--workspace-nextest-ran",
                "--count-out",
                str(count_file),
            ],
            cwd=ROOT,
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
        calls = calls_file.read_text().splitlines()
        # Only fn64-ui feature combos (3) + workspace build (1) + scoped cargo hack (1) = 5 calls
        self.assertEqual(int(count_file.read_text().strip()), len(calls))
        self.assertEqual(len(calls), 5, calls)
        self.assertTrue(any("-p fn64-ui --no-default-features" in c for c in calls))
        self.assertTrue(any("build --workspace --all-targets" in c for c in calls))
        self.assertTrue(any("hack check" in c and "-p fn64-shell -p fn64-ui" in c for c in calls))
        self.assertFalse(any("motion-qualification" in c for c in calls))
        self.assertFalse(any("wasm-extensions" in c for c in calls))
        self.assertFalse(any("recomp-rs" in c for c in calls))
        recs = [json.loads(line) for line in timings_file.read_text().splitlines() if line.strip()]
        self.assertEqual(len(recs), 5)
        self.assertTrue(all(rec["exit"] == 0 and rec["run"] == "test-run-1" for rec in recs))


if __name__ == "__main__":
    unittest.main(verbosity=1)
