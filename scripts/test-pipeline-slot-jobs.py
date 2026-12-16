#!/usr/bin/env python3
"""Tests for scripts/pipeline-slot-jobs.sh: CARGO_BUILD_JOBS follows the held build slots and the load."""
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
        self.bin = Path(self.tmp.name) / "bin"
        self.bin.mkdir()
        sysctl = self.bin / "sysctl"
        sysctl.write_text('#!/bin/sh\n[ -n "$FAKE_LOAD5" ] || exit 1\necho "{ 1.00 $FAKE_LOAD5 1.00 }"\n')
        sysctl.chmod(0o755)

    def tearDown(self):
        self.tmp.cleanup()

    def run_script(self, args, active=None, load5="5.00", **env):
        e = {k: v for k, v in os.environ.items()
             if k not in ("CARGO_BUILD_JOBS", "FN64_BUILD_JOBS_ADAPTIVE", "FN64_BUILD_JOBS_AUTO", "FN64_BUILD_JOBS_CLI")}
        e["PATH"] = f"{self.bin}{os.pathsep}{e['PATH']}"
        e["FAKE_LOAD5"] = "" if load5 is None else load5
        if active is not None:
            e["FAKE_ACTIVE"] = str(active)
        e.update(env)
        r = subprocess.run([str(SCRIPT), str(self.cli), *args], env=e, capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr)
        return r.stdout

    def jobs(self, active=None, **env):
        return self.run_script(["--", "sh", "-c", 'printf "%s" "${CARGO_BUILD_JOBS-unset}"'], active, **env)

    def pick(self, active=None, **env):
        return self.run_script(["--pick"], active, **env).strip()

    def test_up_to_two_held_slots_get_six_jobs(self):
        for active in (1, 2):
            self.assertEqual(self.jobs(active), "6", active)

    def test_all_three_held_get_four_jobs(self):
        self.assertEqual(self.jobs(3), "4")

    def test_the_landing_slot_above_capacity_gets_three_jobs(self):
        self.assertEqual(self.jobs(4), "3")

    def test_load_lowers_the_count_even_with_few_slots_held(self):
        self.assertEqual(self.jobs(1, load5="19.99"), "6")
        self.assertEqual(self.jobs(1, load5="20.00"), "4")
        self.assertEqual(self.jobs(1, load5="32.40"), "4")
        self.assertEqual(self.jobs(1, load5="33.10"), "3")

    def test_an_unreadable_load_is_ignored(self):
        self.assertEqual(self.jobs(2, load5=None), "6")

    def test_pick_reports_the_value_for_right_now_without_running_anything(self):
        self.assertEqual(self.pick(2), "6")
        self.assertEqual(self.pick(4), "3")

    def test_a_value_it_chose_is_marked_for_a_gate_to_repick(self):
        out = self.run_script(["--", "sh", "-c", 'printf "%s|%s" "${FN64_BUILD_JOBS_AUTO-}" "${FN64_BUILD_JOBS_CLI-}"'], 2)
        self.assertEqual(out, f"1|{self.cli}")

    def test_an_explicit_value_is_not_marked_for_repicking(self):
        out = self.run_script(["--", "sh", "-c", 'printf "%s" "${FN64_BUILD_JOBS_AUTO-}"'], 2, CARGO_BUILD_JOBS="8")
        self.assertEqual(out, "")

    def test_an_explicit_value_is_kept(self):
        self.assertEqual(self.jobs(3, CARGO_BUILD_JOBS="8"), "8")

    def test_opt_out_leaves_it_unset(self):
        self.assertEqual(self.jobs(3, FN64_BUILD_JOBS_ADAPTIVE="off"), "unset")

    def test_an_unreadable_status_falls_back_to_six(self):
        self.assertEqual(self.jobs(3, FAKE_STATUS_FAIL="1"), "6")

    def refresh_shell(self, script):
        """local-gate.sh's own refresh_jobs, cut from the script, then SCRIPT in one shell. The picker
        is a fake printing $PICK (exit 1 when it is empty); the real one is tested above."""
        gate = (SCRIPT.parent / "local-gate.sh").read_text()
        start = gate.index("refresh_jobs() {")
        func = gate[start:gate.index("\n}\n", start) + 3]
        root = Path(self.tmp.name) / "root"
        (root / "scripts").mkdir(parents=True, exist_ok=True)
        picker = root / "scripts" / "pipeline-slot-jobs.sh"
        picker.write_text('#!/bin/sh\n[ -n "$PICK" ] || exit 1\necho "$PICK"\n')
        picker.chmod(0o755)
        body = f'set -euo pipefail\nnextest_default=5\ntrial_flag="$FLAG"\nNEXTEST_TEST_THREADS=5\n{func}{script}'
        e = dict(os.environ, FN64_BUILD_JOBS_AUTO="1", FN64_BUILD_JOBS_CLI="cli", FLAG=str(root / "trial flag"))
        r = subprocess.run(["bash", "-c", body], cwd=root, env=e, capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr)
        return r.stdout

    def test_nextest_threads_follow_the_jobs_only_during_the_trial(self):
        show = 'printf "%s %s;" "$CARGO_BUILD_JOBS" "$NEXTEST_TEST_THREADS";'
        steps = ["PICK=4", "PICK=4", ': > "$FLAG"; PICK=4', 'PICK=3', 'rm "$FLAG"; PICK=4',
                 ': > "$FLAG"; PICK=3', 'rm "$FLAG"; PICK=', ': > "$FLAG"; PICK=x']
        script = " ".join(f"{step}; refresh_jobs; {show}" for step in steps)
        # nextest: the default 5 outside the trial, the picked jobs during it, back to 5 when it
        # ends, even when the next pick fails (empty) or is not a number.
        self.assertEqual(self.refresh_shell("export PICK; " + script),
                         "4 5;4 5;4 4;3 3;4 5;3 3;3 5;3 5;")

if __name__ == "__main__":
    unittest.main()
