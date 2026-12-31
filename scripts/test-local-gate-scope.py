#!/usr/bin/env python3
"""Unit and integration tests for diff-aware `--full` gating, deduplication,
fail-closed triggers, `--exhaustive`, parallel light steps, and HMAC receipt
compatibility in `scripts/local-gate.sh`, `scripts/gate-light.py`,
`scripts/land-train.py`, and `scripts/main-watch.py`."""
from __future__ import annotations

import importlib.util
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
GATE_LIGHT = ROOT / "scripts" / "gate-light.py"
LOCAL_GATE = ROOT / "scripts" / "local-gate.sh"
CI_STEPS = ROOT / "scripts" / "pipeline-ci-steps.py"
FEATURE_LANES = ROOT / "scripts" / "ci-feature-lanes.py"
LAND_TRAIN = ROOT / "scripts" / "land-train.py"
MAIN_WATCH = ROOT / "scripts" / "main-watch.py"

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
mw_mod = load_module("main_watch_mod", MAIN_WATCH)


def load_real_workspace_graph():
    meta = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            cwd=ROOT,
            text=True,
        )
    )
    crate_dirs, nb_deps, dev_deps, pkg_defaults, pkg_graph = gl.workspace_graph_from_metadata(meta, root=ROOT)
    manifests = gl.inspect_standalone_manifests(crate_dirs, root=ROOT)
    return crate_dirs, nb_deps, dev_deps, pkg_defaults, pkg_graph, manifests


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
    ran_standalone: set[str] = set()
    pkg_defaults = plan.get("pkg_default_features", {})
    for fam, cmd in nonlight:
        act, rew, reason = gl.decide_command(
            cmd,
            plan,
            family=fam,
            workspace_nextest_ran=ws_nextest_ran,
            workspace_build_planned=True,
            ran_standalone_defaults=ran_standalone,
        )
        if act == "run" and rew:
            ran_ci.append((fam, rew, reason))
            if rew == "cargo nextest run --workspace":
                ws_nextest_ran = True
            toks = shlex.split(rew)
            if toks[:2] == ["cargo", "nextest"]:
                skey = gl.standalone_default_key(gl.parse_cargo_command(toks), pkg_defaults)
                if skey is not None:
                    ran_standalone.add(skey)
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
            ran_standalone_defaults=ran_standalone,
        )
        if act == "run" and rew:
            ran_lanes.append((lname, rew, reason))
            toks = shlex.split(rew)
            if toks[:2] == ["cargo", "nextest"]:
                skey = gl.standalone_default_key(gl.parse_cargo_command(toks), pkg_defaults)
                if skey is not None:
                    ran_standalone.add(skey)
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
            cls.pkg_graph,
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
            self.pkg_graph,
            self.manifests,
            **kw,
        )

    def test_ui_only_change_sound_dep_closure_and_skips(self):
        """UI change affects fn64-ui + fn64-shell (nb) and fn64-abi (dev).
        - Runs always-on workspace checks + fn64-ui/fn64-shell/fn64-abi affected targets
          (including fn64-shell feature lanes per B3, fn64-abi --all-targets per B4,
          and non-unified standalone passes per B5).
        - Deduplicates the exact duplicate `-p fn64-ui` lane pass after desktop ran it.
        - Skips untouched suites (tools/stage-d, hardware-suite, cpu-runtime, render-wgpu,
          boot/release-harness, discover, heavy Python self-tests, and 32/35 cargo hack crates)."""
        plan = self.plan_for(["crates/fn64-ui/src/lib.rs"])
        self.assertFalse(plan["exhaustive"])
        self.assertEqual(plan["seeds"], ["fn64-ui"])
        self.assertEqual(plan["affected_nb"], ["fn64-shell", "fn64-ui"])
        self.assertEqual(plan["affected_dev"], ["fn64-abi"])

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

        # B3: fn64-shell is a real transitive dependent of fn64-ui -> its feature lanes MUST run
        self.assertTrue(any("motion-qualification" in c for c in ran_lane_cmds))
        self.assertTrue(any("wasm-extensions" in c for c in ran_lane_cmds))
        self.assertTrue(any("field-costs" in c for c in ran_lane_cmds))

        # B4: fn64-abi dev-depends on fn64-ui -> ABI --all-targets clippy & cargo hack MUST run
        self.assertTrue(any("clippy -p fn64-abi --all-targets --features recomp-rs" in c for c in ran_ci_cmds))
        self.assertTrue(any("clippy -p fn64-abi --all-targets --features dynamic-mapped-runtime" in c for c in ran_ci_cmds))
        hack_cmds = [c for c in ran_lane_cmds if c.startswith("cargo hack ")]
        self.assertTrue(any("-p fn64-abi " in c for c in hack_cmds), hack_cmds)
        self.assertTrue(any("-p fn64-shell -p fn64-ui" in c for c in hack_cmds), hack_cmds)
        self.assertFalse(any("--workspace" in c for c in hack_cmds), hack_cmds)
        self.assertFalse(any("fn64-cpu-runtime" in c for c in hack_cmds), hack_cmds)

        # B5: affected packages whose resolved feature graph differs from --workspace stay kept,
        # while the exact duplicate second `-p fn64-ui` lane pass IS deduplicated
        self.assertIn("cargo nextest run -p fn64-ui", ran_ci_cmds)
        self.assertIn("cargo nextest run -p fn64-shell", ran_ci_cmds)
        self.assertIn("cargo build -p fn64-shell -p fn64-app", ran_ci_cmds)
        self.assertIn("cargo nextest run --profile ci -p fn64-ui", skipped_lane_cmds)

        # Untouched heavy suites MUST be skipped
        self.assertTrue(any("tools/stage-d/Cargo.toml" in c for c in skipped_ci_cmds))
        self.assertTrue(any("hardware-suite.py" in c for c in skipped_ci_cmds))
        self.assertTrue(any("fn64-render-wgpu --features host-gpu-tests" in c for c in skipped_ci_cmds))
        self.assertTrue(any("fn64-cpu-runtime" in c for c in skipped_lane_cmds))
        self.assertTrue(any("fn64-boot-harness" in c for c in skipped_lane_cmds))
        self.assertTrue(any("fn64-discover-core" in c for c in skipped_lane_cmds))
        self.assertTrue(any("test_runtime_*.py" in c for c in skipped_light_cmds))
        self.assertTrue(any("test-gate-self-test-timings.py" in c for c in skipped_light_cmds))
        self.assertTrue(any("land-train.py --self-test" in c for c in skipped_light_cmds))

    def test_isolated_leaf_crate_skips_shell_feature_lanes(self):
        """A leaf crate outside fn64-shell's dep graph (fn64-certification) skips motion-qualification,
        wasm-extensions, field-costs, tools/stage-d, hardware-suite, and 34/35 cargo hack crates."""
        plan = self.plan_for(["crates/fn64-certification/src/lib.rs"])
        self.assertFalse(plan["exhaustive"])
        self.assertEqual(plan["affected_nb"], ["fn64-certification"])
        self.assertEqual(plan["affected_dev"], [])
        sim = simulate_full_gate(plan, self.nonlight, self.light, self.lane_cmds)
        skipped_lanes = [c for _, c, _ in sim["skipped_lanes"]]
        skipped_ci = [c for _, c, _ in sim["skipped_ci"]]
        self.assertTrue(any("motion-qualification" in c for c in skipped_lanes))
        self.assertTrue(any("wasm-extensions" in c for c in skipped_lanes))
        self.assertTrue(any("field-costs" in c for c in skipped_lanes))
        self.assertTrue(any("tools/stage-d/Cargo.toml" in c for c in skipped_ci))
        self.assertTrue(any("hardware-suite.py" in c for c in skipped_ci))

    def test_b4_render_reference_edit_triggers_render_wgpu_dev_tests_and_keeps_render_rest(self):
        """B4 + B5: fn64-render-wgpu dev-depends on fn64-render-reference; editing fn64-render-reference
        MUST trigger fn64-render-wgpu's GPU nextest and --all-targets cargo hack (while skipping
        --lib-only clippy on fn64-render-wgpu since it's a dev-only edge), AND MUST retain the
        render-rest default nextest lane (because --workspace enables transitive external features
        like cc/parallel and syn/full that the package-specific selection does not)."""
        plan = self.plan_for(["crates/fn64-render-reference/src/lib.rs"])
        self.assertIn("fn64-render-wgpu", plan["affected_dev"])
        self.assertNotIn("fn64-render-wgpu", plan["affected_nb"])
        sim = simulate_full_gate(plan, self.nonlight, self.light, self.lane_cmds)
        ran_ci = [c for _, c, _ in sim["ran_ci"]]
        skipped_ci = [c for _, c, _ in sim["skipped_ci"]]
        ran_lanes = [c for _, c, _ in sim["ran_lanes"]]
        self.assertTrue(any("fn64-render-wgpu --features host-gpu-tests" in c for c in ran_ci), ran_ci)
        self.assertTrue(any("cargo hack" in c and "-p fn64-render-wgpu" in c for c in ran_lanes), ran_lanes)
        # B5: render-rest default nextest MUST NOT be falsely skipped against --workspace
        self.assertIn(
            "cargo nextest run --profile ci -p fn64-render-ir -p fn64-render -p fn64-render-reference",
            ran_lanes,
        )
        # Strictly --lib clippy on fn64-render-wgpu is NOT triggered by a dev-only edge
        self.assertTrue(any("clippy -p fn64-render-wgpu --lib -- " in c for c in skipped_ci), skipped_ci)

    def test_b5_certification_edit_keeps_non_unified_default_nextest(self):
        """B5: fn64-certification's resolved dependency feature graph differs from --workspace;
        editing fn64-certification MUST still run `cargo nextest run --profile ci -p fn64-certification`."""
        plan = self.plan_for(["crates/fn64-certification/src/lib.rs"])
        self.assertFalse(plan["exhaustive"])
        self.assertEqual(plan["affected_nb"], ["fn64-certification"])
        sim = simulate_full_gate(plan, self.nonlight, self.light, self.lane_cmds)
        ran_lanes = [c for _, c, _ in sim["ran_lanes"]]
        self.assertIn("cargo nextest run --profile ci -p fn64-certification", ran_lanes)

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
        # B3: fn64-shell depends on fn64-abi -> wasm-extensions (which names -p fn64-shell) MUST run!
        self.assertTrue(any("wasm-extensions" in c for c in ran_lane_cmds))

        # Unrelated feature suites still skipped
        self.assertTrue(any("-p fn64-ui --no-default-features" in c for c in skipped_lane_cmds))
        self.assertTrue(any("-p fn64-cpu-runtime --no-default-features" in c for c in skipped_lane_cmds))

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

    def test_tomllib_manifest_parser_handles_single_quotes_targets_and_ignores_lib_path(self):
        """Astra Note #2: standalone manifest parser uses tomllib, handles single quotes and
        [target.*.dependencies], ignores [lib] path, and fails closed on invalid TOML."""
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "crates" / "alpha").mkdir(parents=True)
            (root / "crates" / "beta").mkdir(parents=True)
            (root / "tools" / "good").mkdir(parents=True)
            (root / "tools" / "broken").mkdir(parents=True)
            (root / "tools" / "good" / "Cargo.toml").write_text(
                "[package]\nname = 'good'\nversion = '0.1.0'\n"
                "[lib]\npath = '../../crates/not-a-dep/lib.rs'\n"
                "[dependencies]\nalpha = { path = '../../crates/alpha' }\n"
                "[target.'cfg(unix)'.dev-dependencies]\nbeta = { path = '../../crates/beta' }\n"
            )
            (root / "tools" / "broken" / "Cargo.toml").write_text("not valid = [toml\n")
            cdirs = {"crates/alpha": "alpha", "crates/beta": "beta"}
            found = gl.inspect_standalone_manifests(cdirs, root=root)
            self.assertEqual(found["tools/good/Cargo.toml"], ["alpha", "beta"])
            self.assertEqual(found["tools/broken/Cargo.toml"], ["*"])


