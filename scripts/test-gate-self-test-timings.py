#!/usr/bin/env python3
"""Every `--self-test` the gate runs leaves the gate's timings file untouched.

The gate exports FN64_GATE_TIMINGS to its steps. A self-test that runs fixture steps through
gate-timings.py with that variable still set appends them to the gate's own records, and a
fixture that fails on purpose then reads as a failed gate step (main-watch counted one as red).
"""
import os
import re
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SELF_TEST = re.compile(r"python3 (scripts/[\w.-]+\.py) --self-test")


def gate_self_tests():
    found = set()
    for source in ("scripts/local-gate.sh", ".github/workflows/ci.yml"):
        found.update(SELF_TEST.findall((ROOT / source).read_text()))
    return sorted(found)


def run_with_live_timings(script, tmp):
    timings = tmp / (Path(script).stem + ".timings.jsonl")
    timings.write_text("")
    env = dict(os.environ, FN64_GATE_TIMINGS=str(timings), FN64_GATE_RUN_ID="live", FN64_GATE_MODE="full")
    run = subprocess.run([sys.executable, script, "--self-test"], cwd=ROOT, env=env,
                         stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=300)
    return script, run, timings.read_text()


class SelfTestTimings(unittest.TestCase):
    def test_discovery_sees_the_gate_self_tests(self):
        found = gate_self_tests()
        self.assertIn("scripts/gate-light.py", found)
        self.assertIn("scripts/gate-timings.py", found)

    def test_no_self_test_writes_gate_timings(self):
        with tempfile.TemporaryDirectory() as tmp:
            with ThreadPoolExecutor() as pool:
                results = list(pool.map(lambda script: run_with_live_timings(script, Path(tmp)), gate_self_tests()))
        for script, run, written in results:
            with self.subTest(script=script):
                self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
                self.assertEqual(written, "", f"{script} --self-test wrote the gate's timings")

if __name__ == "__main__":
    unittest.main()
