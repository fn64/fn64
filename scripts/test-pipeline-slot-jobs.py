#!/usr/bin/env python3
"""Tests for scripts/pipeline-slot-jobs.sh: CARGO_BUILD_JOBS follows the held build slots."""
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "pipeline-slot-jobs.sh"
FAKE_CLI = """\
const [cmd, ...rest] = process.argv.slice(2);
if (cmd === 'status') {
  if (process.env.FAKE_STATUS_FAIL) process.exit(1);
  console.log(JSON.stringify({pool: 'build', active: Number(process.env.FAKE_ACTIVE), capacity: 3}));
}
"""


class SlotJobs(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.cli = Path(self.tmp.name) / "fake-slot.mjs"
        self.cli.write_text(FAKE_CLI)

    def tearDown(self):
        self.tmp.cleanup()

    def jobs(self, active=None, **env):
        e = {k: v for k, v in os.environ.items() if k not in ("CARGO_BUILD_JOBS", "FN64_BUILD_JOBS_ADAPTIVE")}
        if active is not None:
            e["FAKE_ACTIVE"] = str(active)
        e.update(env)
        r = subprocess.run([str(SCRIPT), str(self.cli), "--", "sh", "-c", 'printf "%s" "${CARGO_BUILD_JOBS-unset}"'],
                           env=e, capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr)
        return r.stdout

    def test_up_to_two_held_slots_get_six_jobs(self):
        for active in (1, 2):
            self.assertEqual(self.jobs(active), "6", active)

    def test_all_three_held_get_four_jobs(self):
        self.assertEqual(self.jobs(3), "4")

    def test_the_landing_slot_above_capacity_counts_too(self):
        self.assertEqual(self.jobs(4), "4")

    def test_an_explicit_value_is_kept(self):
        self.assertEqual(self.jobs(3, CARGO_BUILD_JOBS="8"), "8")

    def test_opt_out_leaves_it_unset(self):
        self.assertEqual(self.jobs(3, FN64_BUILD_JOBS_ADAPTIVE="off"), "unset")

    def test_an_unreadable_status_falls_back_to_six(self):
        self.assertEqual(self.jobs(3, FAKE_STATUS_FAIL="1"), "6")


if __name__ == "__main__":
    unittest.main()