class GitFailClosedReceiptAndSoundnessTests(unittest.TestCase):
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

    def test_b6_git_grep_error_128_fails_closed_to_exhaustive(self):
        """B6: git grep returning exit 128 must raise and force exhaustive mode."""
        bare = self.tmp / "grep-origin.git"
        self.git(self.tmp, "init", "-q", "--bare", "-b", "main", str(bare))
        repo = self.tmp / "grep-work"
        self.git(self.tmp, "clone", "-q", str(bare), str(repo))
        (repo / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/a"]\nresolver = "2"\n')
        (repo / "crates" / "a" / "src").mkdir(parents=True)
        (repo / "crates" / "a" / "Cargo.toml").write_text('[package]\nname = "a"\nversion = "0.1.0"\nedition = "2021"\n')
        (repo / "crates" / "a" / "src" / "lib.rs").write_text("pub fn f() {}\n")
        (repo / "scripts").mkdir()
        (repo / "scripts" / "helper.sh").write_text("#!/bin/sh\necho hi\n")
        self.git(repo, "add", ".")
        self.git(repo, "commit", "-qm", "base")
        self.git(repo, "push", "-q", "origin", "main")
        (repo / "scripts" / "helper.sh").write_text("#!/bin/sh\necho hi2\n")

        real_run = subprocess.run

        def fail_grep(cmd, *a, **kw):
            if isinstance(cmd, list) and len(cmd) >= 2 and cmd[0] == "git" and cmd[1] == "grep":
                return subprocess.CompletedProcess(cmd, 128, stdout="", stderr="fatal: simulated grep failure")
            return real_run(cmd, *a, **kw)

        with mock.patch.object(gl.subprocess, "run", side_effect=fail_grep):
            plan = gl.compute_full_plan(base=None, root=repo)
        self.assertTrue(plan["exhaustive"], plan)
        self.assertIn("git grep failed (128)", plan["reason"])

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

        clean_plan = gl.compute_full_plan(base=None, root=repo)
        self.assertTrue(clean_plan["exhaustive"])

        (repo / "crates" / "a" / "src" / "lib.rs").write_text("pub fn f() -> u32 { 1 }\n")
        self.git(repo, "add", "crates/a/src/lib.rs")
        self.git(repo, "commit", "-qm", "committed")
        (repo / "docs" / "a.md").write_text("b\n")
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

    def test_b2_scoped_receipt_accepted_by_land_but_rejected_by_main_watch(self):
        """B2: Real Watch.receipt_for() must reject a diff-scoped `--full` receipt (`exhaustive: false`)
        while land.sh/land-train.py accepts it for landings, and Watch.receipt_for() must accept an
        exhaustive receipt (`exhaustive: true`)."""
        bare = self.tmp / "receipt-origin.git"
        self.git(self.tmp, "init", "-q", "--bare", "-b", "main", str(bare))
        repo = self.tmp / "receipt-work"
        self.git(self.tmp, "clone", "-q", str(bare), str(repo))
        (repo / "scripts").mkdir()
        shutil.copy2(LAND_TRAIN, repo / "scripts" / "land-train.py")
        (repo / "file.txt").write_text("base\n")
        self.git(repo, "add", ".")
        self.git(repo, "commit", "-qm", "base")
        self.git(repo, "push", "-q", "origin", "main")
        (repo / "file.txt").write_text("change\n")
        self.git(repo, "commit", "-qam", "change")

        head = self.git(repo, "rev-parse", "HEAD")
        tree = self.git(repo, "rev-parse", "HEAD^{tree}")
        log_file = self.tmp / "gate.log"
        log_file.write_text("== local gate PASS\n")

        # 1. Record a SCOPED `--full` receipt (`--scope full --scoped`)
        base_rr = [
            sys.executable,
            str(repo / "scripts" / "land-train.py"),
            "record-receipt",
            "--tree",
            tree,
            "--head",
            head,
            "--steps",
            "60",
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
        ]
        r_scoped = subprocess.run([*base_rr, "--scoped"], cwd=repo, env=self.git_env, capture_output=True, text=True)
        self.assertEqual(r_scoped.returncode, 0, r_scoped.stderr)

        receipt_path = repo / ".git" / "fn64-gate-receipts" / tree
        doc = json.loads(receipt_path.read_text())
        self.assertEqual(doc["schema"], "fn64.gate-receipt.v3")
        self.assertEqual(doc["mode"], "full")
        self.assertIs(doc["exhaustive"], False)
        self.assertEqual(len(doc["mac"]), 64)

        # Accepted by land.sh / land-train.py (`has-receipt` and `has-receipt --full`)
        for extra in ([], ["--full"]):
            chk = subprocess.run(
                [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--sha", head, *extra],
                cwd=repo,
                env=self.git_env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(chk.returncode, 0, (extra, chk.stderr))

        # REJECTED by `has-receipt --exhaustive` AND real `Watch.receipt_for()`!
        chk_ex = subprocess.run(
            [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--full", "--exhaustive", "--sha", head],
            cwd=repo,
            env=self.git_env,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(chk_ex.returncode, 0, "scoped receipt must NOT satisfy --exhaustive")
        watcher = mw_mod.Watch(repo)
        self.assertFalse(watcher.receipt_for(head), "real Watch.receipt_for() must NOT skip on a scoped receipt")

        # Tampering `exhaustive` from False -> True MUST fail HMAC!
        tampered = dict(doc, exhaustive=True)
        receipt_path.write_text(json.dumps(tampered, indent=1) + "\n")
        self.assertFalse(watcher.receipt_for(head), "tampered exhaustive flag must fail HMAC")

        # 2. A validly signed legacy v3 receipt LACKING the `exhaustive` field MUST still pass
        #    normal `has-receipt` (for land.sh), but MUST FAIL `has-receipt --full --exhaustive`
        #    and `Watch.receipt_for()`!
        lt_mod = load_module("land_train_b2_mod", repo / "scripts" / "land-train.py")
        train = lt_mod.Train(repo)
        legacy_doc = {k: v for k, v in doc.items() if k not in ("exhaustive", "mac")}
        legacy_doc["mac"] = train.receipt_mac(train.receipt_key(), legacy_doc)
        receipt_path.write_text(json.dumps(legacy_doc, indent=1) + "\n")
        chk_legacy_norm = subprocess.run(
            [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--sha", head],
            cwd=repo,
            env=self.git_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(chk_legacy_norm.returncode, 0, "legacy v3 receipt without exhaustive must still work for land.sh")
        chk_legacy_ex = subprocess.run(
            [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--full", "--exhaustive", "--sha", head],
            cwd=repo,
            env=self.git_env,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(chk_legacy_ex.returncode, 0, "receipt missing explicit exhaustive: true must fail --exhaustive")
        self.assertFalse(watcher.receipt_for(head), "Watch.receipt_for() must reject receipt missing exhaustive: true")

        # 3. Record an EXHAUSTIVE `--full` receipt (no `--scoped`)
        r_ex = subprocess.run(base_rr, cwd=repo, env=self.git_env, capture_output=True, text=True)
        self.assertEqual(r_ex.returncode, 0, r_ex.stderr)
        doc_ex = json.loads(receipt_path.read_text())
        self.assertIs(doc_ex["exhaustive"], True)
        self.assertTrue(watcher.receipt_for(head), "real Watch.receipt_for() MUST accept an exhaustive receipt")

    def test_b7_local_gate_cli_and_watcher_exhaustive_conflicts(self):
        """B7: All exhaustive triggers (CLI, env, and all 3 watcher triggers) reject `--fast` and
        `FN64_GATE_PLAN` with exit 2."""
        cases = [
            (["--fast", "--exhaustive"], {}, "cannot be combined"),
            (["--fast"], {"FN64_GATE_EXHAUSTIVE": "1"}, "cannot be combined"),
            (["--fast"], {"FN64_MAIN_WATCH": "1"}, "cannot be combined"),
            (["--fast"], {"FN64_GATE_CLASS": "watch"}, "cannot be combined"),
            (["--fast", "--holder", "main-watch"], {}, "cannot be combined"),
            (["--exhaustive"], {"FN64_GATE_PLAN": "/tmp/fake-plan.json"}, "cannot be combined"),
            (["--full"], {"FN64_MAIN_WATCH": "1", "FN64_GATE_PLAN": "/tmp/fake-plan.json"}, "cannot be combined"),
            (["--full"], {"FN64_GATE_EXHAUSTIVE": "maybe"}, "invalid FN64_GATE_EXHAUSTIVE"),
        ]
        for args, extra_env, needle in cases:
            with self.subTest(args=args, extra_env=extra_env):
                env = {k: v for k, v in os.environ.items() if k not in ("FN64_GATE_EXHAUSTIVE", "FN64_MAIN_WATCH", "FN64_GATE_CLASS", "FN64_GATE_PLAN")}
                env.update(extra_env)
                r = subprocess.run(["bash", str(LOCAL_GATE), *args], cwd=ROOT, env=env, capture_output=True, text=True)
                self.assertEqual(r.returncode, 2, (r.returncode, r.stderr))
                self.assertIn(needle, r.stderr)

    def test_b8_unstaged_whitespace_check_fails_under_set_e(self):
        """B8: local-gate.sh runs `git diff --check` and `git diff --cached --check` on separate lines
        so `set -e` catches unstaged whitespace/conflict-marker errors."""
        gate_text = LOCAL_GATE.read_text()
        self.assertNotIn("git diff --check && git diff --cached --check", gate_text)
        self.assertIn("  git diff --check\n  git diff --cached --check\n", gate_text)

        repo = self.tmp / "ws-repo"
        repo.mkdir()
        self.git(repo, "init", "-q", "-b", "main")
        (repo / "a.txt").write_text("clean\n")
        self.git(repo, "add", "a.txt")
        self.git(repo, "commit", "-qm", "init")
        (repo / "a.txt").write_text("trailing   \n")  # unstaged whitespace error

        r = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", "git diff --check\ngit diff --cached --check\n"],
            cwd=repo,
            env=self.git_env,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(r.returncode, 0, "unstaged whitespace error must fail under set -e")

    def test_b1_parallel_worker_exception_fails_closed_never_silent_pass(self):
        """B1: If a parallel worker raises (e.g. unwritable log destination) alongside a failing
        command, stream() MUST exit non-zero and NEVER write an empty passing verdict."""
        bad_log_dir = self.tmp / "log-is-a-directory"
        bad_log_dir.mkdir()
        rc = self.tmp / "b1.rc"
        code = gl.stream(
            ["python3 -c 'import sys; sys.exit(5)'", "true", "true"],
            bad_log_dir,
            rc,
            jobs=2,
        )
        self.assertNotEqual(code, 0)
        self.assertTrue(rc.exists())
        self.assertNotEqual(rc.read_text().strip(), "", "worker exception must NEVER produce empty PASS verdict")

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

        crate_dirs, nb_deps, dev_deps, pkg_defaults, pkg_graph, manifests = load_real_workspace_graph()
        # Isolated leaf crate `fn64-certification`: skips motion-qualification, wasm-extensions,
        # field-costs, cpu-runtime, abi, harness, discover, ui; runs fn64-certification non-unified
        # default + workspace build + scoped cargo hack -p fn64-certification!
        leaf_plan = gl.build_full_plan_from_data(
            ["crates/fn64-certification/src/lib.rs"], crate_dirs, nb_deps, dev_deps, pkg_defaults, pkg_graph, manifests
        )
        plan_file = self.tmp / "leaf-plan.json"
        plan_file.write_text(json.dumps(leaf_plan))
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
        self.assertEqual(int(count_file.read_text().strip()), len(calls))
        # fn64-certification non-unified default (1) + workspace build (1) + scoped cargo hack -p fn64-certification (1) = 3 calls
        self.assertEqual(len(calls), 3, calls)
        self.assertTrue(any("-p fn64-certification" in c and "nextest" in c for c in calls))
        self.assertTrue(any("build --workspace --all-targets" in c for c in calls))
        self.assertTrue(any("hack check" in c and "-p fn64-certification" in c for c in calls))
        self.assertFalse(any("motion-qualification" in c for c in calls))
        self.assertFalse(any("wasm-extensions" in c for c in calls))
        self.assertFalse(any("recomp-rs" in c for c in calls))
        recs = [json.loads(line) for line in timings_file.read_text().splitlines() if line.strip()]
        self.assertEqual(len(recs), 3)
        self.assertTrue(all(rec["exit"] == 0 and rec["run"] == "test-run-1" for rec in recs))


if __name__ == "__main__":
    unittest.main(verbosity=1)
