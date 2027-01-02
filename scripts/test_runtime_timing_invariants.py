#!/usr/bin/env python3
"""check-timing-invariants.py: an untouched Compare is not a lost timer interrupt, and a verdict
carries the corpus key of its ROM whatever the file's byte order."""
import contextlib
import hashlib
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("check_timing_invariants", ROOT / "scripts" / "check-timing-invariants.py")
checker = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = checker
spec.loader.exec_module(checker)

INVARIANTS = checker.load_invariants()


def compare_verdict(seconds: int, events: dict[int, tuple[int, int]]) -> dict:
    """The verdict on a GuestKernel run with {second: (Count==Compare matches, timer interrupts)}."""
    rows = [{"vi_interrupt": 60, "guest_interrupt_rcp": 60} for _ in range(seconds)]
    for at, (matches, taken) in events.items():
        rows[at] |= {"cp0_compare_match": matches, "guest_interrupt_timer": taken}
    verdicts = checker.evaluate(INVARIANTS, checker.load_census(checker._synthetic(rows)))
    return next(v for v in verdicts if v["invariant"] == "cp0.compare_interrupt_taken")


class CompareInterrupt(unittest.TestCase):
    def assertStatus(self, want, seconds, events):
        verdict = compare_verdict(seconds, events)
        self.assertEqual(verdict["status"], want, verdict)
        return verdict

    def test_count_passing_an_untouched_compare_is_not_scored(self):
        self.assertStatus("not_applicable", 180, {91: (1, 0)})
        # A longer run wraps more than once. 2**33 master cycles are 91.63 s.
        self.assertStatus("not_applicable", 600, {int(k * 2**33 / 93_750_000): (1, 0) for k in range(1, 7)})
        # Count need not start from zero, nor wrap on a second's edge.
        for start in range(0, 91 * 4):
            at = [int(start / 4 + k * 2**33 / 93_750_000) for k in range(4)]
            self.assertStatus("not_applicable", 400, {second: (1, 0) for second in at})
        self.assertStatus("not_applicable", 180, {40: (1, 0), 132: (1, 0)})

    def test_a_lost_interrupt_still_fails(self):
        for events in ({10: (1, 0), 11: (1, 0)},
                       {91: (1, 0), 120: (1, 0)},
                       {91: (1, 0), 183: (2, 0)},
                       {91: (1, 0), 185: (1, 0)},
                       # Each gap could be a wrap, but two wraps take 183.25 s.
                       {10: (1, 0), 101: (1, 0), 192: (1, 0)},
                       # Spaced like wraps, but the guest took one: it has a timer.
                       {5: (1, 1), 96: (1, 0), 188: (1, 0)},
                       {at: (30, 0) for at in range(5, 100)},
                       {at: (30, 20) for at in range(5, 100)}):
            self.assertStatus("fail", 200, events)

    def test_one_second_is_too_little_evidence_but_keeps_its_counts(self):
        verdict = self.assertStatus("not_applicable", 20, {10: (30, 0)})
        self.assertEqual((verdict["applicable_seconds"], verdict["failing_seconds"]), (1, 1))

    def test_a_working_timer_passes(self):
        self.assertStatus("pass", 120, {at: (30, 30) for at in range(5, 120)})
        self.assertStatus("pass", 120, {10: (1, 1), 11: (1, 1)})

    def test_other_invariants_still_fail_on_one_second(self):
        one = [{"checkpoint_yield": 10, "checkpoint_equal_priority_handoff": 3}]
        verdicts = {v["invariant"]: v["status"] for v in
                    checker.evaluate(INVARIANTS, checker.load_census(checker._synthetic(one)))}
        self.assertEqual(verdicts["sched.no_equal_priority_timeslice"], "fail")


