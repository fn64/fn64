import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import approvals  # noqa: E402
import cohort  # noqa: E402

A, B = "a" * 64, "b" * 64


def rom(rid=A, **over):
    return {"rom": rid, "checks": {"boots": True}, **over}


def doc(*roms, **over):
    return {"schema": cohort.COHORT_SCHEMA, "name": "cohort-1", "roms": list(roms), **over}


class ParseTests(unittest.TestCase):
    def test_a_missing_or_null_check_is_unknown_never_a_pass(self):
        c = cohort.parse_cohort(doc(rom(checks={"boots": True, "in_game": None})), "cohort-1")
        got = c.roms[A[:12]].checks
        self.assertEqual((got["boots"], got["in_game"], got["play_10min"], got["audio_correct"]), (True, None, None, None))
        self.assertEqual(set(got), set(cohort.CHECK_IDS))

    def test_the_ledger_key_and_the_short_id_name_the_same_rom(self):
        self.assertEqual(set(cohort.parse_cohort(doc(rom(A)), "c").roms), {A[:12]})
        self.assertEqual(set(cohort.parse_cohort(doc(rom(A[:12])), "c").roms), {A[:12]})

    def test_full_speed_is_derived_from_the_vi_rate_only_when_the_ledger_left_it_null(self):
        for vi, want in [(100.0, True), (99.9, False), (240, True)]:
            with self.subTest(vi):
                r = cohort.parse_cohort(doc(rom(vi_rate_pct=vi)), "c").roms[A[:12]]
                self.assertEqual((r.checks["full_speed"], r.derived), (want, ("full_speed",)))
        given = cohort.parse_cohort(doc(rom(checks={"full_speed": False}, vi_rate_pct=150)), "c").roms[A[:12]]
        self.assertEqual((given.checks["full_speed"], given.derived), (False, ()))
        none = cohort.parse_cohort(doc(rom()), "c").roms[A[:12]]
        self.assertEqual((none.checks["full_speed"], none.derived), (None, ()))

    def test_signatures_are_strings_or_objects_and_unknown_keys_are_ignored(self):
        d = doc(rom(signatures=["stall:a", {"signature": "stall:b", "impact_rank": 2, "roms_unblocked": 9, "owner": "Stage D", "weighted_reach": 3}, "stall:a"],
                    stage="D1", save_medium="none"), status="draft", rule="picked by a rule")
        r = cohort.parse_cohort(d, "c").roms[A[:12]]
        self.assertEqual(r.signatures, ({"signature": "stall:a", "rank": None, "roms": None, "owner": None},
                                        {"signature": "stall:b", "rank": 2, "roms": 9, "owner": "Stage D"}))

    def test_bad_files_are_refused_with_a_reason(self):
        for name, bad in [("schema", {**doc(rom()), "schema": "x"}), ("rom id", doc(rom("xyz"))), ("unknown check", doc(rom(checks={"vibes": True}))),
                          ("check value", doc(rom(checks={"boots": "yes"}))), ("vi rate", doc(rom(vi_rate_pct="fast"))), ("bool vi rate", doc(rom(vi_rate_pct=True))),
                          ("duplicate", doc(rom(), rom(A[:12]))), ("signatures", doc(rom(signatures="stall:x"))), ("signature item", doc(rom(signatures=[{"rank": 1}]))), ("signature rank", doc(rom(signatures=[{"signature": "s", "impact_rank": "1"}]))), ("evidence", doc(rom(evidence={"vibes": "x"}))),
                          ("roms", {**doc(), "roms": {}})]:
            with self.subTest(name), self.assertRaises(cohort.CohortError):
                cohort.parse_cohort(bad, "c")

    def test_the_queue_maps_signatures_to_ranks_and_refuses_duplicates_and_bad_ranks(self):
        q = cohort.parse_queue({"schema": cohort.QUEUE_SCHEMA, "queue": [{"rank": 1, "signature": "stall:a", "roms": 9}, {"rank": 2, "signature": "stall:b"}]})
        self.assertEqual(q["ranks"], {"stall:a": {"rank": 1, "roms": 9}, "stall:b": {"rank": 2, "roms": None}})
        for bad in ({"queue": [{"rank": 0, "signature": "s"}]}, {"queue": [{"rank": 1, "signature": "s"}, {"rank": 2, "signature": "s"}]}, {"queue": [{"rank": 1}]}):
            with self.subTest(bad), self.assertRaises(cohort.CohortError):
                cohort.parse_queue({"schema": cohort.QUEUE_SCHEMA, **bad})


