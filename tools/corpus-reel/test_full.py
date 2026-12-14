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
    def test_classes_run_c_then_b_then_crashers(self):
        index = [{"sha256": s, "cart_id": s[:4], "path": f"/r/{s}"} for s in ("c1", "b1", "x1", "c0", "b0")]
        rows = [
            {"sha256": "c1", "outcome": "live_vi_gfx"},
            {"sha256": "b1", "outcome": "live_vi_uniform"},
            {"sha256": "x1", "outcome": "panic:foo"},
            {"sha256": "c0", "outcome": "live_vi_gfx_audio"},
            {"sha256": "b0", "outcome": "live_vi_uniform"},
        ]
        order = [(r["selected_as"], r["sha256"]) for r in full.all_roms(rows, index)]
        self.assertEqual(order, [("C", "c0"), ("C", "c1"), ("B", "b0"), ("B", "b1"), ("crash", "x1")])


class ResultTests(unittest.TestCase):
    def test_result_classes(self):
        self.assertEqual(full.result_class({"capture": {"crash": {"message": "x"}}, "frames_captured": 5}), "crashed")
        self.assertEqual(full.result_class({"capture": {"timed_out": True}, "frames_captured": 5}), "timed_out")
        self.assertEqual(full.result_class({"capture": {}, "frames_captured": 1800}), "survived")
        self.assertEqual(full.result_class({"capture": {}, "frames_captured": 12}), "short")


if __name__ == "__main__":
    unittest.main()
