import json
import tempfile
import unittest
from pathlib import Path

import reel


def row(sha, outcome, **kw):
    return {"sha256": sha, "outcome": outcome, "vi_irqs": 60, "gfx_tasks": 0, **kw}


class SelectionTests(unittest.TestCase):
    def setUp(self):
        self.index = [{"sha256": f"{i:064x}", "cart_id": f"C{i:03d}", "path": f"/r/{i}"} for i in range(40)]
        sweep = []
        for i in range(40):
            sha = f"{i:064x}"
            if i < 12:
                sweep.append(row(sha, "live_vi_gfx_audio"))
            elif i < 20:
                sweep.append(row(sha, "live_vi_uniform"))
            elif i < 26:
                sweep.append(row(sha, f"panic:loc{i % 3}"))
            else:
                sweep.append(row(sha, "live_vi_gfx"))
        self.sweep = sweep

    def test_picks_requested_mix_without_duplicates(self):
        picks = reel.select_roms(self.sweep, self.index, 6, 2, 2)
        kinds = [p["selected_as"] for p in picks]
        self.assertEqual((kinds.count("C"), kinds.count("B"), kinds.count("crash")), (6, 2, 2))
        self.assertEqual(len({p["sha256"] for p in picks}), 10)
        self.assertEqual(len({p["sweep_outcome"] for p in picks if p["selected_as"] == "crash"}), 2)

    def test_selection_is_deterministic(self):
        self.assertEqual(reel.select_roms(self.sweep, self.index, 6, 2, 2), reel.select_roms(self.sweep, self.index, 6, 2, 2))


class StageTests(unittest.TestCase):
    def test_stage_ladder(self):
        self.assertEqual(reel.classify_stage({"non_black_frames": 3, "vi_interrupts": 9}), "C")
        self.assertEqual(reel.classify_stage({"non_black_frames": 0, "vi_interrupts": 9}), "B")
        self.assertEqual(reel.classify_stage({"non_black_frames": 0, "vi_interrupts": 0}), "A")

    def test_crash_summary_strips_absolute_prefix(self):
        text = reel.crash_summary({"crash": {"phase": "run", "location": "/Users/x/fn64/crates/a/b.rs:1:2", "message": "boom"}})
        self.assertEqual(text, "run panic at crates/a/b.rs:1:2: boom")
        withf = reel.crash_summary({"crash": {"phase": "run", "location": "crates/a/b.rs:1:2", "message": "boom", "field": 7}})
        self.assertEqual(withf, "run panic at crates/a/b.rs:1:2 (field 7): boom")
        self.assertNotIn("/Users", text)
        self.assertIsNone(reel.crash_summary({}))


