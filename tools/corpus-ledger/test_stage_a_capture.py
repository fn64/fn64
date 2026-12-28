"""Synthetic CLI doubles for the assisted-only pilot. No corpus or ledger access."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import normalize
import stage_a_capture as pilot


FAKE = r"""
import json, os, sys
from pathlib import Path

home = Path(__file__).parent
env = os.environ
assert Path(env["TMPDIR"]).parent.parent == home
assert "FN64_INJECTED" not in env
if sys.argv[1] == "select-boot-capture":
    assert "FN64_BOOT_CAPTURE_RECEIPT" not in env
    assert sys.argv[2] == "--rom" and sys.argv[4] == "--output"
    assert Path(sys.argv[3]).parent == Path(env["TMPDIR"])
    s = (home / "selection").read_text()
    print(s)
    if json.loads(s)["selected_index"] is None:
        print("diagnostic from the evaluator", file=sys.stderr)
        sys.exit("no capture passed gate preparation")
    with Path(sys.argv[5]).open("xb") as dest:
        dest.write((home / "receipt").read_bytes())
else:
    assert sys.argv[1:] == ["gate-rom-recompile"]
    assert env["FN64_RECOMPILE_JOBS"] == "2"
    assert Path(env["FN64_DISCOVER_ROM"]).parent == Path(env["TMPDIR"])
    assert Path(env["FN64_BOOT_CAPTURE_RECEIPT"]).read_bytes() == (home / "receipt").read_bytes()
    assert Path(env["FN64_CARGO_ARTIFACTS"]) == home / "artifacts"
    g = json.loads((home / "report").read_text())
    print("rom_sha256=" + g["normalized_rom_sha256"])
    print(f"generated runners: banks=1 sha256={g['runner_sha256']} rustc_compiles=true harness_runs=true")
    print("runner: bank=x first_pc=0")
    print("runner: bank=x typed_fault=AddressErrorLoad")
    Path(env["FN64_RECOMPILE_REPORT"]).write_text(json.dumps(g))
