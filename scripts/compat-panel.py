#!/usr/bin/env python3
"""Freeze a private K08 panel or report its stage counts from first-attempt evidence."""

from __future__ import annotations

import argparse
import hashlib
import importlib
import json
import sys
from collections import Counter
from enum import StrEnum
from pathlib import Path
from typing import Any

cold = importlib.import_module("cold-coverage-panel")
PANEL_SCHEMA = "fn64.compat-panel.v1"
COHORTS = ("unseen", "controls")
Record = dict[str, Any]


class Stage(StrEnum):
    NORMALIZATION = "normalization"
    DISCOVERY = "discovery"
    MATERIALIZATION = "materialization"
    GENERATED_RUST = "generated_rust"
    PROBE = "probe"
    SHELL_LINK = "shell_link"
    BOOT = "boot"
    DISPLAY = "display"
    INPUT = "input"
    AUDIO = "audio"
    SUSTAINED_PLAY = "sustained_play"


# Only these terms can cross from a private observation into a public cause.
CAUSES = {
    Stage.NORMALIZATION: {"invalid_image", "digest_mismatch"},
    Stage.DISCOVERY: {"no_proven_mappings", "ambiguous_mapping"},
    Stage.MATERIALIZATION: {"bank_preparation_rejected", "snapshot_composition_rejected",
                            "pack_rejected", "empty_pack"},
    Stage.GENERATED_RUST: {"emission_failed", "compile_failed"},
    Stage.PROBE: {"probe_failed", "unsupported_destinations"},
    Stage.SHELL_LINK: {"link_failed", "missing_binding", "assisted"},
    Stage.BOOT: {"boot_failed", "checkpoint_missed", "device_stall", "assisted"},
    Stage.DISPLAY: {"no_frame", "incorrect_frame"},
    Stage.INPUT: {"no_state_change", "control_mismatch"},
    Stage.AUDIO: {"audio_mismatch", "missing_audio"},
    Stage.SUSTAINED_PLAY: {"stalled", "restart_failed", "short_run"},
}
COMMON = {"refused", "timeout", "resource_limit", "crash"}
RUNTIME = {Stage.BOOT, Stage.DISPLAY, Stage.INPUT, Stage.AUDIO, Stage.SUSTAINED_PLAY}
for execution_stage in RUNTIME | {Stage.PROBE}:
    CAUSES[execution_stage].update({"cpu_fallback", "unresolved_transfer"})
PASS = "pass"
UNTESTED = "untested"


def check(condition: bool) -> None:
    if not condition:
        raise cold.PanelError("inconsistent panel evidence")


def read(path: Path, limit: int = cold.MAX_MANIFEST_BYTES) -> bytes:
    return cold.stable_read(path, "private input", limit)


def decode(data: bytes) -> Record:
    return cold.object_value(cold.decode_json(data, "private record"), "private record")


def seal(panel: Record) -> str:
    return hashlib.sha256(cold.canonical_sorted(panel)).hexdigest()


def members(panel: Record, cohort: str) -> dict[str, str]:
    cold.exact_keys(panel, {"schema", "fn64_discover_sha256", "protocol_sha256", *COHORTS}, "panel")
    check(panel["schema"] == PANEL_SCHEMA)
    cold.require_digest(panel["fn64_discover_sha256"], "binary")
    cold.require_digest(panel["protocol_sha256"], "protocol")
    ids, digests = set(), set()
    for group in COHORTS:
        entries = cold.object_value(panel[group], "cohort")
        check(0 < len(entries) <= cold.MAX_PANEL_ENTRIES)
        for key, digest in entries.items():
            cold.require_stable_id(key)
            cold.require_digest(digest, "ROM")
            check(key not in ids and digest not in digests)
            ids.add(key)
            digests.add(digest)
    check(len(panel["unseen"]) == 6)
    return panel[cohort]


def freeze(args: argparse.Namespace) -> None:
    executable = cold.validate_executable(args.binary)
    binary, _ = cold.stable_file_sha256(executable, "binary", cold.MAX_EXECUTABLE_BYTES)
    protocol = read(args.protocol)
    check(bool(protocol.strip()))
    panel = {
        "schema": PANEL_SCHEMA,
        "fn64_discover_sha256": binary,
        "protocol_sha256": hashlib.sha256(protocol).hexdigest(),
        **{
            group: {e.stable_id: e.expected_normalized_rom_sha256
                    for e in cold.parse_manifest(getattr(args, group))}
            for group in COHORTS
        },
    }
    members(panel, "unseen")
    cold.publish_records(args.output, [{"panel": panel, "panel_sha256": seal(panel)}])


