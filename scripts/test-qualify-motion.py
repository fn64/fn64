#!/usr/bin/env python3
"""Self-tests for Slice 1F motion qualification harness (`qualify-motion.py` & `tools/motion-metal`).

Verifies:
1. All 11 built-in negative-control mutation proofs in `tools/motion-metal`
   fail their exact intended detectors (including Mutation 9 feeding a real
   dropped row through `import_xctrace_dir`).
2. `qualify-motion.py` rejects external ROM/patch flags and non-empty `--out`
   directories loudly (exit 2).
3. `verify_subreceipt` passes on a valid receipt bundle (with unit-test passing
   Metal cadence + visual pixel fixtures across 20/30/60 Hz and non-overlapping
   timestamps) and FAILS CLOSED on:
   - forged `passed: true` on failing raw midpoint (`150 px` screen LERP)
   - missing required rate (only 30/60 Hz instead of full 5 rates)
   - tampered raw artifact SHA-256
   - mismatched `binary_sha256`
   - dirty git manifest (`git_dirty: true`)
   - altered threshold policy SHA-256
   - stale git revision
   - unqualified Metal environment receipt
   - unknown manifest schema
   - failing Metal cadence trace (16.67 ms stall)
   - copied/overlapping Metal run timestamps
   - missing or failing `visual-flight.json` pixel analysis
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

os.environ.setdefault("FN64_BUILD_SLOT", "off")

REPO_ROOT = Path(__file__).resolve().parent.parent
QUALIFY_SCRIPT = REPO_ROOT / "scripts" / "qualify-motion.py"


def load_qualify_module():
    spec = importlib.util.spec_from_file_location("qualify_motion", QUALIFY_SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def write_json(path: Path, obj: object) -> str:
    text = json.dumps(obj, indent=2, sort_keys=True) + "\n"
    path.write_text(text, encoding="utf-8")
    return sha256_file(path)


def make_passing_metal_trace(run_id: str, rate_hz: int, base_ns: int, n: int = 120) -> dict:
    slots = []
    for i in range(n):
        disp = base_ns + (i * 1_000_000_000) // 120
        slots.append(
            {
                "slot_index": i,
                "submission_id": i + 1,
                "drawable_id": i + 100,
                "is_interior": (i % 2) == 1,
                "is_fallback": False,
                "displayed": True,
                "display_on_ns": disp,
                "gpu_work_ns": 2_400_000,
                "submit_to_retire_ns": 3_100_000,
                "queue_delay_ns": 200_000,
                "callback_delay_ns": 150_000,
                "trace_correlated": True,
            }
        )
    return {
        "schema": "fn64.motion-cadence-run.v1",
        "run_id": run_id,
        "source_rate_hz": rate_hz,
        "host_hz": 120,
        "scheduled_slots": n,
        "slots": slots,
        "dropped_trace_events": 0,
        "swap_id_gaps": 0,
        "uncorrelated_drawables": 0,
        "missing_contention_symbols": False,
        "snatchable_lock_stalls": 0,
        "blocking_status_waits": 0,
        "callback_timeouts": 0,
        "unretired_reuses": 0,
        "budget_overruns": 0,
        "guest_drift_exceeded": False,
    }


def make_passing_visual_flight() -> dict:
    w, h = 64, 64
    bg = [16, 16, 24, 255]
    fid = [240, 40, 40, 255]
    hud = [255, 255, 255, 255]

    def paint(cx: int) -> list[int]:
        buf = bg * (w * h)
        for y in range(28, 36):
            for x in range(cx - 4, cx + 4):
                off = (y * w + x) * 4
                buf[off : off + 4] = fid
        for y in range(2, 10):
            for x in range(2, 10):
                off = (y * w + x) * 4
                buf[off : off + 4] = hud
        return buf

    return {
        "schema": "fn64.motion-visual-flight.v1",
        "flight_id": "unit-test-passing-flight",
        "expected_frame_count": 2,
        "frames": [
            {
                "frame_index": 0,
                "epoch": 1,
                "prev_seq": 1,
                "curr_seq": 2,
                "overlay_rev": 1,
                "alpha_num": 0,
                "alpha_den": 2,
                "width": w,
                "height": h,
                "rgba8": paint(20),
                "fiducials": [
                    {
                        "id": "marker",
                        "rgba": fid,
                        "expected_centroid_x": 20.0,
                        "expected_centroid_y": 32.0,
                        "expected_radius_px": None,
                        "expected_min_pixels": 32,
                        "truth_bbox": [16, 28, 24, 36],
                        "expected_delta_xy": None,
                        "enforce_monotonic_motion": False,
                    }
                ],
                "hud": {"rect": [2, 2, 10, 10], "expected_rgba": hud, "old_rect": None, "stale_rgba": None},
                "cut": None,
                "occlusion_samples": [],
                "exact_reference_rgba8": None,
            },
            {
                "frame_index": 1,
                "epoch": 1,
                "prev_seq": 1,
                "curr_seq": 2,
                "overlay_rev": 1,
                "alpha_num": 1,
                "alpha_den": 2,
                "width": w,
                "height": h,
                "rgba8": paint(30),
                "fiducials": [
                    {
                        "id": "marker",
                        "rgba": fid,
                        "expected_centroid_x": 30.0,
                        "expected_centroid_y": 32.0,
                        "expected_radius_px": None,
                        "expected_min_pixels": 32,
                        "truth_bbox": [26, 28, 34, 36],
                        "expected_delta_xy": [10.0, 0.0],
                        "enforce_monotonic_motion": True,
                    }
                ],
                "hud": {"rect": [2, 2, 10, 10], "expected_rgba": hud, "old_rect": None, "stale_rgba": None},
                "cut": None,
                "occlusion_samples": [],
                "exact_reference_rgba8": None,
            },
        ],
    }


def make_valid_receipt_bundle(
    root: Path,
    qmod,
    policy: dict,
    policy_sha: str,
    rev: str,
    metal_bin_sha: str,
) -> None:
    fake_fn64_sha = "a" * 64
    bin_hashes = {"fn64": fake_fn64_sha, "fn64_motion_metal": metal_bin_sha}

    # 1. synthetic/
    syn = root / "synthetic"
    syn.mkdir(parents=True)
    (syn / "events.jsonl").write_text('{"event":"ok"}\n', encoding="utf-8")
    cases = [
        {"id": "discriminating_translation_midpoint", "midpoint_x_px": 160.0, "max_xy_err_px": 0.0, "passed": True},
        {"id": "discriminating_rotating_arm", "observed_radius_px": 40.0, "max_xy_err_px": 0.0001, "passed": True},
        {"id": "camera_yaw_and_rotating_object", "matched_draws": 1, "passed": True},
        {
            "id": "discontinuity_and_hazard_guards",
            "guards": {
                "explicit_cut": True,
                "articulated_parent_v1_reject": True,
                "translucent_hud_reject": True,
                "interlaced_reject": True,
                "fallback_or_lle_reject": True,
            },
            "passed": True,
        },
        {
            "id": "cadence_rates_and_virtual_10min",
            "rates": [
                {
                    "rate_hz": r,
                    "locked": True,
                    "monotonic_within_pairs": True,
                    "virtual_10min_slots": 72000,
                    "virtual_10min_interior_slots": qmod.EXPECTED_10MIN_INTERIOR[r],
                    "passed": True,
                }
                for r in qmod.REQUIRED_RATES
            ],
            "passed": True,
        },
        {"id": "mixed_stress_1024_tris_64_nodes", "nodes": 64, "triangles": 1024, "passed": True},
        {
            "id": "shell_120hz_off_default_and_netplay_suspend",
            "frame_rate_120_without_consent_blocked": True,
            "netplay_auto_suspended": True,
            "passed": True,
        },
    ]
    write_json(
        syn / "metrics.json",
        {"schema": "fn64.motion-synthetic-metrics.v1", "slice": 1, "passed": True, "case_count": len(cases)},
    )
    write_json(
        syn / "visual-diff.json",
        {"schema": "fn64.motion-synthetic-visual.v1", "passed": True, "cases": cases},
    )
    write_json(
        syn / "mutation-self-test.json",
        {
            "schema": "fn64.motion-negative-control.v1",
            "passed": True,
            "baseline_passed": True,
            "rows": [
                {"id": mid, "expected_detector_prefix": "x", "detected": True, "observed_codes": ["x"]}
                for mid in qmod.REQUIRED_MUTATION_IDS
            ],
        },
    )
    write_json(
        syn / "manifest.json",
        {
            "schema": qmod.MANIFEST_SCHEMA,
            "mode": "synthetic",
            "slice": 1,
            "fixture_version": 1,
            "git_revision": rev,
            "git_dirty": False,
            "binary_sha256": bin_hashes,
            "policy_sha256": policy_sha,
            "policy": policy,
            "required_cases": qmod.REQUIRED_SYNTHETIC_CASES,
            "observed_cases": qmod.REQUIRED_SYNTHETIC_CASES,
            "artifacts": {
                f: sha256_file(syn / f)
                for f in ("events.jsonl", "metrics.json", "visual-diff.json", "mutation-self-test.json")
            },
        },
    )
    write_json(
        syn / "verdict.json",
        {
            "schema": qmod.VERDICT_SCHEMA,
            "mode": "synthetic",
            "slice": 1,
            "status": "pass",
            "git_revision": rev,
            "git_dirty": False,
            "policy_sha256": policy_sha,
            "reasons": [],
            "first_failure": None,
        },
    )

    # 2. isolation/
    iso = root / "isolation"
    iso.mkdir(parents=True)
    (iso / "events.jsonl").write_text('{"event":"iso_ok"}\n', encoding="utf-8")
    write_json(iso / "metrics.json", {"schema": "fn64.motion-isolation-metrics.v1", "passed": True})
    write_json(
        iso / "guest-diff.json",
        {
            "schema": "fn64.motion-guest-diff.v1",
            "slice": 1,
            "fields_per_rate": 600,
            "passed": True,
            "diffs": [],
            "simulation": [
                {
                    "rate_hz": r,
                    "fields": 600,
                    "divergences": 0,
                    "passed": True,
                    "off_and_120_only_zero_motion_work": True,
                    "guarded_3d_interior_submissions": 100,
                }
                for r in qmod.REQUIRED_RATES
            ],
            "save_states": {
                "passed": True,
                "checkpoints": [
                    {
                        "checkpoint_field": f,
                        "serialized_bytes": 4096,
                        "blobs_byte_identical": True,
                        "post_restore_60_fields_identical": True,
                    }
                    for f in (60, 300, 540)
                ],
            },
            "netplay": {
                "passed": True,
                "simulation_policy_digest_equal": True,
                "semantic_fingerprint_equal": True,
                "admission_gate_admitted": True,
                "netplay_auto_suspends_motion": True,
                "mismatched_sim_setting_rejected": True,
            },
            "static_runner": {
                "passed": True,
                "artifacts_byte_identical": True,
                "static_entry_count": 4,
                "dynamic_fallback_count": 0,
            },
        },
    )
    write_json(
        iso / "manifest.json",
        {
            "schema": qmod.MANIFEST_SCHEMA,
            "mode": "isolation",
            "slice": 1,
            "fixture_version": 1,
            "git_revision": rev,
            "git_dirty": False,
            "binary_sha256": bin_hashes,
            "policy_sha256": policy_sha,
            "policy": policy,
            "artifacts": {
                f: sha256_file(iso / f) for f in ("events.jsonl", "guest-diff.json", "metrics.json")
            },
        },
    )
    write_json(
        iso / "verdict.json",
        {
            "schema": qmod.VERDICT_SCHEMA,
            "mode": "isolation",
            "slice": 1,
            "status": "pass",
            "git_revision": rev,
            "git_dirty": False,
            "policy_sha256": policy_sha,
            "reasons": [],
            "first_failure": None,
        },
    )

    # 3. metal/ (unit-test passing fixture with 3 non-overlapping runs across 20/30/60 Hz + visual-flight.json)
    met = root / "metal"
    met.mkdir(parents=True)
    (met / "events.jsonl").write_text('{"event":"metal_ok"}\n', encoding="utf-8")
    runs = []
    art_map = {"events.jsonl": sha256_file(met / "events.jsonl")}
    for i, rate in enumerate(qmod.REQUIRED_METAL_RATES):
        tname = f"run-{i + 1}-trace.json"
        base_ns = (i + 1) * 5_000_000_000
        art_map[tname] = write_json(
            met / tname,
            make_passing_metal_trace(f"metal-run-{i + 1}", rate, base_ns),
        )
        runs.append({"run_id": f"metal-run-{i + 1}", "source_rate_hz": rate, "trace_file": tname})
    art_map["visual-flight.json"] = write_json(met / "visual-flight.json", make_passing_visual_flight())
    art_map["metrics.json"] = write_json(
        met / "metrics.json",
        {
            "schema": "fn64.motion-metal-metrics.v1",
            "slice": 1,
            "qualified_environment": True,
            "status": "pass",
            "runs": runs,
            "visual_flight_file": "visual-flight.json",
        },
    )
    write_json(
        met / "manifest.json",
        {
            "schema": qmod.MANIFEST_SCHEMA,
            "mode": "metal",
            "slice": 1,
            "fixture_version": 1,
            "git_revision": rev,
            "git_dirty": False,
            "binary_sha256": bin_hashes,
            "policy_sha256": policy_sha,
            "policy": policy,
            "artifacts": art_map,
        },
    )
    write_json(
        met / "verdict.json",
        {
            "schema": qmod.VERDICT_SCHEMA,
            "mode": "metal",
            "slice": 1,
            "status": "pass",
            "git_revision": rev,
            "git_dirty": False,
            "policy_sha256": policy_sha,
            "reasons": [],
            "first_failure": None,
        },
    )


class QualifyMotionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qmod = load_qualify_module()
        cls.metal_bin, _ = cls.qmod.ensure_metal_tool_bin(None)
        cls.metal_sha = sha256_file(cls.metal_bin)
        cls.policy, cls.policy_sha = cls.qmod.load_authoritative_policy(cls.metal_bin)
        cls.rev = cls.qmod.git_head_sha()

    def run_qualify(self, args: list[str]) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(QUALIFY_SCRIPT), *args],
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
        )

    def verify_bundle(self, root: Path) -> list[str]:
        errs: list[str] = []
        for mode in ("synthetic", "isolation", "metal"):
            errs.extend(
                self.qmod.verify_subreceipt(
                    root / mode,
                    expected_mode=mode,
                    expected_slice=1,
                    expected_rev=self.rev,
                    expected_policy_sha=self.policy_sha,
                    expected_metal_bin_sha=self.metal_sha,
                    expected_fn64_bin_sha=None,
                    metal_bin=self.metal_bin,
                )
            )
        return errs

    def test_01_metal_tool_negative_control_mutation_proofs(self) -> None:
        res = subprocess.run(
            [str(self.metal_bin), "self-test"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(res.returncode, 0, f"self-test failed: {res.stdout}\n{res.stderr}")
        payload = json.loads(res.stdout)
        self.assertTrue(payload["passed"])
        self.assertTrue(payload["baseline_passed"])
        names = {m["id"] for m in payload["rows"]}
        for expected in self.qmod.REQUIRED_MUTATION_IDS:
            self.assertIn(expected, names)

    def test_02_rejects_external_inputs_and_nonempty_out_dir(self) -> None:
        for bad_args in (
            ["synthetic", "--slice", "1", "--rom", "/tmp/game.z64", "--out", "/tmp/x"],
            ["isolation", "--slice", "1", "--patch", "/tmp/p.bps", "--out", "/tmp/x"],
            ["synthetic", "--slice", "1", "--out", "/tmp/x", "/tmp/some.z64"],
        ):
            res = self.run_qualify(bad_args)
            self.assertEqual(res.returncode, 2, f"expected exit 2 for {bad_args}, got {res.returncode}")
            self.assertIn("forbidden", res.stderr)

        with tempfile.TemporaryDirectory() as td:
            stale = Path(td)
            (stale / "metrics.json").write_text('{"passed":true}', encoding="utf-8")
            res = self.run_qualify(["synthetic", "--slice", "1", "--out", str(stale)])
            self.assertEqual(res.returncode, 2)
            self.assertIn("empty/fresh", res.stderr)

    def test_03_verify_recomputes_raw_evidence_and_rejects_every_tamper_mode(self) -> None:
        # Clean valid bundle passes independent recomputation with 0 errors.
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_valid_receipt_bundle(root, self.qmod, self.policy, self.policy_sha, self.rev, self.metal_sha)
            self.assertEqual(self.verify_bundle(root), [])

            # 1. Tampered raw artifact SHA-256 fails closed.
            (root / "synthetic" / "events.jsonl").write_text('{"event":"tampered"}\n', encoding="utf-8")
            errs = self.verify_bundle(root)
            self.assertTrue(any("tampered_artifact_sha256" in e for e in errs), errs)

        # 2. Forged `passed: true` on a failing screen-LERP 150px midpoint fails recomputation!
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_valid_receipt_bundle(root, self.qmod, self.policy, self.policy_sha, self.rev, self.metal_sha)
            vpath = root / "synthetic" / "visual-diff.json"
            vobj = json.loads(vpath.read_text(encoding="utf-8"))
            vobj["cases"][0]["midpoint_x_px"] = 150.0  # screen LERP defect, even with passed=True!
            new_sha = write_json(vpath, vobj)
            mpath = root / "synthetic" / "manifest.json"
            m = json.loads(mpath.read_text(encoding="utf-8"))
            m["artifacts"]["visual-diff.json"] = new_sha
            write_json(mpath, m)
            errs = self.verify_bundle(root)
            self.assertTrue(any("midpoint_recompute_failed" in e for e in errs), errs)

        # 3. Forged Metal cadence trace (16.67 ms stall) fails recomputation!
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_valid_receipt_bundle(root, self.qmod, self.policy, self.policy_sha, self.rev, self.metal_sha)
            tpath = root / "metal" / "run-1-trace.json"
            bad_trace = json.loads(tpath.read_text(encoding="utf-8"))
            bad_trace["slots"][10]["display_on_ns"] += 17_000_000
            new_sha = write_json(tpath, bad_trace)
            mpath = root / "metal" / "manifest.json"
            m = json.loads(mpath.read_text(encoding="utf-8"))
            m["artifacts"]["run-1-trace.json"] = new_sha
            write_json(mpath, m)
            errs = self.verify_bundle(root)
            self.assertTrue(any("recomputed_cadence_failed" in e for e in errs), errs)

        # 4. Copied/overlapping Metal run timestamps fail closed!
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_valid_receipt_bundle(root, self.qmod, self.policy, self.policy_sha, self.rev, self.metal_sha)
            tpath = root / "metal" / "run-2-trace.json"
            dup_trace = make_passing_metal_trace("metal-run-2", 30, 5_000_000_000)  # overlaps run-1!
            new_sha = write_json(tpath, dup_trace)
            mpath = root / "metal" / "manifest.json"
            m = json.loads(mpath.read_text(encoding="utf-8"))
            m["artifacts"]["run-2-trace.json"] = new_sha
            write_json(mpath, m)
            errs = self.verify_bundle(root)
            self.assertTrue(any("overlapping_or_copied_run_timestamps" in e for e in errs), errs)

        # 5. Altered threshold policy SHA-256, stale git rev, dirty tree, & mismatched binary SHA fail closed.
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_valid_receipt_bundle(root, self.qmod, self.policy, "0" * 64, "deadbeef" * 5, "b" * 64)
            mpath = root / "synthetic" / "manifest.json"
            m = json.loads(mpath.read_text(encoding="utf-8"))
            m["git_dirty"] = True
            write_json(mpath, m)
            errs = self.verify_bundle(root)
            self.assertTrue(any("altered_threshold_policy_sha256" in e for e in errs), errs)
            self.assertTrue(any("stale_git_revision" in e for e in errs), errs)
            self.assertTrue(any("dirty_git_tree_receipt_rejected" in e for e in errs), errs)
            self.assertTrue(any("mismatched_motion_metal_binary_sha256" in e for e in errs), errs)

        # 6. Missing isolation rate (dropping 50 Hz) fails recomputation!
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_valid_receipt_bundle(root, self.qmod, self.policy, self.policy_sha, self.rev, self.metal_sha)
            gd_path = root / "isolation" / "guest-diff.json"
            gd = json.loads(gd_path.read_text(encoding="utf-8"))
            gd["simulation"] = [r for r in gd["simulation"] if r["rate_hz"] != 50]
            new_sha = write_json(gd_path, gd)
            mpath = root / "isolation" / "manifest.json"
            m = json.loads(mpath.read_text(encoding="utf-8"))
            m["artifacts"]["guest-diff.json"] = new_sha
            write_json(mpath, m)
            errs = self.verify_bundle(root)
            self.assertTrue(any("missing_required_rate:50" in e for e in errs), errs)

        # 7. Unqualified metal verdict fails closed.
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_valid_receipt_bundle(root, self.qmod, self.policy, self.policy_sha, self.rev, self.metal_sha)
            vpath = root / "metal" / "verdict.json"
            v = json.loads(vpath.read_text(encoding="utf-8"))
            v["status"] = "unqualified"
            write_json(vpath, v)
            errs = self.verify_bundle(root)
            self.assertTrue(any("verdict_not_pass:unqualified" in e for e in errs), errs)


if __name__ == "__main__":
    unittest.main(verbosity=2)
