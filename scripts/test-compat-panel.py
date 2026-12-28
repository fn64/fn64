#!/usr/bin/env python3
"""ROM-free CLI checks for the K08 report."""

import importlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

fixtures = importlib.import_module("test-cold-coverage-panel")
SCRIPT = Path(__file__).with_name("compat-panel.py")
STAGES = ("normalization", "discovery", "materialization", "generated_rust", "probe",
          "shell_link", "boot", "display", "input", "audio", "sustained_play")


class CompatPanelTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.cold = fixtures.PanelFixture(self.root)
        self.ids = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta"]
        for name in ("control", *self.ids[2:]):
            self.cold.roms[name] = self.root / name
            self.cold.roms[name].write_text("ok")
            self.cold.digests[name] = fixtures.digest(name.encode())
        self.controls = self.root / "controls"
        self.cold.write_manifest(["control"])
        self.cold.manifest.rename(self.controls)
        self.cold.write_manifest(sorted(self.ids))
        self.panel = self.root / "frozen"
        self.private = self.root / "results"
        self.protocol = self.root / "protocol"
        self.protocol.write_text("synthetic test only")
        self.freeze(self.panel)
        self.frozen = json.loads(self.panel.read_text())

    def cli(self, *args, ok=True):
        process = subprocess.run([sys.executable, SCRIPT, *args], capture_output=True, timeout=10)
        if ok:
            self.assertEqual(process.returncode, 0, process.stderr)
            self.assertEqual(process.stderr, b"")
        else:
            self.assertEqual(process.returncode, 1)
            self.assertEqual(process.stdout, b"")
            self.assertNotIn(str(self.root).encode(), process.stderr)
            self.assertNotIn(b"SECRET", process.stderr)
        return process.stdout

    def freeze(self, path, ok=True):
        output = self.cli("freeze", "--unseen", self.cold.manifest, "--controls", self.controls,
                          "--binary", self.cold.binary, "--protocol", self.protocol, "--output", path, ok=ok)
        self.assertEqual(output, b"")

    def report(self, *args, cohort="unseen", ok=True, private=None):
        dest = private or self.private
        output = self.cli("report", "--panel", self.panel, "--cohort", cohort,
                          "--private", dest, *args, ok=ok)
        if not ok:
            self.assertFalse(dest.exists())
            return
        self.assertEqual(dest.stat().st_mode & 0o777, 0o600)
        return json.loads(output)

    def gate(self, name, **overrides):
        report = {
            "schema": "fn64.rom-recompile-report.v1", "schema_version": 1,
            "normalized_rom_sha256": self.cold.digests[name], "internal_name": "SECRET",
            "banks": 1, "pack_blocks": 1, "pack_words": 4, "emitted_code_bytes": 16,
            "exact_aot_bytes": 0, "block_aot_bytes": 16, "dynamic_mips_destinations": 0,
            "unsupported_destinations": 0, "total_destinations": 1, "runner_sha256": "c" * 64,
            "rustc_compiles": True, "harness_runs": True, **overrides,
        }
        path = self.root / (name + ".json")
        path.write_text(json.dumps(report, indent=2))
        return path

    def event(self, name, stage, result):
        return {"panel_sha256": self.frozen["panel_sha256"], "stable_id": name,
                "normalized_rom_sha256": self.cold.digests[name], "stage": stage, "result": result}

    def events(self, *records):
        path = self.root / "events"
        path.write_bytes(b"".join(fixtures.encoded(event) for event in records))
        return path

    def test_every_case_at_every_stage_and_public_allowlist(self):
        # The existing cold tool emits one open discovery and two timing rows.
        self.cold.write_manifest(["alpha"])
        cold = self.root / "cold.jsonl"
        cold.write_text(self.cold.run().stdout)
        events = self.events(
            *(self.event("beta", stage, "pass") for stage in STAGES[5:]),
            self.event("gamma", "normalization", "refused"),
            self.event("delta", "generated_rust", "timeout"),
            self.event("epsilon", "shell_link", "link_failed"),
            self.event("epsilon", "shell_link", "timeout"),
            self.event("epsilon", "shell_link", "pass"),
            self.event("epsilon", "boot", "crash"),
        )
        args = ("--cold", cold, "--gate", self.gate("epsilon"),
                "--gate", self.gate("beta"), "--events", events)
        public = self.report(*args)
        expected = {}
        for stage, passed, cause in zip(
            STAGES, (3, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1),
            ("refused", "no_proven_mappings", None, "timeout", None, "link_failed",
             "crash", None, None, None, None), strict=True
        ):
            failed = int(cause is not None)
            expected[stage] = {"pass": passed, "failed": failed, "untested": 6 - passed - failed,
                               "passed_through": passed, "causes": {cause: 1} if cause else {}}
        self.assertEqual(public, {"count": 6, "stages": expected})
        rows = {r["stable_id"]: r for r in json.loads(self.private.read_text())["entries"]}
        self.assertEqual(set(rows), set(self.ids))
        self.assertEqual(set(rows["beta"]["stages"].values()), {"pass"})
        self.assertEqual(set(rows["zeta"]["stages"].values()), {"untested"})
        self.assertEqual(rows["epsilon"]["stages"]["probe"], "pass")
        self.assertEqual(rows["epsilon"]["first_failure"], {"stage": "shell_link", "cause": "link_failed"})
        replay = self.root / "replay"
        self.assertEqual(self.report(*args, private=replay), public)
        self.assertEqual(self.private.read_bytes(), replay.read_bytes())

    def test_later_observations_cannot_claim_an_unbroken_run(self):
        events = self.events(
            self.event("alpha", "shell_link", "link_failed"),
            *(self.event("alpha", stage, "pass") for stage in STAGES[6:]),
            self.event("beta", "sustained_play", "pass"),
        )
        public = self.report("--gate", self.gate("alpha"), "--events", events)
        stages = public["stages"]
        self.assertEqual(stages["sustained_play"]["pass"], 2)
        self.assertEqual(stages["probe"]["passed_through"], 1)
        for stage in STAGES[5:]:
            self.assertEqual(stages[stage]["passed_through"], 0)

    def test_freeze_rejects_substitution_overlap_and_clobber(self):
        self.assertEqual(self.panel.stat().st_mode & 0o777, 0o600)
        self.freeze(self.panel, ok=False)
        self.cold.write_manifest(sorted(self.ids[:-1]))
        self.freeze(self.root / "five", ok=False)
        self.cold.digests["alpha"] = self.cold.digests["control"]
        self.cold.write_manifest(sorted(self.ids))
        self.freeze(self.root / "overlap", ok=False)
        self.panel.write_bytes(fixtures.encoded(self.frozen | {"extra": "SECRET"}))
        self.report(ok=False)
        self.frozen["panel"]["unseen"]["alpha"] = "e" * 64
        self.panel.write_bytes(fixtures.encoded(self.frozen))
        self.report(ok=False)

    def test_controls_are_separate_and_gate_does_not_prove_link(self):
        gate = self.gate("control")
        self.report("--gate", gate, ok=False)
        report = self.report("--gate", gate, cohort="controls")
        self.assertEqual(report["count"], 1)
        self.assertEqual(report["stages"]["probe"]["pass"], 1)
        for stage in STAGES[5:]:
            self.assertEqual(report["stages"][stage]["untested"], 1)

    def test_gate_input_distinguishes_capture_even_with_no_modeled_tasks(self):
        current = dict(emitted_banks=1, unreached_overlay_banks=[], boot_capture_rsp_modeled_tasks=0)
        refused = dict(unsupported_destinations=1, rustc_compiles=False, harness_runs=False)
        for change in ({"gate_input": "other"}, {"gate_input": None},
                       {"gate_input": "cold", "boot_capture_rsp_modeled_tasks": 1},
                       {"gate_input": "cold", "boot_capture_rsp_launch_policy": "async_graphics_v1"},
                       {"gate_input": "capture", "boot_capture_rsp_launch_policy": "bad"},
                       {"gate_input": "cold", "boot_capture_input_schedule": "title_advance_v1"},
                       {"gate_input": "capture", "boot_capture_input_schedule": "neutral"},
                       {"gate_input": "capture", "boot_capture_input_schedule": "bad"},
                       {"gate_input": "capture", "boot_capture_input_schedule": None},
                       {"gate_input": "cold", "boot_capture_vi_cadence": "realistic250k"},
                       {"gate_input": "capture", "boot_capture_vi_cadence": "legacy33600"},
                       {"gate_input": "capture", "boot_capture_vi_cadence": "bad"},
                       {"gate_input": "capture", "boot_capture_vi_cadence": None},
                       {"gate_input": "cold", **refused}):
            self.report("--gate", self.gate("alpha", **(current | change)), ok=False)
        for schedule in ("menu_confirm_v1", "menu_navigate_v1"):
            self.report("--gate", self.gate("alpha", **current, gate_input="capture",
                                            boot_capture_input_schedule=schedule,
                                            boot_capture_vi_cadence="realistic250k"), private=self.root / schedule)
        self.report("--gate", self.gate("alpha", gate_input="capture"), ok=False)
        self.report("--gate", self.gate("alpha", boot_capture_input_schedule="title_advance_v1"), ok=False)
        self.report("--gate", self.gate("alpha", boot_capture_vi_cadence="realistic250k"), ok=False)
        public = self.report("--gate", self.gate("alpha", **current, gate_input="cold"),
                             "--gate", self.gate("delta", **current, gate_input="capture",
                                                 boot_capture_input_schedule="title_advance_v1"),
                             "--gate", self.gate("epsilon", **current, gate_input="capture",
                                                 boot_capture_vi_cadence="realistic250k"),
                             "--gate", self.gate("beta", **current, gate_input="capture",
                                                 boot_capture_input_schedule="analog_menu_v1",
                                                 boot_capture_rsp_launch_policy="async_graphics_v1"),
                             "--gate", self.gate("zeta", **current, gate_input="capture",
                                                 boot_capture_input_schedule="title_advance_v1",
                                                 boot_capture_vi_cadence="realistic250k"),
                             "--gate", self.gate("gamma", **current, **refused, gate_input="capture"))
        self.assertEqual(public["stages"]["probe"]["pass"], 5)
        self.assertEqual(public["stages"]["probe"]["causes"], {"unsupported_destinations": 1})

    def test_capture_preflight_does_not_credit_an_unbuilt_runner(self):
        current = dict(emitted_banks=1, unreached_overlay_banks=[], boot_capture_rsp_modeled_tasks=0)
        refused = dict(unsupported_destinations=1, rustc_compiles=False, harness_runs=False)
        for change in ({"unsupported_destinations": 0}, {"rustc_compiles": True},
                       {"harness_runs": True}, {"rustc_compiles": 0}, {"harness_runs": 0},
                       {"boot_capture_rsp_modeled_tasks": -1}, {"banks": 0, "emitted_banks": 0},
                       {"pack_blocks": 0}, {"pack_words": 0, "emitted_code_bytes": 0}):
            self.report("--gate", self.gate("alpha", **(current | refused | change)), ok=False)
        self.report("--gate", self.gate("alpha", **refused), ok=False)
        public = self.report("--gate", self.gate("alpha", **current, **refused),
                             "--gate", self.gate("beta", **current))
        self.assertEqual(public["stages"]["probe"]["causes"], {"unsupported_destinations": 1})
        self.assertEqual(public["stages"]["generated_rust"]["pass"], 1)
        self.assertEqual(public["stages"]["generated_rust"]["untested"], 5)
        self.assertEqual(public["stages"]["probe"]["passed_through"], 1)

    def test_static_trap_stubs_are_disjoint_from_blocking_destinations(self):
        current = dict(emitted_banks=1, unreached_overlay_banks=[], boot_capture_rsp_modeled_tasks=0)
        for invalid in ({"absent_device_target_stubs": True}, {"impossible_target_stubs": -1},
                        {"impossible_target_stubs": 1, "unsupported_destinations": 1},
                        {"absent_device_target_stubs": 1, "dynamic_mips_destinations": 1},
                        {"guarded_unmapped_exits": True, "gate_input": "capture"},
                        {"guarded_unmapped_exits": 1, "gate_input": "cold"},
                        {"guarded_unmapped_exits": 1, "gate_input": "capture",
                         "unsupported_destinations": 1}):
            self.report("--gate", self.gate("alpha", **current, **invalid), ok=False)
        public = self.report("--gate", self.gate("alpha", **current, gate_input="capture",
                                                 impossible_target_stubs=1,
                                                 absent_device_target_stubs=1,
                                                 guarded_unmapped_exits=1,
                                                 total_destinations=3))
        self.assertEqual(public["stages"]["probe"]["pass"], 1)

    def test_mixed_guarded_and_blocking_report_with_unsupported_destination_reasons(self):
        current = dict(emitted_banks=1, unreached_overlay_banks=[], boot_capture_rsp_modeled_tasks=0)
        mixed_reasons = {
            "by_reason": {"outside_all_mappings": 1},
            "by_edge_kind": {"call": 1},
            "by_reason_and_edge_kind": {"outside_all_mappings:call": 1},
            "by_hardware_domain": {"expansion_pak_rdram": 1},
        }
        mixed = dict(
            **current,
            gate_input="capture",
            guarded_unmapped_exits=1,
            unsupported_destinations=1,
            unsupported_destination_reasons=mixed_reasons,
            total_destinations=2,
            rustc_compiles=False,
            harness_runs=False,
        )
        for bad_reasons in (
            # Present when unsupported_destinations == 0.
            dict(
                **current,
                gate_input="capture",
                guarded_unmapped_exits=1,
                unsupported_destinations=0,
                unsupported_destination_reasons=mixed_reasons,
                total_destinations=2,
            ),
            # Sum of by_reason != unsupported_destinations.
            {
                **mixed,
                "unsupported_destination_reasons": {
                    **mixed_reasons,
                    "by_reason": {"outside_all_mappings": 2},
                },
            },
            # Unknown extra key inside unsupported_destination_reasons.
            {
                **mixed,
                "unsupported_destination_reasons": {**mixed_reasons, "extra": {"x": 1}},
            },
        ):
            self.report("--gate", self.gate("alpha", **bad_reasons), ok=False)
        public_mixed = self.report("--gate", self.gate("alpha", **mixed))
        self.assertEqual(public_mixed["stages"]["probe"]["causes"], {"unsupported_destinations": 1})

    def test_gate_exit_frontier_and_independent_compile_probe_evidence(self):
        public = self.report(
            "--gate", self.gate("alpha", unsupported_destinations=1),
            "--events", self.events(
                self.event("beta", "generated_rust", "compile_failed"),
                self.event("gamma", "probe", "probe_failed"),
            ),
            "--gate", self.gate("delta", pack_words=0, pack_blocks=0, emitted_code_bytes=0),
        )
        self.assertEqual(public["stages"]["materialization"]["causes"], {"empty_pack": 1})
        self.assertEqual(public["stages"]["generated_rust"]["causes"], {"compile_failed": 1})
        self.assertEqual(public["stages"]["probe"], {
            "pass": 0, "failed": 2, "untested": 4, "passed_through": 0,
            "causes": {"unsupported_destinations": 1, "probe_failed": 1},
        })

    def test_reject_unknown_causes_forged_pass_duplicate_and_foreign_evidence(self):
        event = self.event("alpha", "probe", "timeout")
        for change in ({"result": "SECRET"}, {"result": "pass"}, {"stage": "SECRET"},
                       {"panel_sha256": "a" * 64}, {"stable_id": "beta"},
                       {"stage": "normalization", "result": "cpu_fallback"},
                       {"stage": "audio", "result": "assisted"}):
            self.report("--events", self.events(event | change), ok=False)
        gate = self.gate("alpha")
        self.report("--gate", gate, "--gate", gate, ok=False)
        for change in ({"schema": "wrong"}, {"rustc_compiles": 1}, {"pack_blocks": -1},
                       {"unsupported_destinations": 2}, {"harness_runs": "false"},
                       {"rustc_compiles": False}, {"harness_runs": False}):
            self.report("--gate", self.gate("alpha", **change), ok=False)

    def test_measured_cold_join_requires_gate_for_pack_and_probe(self):
        self.cold.write_manifest(["beta"])
        result = json.loads(self.cold.run().stdout.splitlines()[-1])
        entry = result["entries"][0]
        measurement = entry["receipt"]["measurement"]
        measurement["proven_bank_count"] = 1
        measurement["selected_strategy"] = "boot_bank_only"
        measurement["strategy_outcomes"][0]["strategy"] = "boot_bank_only"
        measurement["stage1_effects"]["blocker"] = "scan_rejected"
        measurement["closure"] = {"status": "measured", "scoreboard": {
            "total_destinations": 1, "unsupported": 0, "dynamic_mips": 0,
            "per_class": {
                name: {"destinations": int(name == "block_aot"), "bytes": 4 if name == "block_aot" else 0}
                for name in fixtures.PANEL.DESTINATION_CLASSES
            },
            "per_reason": {name: int(name == "in_proven_block") for name in fixtures.PANEL.DESTINATION_REASONS},
        }}
        digest = fixtures.digest(fixtures.PANEL.rust_struct_json(measurement))
        entry["receipt_sha256"] = entry["receipt"]["receipt_sha256"] = digest
        result["panel_sha256"] = fixtures.PANEL.panel_digest(
            result["entries"], result["repetitions"], result["fn64_discover_sha256"]
        )
        path = self.root / "cold"
        path.write_bytes(fixtures.encoded(result))
        before = self.report("--cold", path, private=self.root / "before")
        self.assertEqual(before["stages"]["discovery"]["pass"], 1)
        for stage in STAGES[2:]:
            self.assertEqual(before["stages"][stage]["untested"], 6)
        after = self.report("--cold", path, "--gate", self.gate("beta"))
        for stage in STAGES[:5]:
            self.assertEqual(after["stages"][stage], {
                "pass": 1, "failed": 0, "untested": 5, "passed_through": 1, "causes": {},
            })

    def test_cold_failure_survives_same_digest_gate_and_duplicate_cold_is_rejected(self):
        self.cold.write_manifest(["alpha"])
        cold = self.root / "cold"
        data = self.cold.run().stdout
        first, rest = data.split("\n", 1)
        for change in ({"run_index": True}, {"schema_version": 2}, {"extra": "SECRET"}):
            cold.write_bytes(fixtures.encoded(json.loads(first) | change) + rest.encode())
            self.report("--cold", cold, ok=False)
        cold.write_text(data + data)
        self.report("--cold", cold, ok=False)
        cold.write_text(data)
        self.report("--cold", cold, "--cold", cold, ok=False)
        public = self.report("--cold", cold, "--gate", self.gate("alpha"))
        self.assertEqual(public["stages"]["discovery"]["causes"], {"no_proven_mappings": 1})
        self.assertEqual(public["stages"]["normalization"]["pass"], 1)
        result = json.loads(self.private.read_text())
        self.assertEqual(result["source_sha256"]["cold"], [fixtures.digest(cold.read_bytes())])
        self.assertEqual(result["entries"][0]["first_failure"]["stage"], "discovery")

    def test_reject_tampered_receipt_even_with_recomputed_panel_digest(self):
        self.cold.write_manifest(["alpha"])
        result = json.loads(self.cold.run().stdout.splitlines()[-1])
        result["entries"][0]["receipt"]["measurement"]["fact_count"] += 1
        result["panel_sha256"] = fixtures.PANEL.panel_digest(
            result["entries"], result["repetitions"], result["fn64_discover_sha256"]
        )
        path = self.root / "cold"
        path.write_bytes(fixtures.encoded(result))
        self.report("--cold", path, ok=False)

    def test_gate_report_accepts_legacy_and_bank_breakdown_shapes_and_validates_counts(self):
        # Accept legacy V1 (no bank-breakdown fields), boot-only extended V1, and
        # multi-bank extended V1 with skipped unreached overlay banks together.
        public = self.report(
            "--gate", self.gate("alpha"),
            "--gate", self.gate("beta", banks=1, emitted_banks=1, unreached_overlay_banks=[]),
            "--gate", self.gate(
                "gamma",
                banks=3,
                emitted_banks=1,
                unreached_overlay_banks=["recovered_overlay_1", "recovered_overlay_2"],
            ),
        )
        self.assertEqual(public["stages"]["probe"]["pass"], 3)

        # Reject partial, inconsistent, unsorted, duplicate, or boot-skipping reports.
        invalid_cases = (
            {"emitted_banks": 1},
            {"unreached_overlay_banks": []},
            {"banks": 2, "emitted_banks": 2, "unreached_overlay_banks": ["recovered_overlay_1"]},
            {"banks": 2, "emitted_banks": 0, "unreached_overlay_banks": ["recovered_overlay_1", "recovered_overlay_2"]},
            {"banks": 2, "emitted_banks": 1, "unreached_overlay_banks": ["boot"]},
            {"banks": 3, "emitted_banks": 1, "unreached_overlay_banks": ["recovered_overlay_2", "recovered_overlay_1"]},
            {"banks": 3, "emitted_banks": 1, "unreached_overlay_banks": ["recovered_overlay_1", "recovered_overlay_1"]},
            {"banks": 2, "emitted_banks": 1, "unreached_overlay_banks": [""]},
            {"banks": 1, "emitted_banks": True, "unreached_overlay_banks": []},
        )
        for overrides in invalid_cases:
            self.report("--gate", self.gate("delta", **overrides), ok=False, private=self.root / "bad")


if __name__ == "__main__":
    unittest.main()
