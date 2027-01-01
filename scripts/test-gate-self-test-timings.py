#!/usr/bin/env python3
"""Every `--self-test` the gate runs, and every `scripts/test-gate-*.py` (which starts fixture
gate streams), leaves the gate's timings file and its lifecycle records untouched.

The gate exports FN64_GATE_TIMINGS to its steps. A self-test that runs fixture steps through
gate-timings.py with that variable still set appends them to the gate's own records, and a
fixture that fails on purpose then reads as a failed gate step (main-watch counted one as red).
FN64_GATE_EVENTS / FN64_GATE_KEY (scripts/gate_measure.py) are held to the same rule: a fixture
event would read as a real gate's lifecycle.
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
GATE_TEST = re.compile(r"python3 (scripts/test-gate-[\w.-]+\.py)\s*$", re.M)
THIS = f"scripts/{Path(__file__).name}"


def gate_self_tests():
    """(script, args) for each check that runs fixture gate steps inside the gate."""
    # The timing sentinel is the full gate's single execution of the train fixtures.
    found = {("scripts/land-train.py", "--self-test")}
    for source in ("scripts/local-gate.sh", ".github/workflows/ci.yml"):
        text = (ROOT / source).read_text()
        found.update((script, "--self-test") for script in SELF_TEST.findall(text))
        found.update((script, None) for script in GATE_TEST.findall(text) if script != THIS)
    return sorted(found, key=lambda c: (c[0], c[1] or ""))


def run_with_live_timings(check, tmp):
    script, arg = check
    timings = tmp / (Path(script).stem + ".timings.jsonl")
    events = tmp / (Path(script).stem + ".events.jsonl")
    timings.write_text("")
    events.write_text("")
    env = dict(os.environ, FN64_GATE_TIMINGS=str(timings), FN64_GATE_RUN_ID="live", FN64_GATE_MODE="full",
               FN64_GATE_EVENTS=str(events), FN64_GATE_KEY="live")
    # main-watch runs under `ci`-class nice +10; land-train.py --self-test can exceed 300s under load.
    run = subprocess.run([sys.executable, script, *([arg] if arg else [])], cwd=ROOT, env=env,
                         stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=600)
    return check, run, timings.read_text() + events.read_text()


class SelfTestTimings(unittest.TestCase):
    def test_discovery_sees_the_gate_self_tests(self):
        found = gate_self_tests()
        self.assertIn(("scripts/land-train.py", "--self-test"), found)
        self.assertIn(("scripts/gate-light.py", "--self-test"), found)
        self.assertIn(("scripts/gate-timings.py", "--self-test"), found)
        self.assertIn(("scripts/gate_measure.py", "--self-test"), found)
        self.assertIn(("scripts/test-gate-light-stop.py", None), found)
        self.assertNotIn((THIS, None), found)

    def test_no_self_test_writes_gate_timings(self):
        with tempfile.TemporaryDirectory() as tmp:
            with ThreadPoolExecutor() as pool:
                results = list(pool.map(lambda check: run_with_live_timings(check, Path(tmp)), gate_self_tests()))
        for (script, arg), run, written in results:
            with self.subTest(script=script):
                self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
                self.assertEqual(written, "", f"{script} {arg or ''} wrote the gate's timings or lifecycle records")

if __name__ == "__main__":
    unittest.main()
