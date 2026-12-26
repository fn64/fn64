#!/usr/bin/env python3
"""Synthetic K10 traces only. No Cargo build or ROM required."""

import importlib.util
import json
import subprocess
import tempfile
from types import SimpleNamespace
from unittest.mock import patch
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("fields", Path(__file__).with_name("compare-aot-fields.py"))
fields = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(fields)
CLOCKS = {"block-v2", "issue-v2"}


class ComparisonTests(unittest.TestCase):
    def setUp(self):
        self.rows = [
            dict.fromkeys(fields.TRACE_KEYS, "0") | {"pump": str(i), "field": str(i), "vi": str(i),
                                                     "present_hash": "a" * 16, "rdram": "b" * 16}
            for i in (1, 2)
        ]
        self.stamp = dict(protocol=fields.PROTOCOL, timing_revision=fields.PLAY_CLOCK, policy_digest="e"*64, raw_file_key="1"*12)
        self.other, = CLOCKS - {fields.PLAY_CLOCK}
        self.native_by_origin = {
            "proven_resident": {"instructions": 10, "staged_words": 4},
            "proven_overlay": {"instructions": 0, "staged_words": 0},
            "resident_gap": {"instructions": 0, "staged_words": 0},
            "boot_capture": {"instructions": 0, "staged_words": 0},
            "play_observed": {"instructions": 0, "staged_words": 0},
        }
        self.record = dict(timing_stamp=self.stamp, paired_policy="e"*64, input_provenance="built-in",
                           rc=0, schema="fn64.k10-probe.run.v1", path="aot", profile="gate", timed_out=False,
                           first_nonuniform_field=1, blank=True,
                           file_sha256="1" * 64, outcome="completed", unsupported_presents=0,
                           requested={"fields": 2}, pumps=2, vi_fields=2, vi_irqs=2, generated_instructions=10,
                           native_by_origin=self.native_by_origin,
                           fields_per_second=25.0, fn64_sha="e" * 40, dirty="true", rom_sha256="f" * 64,
                           observed_vi=2, pump_elapsed_secs=0.08, frame_hashes=["a" * 16] * 2)

    def test_timing_stamp_is_required_and_all_fields_must_match(self):
        old = self.record.copy()
        del old["timing_stamp"]
        self.assertFalse(fields.same_inputs(old, old))
        self.assertFalse(fields.complete(old, self.rows, "aot", 2))
        for change in (dict(protocol=fields.PROTOCOL + 1), dict(timing_revision="issue"), dict(timing_revision=self.other), dict(policy_digest="a"*64),
                       dict(raw_file_key="f"*12)):
            self.assertFalse(fields.same_inputs(self.record, self.record | {"timing_stamp":self.stamp | change}))
        diagnostic = self.record | {"input_provenance":"unstamped diagnostic input"}
        self.assertFalse(fields.complete(diagnostic, self.rows, "aot", 2))

    def test_only_this_checkouts_simulation_protocol_is_compared(self):
        def stamped(protocol):
            return self.record | {"timing_stamp": self.stamp | {"protocol": protocol}}
        now, older, newer = (stamped(fields.PROTOCOL + step) for step in (0, -1, 1))
        self.assertTrue(fields.same_inputs(now, now) and fields.complete(now, self.rows, "aot", 2))
        for other in (older, newer):
            self.assertFalse(fields.complete(other, self.rows, "aot", 2))
            for pair in ((other, other), (now, other), (other, now)):
                self.assertFalse(fields.same_inputs(*pair))

    def test_the_protocol_is_read_from_the_source_or_refused(self):
        line = "pub const SIMULATION_PROTOCOL_VERSION: u16 = 41;\n"
        with tempfile.TemporaryDirectory() as folder:
            source = Path(folder) / "wire.rs"
            with self.assertRaisesRegex(SystemExit, "cannot read the simulation protocol"):
                fields.simulation_protocol(source)
            source.write_text("//! wire\n" + line)
            self.assertEqual(fields.simulation_protocol(source), 41)
            for text in ("", "// " + line, line * 2, line.replace("41", "OTHER")):
                source.write_text(text)
                with self.assertRaisesRegex(SystemExit, "readable SIMULATION_PROTOCOL_VERSION"):
                    fields.simulation_protocol(source)

    def test_only_the_clock_play_uses_makes_a_complete_record(self):
        timing = (fields.ROOT / "crates/fn64-runtime/src/timing.rs").read_text()
        declared = f"PLAY: Self = Self::{'Block' if fields.PLAY_CLOCK == 'block-v2' else 'Issue'};"
        self.assertIn(declared, timing)
        for variant, clock in (("Block", "block-v2"), ("Issue", "issue-v2")):
            source = timing.replace(declared, f"PLAY: Self = Self::{variant};")
            with patch.object(fields, "PLAY_CLOCK", fields.play_clock(source)):
                for stamped in CLOCKS:
                    record = self.record | {"timing_stamp": self.stamp | {"timing_revision": stamped}}
                    self.assertEqual(fields.complete(record, self.rows, "aot", 2), stamped == clock)
        for gone in ("", timing.replace("PLAY", "PLAYS"), timing.replace('=> "', '=> b"')):
            with self.assertRaises(ValueError):
                fields.play_clock(gone)

    def test_trace_header_must_match_even_when_both_arms_finish(self):
        with tempfile.TemporaryDirectory() as folder:
            trace = Path(folder) / "trace"
            for header in ("", json.dumps({k: self.record[k] for k in fields.HEADER})):
                trace.write_text(header)
                other = self.record | {"timing_stamp":self.stamp | {"protocol": fields.PROTOCOL + 1}}
                list(fields.trace_rows(trace, record=other))
                self.assertIn("trace_error", other)
        self.assertFalse(fields.same_inputs(self.record, self.record | {"path":"dynamic", "paired_policy":"d"*64}))

    def test_requires_generated_execution_and_every_vi(self):
        self.assertTrue(fields.complete(self.record, self.rows, "aot", 2))
        for bad in ({"outcome": "skipped_host_kernel"}, {"unsupported_presents": 1}, {"file_sha256": None},
                    {"generated_instructions": 0}, {"rc": 1}, {"timed_out": True}, {"path": "dynamic"},
                    {"vi_irqs": 1}, {"pumps": 3}, {"requested": {"fields": 1}}, {"requested": None},
                    {"generated_instructions": "10"}, {"fields_per_second": float("nan")},
                    {"trace_error": "truncated"}, {"profile": ""}, {"profile": None},
                    {"observed_vi": 1}, {"fn64_sha": "unstamped"}, {"pump_elapsed_secs": 0.16},
                    {"frame_hashes": ["a" * 16]}, {"frame_hashes": [None, "b" * 16]}):
            self.assertFalse(fields.complete(self.record | bad, self.rows, "aot", 2), bad)
        self.rows[0]["vi"] = "0"
        self.assertFalse(fields.complete(self.record, self.rows, "aot", 2))
        self.assertFalse(fields.complete(self.record, [], "aot", 2))

    def test_vi_trace_uses_absolute_interrupts_but_times_only_pumped_fields(self):
        record = self.record | {"vi_irqs": 5}
        rows = [row | {"vi": str(int(row["vi"]) + 3)} for row in self.rows]
        self.assertTrue(fields.complete(record, rows, "aot", 2))
        self.assertFalse(fields.complete(record, self.rows, "aot", 2))
        rows[0]["vi"] = "3"
        self.assertFalse(fields.complete(record, rows, "aot", 2))

    def test_comparison_checks_file_and_normalized_digests(self):
        for key in ("file_sha256", "rom_sha256"):
            self.assertFalse(fields.same_inputs(self.record, self.record | {key: "2" * 64}))

    def test_reports_first_frame_or_missing_pump(self):
        compare = fields.first_difference
        self.assertIsNone(compare(self.rows, self.rows, fields.TRACE_KEYS))
        other = [self.rows[0] | {"rdram": "1"}, self.rows[1] | {"present_hash": "2"}]
        self.assertEqual(compare(self.rows, other, fields.TRACE_KEYS)["pump"], 1)
        self.assertEqual(compare(self.rows, other, ("vi", "present_hash"))["pump"], 2)
        self.assertEqual(compare(self.rows, other[:1], ("vi",)), {"pump": 2, "missing": "aot"})

    def test_trace_parser_rejects_partial_or_skipped_rows(self):
        with tempfile.TemporaryDirectory() as folder:
            trace = Path(folder) / "trace"
            row = self.rows[0] | {"present_hash": "a" * 16, "rdram": "b" * 16}
            line = " ".join(f"{k}={v}" for k, v in row.items())
            trace.write_text(line + "\n")
            self.assertEqual(list(fields.trace_rows(trace)), [row])
            for bad in (line, line[:-1] + "\n", line + " vi=1\n", line.replace("pump=1", "pump=2") + "\n",
                        line.replace("field=1", "field=-1") + "\n"):
                trace.write_text(bad)
                with self.assertRaises(ValueError):
                    list(fields.trace_rows(trace))

    def paired(self, *, truncate=False, malformed=False, mismatch=False, timed_fail=False,
               swapped=False, missed_frame=False, stalled_control=False, slotted=False,
               cpu=None, record=None):
        """`cpu(mode, pump, columns)` edits the CPU columns of one row, and `record(mode, record)` a record."""
        with tempfile.TemporaryDirectory() as folder:
            args = SimpleNamespace(dynamic=Path("dynamic"), aot=Path("aot"), rom=Path("synthetic"),
                                   out=Path(folder), fields=2, timeout_secs=5, measure=True,
                                   run_slot=Path("build-slot.mjs") if slotted else None)
            if cpu:
                args.cpu_trace, args.measure = True, False
            admitted, record_edit = [], record

            def simulate(command, **kwargs):
                if slotted:
                    self.assertEqual(command[:5], ["node", "build-slot.mjs", "exec", "--pool", "run"])
                    self.assertIsNone(kwargs["timeout"])
                    start = command.index("--admitted-probe")
                    self.assertEqual(command[start + 1], "125")
                    command = command[start + 2:]
                    admitted.append(Path(command[0]).name)
                mode = Path(command[0]).name
                traced = "--field-trace" in command
                for variable in ("FN64_DISPATCH_CENSUS", "FN64_EXECUTOR_YIELD_CENSUS"):
                    self.assertEqual(kwargs["env"].get(variable), "1" if traced else None)
                record = self.record | dict(path=mode, generated_instructions=10 if mode == "aot" else 0,
                                            fields_per_second=25.0 if traced else 80.0)
                record["pump_elapsed_secs"] = 2 / record["fields_per_second"]
                frame = "c" if mismatch and mode == "aot" else "a"
                record["frame_hashes"] = [frame * 16] * 2 if traced else None
                if traced and missed_frame and mode == "aot":
                    record["frame_hashes"][1] = None
                if mode == "dynamic":
                    record["profile"] = None
                    record.pop("native_by_origin", None)
                    if stalled_control:
                        record.update(vi_irqs=0, observed_vi=0, fields_per_second=0.0)
                elif swapped and not traced:
                    record["profile"] = "play-o3"
                self.assertEqual("--cpu-trace" in command, bool(cpu) and traced)
                if record_edit:
                    record_edit(mode, record)
                path = Path(command[command.index("--record") + 1])
                path.write_text("{" if malformed and mode == "dynamic" else json.dumps(record))
                if traced:
                    trace = Path(command[command.index("--field-trace") + 1])
                    with trace.open("w") as stream:
                        print(json.dumps({k: record[k] for k in fields.HEADER}), file=stream)
                        for row in self.rows:
                            full = row | {"present_hash": frame * 16, "rdram": "b" * 16}
                            if stalled_control and mode == "dynamic":
                                full["vi"] = "0"
                            if cpu:
                                columns = dict.fromkeys(fields.CPU_KEYS, "0" * 16)
                                cpu(mode, int(row["pump"]), columns)
                                full |= columns
                            print(" ".join(f"{k}={v}" for k, v in full.items()), file=stream)
                        if truncate and mode == "dynamic":
                            stream.write("pump=3 field=")
                kwargs["stdout"].write(b"[fn64-k10-probe] diag: simulated\n[dispatch-census] test\n")
                return subprocess.CompletedProcess(command, int(timed_fail and not traced and mode == "aot"))

            with patch.object(subprocess, "run", side_effect=simulate):
                rc, summary = fields.compare(args)
            run_text = (args.out / "aot" / "run.json").read_text()
            self.assertEqual(len(run_text.splitlines()), 1)
            self.assertTrue(run_text.endswith("\n"))
            aot = json.loads(run_text)
            self.assertEqual(aot["run_kind"], "aot-2f")
            self.assertEqual(aot["fields_per_s"], 25.0)
            self.assertIs(aot["non_uniform"], True)
            self.assertEqual(aot["diag"], "simulated")
            self.assertEqual(aot["census"], ["[dispatch-census] test"])
            if slotted:
                self.assertEqual(admitted, ["dynamic", "aot", "aot", "dynamic"])
            return rc, summary

    def cpu_pair(self, edit=lambda *_: None, record=None):
        def clean(mode, data):
            data.update(dirty="false", kernel_authority="guest")
            if record:
                record(mode, data)
        return self.paired(cpu=edit, record=clean)

    def test_cpu_columns_decide_the_verdict(self):
        rc, summary = self.cpu_pair()
        self.assertEqual((rc, summary["first_cpu_differences"]), (0, {}))
        for key in fields.CPU_KEYS:
            def edit(mode, pump, columns):
                if mode == "aot" and pump == 2:
                    columns[key] = "1".rjust(16, "0")
            rc, summary = self.cpu_pair(edit)
            self.assertEqual((rc, summary["first_cpu_differences"]), (1, {key: 2}))
            self.assertIsNone(summary["first_trace_difference"])

    def test_a_missing_cpu_column_is_no_verdict(self):
        for key in fields.CPU_KEYS:
            for lanes in (("aot",), ("dynamic",), ("aot", "dynamic")):
                def edit(mode, pump, columns):
                    if mode in lanes and pump == 2:
                        del columns[key]
                rc, summary = self.cpu_pair(edit)
                self.assertEqual(rc, 2, (key, lanes))
                self.assertEqual(summary["complete"], {m: m not in lanes for m in ("dynamic", "aot")})
                # The rows that are left agree. None of the columns differs.
                self.assertEqual(summary["first_cpu_differences"], {})

    def test_cpu_comparison_needs_clean_builds_and_guest_kernel(self):
        for key, value in (("dirty", "true"), ("dirty", "unknown"), ("dirty", None),
                           ("kernel_authority", "host"), ("kernel_authority", None)):
            for lanes in (("aot",), ("dynamic", "aot")):
                def edit(mode, data):
                    if mode in lanes:
                        data[key] = value
                rc, summary = self.cpu_pair(record=edit)
                self.assertEqual((rc, summary["same_inputs"]), (2, False), (key, value, lanes))
        # Without CPU columns equal stamps still pass, as before.
        self.assertEqual(self.record["dirty"], "true")
        self.assertEqual(self.paired()[0], 0)

    def test_each_probe_acquires_its_own_run_slot(self):
        self.assertEqual(self.paired(slotted=True)[0], 0)

    def test_incomplete_side_preserves_other_side_and_common_prefix(self):
        for failure in ({"truncate": True}, {"malformed": True}):
            rc, summary = self.paired(mismatch=True, **failure)
            self.assertEqual(rc, 2)
            self.assertEqual(summary["complete"], {"aot": True, "dynamic": False})
            self.assertEqual(summary["first_vi_or_frame_difference"]["pump"], 1)
            self.assertNotIn("untraced_fields_per_second", summary)

    def test_stalled_dynamic_control_keeps_aot_evidence_without_claiming_parity(self):
        rc, summary = self.paired(stalled_control=True)
        self.assertEqual(rc, 2)
        self.assertEqual(summary["complete"], {"dynamic": False, "aot": True})
        self.assertEqual(summary["traced_fields_per_second"], {"dynamic": None, "aot": 25.0})
        self.assertEqual(summary["first_vi_or_frame_difference"]["pump"], 1)
        self.assertNotIn("untraced_fields_per_second", summary)

    def test_missing_delivery_differs_from_repeated_frame(self):
        rc, summary = self.paired(missed_frame=True)
        self.assertEqual(rc, 1)
        diff = summary["first_vi_or_frame_difference"]
        self.assertEqual(diff["pump"], 2)
        self.assertEqual(diff["dynamic_vs_aot"]["delivered_hash"], ["a" * 16, None])

    def test_measures_separately_and_preserves_differences(self):
        for mismatch in (True, False):
            rc, summary = self.paired(mismatch=mismatch)
            self.assertEqual(rc, int(mismatch))
            self.assertEqual(summary["traced_fields_per_second"]["aot"], 25.0)
            self.assertEqual(summary["untraced_fields_per_second"]["aot"], 80.0)
        rc, summary = self.paired(swapped=True)
        self.assertEqual(rc, 2)
        self.assertEqual(summary["profile"], "gate")
        self.assertEqual(summary["fn64_sha"], "e" * 40)
        self.assertIsNone(summary["untraced_fields_per_second"]["aot"])
        rc, summary = self.paired(timed_fail=True)
        self.assertEqual(rc, 2)
        self.assertIsNone(summary["untraced_fields_per_second"]["aot"])

    def test_a_row_that_compiled_an_origin_and_ran_none_is_inconclusive(self):
        def unused_capture(mode, data):
            if mode == "aot":
                data["native_by_origin"] = {
                    **self.native_by_origin,
                    "boot_capture": {"instructions": 0, "staged_words": 64},
                }

        rc, summary = self.paired(record=unused_capture)
        self.assertEqual(rc, 3)
        self.assertEqual(summary["verdict"], "inconclusive")
        self.assertEqual(summary["inconclusive_origins"], ["boot_capture"])

        # Real builder-emitted JSON shape: `capture` is an identity string and
        # captured staged words live under `capture_report.staged_words`.
        builder_sample = {
            "schema": "fn64.aot-probe.build.v1",
            "status": "built",
            "capture": "receipt:32768:64:" + "a" * 64,
            "cold": {"composed_banks": 1, "unsupported": 1},
            "overlays": {"staged_words": 0, "staged_gap_words": 0},
            "capture_report": {
                "images": 1,
                "staged_words": 4096,
                "native_words": 4096,
                "roots_first_words": 4096,
            },
        }
        self.assertEqual(
            fields.inconclusive_origins(self.record, builder_sample),
            ["boot_capture"],
        )

    def test_a_row_missing_a_count_is_a_failure(self):
        missing_table = dict(self.record)
        del missing_table["native_by_origin"]
        self.assertFalse(fields.complete(missing_table, self.rows, "aot", 2))

        missing_origin = dict(self.native_by_origin)
        del missing_origin["boot_capture"]
        self.assertFalse(
            fields.complete(self.record | {"native_by_origin": missing_origin}, self.rows, "aot", 2)
        )

        # Missing `staged_words` inside an origin must fail, never default to 0.
        missing_staged = {
            **self.native_by_origin,
            "boot_capture": {"instructions": 0},
        }
        self.assertFalse(
            fields.complete(self.record | {"native_by_origin": missing_staged}, self.rows, "aot", 2)
        )

        mismatched_sum = {
            **self.native_by_origin,
            "proven_resident": {"instructions": 9, "staged_words": 4},
        }
        self.assertFalse(
            fields.complete(self.record | {"native_by_origin": mismatched_sum}, self.rows, "aot", 2)
        )

        def drop_origin(mode, data):
            if mode == "aot":
                data["native_by_origin"] = missing_origin

        rc, summary = self.paired(record=drop_origin)
        self.assertEqual(rc, 2)
        self.assertEqual(summary["verdict"], "fail")
        self.assertFalse(summary["complete"]["aot"])


if __name__ == "__main__":
    unittest.main()
