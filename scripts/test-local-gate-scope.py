#!/usr/bin/env python3
"""Unit and integration tests for affected and exhaustive gates, offline scope comparisons,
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
import tomllib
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
PIPELINE_AFFECTED = ROOT / "scripts" / "pipeline-affected.py"
CARGO_SLOT = ROOT / "scripts" / "cargo-slot.sh"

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
pa_mod = load_module("pipeline_affected_mod", PIPELINE_AFFECTED)


class ShellCoverageTests(unittest.TestCase):
    standalone = {"fn64-shell": {"fn64-shell": {"runtime-rom"}, "cpu": {"default"}}}
    group = ["nextest", "run", "--profile", "ci", "-p", "fn64-shell", "-p", "fn64-session"]
    shell_ids = frozenset({("fn64-shell::fn64-shell", "test_boot"), ("fn64-shell::fn64-shell", "test_play")})

    def test_matching_successful_group(self):
        extended = {**self.standalone, "fn64-session": {"fn64-session": {"default"}}}
        with mock.patch.object(lanes_mod, "feature_sets", side_effect=[self.standalone, extended]), \
                mock.patch.object(lanes_mod, "listed_test_ids", return_value=self.shell_ids), \
                mock.patch.object(subprocess, "run") as run:
            self.assertEqual(lanes_mod.finish_shell([self.group]), 0)
            run.assert_not_called()

    def test_missing_or_different_coverage_runs_standalone_and_propagates_failure(self):
        changed = {"fn64-shell": {**self.standalone["fn64-shell"], "cpu": {"default,dev-interpreter"}}}
        default_profile_group = ["nextest", "run", "-p", "fn64-shell", "-p", "fn64-session"]
        for completed, graphs, test_ids in (
            ([], [], []),
            ([default_profile_group], [], []),
            ([self.group + ["-E", "test(one)"]], [], []),
            ([self.group + ["--partition", "hash:1/2"]], [], []),
            ([self.group + ["--test", "integration"]], [], []),
            ([self.group + ["--release"]], [], []),
            ([self.group + ["--cargo-profile", "release"]], [], []),
            ([self.group + ["--target", "x86_64-unknown-linux-gnu"]], [], []),
            ([self.group + ["--no-default-features"]], [], []),
            ([self.group + ["--all-features"]], [], []),
            ([["nextest", "run", "--profile", "custom", "-p", "fn64-shell"]], [], []),
            ([self.group], [self.standalone, changed], []),
            ([self.group], [OSError()], []),
            ([self.group], [self.standalone, self.standalone], [self.shell_ids, frozenset({("fn64-shell::fn64-shell", "test_boot")})]),
            ([self.group], [self.standalone, self.standalone], [frozenset(), frozenset()]),
            ([self.group], [self.standalone, self.standalone], [OSError()]),
        ):
            with self.subTest(completed=completed, graphs=graphs, test_ids=test_ids), \
                    mock.patch.object(lanes_mod, "feature_sets", side_effect=graphs), \
                    mock.patch.object(lanes_mod, "listed_test_ids", side_effect=test_ids), \
                    mock.patch.object(lanes_mod, "record_timing"), mock.patch.object(subprocess, "run") as run:
                run.return_value.returncode = 17
                self.assertEqual(lanes_mod.finish_shell(completed), 17)
                run.assert_called_once_with(["cargo", "nextest", "run", "--profile", "ci", "-p", "fn64-shell"], cwd=ROOT)

        # Also prove the reverse direction: `--profile ci` CANNOT discharge a `default`-profile target.
        with mock.patch.object(lanes_mod, "feature_sets") as fs, \
                mock.patch.object(lanes_mod, "listed_test_ids") as li:
            self.assertFalse(lanes_mod.equivalent_coverage(["nextest", "run", "-p", "fn64-shell"], [self.group]))
            fs.assert_not_called()
            li.assert_not_called()

    def test_local_gate_wires_cover_shell_and_exact_duplicate_suppression(self):
        gate_text = LOCAL_GATE.read_text(encoding="utf-8")
        self.assertIn("--cover-shell", gate_text)
        self.assertIn("--completed-file", gate_text)
        self.assertIn('"$cmd" == "cargo nextest run -p fn64-shell"', gate_text)
        self.assertIn('cmd="cargo nextest run --profile ci -p fn64-ui"', gate_text)

        ui_graph = {"fn64-ui": {"fn64-ui": {"default"}}}
        ui_ids = frozenset({("fn64-ui::fn64-ui", "test_keys")})
        lanes_data = {
            "lanes": [
                {
                    "name": "shell-ui",
                    "local": "full",
                    "commands": [
                        {"args": ["nextest", "run", "-p", "fn64-ui"]},
                        {"args": ["nextest", "run", "-p", "fn64-ui", "--no-default-features"]},
                        {"args": ["nextest", "run", "-p", "fn64-shell", "-p", "fn64-session"]},
                    ],
                }
            ]
        }
        with tempfile.TemporaryDirectory(prefix="fn64-cover-shell-") as td:
            completed_file = Path(td) / "completed.jsonl"
            # Matching `--profile ci` completed UI run discharges shell-ui's `--profile ci` UI run.
            completed_file.write_text(
                json.dumps(["nextest", "run", "--profile", "ci", "-p", "fn64-ui"]) + "\n",
                encoding="utf-8",
            )
            ran_cmds: list[list[str]] = []

            def fake_run(cmd, **kwargs):
                if cmd and cmd[0] == "git":
                    return subprocess.CompletedProcess(cmd, 0, stdout="a" * 40 + "\n", stderr="")
                ran_cmds.append(list(cmd))
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

            def fake_features(flags):
                if "--no-default-features" in flags:
                    return {"fn64-ui": {"fn64-ui": set()}}
                if "fn64-ui" in flags:
                    return ui_graph
                return {**self.standalone, "fn64-session": {"fn64-session": {"default"}}}

            def fake_ids(argv, pkg):
                return ui_ids if pkg == "fn64-ui" else self.shell_ids

            with mock.patch.object(lanes_mod, "feature_sets", side_effect=fake_features), \
                    mock.patch.object(lanes_mod, "listed_test_ids", side_effect=fake_ids), \
                    mock.patch.object(lanes_mod, "record_timing"), \
                    mock.patch.object(subprocess, "run", side_effect=fake_run):
                code = lanes_mod.run_local(
                    lanes_data,
                    fast=False,
                    cover_shell=True,
                    completed_file=str(completed_file),
                )
            self.assertEqual(code, 0)
            self.assertEqual(
                ran_cmds,
                [
                    ["cargo", "nextest", "run", "--profile", "ci", "-p", "fn64-ui", "--no-default-features"],
                    ["cargo", "nextest", "run", "--profile", "ci", "-p", "fn64-shell", "-p", "fn64-session"],
                ],
            )

            # Negative control: a `default`-profile UI run MUST NOT discharge `--profile ci -p fn64-ui`!
            completed_file.write_text(
                json.dumps(["nextest", "run", "-p", "fn64-ui"]) + "\n",
                encoding="utf-8",
            )
            ran_cmds.clear()
            with mock.patch.object(lanes_mod, "feature_sets", side_effect=fake_features), \
                    mock.patch.object(lanes_mod, "listed_test_ids", side_effect=fake_ids), \
                    mock.patch.object(lanes_mod, "record_timing"), \
                    mock.patch.object(subprocess, "run", side_effect=fake_run):
                code2 = lanes_mod.run_local(
                    lanes_data,
                    fast=False,
                    cover_shell=True,
                    completed_file=str(completed_file),
                )
            self.assertEqual(code2, 0)
            self.assertIn(["cargo", "nextest", "run", "--profile", "ci", "-p", "fn64-ui"], ran_cmds)

    def test_cross_package_source_consumers_zero_omissions(self):
        """FN64-623: Every cross-package #[path] / include! / include_str! / include_bytes!
        consumer in the workspace is seeded in pipeline-affected.py (0 omitted across all sites),
        plus syntax-aware fixtures covering raw strings, block comments, inline mods, and fail-closed."""
        meta = manifest_metadata()
        crate_dirs, deps = pa_mod.workspace_graph(meta)
        _, build_deps = pa_mod.workspace_graph(meta, include_dev=False)
        rules = json.loads((ROOT / ".github" / "ci" / "affected-rules.json").read_text())
        full_only = pa_mod.full_only_test_crates(json.loads((ROOT / ".github" / "ci" / "feature-lanes.json").read_text()))
        consumers = pa_mod.cross_package_source_consumers(crate_dirs)

        # Spot-check all 4 named classes from FN64-623
        for target_file, expected_consumer in (
            ("crates/fn64-net/src/room/speculation.rs", "fn64-session"),
            ("crates/fn64-session/tests/support/elf_rom.rs", "fn64-discover"),
            ("crates/fn64-session/tests/support/compressed.rs", "fn64-discover"),
            ("crates/fn64-render-rt64/adapter_source_identity.rs", "fn64-release-harness"),
            ("crates/fn64-certification/examples/rt64_hfr_interpolation_behavior.rs", "fn64-render-rt64"),
        ):
            pl = pa_mod.make_plan(
                [target_file], rules, crate_dirs, deps,
                full_only=full_only, build_deps=build_deps, source_consumers=consumers,
            )
            self.assertEqual(pl["mode"], "affected", (target_file, pl))
            self.assertIn(expected_consumer, pl["seeds"], (target_file, pl))
            self.assertIn(expected_consumer, pl["crates"], (target_file, pl))

        # Editing an unshared file in fn64-certification must NOT falsely pull in fn64-render-rt64.
        leaf_pl = pa_mod.make_plan(
            ["crates/fn64-certification/src/lib.rs"], rules, crate_dirs, deps,
            full_only=full_only, build_deps=build_deps, source_consumers=consumers,
        )
        self.assertNotIn("fn64-render-rt64", leaf_pl["crates"])

        # Exhaustive repo-wide sweep across all tracked .rs files (all 4 constructs).
        tracked_rs = subprocess.check_output(["git", "ls-files", "*.rs"], cwd=ROOT, text=True).splitlines()
        sites = []
        for src_rel in tracked_rs:
            src_owner = pa_mod._owner_crate(src_rel, crate_dirs)
            if not src_owner:
                continue
            src_text = (ROOT / src_rel).read_text(encoding="utf-8", errors="replace")
            for tgt_rel in sorted(pa_mod._scan_rust_includes(src_text, src_rel, crate_dirs)):
                tgt_owner = pa_mod._owner_crate(tgt_rel, crate_dirs)
                if tgt_owner and tgt_owner != src_owner:
                    sites.append((src_rel, src_owner, tgt_rel, tgt_owner))
        self.assertGreaterEqual(len(sites), 29)
        for src_rel, src_owner, tgt_rel, tgt_owner in sites:
            pl = pa_mod.make_plan(
                [tgt_rel], rules, crate_dirs, deps,
                full_only=full_only, build_deps=build_deps, source_consumers=consumers,
            )
            self.assertIn(tgt_owner, pl["crates"], (src_rel, tgt_rel, pl))
            self.assertIn(src_owner, pl["crates"], (src_rel, tgt_rel, pl))

        # Independent temporary git-repo fixtures covering raw strings, block comments,
        # inline-mod #[path] resolution, and fail-closed unresolved dynamic includes!
        git_env = {
            **os.environ,
            "GIT_AUTHOR_NAME": "t",
            "GIT_AUTHOR_EMAIL": "t@t",
            "GIT_COMMITTER_NAME": "t",
            "GIT_COMMITTER_EMAIL": "t@t",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
        }
        fixture_cases = (
            ("raw_include_bytes", 'const B: &[u8] = include_bytes!(r"../../b/src/x.rs");\n'),
            ("comment_include_str", 'const S: &str = include_str!(/* comment */ "../../b/src/x.rs");\n'),
            ("comment_and_newline_before_paren", 'const S: &str = include_str! /* comment */\n("../../b/src/x.rs");\n'),
            ("newline_in_path_attr", '#[path /* comment */\n= "../../b/src/x.rs"]\nmod x;\n'),
            ("raw_path_attr", '#[path = r#"../../b/src/x.rs"#]\nmod x;\n'),
            ("inline_mod_path", 'mod sub {\n    #[path = "../../../b/src/x.rs"]\n    mod x;\n}\n'),
        )
        for label, code_body in fixture_cases:
            with self.subTest(syntax_fixture=label), tempfile.TemporaryDirectory(prefix=f"fn64-inc-{label}-") as td:
                repo = Path(td)
                subprocess.run(["git", "init", "-q", "-b", "main"], cwd=repo, env=git_env, check=True)
                (repo / "crates" / "a" / "src").mkdir(parents=True)
                (repo / "crates" / "b" / "src").mkdir(parents=True)
                (repo / "crates" / "a" / "src" / "lib.rs").write_text(code_body, encoding="utf-8")
                (repo / "crates" / "b" / "src" / "x.rs").write_text("pub fn x() {}\n", encoding="utf-8")
                subprocess.run(["git", "add", "."], cwd=repo, env=git_env, check=True)
                subprocess.run(["git", "commit", "-qm", "init"], cwd=repo, env=git_env, check=True)
                fdirs = {"crates/a": "a", "crates/b": "b"}
                found = pa_mod.cross_package_source_consumers(fdirs, root=repo)
                self.assertEqual(found.get("crates/b/src/x.rs"), {"a"}, (label, found))

        # Unresolved dynamic includes (arbitrary macro OR external env! var, even with commented build.rs) MUST fail closed.
        for dyn_label, dyn_body, build_rs_body in (
            ("macro_expr", "include!(some_macro!());\n", None),
            ("external_env_var", 'const S: &str = include_str!(env!("SHARED_INPUT"));\n', None),
            (
                "commented_build_rs_env",
                'const S: &str = include_str!(env!("SHARED_INPUT"));\n',
                'fn main() {\n    // println!("cargo:rustc-env=SHARED_INPUT=/tmp/x");\n    /* cargo:rustc-env=SHARED_INPUT=1 */\n}\n',
            ),
        ):
            with self.subTest(unresolved=dyn_label), tempfile.TemporaryDirectory(prefix=f"fn64-inc-{dyn_label}-") as td:
                repo = Path(td)
                subprocess.run(["git", "init", "-q", "-b", "main"], cwd=repo, env=git_env, check=True)
                (repo / "crates" / "a" / "src").mkdir(parents=True)
                (repo / "crates" / "a" / "src" / "lib.rs").write_text(dyn_body, encoding="utf-8")
                if build_rs_body is not None:
                    (repo / "crates" / "a" / "build.rs").write_text(build_rs_body, encoding="utf-8")
                subprocess.run(["git", "add", "."], cwd=repo, env=git_env, check=True)
                subprocess.run(["git", "commit", "-qm", "init"], cwd=repo, env=git_env, check=True)
                with self.assertRaises(RuntimeError):
                    pa_mod.cross_package_source_consumers({"crates/a": "a"}, root=repo)

    def test_workspace_filter_requires_active_unfiltered_linux_lane(self):
        command = {"args": ["nextest", "run", "-p", "fn64-shell"]}
        data = {"oses": [], "lanes": [{"commands": [command]}]}
        with mock.patch.object(lanes_mod, "feature_sets", return_value=self.standalone):
            self.assertEqual(lanes_mod.workspace_filter(data), [])
            data["oses"].append("ubuntu-latest")
            self.assertEqual(lanes_mod.workspace_filter(data), ["-E", "not (package(=fn64-shell))"])
            command["args"].extend(["-E", "test(one)"])
            self.assertEqual(lanes_mod.workspace_filter(data), [])

    def test_shared_subtree_preserves_all_configurations_and_excludes_unrelated_roots(self):
        features = lanes_mod.root_features(
            "0|one v1|a\n1|shared v1|b\n2|dep v1|x\n2|dep v1|y\n"
            "0|two v1|c\n1|shared v1|b (*)\n0|three v1|\n")
        self.assertEqual(features["two"], {"two v1": {"c"}, "shared v1": {"b"}, "dep v1": {"x", "y"}})
        self.assertEqual(features["three"], {"three v1": {""}})
        with self.assertRaises(ValueError):
            lanes_mod.root_features("0|one v1|a\n2|dep v1|b")

    def test_light_workers_only_scale_with_auto_budget(self):
        for auto, budget, expected in (("1", "12", 6), ("1", "6", 3), ("0", "12", 3), ("1", "", 3)):
            with mock.patch.dict(os.environ, FN64_BUILD_JOBS_AUTO=auto, CARGO_BUILD_JOBS=budget):
                self.assertEqual(gl.light_jobs(), expected)


def manifest_metadata(root: Path = ROOT) -> dict:
    """The fields used by gate-light, without running Cargo inside the no-build gate."""
    shared = tomllib.loads((root / "Cargo.toml").read_text())["workspace"].get("dependencies", {})
    packages = []
    for directory, name in pa_mod.workspace_graph_from_manifests(root)[0].items():
        path = root / directory / "Cargo.toml"
        manifest = tomllib.loads(path.read_text())
        features = manifest.get("features", {})
        explicit = {edge for edges in features.values() for edge in edges}
        deps = []
        for table in (manifest, *manifest.get("target", {}).values()):
            for section, kind in (("dependencies", "normal"), ("build-dependencies", "build"),
                                  ("dev-dependencies", "dev")):
                for alias, value in table.get(section, {}).items():
                    spec = value if isinstance(value, dict) else {}
                    base = shared.get(alias) if spec.get("workspace") else None
                    if isinstance(base, dict):
                        extra = base.get("features", []) + spec.get("features", [])
                        spec = {**base, **spec, "features": extra}
                    if spec.get("optional") and f"dep:{alias}" not in explicit:
                        features.setdefault(alias, [f"dep:{alias}"])
                    deps.append({"name": spec.get("package", alias), "kind": kind,
                                 "rename": alias if "package" in spec else None, "path": spec.get("path"),
                                 "features": spec.get("features", []), "optional": spec.get("optional", False),
                                 "uses_default_features": spec.get("default-features", True)})
        packages.append({"name": name, "manifest_path": str(path), "features": features, "dependencies": deps})
    return {"packages": packages}


def offline_metadata(root: Path):
    """Keep plan construction and Git plumbing live while replacing only Cargo metadata."""
    run = subprocess.run

    def fixture_run(cmd, *args, **kwargs):
        if cmd[:2] == ["cargo", "metadata"]:
            return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(manifest_metadata(root)))
        return run(cmd, *args, **kwargs)

    return mock.patch.object(subprocess, "run", side_effect=fixture_run)


def load_real_workspace_graph():
    meta = manifest_metadata()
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
        """UI change affects fn64-ui + fn64-shell (nb) and fn64-render-conformance (dev).
        - Runs always-on workspace checks + fn64-ui/fn64-shell/fn64-render-conformance affected targets
          (including fn64-shell feature lanes per B3, fn64-render-conformance --all-targets per B4,
          and non-unified standalone passes per B5).
        - Deduplicates the exact duplicate `-p fn64-ui` lane pass after desktop ran it.
        - Skips untouched suites (tools/stage-d, hardware-suite, cpu-runtime, render-wgpu,
          boot/release-harness, discover, heavy Python self-tests, and 32/35 cargo hack crates)."""
        plan = self.plan_for(["crates/fn64-ui/src/lib.rs"])
        self.assertFalse(plan["exhaustive"])
        self.assertEqual(plan["seeds"], ["fn64-ui"])
        self.assertEqual(plan["affected_nb"], ["fn64-shell", "fn64-ui"])
        self.assertEqual(plan["affected_dev"], ["fn64-render-conformance"])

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
        self.assertIn("python3 scripts/lint-unsafe-safety.py --self-test", ran_light_cmds)
        self.assertIn("python3 scripts/lint-unsafe-safety.py", ran_light_cmds)
        self.assertIn("python3 scripts/check-sanitizers.py --self-test", ran_light_cmds)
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

        # B4: UI changes reach conformance through a dev edge, leaving ABI-only commands out.
        self.assertFalse(any("clippy -p fn64-abi" in c for c in ran_ci_cmds))
        self.assertTrue(any("fn64-render-conformance --test abi_render" in c for c in ran_lane_cmds))
        hack_cmds = [c for c in ran_lane_cmds if c.startswith("cargo hack ")]
        self.assertTrue(any("-p fn64-render-conformance " in c for c in hack_cmds), hack_cmds)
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
        self.assertFalse(any("land-train.py --self-test" in c for c in ran_light_cmds))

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
        self.assertFalse(any("land-train.py --self-test" in c for c in ran_light))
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
        self.git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")
        (repo / "scripts" / "helper.sh").write_text("#!/bin/sh\necho hi2\n")

        real_run = subprocess.run

        def fail_grep(cmd, *a, **kw):
            if isinstance(cmd, list) and len(cmd) >= 2 and cmd[0] == "git" and cmd[1] == "grep":
                return subprocess.CompletedProcess(cmd, 128, stdout="", stderr="fatal: simulated grep failure")
            return real_run(cmd, *a, **kw)

        with mock.patch.object(gl.subprocess, "run", side_effect=fail_grep), offline_metadata(repo):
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
        self.git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")

        with offline_metadata(repo):
            clean_plan = gl.compute_full_plan(base=None, root=repo)
        self.assertTrue(clean_plan["exhaustive"])

        (repo / "crates" / "a" / "src" / "lib.rs").write_text("pub fn f() -> u32 { 1 }\n")
        self.git(repo, "add", "crates/a/src/lib.rs")
        self.git(repo, "commit", "-qm", "committed")
        (repo / "docs" / "a.md").write_text("b\n")
        (repo / "docs" / "staged.md").write_text("s\n")
        self.git(repo, "add", "docs/staged.md")
        (repo / "docs" / "untracked.md").write_text("u\n")

        with offline_metadata(repo):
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
            (["--fast", "--full"], {}, "cannot be combined"),
            (["--full"], {"FN64_GATE_PLAN": "/tmp/fake-plan.json"}, "cannot be combined"),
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


class NonRustGateScopeAndSccacheTests(unittest.TestCase):
    """Pin fast non-Rust gate routing in pipeline-affected.py/local-gate.sh, receipt
    compatibility, and fail-open sccache auto-wiring in scripts/cargo-slot.sh."""

    @classmethod
    def setUpClass(cls):
        for k in GATE_ENV_KEYS:
            os.environ.pop(k, None)
        meta = manifest_metadata()
        cls.crate_dirs, cls.deps = pa_mod.workspace_graph(meta)
        cls.consumers = pa_mod.cross_package_source_consumers(cls.crate_dirs)
        _, cls.build_deps = pa_mod.workspace_graph(meta, include_dev=False)
        cls.rules = json.loads((ROOT / ".github" / "ci" / "affected-rules.json").read_text())
        cls.full_only = pa_mod.full_only_test_crates(json.loads((ROOT / ".github" / "ci" / "feature-lanes.json").read_text()))
        cls.nonlight, cls.light, cls.lanes = load_all_real_steps()

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="fn64-nonrust-sccache-"))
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

    def make_real_plan(self, files: list[str]) -> dict:
        return pa_mod.make_plan(files, self.rules, self.crate_dirs, self.deps,
                                full_only=self.full_only, build_deps=self.build_deps,
                                source_consumers=self.consumers)

    def selected(self, pl):
        commands = self.nonlight + [("light", c) for c in self.light] + self.lanes
        return [out for family, cmd in commands if (out := pa_mod.rewrite(cmd, pl, family))]

    def test_renderer_keeps_policy_and_real_consumers(self):
        path = "crates/fn64-render-wgpu/src/lib.rs"
        with mock.patch.object(pa_mod, "changed_files", return_value=[path]), offline_metadata(ROOT):
            pl = pa_mod.plan("HEAD", False)
        self.assertEqual(pl["crates"], [
            "fn64-render-conformance", "fn64-render-wgpu", "fn64-rt64-characterization",
            "fn64-session", "fn64-shell",
        ])
        self.assertEqual(pl["mode"], "affected")
        ran = self.selected(pl)
        render_tests = [c for c in ran if "fn64-render-conformance --test abi_render" in c]
        self.assertTrue(any("--features" not in c for c in render_tests), render_tests)
        self.assertTrue(any("dynamic-mapped-runtime,issue-clock-test" in c for c in render_tests), render_tests)
        self.assertTrue(all("--test determinism_gate --test session_teardown" in c for c in render_tests))
        self.assertTrue(any("field-costs" in c and "fn64-render-conformance" in c for c in ran))
        for lint in ("lint-docs", "lint-unsafe-safety", "lint-guest-panics", "lint-hot-path-env",
                     "lint-per-rom", "lint-clean-room-names", "knob-registry", "check-save-format"):
            self.assertIn(f"python3 scripts/{lint}.py", ran)
        for cmd in ("python3 scripts/ci-feature-lanes.py lint", "python3 scripts/land-train.py --check-map",
                    "python3 scripts/flagship-card.py", "cargo deny check"):
            self.assertIn(cmd, ran)
        for prefix, excluded in (("cargo clippy -p", set()), ("cargo nextest run -p", set(pl["test_skip"]))):
            args = shlex.split(next(c for c in ran if c.startswith(prefix)))
            self.assertEqual({b for a, b in zip(args, args[1:]) if a == "-p"}, set(pl["crates"]) - excluded)
        for needle in ("hardware-suite.py --package", "motion-qualification", "tools/stage-d/Cargo.toml",
                       "tools/corpus-reel/Cargo.toml", "crates/fn64-shell/play/Cargo.toml"):
            self.assertTrue(any(needle in c for c in ran), needle)
        for needle in ("cargo hack", "wasm-extensions", "scripts/test-gate-", "test-sync-main", "test-probe-at-main",
                       "test-land-train", "test-flagship-card", "main-watch.py --self-test", "test_runtime_",
                       "tools/corpus-ledger", "-s tools/corpus-reel", "-s tools/stage-d", "tools/motion-metal",
                       "scripts/check-tool-workspaces.sh"):
            self.assertFalse(any(needle in c for c in ran), needle)
        self.assertEqual(set(pl["needed"]), {f"tools/{name}/Cargo.toml" for name in
                         ("android-poc", "stage-d", "corpus-reel", "k10-probe")} | {"crates/fn64-shell/play/Cargo.toml"})
        plan = self.tmp / "plan"
        plan.write_text(json.dumps(pl))
        background = subprocess.run([sys.executable, str(PIPELINE_AFFECTED), "filter-light", "--plan", str(plan)],
                                    input="\n".join(self.light), text=True, capture_output=True, check=True)
        self.assertEqual(background.stdout.splitlines(), [c for c in self.light if c in ran])

    def test_path_ownership_and_exhaustive_backstop(self):
        full = pa_mod.plan(None, True)
        self.assertEqual(self.selected(full), [c for _, c in self.nonlight] + self.light + [c for _, c in self.lanes])
        for path in ("Cargo.toml", "Cargo.lock", ".github/ci/feature-lanes.json", "scripts/ci-feature-lanes.py"):
            self.assertEqual(self.selected(self.make_real_plan([path])), self.selected(full), path)
        for crate in ("fn64-abi", "fn64-session", "fn64-save-format"):
            ran = self.selected(self.make_real_plan([f"crates/{crate}/src/lib.rs"]))
            self.assertTrue(any("tools/stage-d/Cargo.toml" in c for c in ran), crate)
            self.assertTrue(any("motion-qualification" in c for c in ran), crate)
            self.assertFalse(any("wasm-extensions" in c for c in ran), crate)
        for crate in ("fn64-shell", "fn64-extension-host"):
            ran = self.selected(self.make_real_plan([f"crates/{crate}/src/lib.rs"]))
            self.assertTrue(any("wasm-extensions" in c for c in ran), crate)
        ui = self.make_real_plan(["crates/fn64-ui/src/lib.rs"])
        self.assertIn("fn64-render-conformance", ui["crates"])
        self.assertNotIn("fn64-abi", ui["crates"])
        self.assertNotIn("tools/stage-d/Cargo.toml", ui["needed"])
        self.assertIn("crates/fn64-shell/play/Cargo.toml", ui["needed"])
        leaf = self.selected(self.make_real_plan(["crates/fn64-certification/src/lib.rs"]))
        self.assertFalse(any("motion-qualification" in c or "manifest-path" in c or "check-tool-workspaces" in c for c in leaf))
        for path in ("tools/corpus-reel/src/lib.rs", "tools/corpus-ledger/nightly.py", "crates/fn64-abi/Cargo.toml"):
            ran = self.selected(self.make_real_plan([path]))
            self.assertIn("scripts/check-tool-workspaces.sh", ran)
            if path.startswith("tools/"):
                self.assertIn("python3 tools/corpus-ledger/test_nightly.py", ran)
                self.assertTrue(any("-s tools/corpus-reel" in c for c in ran))
            else:
                self.assertEqual(sum(c.startswith("cargo hack ") for c in ran), 3)

    def test_scheduled_and_owned_faults(self):
        workflow = (ROOT / ".github/workflows/scheduled-main.yml").read_text()
        for text in ("uses: ./.github/workflows/ci.yml", "uses: ./.github/workflows/portable-tests.yml",
                     "run: python3 scripts/test-local-gate-scope.py", "needs: [ci, portable, sanitizers]",
                     "if: ${{ always() }}", "run: python3 scripts/ci-scheduled-report.py"):
            self.assertIn(text, workflow)
        data = lanes_mod.load()
        required = [shlex.join(["cargo", *args]) for cell in lanes_mod.matrix(data, "required")
                    for lane in data["lanes"] if lane["name"] == cell["lane"] for cmd in lane["commands"]
                    for args in lanes_mod.plan_command(cmd, cell["os"], False, cell["shard"])]
        ci = [c for _, c in self.nonlight] + self.light
        full = self.selected(pa_mod.plan(None, True))
        reporter = load_module("scheduled", ROOT / "scripts/ci-scheduled-report.py")
        for needle, owner, job in (
            ("cargo hack", "crates/fn64-shell/Cargo.toml", "portable / feature-build"),
            ("test-sync-main.py", "scripts/sync-main.sh", "ci / scripts"),
            ("check-tool-workspaces.sh", "tools/stage-d/src/lib.rs", "ci / lint"),
            ("test_runtime_", "scripts/runtime.py", "ci / scripts"),
            ("motion-qualification", "crates/fn64-session/src/lib.rs", "portable / shell-ui"),
            ("wasm-extensions", "crates/fn64-extension-host/src/lib.rs", "portable / shell-ui"),
            ("-s tools/corpus-reel", "tools/corpus-reel/reel.py", "ci / scripts"),
            ("tools/corpus-ledger/test_nightly", "tools/corpus-ledger/nightly.py", "ci / scripts"),
        ):
            with self.subTest(check=needle):
                self.assertTrue(any(needle in c for c in ci + required))
                self.assertTrue(any(needle in c for c in full))
                self.assertTrue(any(needle in c for c in self.selected(self.make_real_plan([owner]))))
                failed = [{"jobs": [{"name": job, "conclusion": "failure"}]}]
                with (mock.patch.dict(os.environ, GITHUB_REPOSITORY="fixture/repo", GITHUB_RUN_ID="7"),
                      mock.patch.object(reporter, "gh", side_effect=[json.dumps(failed), "[]", "fixture"]) as gh,
                      mock.patch("builtins.print")):
                    self.assertEqual(reporter.run(), 0)
                    self.assertEqual(gh.call_args.args[:2], ("issue", "create"))
                    self.assertIn(job, gh.call_args.args[-1])

        # Run a real light-stream failure in a temporary checkout, with no repository writes.
        (self.tmp / "scripts").mkdir()
        for script in ("gate-timings.py", "gate_measure.py"):
            shutil.copy2(ROOT / "scripts" / script, self.tmp / "scripts")
        (self.tmp / "scripts/test-sync-main.py").write_text("raise SystemExit(19)\n")
        for pl in (self.make_real_plan(["scripts/sync-main.sh"]), pa_mod.plan(None, True)):
            cmd = "python3 scripts/test-sync-main.py"
            steps = [c for c in self.selected(pl) if c == cmd]
            rc = self.tmp / "rc"
            with mock.patch.object(gl, "ROOT", self.tmp):
                self.assertEqual(gl.stream(steps, self.tmp / "log", rc), 19)
            self.assertEqual(rc.read_text().strip(), f"19 {cmd}")

    def test_strictly_non_rust_diffs_route_to_fast_non_rust_scope(self):
        cases = (
            [".github/workflows/ci.yml"],
            ["scripts/local-gate.sh", "scripts/pipeline-affected.py", "scripts/cargo-slot.sh"],
            ["scripts/test_runtime_handoff.py", "scripts/test-local-gate-scope.py", "docs/CI.md"],
            ["README.md", "docs/PIPELINE.md", ".github/workflows/portable-tests.yml"],
        )
        for files in cases:
            with self.subTest(files=files):
                pl = self.make_real_plan(files)
                self.assertEqual(pl["mode"], "non-rust", pl)
                self.assertEqual(pl["crates"], [])

        nr_plan = self.make_real_plan([".github/workflows/ci.yml", "scripts/test_runtime_handoff.py"])
        kept_nonlight = []
        skipped_nonlight = []
        for fam, cmd in self.nonlight:
            rew = pa_mod.rewrite(cmd, nr_plan, fam)
            if rew is None:
                skipped_nonlight.append(cmd)
            else:
                kept_nonlight.append(rew)

        # Zero Cargo / tool-workspace / hardware-suite commands survive non-rust rewrite
        self.assertFalse(any(c.startswith("cargo ") for c in kept_nonlight), kept_nonlight)
        self.assertNotIn("scripts/check-tool-workspaces.sh", kept_nonlight)
        self.assertFalse(any("hardware-suite.py --package" in c for c in kept_nonlight), kept_nonlight)
        self.assertIn("cargo nextest run --workspace", skipped_nonlight)
        self.assertIn("cargo clippy --workspace --all-targets -- -D warnings -A clippy::all", skipped_nonlight)
        self.assertIn("scripts/check-tool-workspaces.sh", skipped_nonlight)

        # Core Python lints and script test suites MUST remain active
        self.assertIn("python3 scripts/lint-docs.py", kept_nonlight)
        self.assertIn("python3 scripts/pipeline-affected.py --self-test", kept_nonlight)
        light_set = set(self.light)
        for expected in (
            "python3 scripts/lint-clean-room-names.py",
            "python3 scripts/lint-per-rom.py",
            "python3 scripts/knob-registry.py",
            "python3 scripts/test-land-train.py",
            "python3 scripts/test-sync-main.py",
            "python3 scripts/test-pipeline-slot-jobs.py",
            "python3 scripts/test-gate-self-test-timings.py",
            "python3 scripts/main-watch.py --self-test",
            "python3 scripts/parallel-unittest.py -s scripts -p 'test_runtime_*.py'",
        ):
            self.assertIn(expected, light_set)
            self.assertEqual(pa_mod.rewrite(expected, nr_plan, "light"), expected)

        # local-gate.sh explicitly invokes test-local-gate-scope.py in non-rust mode
        gate_text = LOCAL_GATE.read_text()
        self.assertIn("python3 scripts/test-local-gate-scope.py", gate_text)

    def test_rust_cargo_c_shader_vendor_and_crate_referenced_diffs_never_use_non_rust(self):
        must_require_rust = (
            ["crates/fn64-ui/src/lib.rs"],
            ["Cargo.toml"],
            ["Cargo.lock"],
            ["rust-toolchain.toml"],
            ["deny.toml"],
            ["docs/compat.toml"],
            ["docs/MOD-PROFILES.md"],
            ["docs/rt64/inventory.json"],
            ["docs/samples/aot-shell-driver.rs"],
            ["docs/samples/aot-build-report.jsonl"],
            ["scripts/hardware-suite.py"],
            ["scripts/macos-game-launcher.m"],
            ["scripts/fn64-pack.py"],
            ["scripts/memory-guard.zsh"],
            ["scripts/check-nmr-surface.py"],
            [".github/ci/feature-lanes.json"],
            [".github/ci/affected-rules.json"],
            ["vendor/third_party/foo.c"],
            ["shader.wgsl"],
            ["include/foo.h"],
            ["examples/oot-boot/src/lib.rs"],
            ["tools/stage-d/src/main.rs"],
            [],
        )
        for files in must_require_rust:
            with self.subTest(files=files):
                pl = self.make_real_plan(files)
                self.assertNotEqual(pl["mode"], "non-rust", f"{files} must NOT take fast non-rust gate: {pl}")

        # Mixed workflow + Rust change MUST escalate to full Rust gate
        mixed = self.make_real_plan([".github/workflows/ci.yml", "crates/fn64-ui/src/lib.rs"])
        self.assertEqual(mixed["mode"], "full", mixed)

        # Explicit --full MUST always return full regardless of branch diff
        forced = pa_mod.plan(base=None, force_full=True)
        self.assertEqual(forced["mode"], "full", forced)

    def test_non_rust_receipt_accepted_by_land_rejected_by_main_watch_and_new_rust_tree(self):
        bare = self.tmp / "nr-origin.git"
        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(bare)], env=self.git_env, check=True)
        repo = self.tmp / "nr-work"
        subprocess.run(["git", "clone", "-q", str(bare), str(repo)], env=self.git_env, check=True)
        (repo / "scripts").mkdir()
        shutil.copy2(LAND_TRAIN, repo / "scripts" / "land-train.py")
        (repo / "docs").mkdir()
        (repo / "docs" / "CI.md").write_text("base\n")
        subprocess.run(["git", "add", "."], cwd=repo, env=self.git_env, check=True)
        subprocess.run(["git", "commit", "-qm", "base"], cwd=repo, env=self.git_env, check=True)
        subprocess.run(["git", "push", "-q", "origin", "main"], cwd=repo, env=self.git_env, check=True)

        # Non-Rust commit gets the exact receipt shape local-gate.sh records for non-rust mode
        (repo / "docs" / "CI.md").write_text("non-rust update\n")
        subprocess.run(["git", "commit", "-qam", "docs update"], cwd=repo, env=self.git_env, check=True)
        nr_head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, env=self.git_env, text=True).strip()
        nr_tree = subprocess.check_output(["git", "rev-parse", "HEAD^{tree}"], cwd=repo, env=self.git_env, text=True).strip()
        log_file = self.tmp / "nr-gate.log"
        log_file.write_text("== gate scope: non-rust: 1 changed files\n== local gate PASS\n")

        rec = subprocess.run(
            [
                sys.executable,
                str(repo / "scripts" / "land-train.py"),
                "record-receipt",
                "--tree", nr_tree,
                "--head", nr_head,
                "--steps", "48",
                "--holder", "nr-test",
                "--run-id", "20270101T000000-1",
                "--log", str(log_file),
                "--scope", "full",
                "--scoped",
                "--non-rust",
                "--crates", "",
                "--skipped-lanes=",
            ],
            cwd=repo,
            env=self.git_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(rec.returncode, 0, rec.stderr)

        receipt_path = repo / ".git" / "fn64-gate-receipts" / nr_tree
        doc = json.loads(receipt_path.read_text())
        self.assertIs(doc["non_rust"], True)
        self.assertIs(doc["exhaustive"], False)

        # Plain land.sh accepts the non-rust receipt
        chk = subprocess.run(
            [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--sha", nr_head],
            cwd=repo,
            env=self.git_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(chk.returncode, 0, chk.stderr)

        # land.sh --full (`has-receipt --full`) MUST reject a non-rust receipt!
        chk_full = subprocess.run(
            [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--full", "--sha", nr_head],
            cwd=repo,
            env=self.git_env,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(chk_full.returncode, 0, "non-rust receipt must NOT satisfy has-receipt --full")

        # has-receipt --exhaustive and main-watch MUST reject it too
        chk_ex = subprocess.run(
            [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--exhaustive", "--sha", nr_head],
            cwd=repo,
            env=self.git_env,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(chk_ex.returncode, 0, "non-rust receipt must NOT satisfy has-receipt --exhaustive")
        watcher = mw_mod.Watch(repo)
        self.assertFalse(watcher.receipt_for(nr_head))

        # Tampering non_rust True -> False MUST fail HMAC!
        tampered = dict(doc, non_rust=False)
        receipt_path.write_text(json.dumps(tampered, indent=1) + "\n")
        chk_tampered = subprocess.run(
            [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--full", "--sha", nr_head],
            cwd=repo,
            env=self.git_env,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(chk_tampered.returncode, 0, "tampered non_rust flag must fail HMAC")
        receipt_path.write_text(json.dumps(doc, indent=1) + "\n")

        # Subsequent Rust commit has a new tree and MUST NOT reuse the non-rust receipt
        (repo / "lib.rs").write_text("pub fn x() {}\n")
        subprocess.run(["git", "add", "lib.rs"], cwd=repo, env=self.git_env, check=True)
        subprocess.run(["git", "commit", "-qm", "rust change"], cwd=repo, env=self.git_env, check=True)
        rs_head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, env=self.git_env, text=True).strip()
        chk_rs = subprocess.run(
            [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--sha", rs_head],
            cwd=repo,
            env=self.git_env,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(chk_rs.returncode, 0, "Rust commit must not inherit non-rust receipt")

    def test_cargo_slot_sccache_wiring_fail_open_and_overrides(self):
        fake_with = self.tmp / "bin-with-sccache"
        fake_without = self.tmp / "bin-without-sccache"
        fake_with.mkdir()
        fake_without.mkdir()

        cargo_stub = (
            "#!/bin/sh\n"
            'printf "WRAPPER=%s\\nDIR=%s\\nSIZE=%s\\n" '
            '"${RUSTC_WRAPPER-<unset>}" "${SCCACHE_DIR-<unset>}" "${SCCACHE_CACHE_SIZE-<unset>}"\n'
        )
        for d in (fake_with, fake_without):
            c = d / "cargo"
            c.write_text(cargo_stub)
            c.chmod(0o755)
        fake_sccache = fake_with / "sccache"
        fake_sccache.write_text("#!/bin/sh\nexit 0\n")
        fake_sccache.chmod(0o755)

        def run_cargo_slot(path_dir: Path, args: list[str], extra_env: dict[str, str] | None = None) -> dict[str, str]:
            # Minimal PATH: only the stub dir + /usr/bin:/bin so host /opt/homebrew/bin/sccache never leaks in.
            env = {
                "HOME": str(self.tmp / "home"),
                "XDG_CACHE_HOME": str(self.tmp / "xdg"),
                "PATH": f"{path_dir}:/usr/bin:/bin",
                "FN64_BUILD_SLOT": "off",
                "CARGO_TARGET_DIR": str(self.tmp / "target"),
            }
            if extra_env:
                env.update(extra_env)
            r = subprocess.run(["bash", str(CARGO_SLOT), *args], cwd=ROOT, env=env, capture_output=True, text=True)
            self.assertEqual(r.returncode, 0, r.stderr + r.stdout)
            return dict(line.split("=", 1) for line in r.stdout.strip().splitlines() if "=" in line)

        # 1. Auto-enables when sccache is on PATH
        got = run_cargo_slot(fake_with, ["check", "-p", "fn64-diag"])
        self.assertEqual(got["WRAPPER"], str(fake_sccache))
        self.assertNotEqual(got["DIR"], "<unset>")
        self.assertEqual(got["SIZE"], "40G")

        # 2. Fails open cleanly when sccache is absent
        got_absent = run_cargo_slot(fake_without, ["check", "-p", "fn64-diag"])
        self.assertEqual(got_absent["WRAPPER"], "<unset>")
        self.assertEqual(got_absent["DIR"], "<unset>")

        # 3. FN64_SCCACHE=off explicitly clears RUSTC_WRAPPER="" (bypassing global ~/.cargo/config.toml)
        got_off = run_cargo_slot(fake_with, ["check", "-p", "fn64-diag"], {"FN64_SCCACHE": "off"})
        self.assertEqual(got_off["WRAPPER"], "")

        # 4. Preserves caller RUSTC_WRAPPER and CARGO_BUILD_RUSTC_WRAPPER (both custom and explicit empty)
        got_custom = run_cargo_slot(fake_with, ["check"], {"RUSTC_WRAPPER": "/custom/wrapper"})
        self.assertEqual(got_custom["WRAPPER"], "/custom/wrapper")
        got_empty = run_cargo_slot(fake_with, ["check"], {"RUSTC_WRAPPER": ""})
        self.assertEqual(got_empty["WRAPPER"], "")
        got_cargo_wrap = run_cargo_slot(fake_with, ["check"], {"CARGO_BUILD_RUSTC_WRAPPER": "/custom/cargo-wrap"})
        self.assertEqual(got_cargo_wrap["WRAPPER"], "<unset>")
        got_cargo_wrap_empty = run_cargo_slot(fake_with, ["check"], {"CARGO_BUILD_RUSTC_WRAPPER": ""})
        self.assertEqual(got_cargo_wrap_empty["WRAPPER"], "<unset>")

        # 5. Preserves explicit SCCACHE_DIR and SCCACHE_CACHE_SIZE
        got_cfg = run_cargo_slot(
            fake_with, ["check"], {"SCCACHE_DIR": "/tmp/custom-sc", "SCCACHE_CACHE_SIZE": "16G"}
        )
        self.assertEqual(got_cfg["DIR"], "/tmp/custom-sc")
        self.assertEqual(got_cfg["SIZE"], "16G")

        # 6. Cross-compile / xwin safety: does not force RUSTC_WRAPPER
        got_xwin = run_cargo_slot(fake_with, ["xwin", "check", "--target", "x86_64-pc-windows-msvc"])
        self.assertEqual(got_xwin["WRAPPER"], "<unset>")
        got_win = run_cargo_slot(fake_with, ["check", "--target", "x86_64-pc-windows-msvc"])
        self.assertEqual(got_win["WRAPPER"], "<unset>")
        got_env_win = run_cargo_slot(fake_with, ["check"], {"CARGO_BUILD_TARGET": "x86_64-pc-windows-msvc"})
        self.assertEqual(got_env_win["WRAPPER"], "<unset>")


if __name__ == "__main__":
    unittest.main(verbosity=1)
