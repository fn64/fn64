import argparse
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import runtime_screen as screen
from runtime_screen import paired, stage_d
import test_paired


class Screen(unittest.TestCase):
    def test_compares_tiers_and_every_role(self):
        row = {"trace": {"frame": ["x"], "flags": [2], "polls": [3], "gfx_tasks": 1}}
        changed = {"trace": {**row["trace"], "frame": ["y"]}}
        diff = screen.compare({"driven": row}, {"driven": changed})
        self.assertEqual(diff, {"divergences": {"driven/frame": 0}, "losses": [], "incomplete": []})
        crash = {"crash": {"location": "test"}}
        for role in ("driven", "probe", "control"):
            self.assertIn(f"{role}:crash", screen.compare({}, {role: crash})["losses"])
            self.assertFalse(screen.compare({role: crash}, {role: crash})["losses"])
        bad = {"trace": {"flags": [0], "polls": [0], "gfx_tasks": 0}}
        diff = screen.compare({"driven": row, "tiers": {"d2": True}}, {"driven": bad, "tiers": {"d2": False}})
        self.assertEqual(diff["losses"], ["graphics", "nonblank", "polls", "d2"])
        for failure in ({"timed_out": True}, {"crash": {"location": "exit:9"}}):
            self.assertTrue(screen.compare({"driven": failure}, {})["incomplete"])

    def test_cold_reservation(self):
        budget = screen.budget
        day = 1797984000
        with patch.object(budget, "needs_short", return_value=False):
            plan = budget.cold_plan({"guard": 1, "short": 20}, {"guard": 1800}, ["guard"], 9)
        self.assertEqual(plan.ordinary, 1800 + 20 + 2 * budget.BUILD)
        # Four midpoints, a tip repeat and two boundary checks for one witness.
        self.assertEqual(plan.diagnosis["guard"], 7 * 1800 + 4 * budget.BUILD)
        with patch.object(budget.time, "monotonic", return_value=0) as clock:
            slot = budget.ReplaySlot(day + 14 * 3600)
            self.assertTrue(slot.admit(plan, diagnose=True))
            clock.return_value = 8 * 3600
            self.assertFalse(slot.can_diagnose("guard"))
            self.assertTrue(slot.can_diagnose("short"))
            clock.return_value = 10 * 3600
            self.assertFalse(slot.admit(plan, diagnose=False))
            clock.return_value = 24 * 3600
            self.assertFalse(slot.fits(1))
        with patch.object(budget.time, "time", return_value=day + 15 * 3600) as wall, \
                patch.object(budget.time, "monotonic", return_value=1):
            slot = budget.ReplaySlot()
            self.assertTrue(slot.fits(1))
            wall.return_value = slot.deadline
            self.assertFalse(slot.fits(0))

    def test_deadline_at_dispatch(self):
        gate = stage_d.Gate(1, 20)
        slot = screen.budget.ReplaySlot(1797984000 + 15 * 3600)

        def wait_budget():
            return screen.wait_budget(slot)

        with patch.object(slot, "remaining", return_value=4 * paired.CAP_SECS), \
                patch.object(os, "getloadavg", return_value=(40, 0, 0)), \
                patch.object(stage_d.time, "sleep", side_effect=AssertionError):
            with self.assertRaises(screen.budget.DeadlineReached):
                gate.acquire(wait_budget)
        self.assertTrue(gate.sem.acquire(blocking=False))
        gate.release()
        prefix = ["fixture", "--wait-sec", str(stage_d.RUN_SLOT_WAIT_SECS), "--"]
        args = argparse.Namespace(policy="fixture", cap_secs=paired.CAP_SECS, nice=10, quiet=True,
                                  run_slot=prefix, wait_budget=wait_budget)
        with tempfile.TemporaryDirectory() as temp, patch.object(os, "getloadavg", return_value=(0, 0, 0)), \
                patch.object(slot, "remaining", return_value=4 * paired.CAP_SECS + 43), \
                patch.object(stage_d.subprocess, "Popen") as popen:
            popen.return_value.wait.return_value = stage_d.RUN_SLOT_BUSY_EXIT
            stage_d.capture(args, gate, Path(temp) / "input", Path(temp) / "output", 1, None, False)
            self.assertEqual(popen.call_args.args[0][2], "21")
            self.assertEqual(prefix[2], str(stage_d.RUN_SLOT_WAIT_SECS))

    def test_short_boundary(self):
        trace = {"frame": ["x"] * 1800, "flags": [2] * 1800, "polls": [1] * 1800,
                 "ai_buffers": [0] * 30, "audio_nonzero": list(range(30)), "si_dma": list(range(30)),
                 "ai_rate_changes": [[0, 30], [1500, 42]], "gfx_tasks": 10,
                 "holds": [{"from": 1490, "to": 1520, "reads": 9, "buttons": 1, "stick": [0, 1]}]}
        run = {"schema": stage_d.RUN_SCHEMA, "vi_fields": 1800, "timed_out": False,
               "trace": trace, "crash": {"location": "late"}, "ai_rate_hz": 42}
        self.assertIsNone(screen.short_prefix(run))
        trace["at_1500"] = {"gfx_tasks": 0, "hold_reads": 4}
        prefix = screen.short_prefix(run)
        self.assertIsNone(prefix["crash"])
        self.assertEqual(prefix["trace"]["holds"][0]["reads"], 4)
        self.assertEqual(prefix["trace"]["audio_nonzero"], list(range(25)))
        self.assertEqual(prefix["ai_rate_hz"], 30)
        self.assertEqual(prefix["trace"]["gfx_tasks"], 0)
        base = {"driven": {**prefix, "trace": {**prefix["trace"], "gfx_tasks": 1}}}
        self.assertEqual(screen.compare(base, {"driven": prefix})["losses"], ["graphics"])
        self.assertIsNone(screen.short_prefix({**run, "vi_fields": 1500}))
        self.assertIsNone(screen.short_prefix({**run, "timed_out": True}))

    def test_guard_rotation(self):
        spec = json.loads(screen.GUARDS.read_text())
        fixed = set(spec["history"]) | {k for group in spec["variety"].values() for k in group.values()}
        keys = [k.ljust(64, "0") for k in fixed] + [paired.sha256(bytes([n])) for n in range(32)]
        first = screen.guards(keys, "a", screen.GUARDS)
        self.assertEqual(first, screen.guards(keys[::-1], "a", screen.GUARDS))
        self.assertNotEqual(first, screen.guards(keys, "b", screen.GUARDS))
        self.assertEqual(len(first), len(fixed) + 4)
        self.assertTrue({"7247b79c4947", "f35d2423ebcb", "33d4609661bd", "9ccebc317b7e"} <= fixed)
        with self.assertRaises(ValueError):
            screen.guards(keys[1:], "a", screen.GUARDS)
        with self.assertRaises(ValueError):
            screen.guards(keys + [keys[0][:-1] + "1"], "a", screen.GUARDS)

    def test_muted_probe_crash(self):
        with tempfile.TemporaryDirectory() as temp, patch.dict(os.environ, {}, clear=True):
            out = Path(temp).resolve()
            binaries = {}
            for arm in paired.ARMS:
                path = out / arm
                path.write_text(test_paired.FAKE_PROBE % {"python": sys.executable, "build": arm, "hex": "x"})
                binaries[arm] = path
            source = out / "fixture"
            source.write_bytes(test_paired.rom_image({"control": "d2", "candidate": "late-probe-crash"}, 1))
            key = paired.sha256(source.read_bytes())
            roms = {"rom-0000": (str(source), key)}
            with patch.object(stage_d, "run_slot_prefix", return_value=test_paired.RUN_SLOT), \
                    patch.object(os, "getloadavg", return_value=(0, 0, 0)):
                report = screen.panel(out, [key], roms, binaries, None)
            self.assertEqual(report["losses"], 1)
            row = json.loads((out / "run-0000/diff.json").read_bytes())[key]
            self.assertIn("probe:crash", row["losses"])
            self.assertIn("d2", row["losses"])

    def test_end_to_end(self):
        with tempfile.TemporaryDirectory() as temp, patch.dict(os.environ, {}, clear=True):
            root = Path(temp).resolve()
            fixture = root / "input"
            fixture.write_bytes(bytes.fromhex("80371240") + bytes(60))
            key = paired.sha256(fixture.read_bytes())
            index = root / "index.json"
            index.write_text(json.dumps({"entries": [{"path": str(fixture), "sha256": key}]}))
            guards = root / "guards.json"
            guards.write_text(json.dumps({"history": [key[:12]]}))

            def build(sha, out):
                binary = out / sha
                binary.write_text(sha)
                return binary

            def capture(args, gate, path, dest, role, seconds, mute):
                candidate = args.binary.read_text() == "new"
                n = seconds * stage_d.FPS
                crash = candidate and n == 1500
                count = 1212 if crash else n
                trace = {"frame": ["x"] * count, "polls": [1] * count, "flags": [2] * count,
                         "holds": [], "gfx_tasks": 1, "audio_nonzero": [0] * (count // 60),
                         "ai_buffers": [0] * (count // 60)}
                data = {"schema": stage_d.RUN_SCHEMA, "rom_sha256": key, "policy_sha256": args.policy.name,
                        "target_fields": n, "vi_fields": count, "timed_out": False, "trace": trace,
                        "cap_secs": args.cap_secs, "mute_from": None,
                        "crash": {"location": "synthetic", "message": "test"} if crash else None}
                stage_d.write_json(dest / role / "run.json", data)

            with patch.object(screen.receipt, "INDEX_COUNT", 1), \
                    patch.object(screen.receipt, "INDEX_SHA", paired.sha256(index.read_bytes())), \
                    patch.object(screen, "guards", return_value=[key]), \
                    patch.object(screen.nightly, "DEFAULT_INDEX", index), patch.object(screen, "build", build), \
                    patch.object(stage_d, "run_slot_prefix", return_value=["fixture"]), \
                    patch.object(stage_d, "capture_role", capture):
                rc = screen.screen(root, "base", "new", guards, True)
            self.assertEqual(rc, 1)
            self.assertEqual((root / "first.input").read_bytes(), fixture.read_bytes())
            report = json.loads((root / "report.json").read_text())
            self.assertEqual([report["phases"][k]["losses"] for k in ("600", "1500", "full")], [0, 1, 0])


if __name__ == "__main__":
    unittest.main()
