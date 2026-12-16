import json
import stat
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import approvals  # noqa: E402

FIELDS = {"rom_sha12": "a" * 12, "capture": "run-1", "fn64_sha": "65f02dfb", "frame": "d-0030", "field": 1800,
          "content_sha256": "c" * 64, "phash": "0123456789abcdef", "d_tier": "D1"}


class DhashTests(unittest.TestCase):
    def test_a_ramp_sets_every_bit_and_its_reverse_sets_none(self):
        down = bytes(range(72, 0, -1)[i] for i in range(72))
        up = bytes(range(72))
        self.assertEqual(approvals.dhash(down), "f" * 16)
        self.assertEqual(approvals.dhash(up), "0" * 16)

    def test_a_flat_image_hashes_to_zero_and_the_size_is_checked(self):
        self.assertEqual(approvals.dhash(bytes([7]) * 72), "0" * 16)
        with self.assertRaises(approvals.ApprovalError):
            approvals.dhash(b"\x00" * 71)

    def test_hamming_counts_differing_bits(self):
        self.assertEqual(approvals.hamming("0" * 16, "0" * 16), 0)
        self.assertEqual(approvals.hamming("0" * 16, "f" * 16), 64)
        self.assertEqual(approvals.hamming("0000000000000001", "0000000000000003"), 1)

    def test_a_failed_hash_raises(self):
        with tempfile.TemporaryDirectory() as d:
            fake = Path(d) / "ffmpeg"
            fake.write_text("#!/bin/sh\nexit 1\n")
            fake.chmod(0o755)
            with self.assertRaises(approvals.ApprovalError):
                approvals.image_phash(str(fake), Path(d) / "x.jpg")


class StoreTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.path = Path(self.tmp.name) / "reel" / "approvals.jsonl"
        self.store = approvals.ApprovalStore(self.path)

    def approve(self, **over):
        return self.store.approve(approvals.new_id(), {**FIELDS, **over})

    def statuses(self):
        return {a.id: a.status for a in self.store.current()}

    def test_a_new_approval_is_approved(self):
        a = self.approve()
        self.assertEqual(self.statuses(), {a.id: "approved"})

    def test_a_later_approval_of_the_same_frame_supersedes_and_other_frames_are_untouched(self):
        first = self.approve()
        other = self.approve(frame="d-0060")
        second = self.approve(content_sha256="d" * 64)
        self.assertEqual(self.statuses(), {first.id: "superseded", other.id: "approved", second.id: "approved"})

    def test_revoke_appends_and_never_edits(self):
        a = self.approve()
        before = self.path.read_text()
        self.store.revoke(a.id)
        self.assertEqual(self.statuses(), {a.id: "revoked"})
        self.assertTrue(self.path.read_text().startswith(before))
        self.assertEqual(len(self.path.read_text().splitlines()), 2)

    def test_only_an_approved_approval_can_be_revoked(self):
        first = self.approve()
        self.approve(content_sha256="d" * 64)
        for bad in (first.id, "appr-00000000"):
            with self.assertRaises(approvals.ApprovalError):
                self.store.revoke(bad)

    def test_a_revoked_frame_can_be_approved_again(self):
        a = self.approve()
        self.store.revoke(a.id)
        b = self.approve()
        self.assertEqual(self.statuses(), {a.id: "revoked", b.id: "approved"})

    def test_bad_fields_are_rejected_and_write_nothing(self):
        for over in ({"content_sha256": "zz"}, {"phash": "12"}, {"rom_sha12": "abc"}, {"frame": "../x"}, {"field": "1"}, {"capture": ""}):
            with self.assertRaises(approvals.ApprovalError, msg=str(over)):
                self.approve(**over)
        self.assertFalse(self.path.exists())

    def test_the_log_is_private_and_each_line_carries_the_schema(self):
        self.approve()
        self.assertEqual(stat.S_IMODE(self.path.stat().st_mode), 0o600)
        self.assertEqual(json.loads(self.path.read_text())["schema"], approvals.APPROVAL_SCHEMA)


if __name__ == "__main__":
    unittest.main()