class PayloadTests(unittest.TestCase):
    def test_no_directory_is_no_cohorts_and_no_problems(self):
        out = cohort.payload(Path("/nonexistent/cohort"))
        self.assertEqual((out["cohorts"], out["queue"], out["problems"]), ([], None, []))

    def test_the_queue_is_read_from_nightly_first_then_from_the_cohort_directory(self):
        def queue(rank):
            return json.dumps({"schema": cohort.QUEUE_SCHEMA, "queue": [{"rank": rank, "signature": "stall:a", "roms": 1, "owner": "x", "by_block": {}}]})
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp) / "cohort"
            d.mkdir()
            (d / "impact-queue.json").write_text(queue(5))
            self.assertEqual(cohort.payload(d)["queue"]["ranks"]["stall:a"]["rank"], 5)
            (Path(tmp) / "nightly").mkdir()
            (Path(tmp) / "nightly" / "impact-queue.json").write_text(queue(2))
            self.assertEqual(cohort.payload(d)["queue"]["ranks"]["stall:a"]["rank"], 2)

    def test_a_broken_file_is_reported_and_left_out_while_the_others_load(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            (d / "cohort-1.json").write_text(json.dumps(doc(rom())))
            (d / "cohort-2.json").write_text("{nope")
            (d / "cohort-3.json").write_text(json.dumps({**doc(rom()), "schema": "old"}))
            (d / "impact-queue.json").write_text(json.dumps({"schema": "wrong", "queue": []}))
            (d / "notes.json").write_text("{}")
            out = cohort.payload(d)
        self.assertEqual([c["name"] for c in out["cohorts"]], ["cohort-1"])
        self.assertEqual(sorted(p["file"] for p in out["problems"]), ["cohort-2.json", "cohort-3.json", "impact-queue.json"])
        self.assertIsNone(out["queue"])


class VerifiedTests(unittest.TestCase):
    def store(self, tmp):
        return approvals.ApprovalStore(Path(tmp) / "approvals.jsonl")

    def test_the_latest_verify_or_unverify_wins_and_current_ignores_them(self):
        with tempfile.TemporaryDirectory() as tmp:
            s = self.store(tmp)
            s.set_verified(A[:12], True)
            s.set_verified(B[:12], True)
            s.set_verified(A[:12], False)
            self.assertEqual(set(s.verified()), {B[:12]})
            s.set_verified(A[:12], True)
            self.assertEqual(set(s.verified()), {A[:12], B[:12]})
            self.assertEqual(s.current(), [])

    def test_a_malformed_verify_event_is_loud(self):
        with tempfile.TemporaryDirectory() as tmp:
            s = self.store(tmp)
            s.log.append({"schema": approvals.APPROVAL_SCHEMA, "op": "verify", "ts": "t", "rom_sha12": "nothex"})
            with self.assertRaises(approvals.ApprovalError):
                s.verified()
            with self.assertRaises(approvals.ApprovalError):
                s.set_verified("nothex", True)

    def test_an_unknown_op_is_still_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            s = self.store(tmp)
            s.log.append({"schema": approvals.APPROVAL_SCHEMA, "op": "bless", "ts": "t"})
            with self.assertRaises(approvals.ApprovalError):
                s.current()


if __name__ == "__main__":
    unittest.main()