class Results:
    def __init__(self, panel: Record, cohort: str):
        self.keys = members(panel, cohort)
        self.by_digest = {digest: key for key, digest in self.keys.items()}
        self.binary = panel["fn64_discover_sha256"]
        self.panel_sha256 = seal(panel)
        self.rows = {key: dict.fromkeys(Stage, UNTESTED) for key in self.keys}
        self.cold_seen: set[str] = set()
        self.gate_seen: set[str] = set()

    def record(self, key: str, stage: Stage, result: str) -> None:
        if result != PASS:
            cold.require_enum(result, COMMON | CAUSES[stage], "cause")
        # A retry can neither erase nor rename the first failure at a stage.
        if self.rows[key][stage] in (UNTESTED, PASS):
            self.rows[key][stage] = result

    def events(self, data: bytes) -> None:
        for line in data.splitlines():
            event = decode(line)
            cold.exact_keys(event, {"panel_sha256", "stable_id", "normalized_rom_sha256",
                                    "stage", "result"}, "event")
            check(event["panel_sha256"] == self.panel_sha256)
            key = event["stable_id"]
            check(self.keys[key] == event["normalized_rom_sha256"])
            stage = Stage(event["stage"])
            result = event["result"]
            if result == PASS:
                check(stage == Stage.SHELL_LINK or stage in RUNTIME)
            self.record(key, stage, result)

    def cold_result(self, data: bytes) -> None:
        # Only the final, sealed measurement counts. Timing rows are repetitions.
        lines = data.splitlines()
        check(bool(lines))
        final = decode(lines.pop())
        check(final["schema"] == cold.RESULT_SCHEMA)
        check(cold.require_u64(final["schema_version"], "cold version") == 1)
        check(final["fn64_discover_sha256"] == self.binary)
        entries = final["entries"]
        check(isinstance(entries, list) and 0 < len(entries) <= len(self.keys))
        check(len(entries) == cold.require_u64(final["entry_count"], "entry count"))
        runs = cold.require_u64(final["repetitions"], "repetitions")
        check(1 <= runs <= 100)
        check(cold.panel_digest(entries, runs, self.binary) == final["panel_sha256"])
        if lines:
            check(len(lines) == runs * len(entries))
            for index, line in enumerate(lines):
                observation = decode(line)
                entry = entries[index // runs]
                cold.exact_keys(observation, {
                    "schema", "schema_version", "stable_id", "normalized_rom_sha256",
                    "run_index", "wall_ms", "peak_rss_bytes", "receipt_sha256",
                }, "observation")
                check(observation["schema"] == cold.OBSERVATION_SCHEMA)
                check(cold.require_u64(observation["schema_version"], "observation version") == 1)
                check(cold.require_u64(observation["run_index"], "run index") == index % runs + 1)
                cold.require_u64(observation["wall_ms"], "wall time")
                cold.require_u64(observation["peak_rss_bytes"], "peak RSS")
                for field in ("stable_id", "normalized_rom_sha256", "receipt_sha256"):
                    check(observation[field] == entry[field])
        for entry in entries:
            key = entry["stable_id"]
            check(self.keys[key] == entry["normalized_rom_sha256"] and key not in self.cold_seen)
            self.cold_seen.add(key)
            receipt = cold.parse_receipt(cold.canonical_sorted(entry["receipt"]), self.keys[key])
            check(entry["receipt_sha256"] == receipt["receipt_sha256"])
            measurement = receipt["measurement"]
            self.record(key, Stage.NORMALIZATION, PASS)
            closure = measurement["closure"]
            if not measurement["proven_bank_count"] or closure.get("blocker") == "no_proven_mappings":
                self.record(key, Stage.DISCOVERY, "no_proven_mappings")
            else:
                self.record(key, Stage.DISCOVERY, PASS)
                if closure["status"] == "open":
                    self.record(key, Stage.MATERIALIZATION, closure["blocker"])

    def gate(self, report: Record) -> None:
        # RecompileReportV1 is written before the gate checks unsupported destinations.
        counts = {"banks", "pack_blocks", "pack_words", "emitted_code_bytes", "exact_aot_bytes",
                  "block_aot_bytes", "dynamic_mips_destinations", "unsupported_destinations",
                  "total_destinations"}
        base_keys = {"schema", "schema_version", "normalized_rom_sha256", "internal_name",
                     "runner_sha256", "rustc_compiles", "harness_runs", *counts}
        has_bank_breakdown = "emitted_banks" in report or "unreached_overlay_banks" in report
        expected_keys = {*base_keys, "emitted_banks", "unreached_overlay_banks"} if has_bank_breakdown else base_keys
        current = "boot_capture_rsp_modeled_tasks" in report
        stubs = 0
        for field in ("impossible_target_stubs", "absent_device_target_stubs", "guarded_unmapped_exits"):
            if field in report:
                check(current)
                if field == "guarded_unmapped_exits":
                    check(report.get("gate_input") == "capture")
                expected_keys.add(field)
                stubs += cold.require_u64(report[field], field)
        if current:
            check(has_bank_breakdown)
            cold.require_u64(report["boot_capture_rsp_modeled_tasks"], "modeled tasks")
            expected_keys.add("boot_capture_rsp_modeled_tasks")
        if "gate_input" in report:
            check(current and report["gate_input"] in ("cold", "capture"))
            if report["gate_input"] == "cold":
                check(report["boot_capture_rsp_modeled_tasks"] == 0)
            expected_keys.add("gate_input")
        if "boot_capture_rsp_launch_policy" in report:
            check(
                current
                and report.get("gate_input") == "capture"
                and report["boot_capture_rsp_launch_policy"] == "async_graphics_v1"
            )
            expected_keys.add("boot_capture_rsp_launch_policy")
        if "boot_capture_input_schedule" in report:
            check(
                current
                and report.get("gate_input") == "capture"
                and report["boot_capture_input_schedule"] in (
                    "title_advance_v1", "analog_menu_v1", "menu_confirm_v1", "menu_navigate_v1"
                )
            )
            expected_keys.add("boot_capture_input_schedule")
        if "boot_capture_vi_cadence" in report:
            check(
                current
                and report.get("gate_input") == "capture"
                and report["boot_capture_vi_cadence"] == "realistic250k"
            )
            expected_keys.add("boot_capture_vi_cadence")
        if "unsupported_destination_reasons" in report:
            check(current)
            expected_keys.add("unsupported_destination_reasons")
        cold.exact_keys(report, expected_keys, "gate")
        check(report["schema"] == "fn64.rom-recompile-report.v1")
        check(cold.require_u64(report["schema_version"], "gate version") == 1)
        check(isinstance(report["internal_name"], str))
        key = self.by_digest[report["normalized_rom_sha256"]]
        check(key not in self.gate_seen)
        self.gate_seen.add(key)
        cold.require_digest(report["runner_sha256"], "runner")
        for field in counts:
            cold.require_u64(report[field], field)
        if "unsupported_destination_reasons" in report:
            reasons = report["unsupported_destination_reasons"]
            check(isinstance(reasons, dict) and report["unsupported_destinations"] > 0)
            reason_keys = {"by_reason", "by_edge_kind", "by_reason_and_edge_kind"}
            if "by_hardware_domain" in reasons:
                reason_keys.add("by_hardware_domain")
            cold.exact_keys(reasons, reason_keys, "unsupported_destination_reasons")
            for subkey in reason_keys:
                bucket = reasons[subkey]
                check(isinstance(bucket, dict) and len(bucket) > 0)
                for label, count in bucket.items():
                    check(isinstance(label, str) and bool(label))
                    check(cold.require_u64(count, f"unsupported_destination_reasons.{subkey}") > 0)
            check(sum(reasons["by_reason"].values()) == report["unsupported_destinations"])
        if has_bank_breakdown:
            emitted_banks = cold.require_u64(report["emitted_banks"], "emitted_banks")
            unreached = report["unreached_overlay_banks"]
            check(isinstance(unreached, list) and all(isinstance(bank, str) and bank for bank in unreached))
            check(len(set(unreached)) == len(unreached) and unreached == sorted(unreached))
            check("boot" not in unreached)
            check(emitted_banks + len(unreached) == report["banks"])
            check(report["banks"] == 0 or emitted_banks >= 1)
        check(report["emitted_code_bytes"] == 4 * report["pack_words"])
        check(stubs + report["dynamic_mips_destinations"] + report["unsupported_destinations"]
              <= report["total_destinations"])
        # Skipped execution is valid only on a current preflight refusal.
        ran = report["rustc_compiles"] is True and report["harness_runs"] is True
        if not ran:
            check(current and report["unsupported_destinations"] > 0)
            check("gate_input" not in report or report["gate_input"] == "capture")
            check(report["banks"] > 0 and report["pack_blocks"] > 0 and report["pack_words"] > 0)
            check(report["rustc_compiles"] is False and report["harness_runs"] is False)
        self.record(key, Stage.NORMALIZATION, PASS)
        if not report["banks"]:
            self.record(key, Stage.DISCOVERY, "no_proven_mappings")
            return
        self.record(key, Stage.DISCOVERY, PASS)
        if not report["pack_blocks"] or not report["pack_words"]:
            self.record(key, Stage.MATERIALIZATION, "empty_pack")
            return
        self.record(key, Stage.MATERIALIZATION, PASS)
        if ran:
            self.record(key, Stage.GENERATED_RUST, PASS)
        result = "unsupported_destinations" if report["unsupported_destinations"] else PASS
        self.record(key, Stage.PROBE, result)

    def private_rows(self) -> list[Record]:
        rows = []
        for key, stages in self.rows.items():
            failure = next(({"stage": stage, "cause": result}
                            for stage, result in stages.items() if result not in (PASS, UNTESTED)), None)
            rows.append({"stable_id": key, "normalized_rom_sha256": self.keys[key],
                         "stages": stages, "first_failure": failure})
        return rows

    def public(self) -> Record:
        stages = {}
        passing = set(self.rows)
        for stage in Stage:
            passing = {key for key in passing if self.rows[key][stage] == PASS}
            counts = Counter(row[stage] for row in self.rows.values())
            passed, untested = counts.pop(PASS, 0), counts.pop(UNTESTED, 0)
            stages[stage] = {
                "pass": passed,
                "failed": counts.total(),
                "untested": untested,
                "passed_through": len(passing),
                "causes": dict(counts),
            }
        return {"count": len(self.rows), "stages": stages}


def report(args: argparse.Namespace) -> None:
    frozen = decode(read(args.panel))
    cold.exact_keys(frozen, {"panel", "panel_sha256"}, "frozen panel")
    results = Results(frozen["panel"], args.cohort)
    check(frozen["panel_sha256"] == results.panel_sha256)
    sources = {"events": [], "cold": [], "gate": []}

    def evidence(kind: str, path: Path) -> bytes:
        data = read(path, 64 * 1024 * 1024 if kind == "cold" else cold.MAX_MANIFEST_BYTES)
        sources[kind].append(hashlib.sha256(data).hexdigest())
        return data

    if args.events:
        results.events(evidence("events", args.events))
    for path in args.cold:
        results.cold_result(evidence("cold", path))
    for path in args.gate:
        results.gate(decode(evidence("gate", path)))
    private = {
        "schema": "fn64.compat-results.v1",
        "panel_sha256": results.panel_sha256,
        "cohort": args.cohort,
        "source_sha256": sources,
        "entries": results.private_rows(),
    }
    cold.publish_records(args.private, [private])
    print(json.dumps(results.public(), indent=2))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True)
    create = commands.add_parser("freeze")
    for option in (*COHORTS, "binary"):
        create.add_argument("--" + option, required=True)
    create.add_argument("--protocol", type=Path, required=True)
    create.add_argument("--output", type=Path, required=True)
    create.set_defaults(run=freeze)
    build = commands.add_parser("report")
    build.add_argument("--panel", type=Path, required=True)
    build.add_argument("--cohort", choices=COHORTS, required=True)
    build.add_argument("--cold", type=Path, action="append", default=[])
    build.add_argument("--gate", type=Path, action="append", default=[])
    build.add_argument("--events", type=Path)
    build.add_argument("--private", type=Path, required=True)
    build.set_defaults(run=report)
    args = parser.parse_args()
    try:
        args.run(args)
    except (cold.PanelError, OSError, ValueError, KeyError, TypeError, RecursionError):
        # Parser exceptions can carry private IDs, object keys, paths or ROM names.
        print("compat-panel: invalid evidence or inaccessible input/output", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
