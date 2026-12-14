import unittest

import full


def cap(location, message, field=1):
    return {"crash": {"phase": "run", "location": location, "message": message, "field": field}}


class SignatureTests(unittest.TestCase):
    def test_signature_ignores_absolute_prefix_column_and_numbers(self):
        a = full.crash_signature(cap("/Users/a/wt/crates/x/y.rs:10:5", "bad pixel (159, 121) at 0x1c9940"))
        b = full.crash_signature(cap("/other/crates/x/y.rs:10:9", "bad pixel (7, 8) at 0xff"))
        self.assertEqual(a, b)
        self.assertTrue(a.startswith("crates/x/y.rs:10 | "))

    def test_different_site_or_message_is_distinct(self):
        base = full.crash_signature(cap("crates/x/y.rs:10:5", "boom"))
        self.assertNotEqual(base, full.crash_signature(cap("crates/x/y.rs:11:5", "boom")))
        self.assertNotEqual(base, full.crash_signature(cap("crates/x/y.rs:10:5", "other")))
        self.assertIsNone(full.crash_signature({}))

    def test_long_hashes_collapse(self):
        h1, h2 = "a" * 64, "b" * 64
        self.assertEqual(
            full.crash_signature(cap("crates/x.rs:1:1", f"workload {h1} failed")),
            full.crash_signature(cap("crates/x.rs:1:1", f"workload {h2} failed")),
        )


class OrderTests(unittest.TestCase):
    def test_classes_run_c_then_b(self):
        index = [{"sha256": s, "cart_id": s[:4], "path": f"/r/{s}"} for s in ("c1", "b1", "c0", "b0")]
        rows = [
            {"sha256": "c1", "outcome": "live_vi_gfx"},
            {"sha256": "b1", "outcome": "live_vi_uniform", "vi_irqs": 60},
            {"sha256": "c0", "outcome": "live_vi_gfx_audio"},
            {"sha256": "b0", "outcome": "live_vi_uniform", "vi_irqs": 60},
        ]
        order = [(r["selected_as"], r["sha256"]) for r in full.all_roms(rows, index)]
        self.assertEqual(order, [("C", "c0"), ("C", "c1"), ("B", "b0"), ("B", "b1")])


class PolicyTests(unittest.TestCase):
    class A:
        load_ceiling = 12.0
        widen_load = 8.0
        widen_secs = 600
        base_parallel = 3
        max_parallel = 6

    def test_widens_after_sustained_quiet_and_drops_at_ceiling(self):
        a = self.A
        q, limit = full.widen_policy(5.0, 0.0, None, 3, a)
        self.assertEqual((q, limit), (0.0, 3))
        q, limit = full.widen_policy(6.0, 599.0, q, limit, a)
        self.assertEqual(limit, 3)
        q, limit = full.widen_policy(6.0, 601.0, q, limit, a)
        self.assertEqual(limit, 6)
        q, limit = full.widen_policy(10.0, 700.0, q, limit, a)
        self.assertEqual((q, limit), (None, 6))
        q, limit = full.widen_policy(13.0, 701.0, q, limit, a)
        self.assertEqual((q, limit), (None, 3))

    def test_roms_without_live_vi_are_deferred(self):
        index = [{"sha256": s, "cart_id": s, "path": f"/r/{s}"} for s in ("a", "b", "c", "d")]
        rows = [
            {"sha256": "a", "outcome": "live_vi_gfx"},
            {"sha256": "b", "outcome": "live_vi_uniform", "vi_irqs": 60},
            {"sha256": "c", "outcome": "live_vi_uniform", "vi_irqs": 0},
            {"sha256": "d", "outcome": "panic:x"},
        ]
        self.assertEqual([r["sha256"] for r in full.all_roms(rows, index)], ["a", "b"])


class ResultTests(unittest.TestCase):
    def test_result_classes(self):
        self.assertEqual(full.result_class({"capture": {"crash": {"message": "x"}}, "frames_captured": 5}), "crashed")
        self.assertEqual(full.result_class({"capture": {"timed_out": True}, "frames_captured": 5}), "timed_out")
        self.assertEqual(full.result_class({"capture": {}, "frames_captured": 1800}), "survived")
        self.assertEqual(full.result_class({"capture": {}, "frames_captured": 12}), "short")


def write_record(root, rom_id, capture, frames):
    import json
    d = root / "roms" / rom_id / "play"
    d.mkdir(parents=True)
    (d / "record.json").write_text(json.dumps({"rom_id": rom_id, "frames_captured": frames, "capture": capture, "fn64_commit": "a" * 40}))


class RerunTests(unittest.TestCase):
    def setUp(self):
        import tempfile
        from pathlib import Path
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        write_record(self.root, "crash1", cap("crates/x.rs:1:1", "boom"), 10)
        write_record(self.root, "slow1", {"timed_out": True}, 1500)
        write_record(self.root, "slow2", {"timed_out": True}, 300)
        write_record(self.root, "ok1", {}, full.FIELDS)
        self.by_id = {i: {"rom_id": i} for i in ("crash1", "slow1", "slow2", "ok1")}

    def tearDown(self):
        self.tmp.cleanup()

    def test_selects_by_result_and_min_frames(self):
        pick = lambda results, mf: sorted(r["rom_id"] for r in full.selected_rerun(self.root, results, mf, self.by_id))
        self.assertEqual(pick({"crashed"}, 0), ["crash1"])
        self.assertEqual(pick({"timed_out"}, 1400), ["slow1"])
        self.assertEqual(pick({"timed_out"}, 0), ["slow1", "slow2"])

    def test_close_fixed_requires_all_roms_rerun_and_clean(self):
        sigs = full.Signatures(self.root / "sigs.json", False)
        sigs.data = {
            "fixed": {"issue": 11, "first_rom": "a", "count": 0, "roms": [], "prev_roms": ["a", "b"]},
            "still": {"issue": 12, "first_rom": "c", "count": 1, "roms": ["c"], "prev_roms": ["c"]},
            "partial": {"issue": 13, "first_rom": "d", "count": 0, "roms": [], "prev_roms": ["d", "never"]},
            "unfiled": {"issue": None, "first_rom": "e", "count": 0, "roms": [], "prev_roms": ["e"]},
        }
        records = {i: {"frames_captured": full.FIELDS, "capture": {}} for i in "abcde"}
        closed = full.close_fixed(sigs, self.root, "b" * 40, "a" * 40, set("abcde"), records, True)
        self.assertEqual([c["issue"] for c in closed], [11])


if __name__ == "__main__":
    unittest.main()
