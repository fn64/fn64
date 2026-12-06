"""ROM-free evidence and paired timing tests for the WM2000 boot benchmark."""

import argparse
from contextlib import redirect_stdout
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("boot", Path(__file__).with_name("compare-wm2000-boot.py"))
boot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(boot)


def fixture(target_ms):
    route_hash = boot.gate.file_hash(boot.ROUTE)
    lines = [f"[fn64-route] schedule={boot.ROUTE} sha256={route_hash} phases=39",
             "[fn64-shell] render backend registered (wgpu, 320x240)",
             "[fn64-shell] linked camera profile: Widescreen (WrestleMania 2000)",
             "[fn64-geometry-playback] phase=final read=3 visible=1 stage_scale=1"]
    for field in range(40):
        ms, steps = (target_ms, 10159) if field == 33 else (0.4, 23)
        lines.append(f"[pump-seq] {field},{ms},{steps},0,0,1")
        lines.append(f"[present-dependency-seq] pump={field} mode=Suppress sha256={field:064x}")
    return "\n".join(lines) + "\n"


class BootComparison(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        self.out = root / "evidence"
        self.args = argparse.Namespace(baseline=root / "baseline", candidate=root / "candidate",
                                       out=self.out, pairs=2)
        for app in (self.args.baseline, self.args.candidate):
            app.write_bytes(app.name.encode())
        self.order = []

    def compare(self, mutate=None, *, candidate_launches=(1,)):
        def fake_bundle(app):
            return {"runtime": str(app), "launcher": str(app), "app": str(app),
                    "runtime_sha256": boot.gate.file_hash(app), "boot_context_sha256": "1" * 64}

        def fake_subprocess(command, *, stdout, **kwargs):
            side = Path(command[command.index("-p") + 2]).name
            count = self.order.count(side)
            self.order.append(side)
            wall = {"baseline": [400, 55, 41, 42], "candidate": [10, 50, 44, 45]}[side][count]
            text = fixture(wall)
            if mutate and side == "candidate" and count in candidate_launches:
                text = mutate(text)
            stdout.write(text.encode())

        with patch.object(boot, "bundle", side_effect=fake_bundle), \
             patch.object(boot.subprocess, "run", side_effect=fake_subprocess), redirect_stdout(io.StringIO()):
            boot.compare(self.args)

    def reject(self, old, new, expected):
        def mutate(text):
            self.assertEqual(text.count(old), 1)
            return text.replace(old, new)

        with self.assertRaisesRegex(ValueError, expected):
            self.compare(mutate)
        self.assertFalse((self.out / "comparison.json").exists())

    def test_ab_ba_with_warmups_excluded_and_one_slower_pair_retained(self):
        self.compare()
        self.assertEqual(self.order, ["baseline", "candidate", "baseline", "candidate", "candidate", "baseline"])
        report = json.loads((self.out / "comparison.json").read_text())
        self.assertEqual(report["baseline_ms"], {"median": 48, "max": 55})
        self.assertEqual(report["candidate_ms"], {"median": 47, "max": 50})
        self.assertEqual(report["candidate_wins"], 1)
        self.assertEqual(report["paired_median_saving_ms"], 1)
        self.assertEqual([p["candidate"] for p in report["pairs_ms"]], [50, 44])
        self.assertEqual(report["excluded_attempts"], [])

    def test_earlier_guest_steps_must_match(self):
        self.reject("[pump-seq] 2,0.4,23,", "[pump-seq] 2,0.4,24,", "differs at field 2")

    def test_earlier_guest_tasks_must_match(self):
        self.reject("[pump-seq] 2,0.4,23,0,0,1", "[pump-seq] 2,0.4,23,0,1,0", "differs at field 2")

    def test_presentation_hash_must_match(self):
        self.reject(f"sha256={2:064x}", f"sha256={3:064x}", "differs at field 2")

    def test_missing_last_pump(self):
        self.reject("[pump-seq] 39,0.4,23,0,0,1\n", "", "40 complete fields")

    def test_duplicate_presentation_field(self):
        self.reject("pump=39 mode=", "pump=38 mode=", "invalid presentation hash or index")

    def test_workload_must_be_the_original_target(self):
        self.reject(",10159,", ",10158,", "10,159 executor turns")

    def test_occluded_second_side_repeats_entire_pair_and_retains_excluded_logs(self):
        self.compare(lambda text: text.replace("visible=1", "visible=0"))
        self.assertEqual(self.order, ["baseline", "candidate", "baseline", "candidate",
                                     "baseline", "candidate", "candidate", "baseline"])
        report = json.loads((self.out / "comparison.json").read_text())
        self.assertEqual(report["pairs_ms"][0], {"order": ["baseline", "candidate"], "baseline": 41, "candidate": 44})
        attempt, = report["excluded_attempts"]
        self.assertIn("visible=0", attempt["reason"])
        self.assertEqual(attempt["logs"], ["pair-01-baseline.log", "pair-01-candidate.log"])
        for name in attempt["logs"]:
            self.assertTrue((self.out / name).is_file())

    def test_second_occlusion_exhausts_pair_retry(self):
        with self.assertRaisesRegex(ValueError, "occluded on retry"):
            self.compare(lambda text: text.replace("visible=1", "visible=0"), candidate_launches=(1, 2))
        self.assertEqual(len(self.order), 6)
        self.assertFalse((self.out / "comparison.json").exists())

    def test_occluded_wrong_scale_fails_immediately(self):
        self.reject("visible=1 stage_scale=1", "visible=0 stage_scale=2", "invalid native-scale")
        self.assertEqual(len(self.order), 4)

    def test_missing_final_observation_fails_immediately(self):
        self.reject("[fn64-geometry-playback] phase=final", "[fn64-geometry-playback] phase=heartbeat", "expected one final")
        self.assertEqual(len(self.order), 4)

    def test_occlusion_does_not_hide_changed_guest_steps(self):
        with self.assertRaisesRegex(ValueError, "differs at field 2"):
            self.compare(lambda text: text.replace("visible=1", "visible=0")
                         .replace("[pump-seq] 2,0.4,23,", "[pump-seq] 2,0.4,24,"))
        self.assertEqual(len(self.order), 4)
        self.assertFalse((self.out / "comparison.json").exists())


if __name__ == "__main__":
    unittest.main()
