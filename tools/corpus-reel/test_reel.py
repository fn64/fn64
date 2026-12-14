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


class CompareTests(unittest.TestCase):
    def test_first_divergent_field(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            for variant, hashes in (("play", ["a", "b", "c", "d"]), ("attract", ["a", "b", "x", "d"])):
                d = out / "roms/r" / variant
                d.mkdir(parents=True)
                (d / "frame-hashes.json").write_text(json.dumps(hashes))
            c = reel.compare_variants(out, "r")
            self.assertEqual((c["first_divergent_field"], c["divergent_fields"]), (2, 1))


if __name__ == "__main__":
    unittest.main()
