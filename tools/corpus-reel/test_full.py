import contextlib
import io
import unittest

import full


def cap(location, message, field=1):
    return {"crash": {"phase": "run", "location": location, "message": message, "field": field}}


class SignatureTests(unittest.TestCase):
    def test_signature_ignores_absolute_prefix_column_and_numbers(self):
        a = full.crash_signature(cap("/Users/a/wt/crates/x/y.rs:10:5", "bad pixel (159, 121) at 0x1c9940"))
        b = full.crash_signature(cap("/other/crates/x/y.rs:10:9", "bad pixel (7, 8) at 0xff"))
        self.assertEqual(a, b)
        self.assertTrue(a.startswith("crates/x/y.rs | "))

    def test_different_site_or_message_is_distinct(self):
        base = full.crash_signature(cap("crates/x/y.rs:10:5", "boom"))
        self.assertEqual(base, full.crash_signature(cap("crates/x/y.rs:99:5", "boom")))
        self.assertNotEqual(base, full.crash_signature(cap("crates/z/y.rs:10:5", "boom")))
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
        below = sorted(r["rom_id"] for r in full.selected_rerun(self.root, {"timed_out"}, 0, self.by_id, 1400))
        self.assertEqual(below, ["slow2"])

    def make_sigs(self):
        sigs = full.Signatures(self.root / "sigs.json", False)
        sigs.data = {
            "fixed": {"issue": 11, "roms": [], "prev_roms": ["a", "b"], "fail_fields": {"a": 100, "b": 50}},
            "still": {"issue": 12, "roms": ["c"], "prev_roms": ["c"], "fail_fields": {"c": 5}},
            "partial": {"issue": 13, "roms": [], "prev_roms": ["d", "never"], "fail_fields": {"d": 5, "never": 5}},
            "stuck": {"issue": 14, "roms": [], "prev_roms": ["e"], "fail_fields": {"e": 900}},
            "unfiled": {"issue": None, "roms": [], "prev_roms": ["f"], "fail_fields": {"f": 5}},
        }
        return sigs

    def records(self):
        ok = {"frames_captured": full.FIELDS, "vi_fields": full.FIELDS, "capture": {}}
        return {"a": ok, "b": ok, "c": ok, "d": ok, "f": ok, "e": {"frames_captured": 800, "vi_fields": 800, "capture": {"timed_out": True}}}

    def test_close_fixed_requires_all_roms_rerun_past_failure_field(self):
        calls = []
        orig = full.gh_close_issue
        full.gh_close_issue = lambda issue, body: (calls.append(issue) or True, "CLOSED")
        try:
            report = full.close_fixed(self.make_sigs(), "b" * 40, "a" * 40, set("abcdef"), self.records(), False)
        finally:
            full.gh_close_issue = orig
        self.assertEqual(calls, [11])
        by = {r["issue"]: r for r in report}
        self.assertTrue(by[11]["closed"])
        self.assertIn("still reproduce", by[12]["kept_open"])
        self.assertIn("not every ROM", by[13]["kept_open"])
        self.assertIn("past the old failure field", by[14]["kept_open"])
        self.assertNotIn(None, by)

    def test_dry_run_closes_nothing_and_unverified_close_is_reported(self):
        orig = full.gh_close_issue
        full.gh_close_issue = lambda issue, body: self.fail("dry run must not call gh")
        try:
            report = full.close_fixed(self.make_sigs(), "b" * 40, "a" * 40, set("abcdef"), self.records(), True)
        finally:
            full.gh_close_issue = orig
        self.assertFalse(any(r["closed"] for r in report))
        full.gh_close_issue = lambda issue, body: (False, "state after close: OPEN")
        stderr = io.StringIO()
        try:
            with contextlib.redirect_stderr(stderr):
                report = full.close_fixed(self.make_sigs(), "b" * 40, "a" * 40, set("abcdef"), self.records(), False)
        finally:
            full.gh_close_issue = orig
        self.assertIn("[close] FAILED to close #11: state after close: OPEN", stderr.getvalue())
        fixed = next(r for r in report if r["issue"] == 11)
        self.assertFalse(fixed["closed"])
        self.assertIn("OPEN", fixed["detail"])

    def test_inherit_rekeys_without_line_numbers_and_carries_fail_fields(self):
        import json
        prev = self.root / "prev-sigs.json"
        prev.write_text(json.dumps({
            "crates/x.rs:10 | boom": {"issue": 21, "first_rom": "a", "roms": ["a"], "count": 1},
            "crates/x.rs:99 | boom": {"issue": 22, "first_rom": "b", "roms": ["b"], "count": 1},
            "crates/t.rs:1 | tool": {"issue": 309, "first_rom": "c", "roms": ["c"], "count": 1},
        }))
        recs = {r: {"capture": {"crash": {"field": f}}} for r, f in (("a", 10), ("b", 20))}
        sigs = full.Signatures(self.root / "new-sigs.json", False)
        sigs.inherit(prev, recs)
        self.assertEqual(list(sigs.data), ["crates/x.rs | boom"])
        e = sigs.data["crates/x.rs | boom"]
        self.assertEqual((e["issue"], e["also_issues"]), (21, [22]))
        self.assertEqual(e["fail_fields"], {"a": 10, "b": 20})


class IssueBodyTests(unittest.TestCase):
    SENTINELS = ("CARTSENTINEL", "/Users/secret/path", "TITLESENTINEL", "rawmsg-SENTINEL")

    def record(self):
        crash = {"phase": "run", "location": "/Users/secret/path/crates/x.rs:1:1", "message": "boom 12", "field": 7}
        return {
            "cart_id": "CARTSENTINEL", "rom_id": "0123456789ab", "frames_captured": 5, "stage_label": "B",
            "title": "TITLESENTINEL", "rom_path": "/Users/secret/path/rom.z64", "crash_reason": "rawmsg-SENTINEL",
            "capture": {"crash": crash, "cart_id": "CARTSENTINEL", "stderr_tail": "TITLESENTINEL"},
        }

    def test_body_and_title_use_only_allowlisted_fields(self):
        rec = self.record()
        sig = full.crash_signature(rec["capture"])
        body = full.issue_body(rec, sig)
        for s in self.SENTINELS:
            self.assertNotIn(s, body)
        self.assertIn("0123456789ab", body)
        self.assertEqual(set(full.public_fields(rec, sig)), set(full.PUBLIC_FIELDS))

    def test_reason_id_is_stable_across_line_shifts(self):
        a = full.crash_signature(cap("crates/x.rs:10:5", "boom 1"))
        b = full.crash_signature(cap("crates/x.rs:400:9", "boom 2"))
        self.assertEqual(full.reason_id(a), full.reason_id(b))


if __name__ == "__main__":
    unittest.main()