class RomKey(unittest.TestCase):
    """One synthetic image in the three byte orders, filed as stage_d.py files it."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        z64 = bytes(range(64))
        v64 = b"".join(z64[i:i + 2][::-1] for i in range(0, 64, 2))
        n64 = b"".join(z64[i:i + 4][::-1] for i in range(0, 64, 4))
        self.normalized = hashlib.sha256(z64).hexdigest()
        self.raw = {name: hashlib.sha256(data).hexdigest() for name, data in (("z64", z64), ("v64", v64), ("n64", n64))}
        self.assertEqual(len(set(self.raw.values())), 3)

    def run_dir(self, where, **record):
        path = self.root / where
        path.mkdir(parents=True)
        (path / "run.json").write_text(json.dumps(record))
        census = checker._synthetic([{"vi_interrupt": 60}] * 3)
        (path / "diag-census.json").write_text(json.dumps({"timing": census}))
        return path

    def test_every_verdict_of_a_stage_d_run_carries_the_corpus_key(self):
        for order, raw in self.raw.items():
            path = self.run_dir(f"runs/{raw[:12]}/driven", rom_sha256=self.normalized,
                                timing_stamp={"raw_file_key": raw[:12]})
            self.assertEqual({row["rom"] for row in checker.check_dir(INVARIANTS, path)}, {raw[:12]}, order)

    def test_a_run_outside_the_corpus_layout_is_keyed_by_its_stamp(self):
        for order, raw in self.raw.items():
            path = self.run_dir(f"adhoc-{order}", rom_sha256=self.normalized, timing_stamp={"raw_file_key": raw[:12]})
            self.assertEqual(checker.rom_id(path), raw[:12])

    def test_one_directory_has_one_key_however_it_is_spelled(self):
        raw = self.raw["n64"][:12]
        for record in ({"rom_sha256": self.normalized}, None):
            path = self.run_dir(f"runs/{raw}/{'stampless' if record else 'crashed'}", **(record or {}))
            if record is None:
                (path / "run.json").unlink()
            for spelling in (path, path / ".." / path.name, path.parent / "." / path.name):
                self.assertEqual(checker.rom_id(spelling), raw, spelling)
            with contextlib.chdir(path):
                self.assertEqual(checker.rom_id(Path(".")), raw)

    def test_a_directory_and_a_stamp_that_disagree_are_refused(self):
        path = self.run_dir(f"runs/{self.raw['n64'][:12]}/driven", timing_stamp={"raw_file_key": self.raw["v64"][:12]})
        with self.assertRaisesRegex(ValueError, "one run names several ROMs"):
            checker.check_dir(INVARIANTS, path)
        # The refusal leaves no earlier verdicts behind for a caller to read.
        jsonl = self.root / "verdicts.jsonl"
        jsonl.write_text('{"rom": "stale"}\n')
        done = subprocess.run([sys.executable, checker.__file__, str(path), "--jsonl", str(jsonl)], capture_output=True, text=True)
        self.assertEqual((done.returncode, jsonl.read_text()), (2, ""), done.stderr)

    def test_verdicts_are_written_in_place(self):
        jsonl, other_name = self.root / "verdicts.jsonl", self.root / "linked.jsonl"
        jsonl.write_text('{"rom": "stale"}\n')
        os.link(jsonl, other_name)
        path = self.run_dir(f"runs/{self.raw['n64'][:12]}/driven")
        subprocess.run([sys.executable, checker.__file__, str(path), "--jsonl", str(jsonl)], check=True, capture_output=True)
        roms = {json.loads(line)["rom"] for line in other_name.read_text().splitlines()}
        self.assertEqual(roms, {self.raw["n64"][:12]})

    def test_a_link_does_not_hide_the_corpus_key_at_either_end(self):
        a, b = self.raw["n64"][:12], self.raw["v64"][:12]
        archive = self.run_dir("archive/one", rom_sha256=self.normalized)
        filed = self.run_dir(f"runs/{a}/driven", rom_sha256=self.normalized)
        (self.root / "runs" / b).mkdir()
        self.link(self.root / "runs" / b / "driven", archive)
        self.link(self.root / "latest", filed)
        self.assertEqual(checker.rom_id(self.root / "runs" / b / "driven"), b)
        self.assertEqual(checker.rom_id(self.root / "latest"), a)
        shouted = self.root / "RUNS" / b.upper() / "driven"
        if shouted.exists():
            self.assertEqual(checker.rom_id(shouted), b)
        (archive / "run.json").write_text(json.dumps({"timing_stamp": {"raw_file_key": a}}))
        with self.assertRaisesRegex(ValueError, "one run names several ROMs"):
            checker.rom_id(self.root / "runs" / b / "driven")

    def test_another_case_of_the_layout_counts_only_as_the_same_directory(self):
        a, b = "a" * 12, "b" * 12
        self.run_dir(f"runs/{b}/driven", rom_sha256=self.normalized)
        other = self.root / "RUNS" / b.upper() / "driven"
        if other.exists():
            self.assertEqual(checker.rom_id(other), b)
        else:
            self.run_dir(f"RUNS/{b.upper()}/driven", timing_stamp={"raw_file_key": a})
            self.assertEqual(checker.rom_id(other), a)

    def link(self, at, to):
        if os.name == "nt":
            subprocess.run(["cmd", "/c", "mklink", "/J", str(at), str(to)], check=True, capture_output=True)
        else:
            at.symlink_to(to, target_is_directory=True)

    def test_runs_without_a_stamp_keep_a_key(self):
        old = self.run_dir("old", rom_sha256=self.normalized)
        self.assertEqual(checker.rom_id(old), self.normalized[:12])
        # A boot crash: run.json has neither, or was never written.
        raw = self.raw["n64"][:12]
        crashed = self.run_dir(f"runs/{raw}/driven", rom_sha256=None, timing_stamp=None)
        self.assertEqual(checker.rom_id(crashed), raw)
        (crashed / "run.json").unlink()
        self.assertEqual(checker.rom_id(crashed), raw)


if __name__ == "__main__":
    unittest.main()