"""


def write(path, data):
    path.write_text(json.dumps(data))


def attempt(i, score):
    policy, budget, schedule, cadence = pilot.LADDER[i]
    a = dict(rsp_launch_policy=policy, instruction_budget=budget)
    if schedule != pilot.NEUTRAL:
        a["input_schedule"] = schedule
    if cadence != pilot.LEGACY33600:
        a["vi_cadence"] = cadence
    if score is None:
        return a | dict(status="capture_refused", error="private")
    return a | dict(status="prepared", unsupported_destinations=score, rsp_modeled_tasks=int(policy != pilot.STOP))


class PilotTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = self.root = Path(tmp.name).resolve()
        self.out = root / "out"
        self.source = root / "source"
        self.source.write_bytes(next(iter(pilot.romkey._ORDER)).to_bytes(4, "big") + bytes(60))
        self.raw = pilot.nightly.file_sha256(self.source)
        self.rev = "a" * 40
        self.exe = root / "discover"
        self.exe.write_text(f"#!{sys.executable}\n" + FAKE)
        self.exe.chmod(0o700)
        cargo = root / "artifacts"
        cargo.write_text(json.dumps(dict(reason="compiler-artifact", target=dict(name="fn64-discover"),
                                         executable=str(self.exe))) + '\n{"reason":"build-finished","success":true}\n')
        self.index = {"entries": [dict(sha256=self.raw, path=str(self.source))]}
        write(root / "index", self.index)
        self.block = dict(excluded_unseen_candidate_sha256=[str(i) * 64 for i in range(4)],
                          excluded_unseen_candidate_paths=[str(root / f"excluded{i}") for i in range(4)])
        write(root / "exclusions", {"strict_exclusions_for_697": self.block})
        self.report = dict(schema=pilot.cold.STAGE_A_ROW_SCHEMA, schema_version=1, banks=1, emitted_banks=1,
                           pack_blocks=1, pack_words=1, emitted_code_bytes=4, unreached_overlay_banks=[],
                           exact_aot_bytes=0, block_aot_bytes=4, dynamic_mips_destinations=0, total_destinations=1,
                           unsupported_destinations=0, gate_input="capture", normalized_rom_sha256=self.raw,
                           rustc_compiles=True, harness_runs=True, runner_sha256="d"*64,
                           boot_capture_rsp_modeled_tasks=1, internal_name="private")
        write(root / "report", self.report)
        self.cold = {k: v for k, v in self.report.items() if k not in pilot.cold.REPORT_DROP}
        self.cold.update(sha256=self.raw, fn64_sha=self.rev, rc=1, passed=False, gate_input="cold",
                         boot_capture_rsp_modeled_tasks=0, unsupported_destinations=1,
                         err_tail="gate_rom_recompile: FAILED: 1 unsupported destination(s) block a full-game gate",
                         unsupported_destination_reasons=dict(by_reason={"outside_all_mappings": 1},
                                                              by_edge_kind={"call": 1},
                                                              by_reason_and_edge_kind={"outside_all_mappings:call": 1}))
        write(root / "cold", self.cold)
        self.req = dict(sha256=self.raw, aliases={self.raw: self.raw}, index=str(root / "index"),
                        exclusions=str(root / "exclusions"), cold=str(root / "cold"), artifacts=str(cargo),
                        cold_sha256=pilot.nightly.file_sha256(root / "cold"),
                        artifacts_sha256=pilot.nightly.file_sha256(cargo),
                        run=pilot.run_metadata(self.rev, pilot.nightly.file_sha256(self.exe), False))
        self.prepare([2, None, 0], 2)
        self.job = pilot.admit(self.req)

    def prepare(self, scores, winner):
        attempts = [attempt(i, n) for i, n in enumerate(scores)]
        self.selection = dict(normalized_rom_sha256=self.raw, selected_index=winner, attempts=attempts)
        write(self.root / "selection", self.selection)
        if winner is not None:
            policy, budget, schedule, cadence = pilot.LADDER[winner]
            v1 = (schedule, cadence) == (pilot.NEUTRAL, pilot.LEGACY33600)
            schema = "fn64.boot-capture-receipt.v1" if v1 else "fn64.boot-capture-receipt.v2"
            self.receipt = dict(schema=schema, normalized_rom_sha256=self.raw,
                                deterministic_runs=2, instruction_budget=budget,
                                retired_instructions=4, banks=[dict(bytes=list(range(4)), seed_roots=[4])])
            if policy != pilot.STOP:
                self.receipt.update(rsp_launch_policy=policy, rsp_modeled_tasks=1)
            if schedule != pilot.NEUTRAL:
                self.receipt["input_schedule"] = schedule
            if cadence != pilot.LEGACY33600:
                self.receipt["vi_cadence"] = cadence
            write(self.root / "receipt", self.receipt)

    def run_pilot(self, code, out=None):
        path = out or self.out
        self.assertEqual(pilot.execute(self.job, path, time.monotonic()), code)
        return json.loads((path / "aot-gate.jsonl").read_text())

    def test_cli_and_ledger_roundtrip(self):
        write(self.root / "request", self.req)
        args = [sys.executable, "-B", pilot.__file__, "--audit-root", self.root,
                "--request", self.root / "request", "--out", "out"]
        env = dict(os.environ, FN64_RUN_SLOT_HELD="1", FN64_BOOT_CAPTURE_RECEIPT="ignored", FN64_INJECTED="yes")
        p = subprocess.run(args, env=env, capture_output=True)
        self.assertEqual((p.returncode, p.stdout, p.stderr), (0, b"", b""))
        row = json.loads((self.out / "aot-gate.jsonl").read_text())
        meta = json.loads((self.out / "run.json").read_text())
        ident = pilot.store.parse_identity(json.dumps(meta["identity"]))
        self.assertIn("capture-profile=" + pilot.PROFILE, ident["knobs"])
        self.assertNotEqual(meta["policy"], pilot.cold.STAGE_A_POLICY)
        self.assertEqual(meta["binary_sha256"], row["binary_sha256"])
        result, = normalize.from_rows([row], "aot-gate", normalize.make_resolver([self.raw]))
        self.assertEqual((result.gate_input, result.stage_a), ("capture", "pass"))
        self.assertEqual(pilot.stage_a.verdict(json.loads(result.raw), self.rev, "capture"), (True, True))
        self.assertNotIn("private", result.raw)
        for field, file in [("report", "gate.json"), ("receipt", "receipt.json"), ("selector", "selector.stdout")]:
            self.assertEqual(row[field + "_sha256"], pilot.nightly.file_sha256(self.out / file))
        self.assertEqual(self.req["cold_sha256"], pilot.nightly.file_sha256(self.root / "cold"))
        self.assertEqual(self.out.stat().st_mode & 0o077, 0)
        self.assertTrue(all(not p.stat().st_mode & 0o077 for p in self.out.iterdir()))
        self.assertEqual(subprocess.run(args, env=env, capture_output=True).returncode, 2)

    def test_slot_no_opt_out_or_input_identity(self):
        args = ["pilot", "--audit-root", str(self.root), "--request", "request", "--out", "out"]
        with patch.object(sys, "argv", args), patch.dict(os.environ, {"FN64_BUILD_SLOT": "off"}, clear=True), \
                patch.object(os, "execve", side_effect=SystemExit) as run, self.assertRaises(SystemExit):
            pilot.main()
        _, cmd, env = run.call_args.args
        self.assertEqual(cmd[1:4], ["--pool", "run", "--holder"])
        self.assertRegex(cmd[4], "^capture-[0-9a-f]{16}$")
        self.assertNotIn("FN64_BUILD_SLOT", env)

    def test_stop_zero_and_diagnostic_refusals(self):
        self.prepare([0], 0)
        write(self.root / "report", self.report | dict(boot_capture_rsp_modeled_tasks=0))
        self.assertEqual(pilot.stage_a.verdict(self.run_pilot(0), self.rev, "capture"), (True, False))
        for tag, (scores, i) in enumerate([([None]*len(pilot.LADDER), None), ([3, 2, 2, 4], 1), ([3, 2, 2, 4, 2, 5], 1),
                                           ([3, 2, 2, 4, 2, 5, 1, 1], 6), ([None]*7 + [3], 7)]):
            self.prepare(scores, i)
            out = self.root / f"diagnostic{tag}"
            row = self.run_pilot(1, out)
            self.assertEqual(row["stage"], "capture")
            self.assertFalse((out / "gate.stdout").exists())
            self.assertEqual(pilot.stage_a.verdict(row, self.rev, "capture"), (False, False))

    def test_scripted_v2_selection_and_mismatched_schema_schedule_rejection(self):
        self.prepare([None, None, None, None, None, 0], 5)
        v2_report = self.report | dict(boot_capture_input_schedule=pilot.TITLE_ADVANCE_V1)
        write(self.root / "report", v2_report)
        row = self.run_pilot(0, self.root / "v2_pass")
        self.assertEqual(row["selected_index"], 5)
        self.assertEqual(row["boot_capture_input_schedule"], pilot.TITLE_ADVANCE_V1)
        self.assertEqual(row["attempts"][5]["input_schedule"], pilot.TITLE_ADVANCE_V1)
        self.assertNotIn("input_schedule", row["attempts"][0])
        self.assertEqual(pilot.stage_a.verdict(row, self.rev, "capture"), (True, True))

        # Mismatched V1/V2 schema + input_schedule combinations must fail closed before replay.
        for label, bad_receipt in [
            ("v2_missing_schedule", {k: v for k, v in self.receipt.items() if k != "input_schedule"}),
            ("v2_neutral_schedule", self.receipt | dict(input_schedule=pilot.NEUTRAL)),
            ("v1_with_scripted_schedule", self.receipt | dict(schema="fn64.boot-capture-receipt.v1")),
            ("v1_wrong_for_scripted_attempt", {k: v for k, v in self.receipt.items() if k != "input_schedule"} | dict(schema="fn64.boot-capture-receipt.v1")),
        ]:
            write(self.root / "receipt", bad_receipt)
            out = self.root / f"bad_{label}"
            with self.subTest(case=label), self.assertRaises(ValueError):
                self.run_pilot(0, out)
            self.assertFalse((out / "gate.stdout").exists())

        # V2 gate report missing or mismatching boot_capture_input_schedule must be rejected.
        self.prepare([None, None, None, None, None, 0], 5)
        for bad_report in [self.report, self.report | dict(boot_capture_input_schedule=pilot.NEUTRAL)]:
            write(self.root / "v2_pass" / "gate.json", bad_report)
            with self.assertRaises(ValueError):
                pilot.gate_evidence(self.root / "v2_pass", self.raw, 1, 0, pilot.TITLE_ADVANCE_V1)

        # V1 neutral attempt carrying a V2 receipt or unexpected input_schedule must fail closed.
        self.prepare([2, None, 0], 2)
        for bad_neutral in [
            self.receipt | dict(schema="fn64.boot-capture-receipt.v2"),
            self.receipt | dict(input_schedule=pilot.TITLE_ADVANCE_V1),
            self.receipt | dict(schema="fn64.boot-capture-receipt.v2", input_schedule=pilot.TITLE_ADVANCE_V1),
        ]:
            write(self.root / "receipt", bad_neutral)
            with self.assertRaises(ValueError):
                pilot.check_receipt(self.root / "receipt", self.raw, self.selection["attempts"][2])

        # Neutral selector attempt carrying unexpected input_schedule or scripted attempt missing it fails.
        self.prepare([0], 0)
        self.selection["attempts"][0]["input_schedule"] = pilot.NEUTRAL
        with self.assertRaises(ValueError):
            pilot.selection(self.selection, self.raw, 0)
        self.prepare([None, None, None, None, 0], 4)
        del self.selection["attempts"][4]["input_schedule"]
        with self.assertRaises(ValueError):
            pilot.selection(self.selection, self.raw, 0)

    def test_cadence_v2_selection_and_mismatched_schema_cadence_rejection(self):
        self.assertEqual(pilot.LADDER[6:8], [
            (pilot.MODELED, 200_000_000, pilot.NEUTRAL, pilot.REALISTIC250K),
            (pilot.MODELED, 200_000_000, pilot.TITLE_ADVANCE_V1, pilot.REALISTIC250K)])
        self.assertEqual(len(pilot.LADDER), 11)
        self.assertTrue(pilot.PROFILE.startswith("v5-two-runs-first-zero-stop_at_first_launch@20000000-"))
        self.assertIn("-complete_modeled_tasks@200000000/title_advance_v1"
                      "-complete_modeled_tasks@200000000/realistic250k"
                      "-complete_modeled_tasks@200000000/title_advance_v1/realistic250k"
                      "-async_graphics_v1@420000000/analog_menu_v1"
                      "-complete_modeled_tasks@800000000/menu_confirm_v1/realistic250k"
                      "-complete_modeled_tasks@1200000000/menu_navigate_v1/realistic250k-bytes", pilot.PROFILE)

        # Rung 6 is a neutral schedule on a V2 receipt: only the cadence is named.
        for winner, schedule in [(6, None), (7, pilot.TITLE_ADVANCE_V1),
                                 (9, pilot.MENU_CONFIRM_V1), (10, pilot.MENU_NAVIGATE_V1)]:
            self.prepare([None] * winner + [0], winner)
            report = self.report | dict(boot_capture_vi_cadence=pilot.REALISTIC250K)
            if schedule:
                report["boot_capture_input_schedule"] = schedule
            write(self.root / "report", report)
            out = self.root / f"cadence{winner}"
            row = self.run_pilot(0, out)
            self.assertEqual((row["selected_index"], row["boot_capture_vi_cadence"]),
                             (winner, pilot.REALISTIC250K))
            self.assertEqual(row.get("boot_capture_input_schedule"), schedule)
            self.assertEqual(row["attempts"][winner]["vi_cadence"], pilot.REALISTIC250K)
            self.assertEqual(row["attempts"][winner].get("input_schedule"), schedule)
            self.assertTrue(all("vi_cadence" not in a for a in row["attempts"][:6]))
            self.assertEqual(self.receipt["schema"], "fn64.boot-capture-receipt.v2")
            self.assertEqual(pilot.stage_a.verdict(row, self.rev, "capture"), (True, True))

            # The gate report must name the cadence the receipt was captured at.
            for bad in [{k: v for k, v in report.items() if k != "boot_capture_vi_cadence"},
                        report | dict(boot_capture_vi_cadence=pilot.LEGACY33600),
                        report | dict(boot_capture_input_schedule=pilot.NEUTRAL)]:
                write(out / "gate.json", bad)
                with self.assertRaises(ValueError):
                    pilot.gate_evidence(out, self.raw, 1, 0, schedule or pilot.NEUTRAL, pilot.REALISTIC250K)

        self.prepare([None] * 6 + [0], 6)
        for label, bad_receipt in [
            ("missing_cadence", {k: v for k, v in self.receipt.items() if k != "vi_cadence"}),
            ("legacy_cadence", self.receipt | dict(vi_cadence=pilot.LEGACY33600)),
            ("v1_with_cadence", self.receipt | dict(schema="fn64.boot-capture-receipt.v1")),
            ("unexpected_schedule", self.receipt | dict(input_schedule=pilot.TITLE_ADVANCE_V1)),
        ]:
            write(self.root / "receipt", bad_receipt)
            out = self.root / f"bad_{label}"
            with self.subTest(case=label), self.assertRaises(ValueError):
                self.run_pilot(0, out)
            self.assertFalse((out / "gate.stdout").exists())

        # A legacy-cadence attempt may not carry a realistic receipt or report.
        self.prepare([2, None, 0], 2)
        with self.assertRaises(ValueError):
            write(self.root / "receipt", self.receipt | dict(vi_cadence=pilot.REALISTIC250K))
            pilot.check_receipt(self.root / "receipt", self.raw, self.selection["attempts"][2])
        with self.assertRaises(ValueError):
            pilot.check_report(self.report | dict(boot_capture_vi_cadence=pilot.REALISTIC250K), "capture", 1)

        # Attempts name the cadence exactly on the cadence rungs.
        self.prepare([0], 0)
        self.selection["attempts"][0]["vi_cadence"] = pilot.LEGACY33600
        with self.assertRaises(ValueError):
            pilot.selection(self.selection, self.raw, 0)
        self.prepare([None] * 6 + [0], 6)
        del self.selection["attempts"][6]["vi_cadence"]
        with self.assertRaises(ValueError):
            pilot.selection(self.selection, self.raw, 0)

        # The search ends on zero, before a tail, or after the full ladder.
        for scores, winner, ok in [([3, 2, 2, 4, 2], 1, False), ([3, 2, 2, 4, 2, 5, 1], 6, False),
                                   ([None] * 8 + [1], 8, True), ([None] * 6, None, False), ([None] * 4 + [3, 3], 4, True),
                                   ([3, 2, 2, 4, 2, 5, 1, 0], 7, True), ([3, 2, 2, 4, 2, 5, 0, 0], 6, False)]:
            self.prepare(scores, winner)
            with self.subTest(scores=scores):
                if ok:
                    self.assertEqual(pilot.selection(self.selection, self.raw, 0)[0], winner)
                else:
                    with self.assertRaises(ValueError):
                        pilot.selection(self.selection, self.raw, int(winner is None))

    def test_async_graphics_analog_menu_requires_policy_in_attempt_receipt_and_gate(self):
        self.prepare([None] * 8 + [0], 8)
        report = self.report | dict(boot_capture_input_schedule=pilot.ANALOG_MENU,
                                    boot_capture_rsp_launch_policy=pilot.ASYNC_GRAPHICS)
        write(self.root / "report", report)
        row = self.run_pilot(0)
        self.assertEqual(row["selected_index"], 8)
        self.assertEqual(row["boot_capture_rsp_launch_policy"], pilot.ASYNC_GRAPHICS)
        self.assertEqual(pilot.stage_a.verdict(row, self.rev, "capture"), (True, True))
        with self.assertRaises(ValueError):
            pilot.check_report(self.report, "capture", 1, policy=pilot.ASYNC_GRAPHICS)
        write(self.root / "receipt", self.receipt | dict(rsp_launch_policy=pilot.MODELED))
        with self.assertRaises(ValueError):
            pilot.check_receipt(self.root / "receipt", self.raw, self.selection["attempts"][8])
        self.selection["attempts"][8]["rsp_launch_policy"] = pilot.MODELED
        with self.assertRaises(ValueError):
            pilot.selection(self.selection, self.raw, 0)

    def test_invalid_cold_and_mixed_reasons(self):
        for k, v in dict(fn64_sha="b"*40, sha256="b"*64, schema="bad", gate_input="capture",
                         normalized_rom_sha256="c"*64, passed=True, timeout=True, gate_timeout=True,
                         err_tail="panic", signal=9, receipt_sha256="d"*64, unsupported_destinations=0,
                         rustc_compiles=False, harness_runs=False, runner_sha256="", pack_words=False,
                         boot_capture_rsp_modeled_tasks=1).items():
            with self.subTest(field=k), self.assertRaises(ValueError):
                pilot.check_cold(self.cold | {k: v}, self.rev, self.raw, self.raw)
        for rc in (0, True, -9, 101, 124, 139):
            with self.assertRaises(ValueError):
                pilot.check_cold(self.cold | dict(rc=rc), self.rev, self.raw, self.raw)
        for summary in ({"other": 1}, {"outside_all_mappings": 1, "other": 1}, {},
                        {"outside_all_mappings": True}, {"outside_all_mappings": 2}):
            self.cold["unsupported_destination_reasons"]["by_reason"] = summary
            with self.assertRaises(ValueError):
                pilot.check_cold(self.cold, self.rev, self.raw, self.raw)

    def test_ambiguous_or_stale_evidence(self):
        for field in ("binary_sha256", "fn64_sha", "policy", "identity", "flags", "seed", "scope"):
            with self.subTest(field=field), self.assertRaises(ValueError):
                pilot.admit(self.req | dict(run=self.req["run"] | {field: "b"*64}))
        for field in ("cold_sha256", "artifacts_sha256"):
            with self.assertRaises(ValueError):
                pilot.admit(self.req | {field: "b"*64})
        c = self.root / "cold"
        c.write_text(c.read_text() + "\n" + c.read_text())
        with self.assertRaises(ValueError):
            pilot.admit(self.req | dict(cold_sha256=pilot.nightly.file_sha256(c)))
        self.source.write_bytes(self.source.read_bytes() + bytes(4))
        with self.assertRaises(ValueError):
            self.run_pilot(0)
        self.assertFalse((self.out / "selector.stdout").exists())

    def test_no_filesystem_lookups_on_sealed_paths(self):
        forbidden = set(self.block["excluded_unseen_candidate_paths"])
        original = os.lstat

        def guard(path, *args, **kwargs):
            self.assertNotIn(os.fspath(path), forbidden)
            return original(path, *args, **kwargs)

        with patch.object(os, "lstat", guard):
            self.assertEqual(pilot.authorized(self.req)[0], self.source)
            entry = self.index["entries"][0]
            link = self.root / "link"
            link.symlink_to(next(iter(forbidden)))
            for name in (str(link), str(link / "child"), *forbidden):
                entry["path"] = name
                write(self.root / "index", self.index)
                with self.assertRaises(ValueError):
                    pilot.authorized(self.req)

    def test_seal_before_input_access(self):
        path = self.root / "exclusions"
        cases = [self.block, {}, {**self.block, "excluded_unseen_candidate_sha256": []},
                 {**self.block, "excluded_unseen_candidate_paths": [str(self.source), *self.block["excluded_unseen_candidate_paths"]]},
                 {**self.block, "excluded_sha256": [self.raw]}]
        for i, block in enumerate(cases):
            write(path, block if i == 0 else {"strict_exclusions_for_697": block})
            with patch.object(pilot, "bounded", wraps=pilot.bounded) as read, self.assertRaises((KeyError, ValueError)):
                pilot.admit(self.req)
            self.assertNotIn(self.source, [c.args[0] for c in read.call_args_list])
        write(path, {"strict_exclusions_for_697": self.block})
        with self.assertRaises(ValueError):
            pilot.admit(self.req | dict(aliases={self.raw: "1" * 64}))
        self.index["entries"].append(self.index["entries"][0])
        write(self.root / "index", self.index)
        with self.assertRaises(ValueError):
            pilot.admit(self.req)

    def test_ladder_order_exhaustion_earliest_minimum_and_exit(self):
        for scores, winner in [([1], 0), ([0, 0], 0), ([2, 2, 3, 4], 1), ([1, 0], 0), ([None]*3, None), ([None]*5, None),
                               ([None]*8, None), ([None]*9, None), ([None]*10, None), ([None]*9 + [1], 9)]:
            self.prepare(scores, winner)
            with self.assertRaises(ValueError):
                pilot.selection(self.selection, self.raw, int(winner is None))
        self.prepare([0], 0)
        for code in (-9, 1, 101):
            with self.assertRaises(ValueError):
                pilot.selection(self.selection, self.raw, code)
        for field, v in dict(instruction_budget=21, rsp_launch_policy=pilot.MODELED, status="unknown",
                             rsp_modeled_tasks=1, unsupported_destinations=False).items():
            self.prepare([0], 0)
            self.selection["attempts"][0][field] = v
            with self.assertRaises(ValueError):
                pilot.selection(self.selection, self.raw, 0)

    def test_receipt_rdram_limit_is_per_generation(self):
        path = self.root / "receipt"
        attempt = self.selection["attempts"][2]
        bank = self.receipt["banks"][0]
        # Scale the physical and aggregate limits down to 32 and 40 elements.
        with patch.object(pilot, "MIB", 4):
            first = bank | dict(bytes=[0] * 32)
            write(path, self.receipt | dict(banks=[first, bank | dict(generation=1)]))
            pilot.check_receipt(path, self.raw, attempt)
            for second in (bank, bank | dict(generation=0), bank | dict(generation=True),
                           bank | dict(generation=-1), bank | dict(generation=1, bytes=[0] * 8)):
                write(path, self.receipt | dict(banks=[first, second]))
                with self.subTest(second=second), self.assertRaises(ValueError):
                    pilot.check_receipt(path, self.raw, attempt)

    def test_receipt_size_and_allocation_before_parse(self):
        path = self.root / "receipt"
        with path.open("wb") as f:
            f.truncate(pilot.MAX_RECEIPT + 1)
        for data in (None, b"[" * (pilot.MAX_BANKS * 2 + 2), b"," * (11 * pilot.MIB)):
            if data:
                path.write_bytes(data)
            with patch.object(pilot, "parse", side_effect=AssertionError), self.assertRaises(ValueError):
                pilot.check_receipt(path, self.raw, {})
        with self.assertRaises(ValueError):
            pilot.parse(b'{"a":0,"a":1}')

    def test_invalid_receipt_never_replayed(self):
        for field, v in dict(deterministic_runs=1, instruction_budget=1, rsp_launch_policy=pilot.STOP,
                             rsp_modeled_tasks=0, normalized_rom_sha256="c"*64, banks=[], schema="bad").items():
            write(self.root / "receipt", self.receipt | {field: v})
            out = self.root / field
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.run_pilot(0, out)
            self.assertFalse((out / "gate.stdout").exists())

    def test_report_and_runner_binding(self):
        self.run_pilot(0)
        for field, v in dict(gate_input="cold", unsupported_destinations=1, rustc_compiles=False,
                             harness_runs=False, runner_sha256="e"*64, normalized_rom_sha256="b"*64,
                             boot_capture_rsp_modeled_tasks=0).items():
            write(self.out / "gate.json", self.report | {field: v})
            with self.subTest(field=field), self.assertRaises(ValueError):
                pilot.gate_evidence(self.out, self.raw, 1, 0)
        write(self.out / "gate.json", self.report)
        with self.assertRaises(ValueError):
            pilot.gate_evidence(self.out, self.raw, 1, -9)
        (self.out / "gate.stdout").write_text("")
        with self.assertRaises(ValueError):
            pilot.gate_evidence(self.out, self.raw, 1, 0)

    def test_missing_gate_artifacts_are_incomplete(self):
        self.out.mkdir()
        (self.out / "gate.stderr").write_text("gate_rom_recompile: FAILED: runtime artifacts: rlib missing")
        with self.assertRaises(ValueError):
            pilot.gate_evidence(self.out, self.raw, 1, 1)

    def test_changed_build_or_external_receipt(self):
        with self.assertRaises(ValueError):
            pilot.admit(self.req | dict(receipt="external"))
        self.exe.write_text(self.exe.read_text() + "\n")
        with self.assertRaises(ValueError):
            self.run_pilot(0)
        self.assertFalse((self.out / "selector.stdout").exists())

    def test_tamper_during_replay_and_combined_budget(self):
        invoke = pilot.invoke
        deadlines = []

        def tamper(cmd, env, out, label, deadline):
            deadlines.append(deadline)
            rc = invoke(cmd, env, out, label, deadline)
            if label == "gate":
                path = Path(env["FN64_BOOT_CAPTURE_RECEIPT"])
                path.chmod(0o600)
                path.write_bytes(path.read_bytes() + b" ")
            return rc

        with patch.object(pilot, "invoke", tamper), self.assertRaises(ValueError):
            self.run_pilot(0)
        self.assertEqual(len(deadlines), 2)
        self.assertEqual(deadlines[0], deadlines[1])
        self.assertFalse((self.out / "aot-gate.jsonl").exists())

    def test_shared_timeout_and_descendants(self):
        with patch.object(pilot.cold, "GATE_TIMEOUT_S", 0):
            row = self.run_pilot(2)
        self.assertTrue(row["timeout"])
        self.assertIsNone(pilot.stage_a.verdict(row, self.rev, "capture"))
        with self.assertRaises(subprocess.TimeoutExpired):
            pilot.invoke(["/bin/sh", "-c", '(sleep 0.5; touch "$OUT/leaked") & echo ready; wait'],
                         dict(os.environ, OUT=str(self.root)), self.root, "slow", time.monotonic() + 0.2)
        self.assertEqual((self.root / "slow.stdout").read_text().strip(), "ready")
        time.sleep(0.55)
        self.assertFalse((self.root / "leaked").exists())


if __name__ == "__main__":
    unittest.main()