class GalleryTests(unittest.TestCase):
    def test_gallery_escapes_crash_text_and_handles_no_frames(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            d = out / "roms/abc/play"
            d.mkdir(parents=True)
            rec = {
                "rom_id": "abc", "cart_id": "X", "selected_as": "crash", "sweep_outcome": "panic:x", "variant": "play",
                "fn64_commit": "0" * 40, "stage": "A", "stage_label": reel.STAGE_LABEL["A"], "has_audio": False,
                "vi_fields": 0, "frames_captured": 0, "crash_reason": "<script>alert(1)</script>",
                "last_frame_before_crash": None, "driver_wall_secs": 1.0, "bytes": {}, "capture": {},
            }
            (d / "record.json").write_text(json.dumps(rec))
            page = reel.build_gallery(out, None).read_text()
            self.assertNotIn("<script>alert", page)
            self.assertIn("&lt;script&gt;", page)
            self.assertIn("no frames captured", page)


class PrivacyAndRobustnessTests(unittest.TestCase):
    def test_normalize_location_strips_host_paths(self):
        cases = {
            "/Users/x/wt/crates/a/b.rs:1:2": "crates/a/b.rs:1:2",
            "C:\\Users\\x\\wt\\crates\\a\\b.rs:3:4": "crates/a/b.rs:3:4",
            "/Users/x/wt/tools/corpus-reel/src/boot.rs:9:1": "tools/corpus-reel/src/boot.rs:9:1",
            "/Users/x/.cargo/registry/src/index.crates.io-abc/foo-1.0/src/lib.rs:5:5": "foo-1.0/src/lib.rs:5:5",
            "/Users/x/wt/vendor/wgpu-hal-30.0.0/src/a.rs:1:1": "vendor/wgpu-hal-30.0.0/src/a.rs:1:1",
        }
        for raw, want in cases.items():
            self.assertEqual(reel.normalize_location(raw), want)

    def test_empty_run_builds_summary_and_attract_only_gallery(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "roms").mkdir()
            self.assertEqual(reel.build_summary(out)["roms"], 0)
            d = out / "roms/abc/attract"
            d.mkdir(parents=True)
            rec = {
                "rom_id": "abc", "cart_id": "X", "selected_as": "C", "sweep_outcome": "o", "variant": "attract",
                "fn64_commit": "0" * 40, "stage": "C", "stage_label": reel.STAGE_LABEL["C"], "has_audio": False,
                "vi_fields": 1, "frames_captured": 1, "crash_reason": None, "last_frame_before_crash": None,
                "driver_wall_secs": 1.0, "bytes": {}, "capture": {},
            }
            (d / "record.json").write_text(json.dumps(rec))
            self.assertIn("attract", reel.build_gallery(out, None).read_text(encoding="utf-8"))

    def test_clear_artifacts_removes_stale_outputs(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            for name in ("capture.json", "video.mp4", "poster.png", "keep.txt"):
                (d / name).write_text("x")
            reel.clear_artifacts(d)
            self.assertEqual(sorted(p.name for p in d.iterdir()), ["keep.txt"])

    def test_stratified_estimate_weights_by_population(self):
        recs = [
            {"selected_as": "C", "driver_wall_secs": 10.0, "bytes": {"a": 100}},
            {"selected_as": "B", "driver_wall_secs": 100.0, "bytes": {"a": 10}},
        ]
        est = reel.stratified_estimate(recs, {"C": 2, "B": 3})
        self.assertAlmostEqual(est["hours_serial"], (2 * 10 + 3 * 100) / 3600)
        self.assertEqual(est["bytes"], 2 * 100 + 3 * 10)


class CompareTests(unittest.TestCase):
    def test_first_divergent_field(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            for variant, hashes in (("play", ["a", "b", "c", "d"]), ("attract", ["a", "b", "x", "d"])):
                d = out / "roms/r" / variant
                d.mkdir(parents=True)
                (d / "frame-hashes.json").write_text(json.dumps(hashes))
                (d / "capture.json").write_text(json.dumps({"input": {"first_nonneutral_field": 2}}))
            c = reel.compare_variants(out, "r")
            self.assertEqual((c["first_divergent_field"], c["divergent_fields"], c["input_first_nonneutral_field"]), (2, 1, 2))


class BackstopTests(unittest.TestCase):
    def test_backstop_capture_is_a_timeout_with_last_progress(self):
        err = "x\n[corpus-reel] field 300 emulation 10.5s\n[corpus-reel] field 600 emulation 31.0s\n"
        cap = reel.backstop_capture(err, 1200, 1800)
        self.assertTrue(cap["timed_out"])
        self.assertEqual((cap["vi_fields"], cap["emulation_secs_used"]), (600, 31.0))
        self.assertIn("backstop of 1200", reel.crash_summary(cap))
        self.assertIsNone(cap.get("crash"))

    def test_backstop_without_progress(self):
        cap = reel.backstop_capture("", 1200, 1800)
        self.assertEqual(cap["vi_fields"], 0)


class RunCaptureTests(unittest.TestCase):
    def setUp(self):
        self._slot = reel.run_slot_cli
        reel.run_slot_cli = lambda: None
        self._nice = reel.low_priority_prefix
        reel.low_priority_prefix = lambda: []

    def tearDown(self):
        reel.run_slot_cli = self._slot
        reel.low_priority_prefix = self._nice

    def test_backstop_counts_from_first_marker_not_spawn(self):
        import sys
        script = "import sys,time; time.sleep(2); print('[corpus-reel] up', file=sys.stderr, flush=True); time.sleep(60)"
        old = reel.WALL_TIMEOUT_SECS
        reel.WALL_TIMEOUT_SECS = 3
        try:
            rc, wall, err, killed, queued = reel.run_capture([sys.executable, "-c", script])
        finally:
            reel.WALL_TIMEOUT_SECS = old
        self.assertTrue(killed)
        self.assertGreaterEqual(queued, 1.5)
        self.assertLess(wall, 8)
        self.assertIn("[corpus-reel] up", err)

    def test_clean_exit_is_not_a_kill(self):
        import sys
        rc, wall, err, killed, queued = reel.run_capture([sys.executable, "-c", "import sys; print('[corpus-reel] hi', file=sys.stderr); sys.exit(3)"])
        self.assertEqual((rc, killed), (3, False))

    def test_slot_prefix_empty_without_cli(self):
        self.assertEqual(reel.run_slot_prefix("h"), [])


if __name__ == "__main__":
    unittest.main()
