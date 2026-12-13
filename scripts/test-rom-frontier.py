#!/usr/bin/env python3
"""ROM-free regression tests for rom-frontier.py."""

from __future__ import annotations

import contextlib
import hashlib
import importlib.util
import io
import json
import os
import signal
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock


SCRIPT = Path(__file__).resolve().with_name("rom-frontier.py")
SPEC = importlib.util.spec_from_file_location("rom_frontier", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
FRONTIER = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = FRONTIER
SPEC.loader.exec_module(FRONTIER)


def catalog_record(**overrides: object) -> dict:
    record = {
        "schema": FRONTIER.CATALOG_SCHEMA,
        "normalized_rom_sha256": "a" * 64,
        "stable_id": "test-rom",
        "internal_name": "TEST",
        "ipl3_group": "cic_6102_7101",
        "distinct_jal_targets": 1000,
        "loader_stub_ratio": 0.8,
        "code_run_share": 0.95,
        "boot_entropy": 5.6,
        "unaligned_mem": 10,
        "cache_ops": 2,
        "branch_likely": 30,
    }
    record.update(overrides)
    return record


def summary(digest: str = "a" * 64, **overrides: object) -> dict:
    states = {"Proven": 1, "Candidate": 500, "Supported": 20}
    coverage = {
        "mapped_banks": 1,
        "executable_bytes": 0,
        "function_entries_by_state": states,
    }
    record = {
        "schema_version": 1,
        "normalized_rom_sha256": digest,
        "selected_strategy": "boot_bank_only",
        "coverage": coverage,
        "strategy_outcomes": [
            outcome(),
            outcome(strategy="recovered_vrom"),
        ],
    }
    record.update(overrides)
    return record


def owner_proof() -> dict:
    marginal = {
        "kind": "unresolved_indirect",
        "affected_assessments": 7,
        "occurrences": 12,
        "sole_blocker_assessments": 3,
    }
    combination = {
        "assessment_state": "candidate",
        "kinds": ["entry_not_authoritative", "unresolved_indirect"],
        "assessments": 9,
    }
    ranges = {
        "proven_range_count": 1,
        "proven_bytes": 64,
        "provenance": [{"rule": "block_closure", "range_count": 1, "bytes": 64}],
    }
    indirect = {
        "total_sites": 8,
        "exhaustive_sites": 2,
        "bounded_sites": 1,
        "open_sites": 5,
        "via_call_sites": 3,
        "via_jump_sites": 5,
        "resolution_kinds": [
            {"kind": "constant", "sites": 2},
            {"kind": "unresolved", "sites": 6},
        ],
        "target_count_distribution": [
            {"target_count": 0, "sites": 5},
            {"target_count": 1, "sites": 3},
        ],
    }
    return {
        "coverage_blocker_payloads_omitted": True,
        "banks": [
            {
                "bank": "boot",
                "assessed_entries": 10,
                "exact_owners": 1,
                "candidate_owners": 9,
                "ambiguous_owners": 0,
                "exact_owner_bytes": 64,
                "blocker_marginals": [marginal],
                "blocker_combinations": [combination],
                "executable_ranges": ranges,
                "indirect_transfers": indirect,
            }
        ],
        "blocker_marginals": [marginal],
        "blocker_combinations": [combination],
        "executable_ranges": ranges,
        "indirect_transfers": indirect,
    }


class ClassifyTests(unittest.TestCase):
    def test_compressed_boot_wins_over_every_other_signal(self) -> None:
        # A packed boot image is a decompression problem, not a geometry
        # problem, however its other measures read.
        record = catalog_record(boot_entropy=7.86, code_run_share=0.005)
        self.assertEqual(FRONTIER.classify(record), "compressed_boot")

    def test_loader_stub_is_separated_from_resident_code(self) -> None:
        self.assertEqual(
            FRONTIER.classify(catalog_record(loader_stub_ratio=49.9)), "loader_stub"
        )
        self.assertEqual(
            FRONTIER.classify(catalog_record(loader_stub_ratio=0.6)), "resident_code"
        )

    def test_sparse_boot_is_not_mistaken_for_compressed(self) -> None:
        # Low code share with LOW entropy is sparse or relocated, which entropy
        # alone would misfile as healthy.
        record = catalog_record(code_run_share=0.064, boot_entropy=5.72)
        self.assertEqual(FRONTIER.classify(record), "sparse_boot")


def outcome(strategy: str = "recovered_overlays", **overrides: object) -> dict:
    record = {
        "strategy": strategy,
        "candidate_tables": 0,
        "admitted_tables": 0,
        "admitted_intervals": 0,
        "decoded_file_limit_hits": 0,
        "proven_mappings": 1,
        "supported_mappings": 0,
        "request_dma_open_rows": 0,
        "request_dma_incomplete": False,
        "request_dma_input_limit_hit": False,
        "physical_wrapper_candidates_examined": 0,
        "wrapper_semantic_proof_unavailable": 0,
        "physical_wrapper_candidate_limit_hit": False,
    }
    record.update(overrides)
    return record


class GeometryFailureTests(unittest.TestCase):
    def test_multi_bank_mapping_is_recovered(self) -> None:
        # Mega Man 64's shape: one table, 29 intervals, 28 proven mappings.
        outcomes = [
            outcome(candidate_tables=1, admitted_tables=1, admitted_intervals=29, proven_mappings=28)
        ]
        self.assertEqual(FRONTIER.geometry_failure(outcomes), "recovered")

    def test_no_candidate_table_is_distinguished_from_rejection(self) -> None:
        self.assertEqual(
            FRONTIER.geometry_failure([outcome()]), "no_candidate_table_found"
        )
        self.assertEqual(
            FRONTIER.geometry_failure([outcome(candidate_tables=3)]),
            "candidate_table_under_mapped",
        )

    def test_wrapper_rejection_is_not_reported_as_a_failure_reason(self) -> None:
        # Measured: Mega Man 64 rejects 631 of 632 wrapper candidates and still
        # recovers 28 banks via descriptor tables. Rejection is the normal
        # state, so it must not mask the real frontier -- no candidate table.
        outcomes = [outcome(strategy="recovered_vrom", physical_wrapper_candidates_examined=1009)]
        self.assertEqual(FRONTIER.geometry_failure(outcomes), "no_candidate_table_found")

    def test_wrapper_shapes_awaiting_proof_are_named(self) -> None:
        self.assertEqual(
            FRONTIER.geometry_failure(
                [outcome(strategy="recovered_vrom", wrapper_semantic_proof_unavailable=4)]
            ),
            "wrapper_shape_awaiting_proof",
        )

    def test_resource_ceilings_outrank_emptier_verdicts(self) -> None:
        # A truncated search is a frontier, not proven absence, so it must not
        # be reported as "no candidate table found".
        self.assertEqual(
            FRONTIER.geometry_failure([outcome(decoded_file_limit_hits=2)]),
            "decode_limit_hit",
        )
        self.assertEqual(
            FRONTIER.geometry_failure([outcome(physical_wrapper_candidate_limit_hit=True)]),
            "wrapper_limit_hit",
        )

    def test_missing_geometry_strategies_are_loud_not_silent(self) -> None:
        self.assertEqual(
            FRONTIER.geometry_failure([outcome(strategy="boot_bank_only")]),
            "no_geometry_strategy_ran",
        )
        self.assertEqual(FRONTIER.geometry_failure([]), "no_geometry_strategy_ran")

    def test_recovered_wins_over_a_concurrent_resource_ceiling(self) -> None:
        outcomes = [
            outcome(proven_mappings=28, admitted_intervals=29, admitted_tables=1),
            outcome(strategy="recovered_vrom", decoded_file_limit_hits=5),
        ]
        self.assertEqual(FRONTIER.geometry_failure(outcomes), "recovered")


class JoinTests(unittest.TestCase):
    def test_join_reports_the_proven_target_gap(self) -> None:
        rows = FRONTIER.join([catalog_record()], {"a" * 64: summary()})
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["proven_entries"], 1)
        self.assertEqual(rows[0]["distinct_jal_targets"], 1000)
        # The gap is reported as its two terms. A derived share is not:
        # proven_entries is 1 for every measured ROM, so a share would be
        # exactly 1/distinct_jal_targets and restate the denominator.
        self.assertNotIn("proven_target_share", rows[0])

    def test_unmatched_catalog_rows_are_dropped_not_guessed(self) -> None:
        with self.assertRaises(FRONTIER.FrontierError):
            FRONTIER.join([catalog_record()], {"b" * 64: summary("b" * 64)})

    def test_zero_targets_is_reported_without_a_derived_ratio(self) -> None:
        rows = FRONTIER.join(
            [catalog_record(distinct_jal_targets=0)], {"a" * 64: summary()}
        )
        self.assertEqual(rows[0]["distinct_jal_targets"], 0)
        self.assertNotIn("proven_target_share", rows[0])

    def test_owner_diagnostics_and_measurement_are_retained_without_renaming(self) -> None:
        proof = owner_proof()
        rows = FRONTIER.join(
            [catalog_record()],
            {"a" * 64: summary(owner_proof=proof)},
            {
                "a" * 64: {
                    "wall_seconds": 1.25,
                    "sampled_peak_rss_bytes": 4096,
                    "discovery_binary_sha256": "b" * 64,
                }
            },
        )
        self.assertEqual(rows[0]["owner_proof"], proof)
        self.assertEqual(rows[0]["wall_seconds"], 1.25)
        self.assertEqual(rows[0]["sampled_peak_rss_bytes"], 4096)
        self.assertEqual(rows[0]["discovery_binary_sha256"], "b" * 64)
        self.assertEqual(rows[0]["rss_scope"], "direct_process")
        self.assertEqual(rows[0]["rss_sample_interval_seconds"], 1.0)
        self.assertEqual(
            rows[0]["owner_proof"]["blocker_marginals"][0]["sole_blocker_assessments"],
            3,
        )

    def test_v1_summary_without_owner_diagnostics_remains_supported(self) -> None:
        row = FRONTIER.join([catalog_record()], {"a" * 64: summary()})[0]
        self.assertNotIn("owner_proof", row)
        self.assertNotIn("wall_seconds", row)

    def test_malformed_owner_diagnostics_are_loud(self) -> None:
        with self.assertRaises(FRONTIER.FrontierError):
            FRONTIER.join(
                [catalog_record()],
                {"a" * 64: summary(owner_proof=[])},
            )
        malformed = owner_proof()
        malformed["blocker_combinations"][0]["kinds"] = [
            "unresolved_indirect",
            "entry_not_authoritative",
        ]
        with self.assertRaises(FRONTIER.FrontierError):
            FRONTIER.join(
                [catalog_record()],
                {"a" * 64: summary(owner_proof=malformed)},
            )

    def test_report_exposes_sole_payoff_and_exact_combinations(self) -> None:
        row = FRONTIER.join(
            [catalog_record()],
            {"a" * 64: summary(owner_proof=owner_proof())},
        )[0]
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            FRONTIER.report([row])
        rendered = output.getvalue()
        self.assertIn("sole immediate payoff", rendered)
        self.assertIn("unresolved_indirect", rendered)
        self.assertIn("entry_not_authoritative + unresolved_indirect", rendered)
        self.assertIn("indirect sites:", rendered)


class DiscoveryRunTests(unittest.TestCase):
    def test_owner_proof_parallelism_default_is_memory_bounded(self) -> None:
        args = FRONTIER.parser().parse_args(["--catalog", "catalog", "--binary", "binary"])
        self.assertEqual(args.jobs, min(2, FRONTIER.os.cpu_count() or 1))

    def test_owner_proof_is_requested_and_cost_is_measured(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            arguments = root / "arguments"
            executable = root / "discover"
            emitted_summary = {
                "schema_version": 2,
                "normalized_rom_sha256": "a" * 64,
                "owner_proof": owner_proof(),
            }
            encoded_summary = json.dumps(
                emitted_summary, separators=(",", ":"), ensure_ascii=False
            )
            receipt = json.dumps(
                {
                    "summary": emitted_summary,
                    "receipt_sha256": __import__("hashlib")
                    .sha256(encoded_summary.encode())
                    .hexdigest(),
                },
                separators=(",", ":"),
            )
            executable.write_text(
                "#!/bin/sh\n"
                f"printf '%s\\n' \"$@\" > '{arguments}'\n"
                f"printf '%s\\n' '{receipt}'\n"
            )
            executable.chmod(0o755)
            result = FRONTIER.run_discovery(executable, root / "sample.z64", 5)
            self.assertEqual(
                arguments.read_text().splitlines(),
                [str(root / "sample.z64"), "--summary", "--prove-owners"],
            )
            self.assertGreaterEqual(result["wall_seconds"], 0)
            self.assertIn("peak_rss_bytes", result)

    def test_tampered_summary_receipt_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            executable = root / "discover"
            emitted_summary = {
                "schema_version": 2,
                "normalized_rom_sha256": "a" * 64,
                "owner_proof": owner_proof(),
            }
            receipt = json.dumps(
                {"summary": emitted_summary, "receipt_sha256": "0" * 64},
                separators=(",", ":"),
            )
            executable.write_text(f"#!/bin/sh\nprintf '%s\\n' '{receipt}'\n")
            executable.chmod(0o755)
            with self.assertRaisesRegex(FRONTIER.FrontierError, "hash does not match"):
                FRONTIER.run_discovery(executable, root / "sample.z64", 5)

    def assert_process_gone(self, pid: int) -> None:
        for _ in range(100):
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return
            time.sleep(0.02)
        self.fail(f"process {pid} survived teardown")

    def test_timeout_tears_down_grandchild_holding_stdout_open(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            pid_file = root / "pids.json"
            ready_file = root / "grandchild.ready"
            executable = root / "discover"
            executable.write_text(
                f"#!{sys.executable}\n"
                "import json, os, pathlib, subprocess, sys, time\n"
                f"ready = pathlib.Path({str(ready_file)!r})\n"
                f"pid_file = pathlib.Path({str(pid_file)!r})\n"
                "child = subprocess.Popen(\n"
                "    [\n"
                "        sys.executable,\n"
                "        '-c',\n"
                "        'import pathlib, sys, time; pathlib.Path(sys.argv[1]).write_text(\"1\"); time.sleep(60)',\n"
                "        str(ready),\n"
                "    ],\n"
                "    stdout=None,\n"
                "    stderr=None,\n"
                ")\n"
                "while not ready.exists():\n"
                "    time.sleep(0.005)\n"
                "tmp = pid_file.with_name('pids.json.tmp')\n"
                "tmp.write_text(json.dumps({'leader': os.getpid(), 'grandchild': child.pid}))\n"
                "tmp.replace(pid_file)\n"
                "sys.stdout.write('partial output holding pipe open\\n')\n"
                "sys.stdout.flush()\n"
                "time.sleep(60)\n"
            )
            executable.chmod(0o755)
            started = time.monotonic()
            with self.assertRaisesRegex(FRONTIER.FrontierError, "exceeded"):
                FRONTIER.run_discovery(executable, root / "sample.z64", 0.35)
            elapsed = time.monotonic() - started
            self.assertLess(elapsed, 4.0)
            pids = json.loads(pid_file.read_text())
            self.assert_process_gone(pids["leader"])
            self.assert_process_gone(pids["grandchild"])
            self.assertFalse(FRONTIER.group_has_members(pids["leader"]))
            self.assertEqual(FRONTIER._ACTIVE_PROCESSES, {})

    def test_uncooperative_sigterm_ignoring_child_timeout_escalates_to_sigkill(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            pid_file = root / "pids.json"
            ready_file = root / "grandchild.ready"
            executable = root / "discover"
            executable.write_text(
                f"#!{sys.executable}\n"
                "import json, os, pathlib, signal, subprocess, sys, time\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                f"ready = pathlib.Path({str(ready_file)!r})\n"
                f"pid_file = pathlib.Path({str(pid_file)!r})\n"
                "child = subprocess.Popen(\n"
                "    [\n"
                "        sys.executable,\n"
                "        '-c',\n"
                "        'import pathlib, signal, sys, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); pathlib.Path(sys.argv[1]).write_text(\"1\"); time.sleep(60)',\n"
                "        str(ready),\n"
                "    ],\n"
                "    stdout=None,\n"
                "    stderr=None,\n"
                ")\n"
                "while not ready.exists():\n"
                "    time.sleep(0.005)\n"
                "tmp = pid_file.with_name('pids.json.tmp')\n"
                "tmp.write_text(json.dumps({'leader': os.getpid(), 'grandchild': child.pid}))\n"
                "tmp.replace(pid_file)\n"
                "time.sleep(60)\n"
            )
            executable.chmod(0o755)
            started = time.monotonic()
            with self.assertRaisesRegex(FRONTIER.FrontierError, "exceeded"):
                FRONTIER.run_discovery(executable, root / "sample.z64", 0.35)
            elapsed = time.monotonic() - started
            self.assertLess(elapsed, 4.0)
            pids = json.loads(pid_file.read_text())
            self.assert_process_gone(pids["leader"])
            self.assert_process_gone(pids["grandchild"])
            self.assertFalse(FRONTIER.group_has_members(pids["leader"]))
            self.assertEqual(FRONTIER._ACTIVE_PROCESSES, {})

    def test_leader_exit_with_grandchild_holding_stdout_does_not_hang_or_poll_dead_pid(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            pid_file = root / "pids.json"
            ready_file = root / "grandchild.ready"
            executable = root / "discover"
            executable.write_text(
                f"#!{sys.executable}\n"
                "import json, os, pathlib, subprocess, sys, time\n"
                f"ready = pathlib.Path({str(ready_file)!r})\n"
                f"pid_file = pathlib.Path({str(pid_file)!r})\n"
                "child = subprocess.Popen(\n"
                "    [\n"
                "        sys.executable,\n"
                "        '-c',\n"
                "        'import pathlib, sys, time; pathlib.Path(sys.argv[1]).write_text(\"1\"); time.sleep(60)',\n"
                "        str(ready),\n"
                "    ],\n"
                "    stdout=None,\n"
                "    stderr=None,\n"
                ")\n"
                "while not ready.exists():\n"
                "    time.sleep(0.005)\n"
                "tmp = pid_file.with_name('pids.json.tmp')\n"
                "tmp.write_text(json.dumps({'leader': os.getpid(), 'grandchild': child.pid}))\n"
                "tmp.replace(pid_file)\n"
                "sys.exit(0)\n"
            )
            executable.chmod(0o755)
            observed_polls: list[int | None] = []
            original_sample = FRONTIER.sample_rss_bytes

            def recording_sample(pid: int) -> int | None:
                active = FRONTIER._ACTIVE_PROCESSES.get(pid)
                observed_polls.append(None if active is None else active.poll())
                return original_sample(pid)

            with mock.patch.object(
                FRONTIER, "sample_rss_bytes", side_effect=recording_sample
            ):
                started = time.monotonic()
                with self.assertRaisesRegex(FRONTIER.FrontierError, "surviving child"):
                    FRONTIER.run_discovery(executable, root / "sample.z64", 10)
                elapsed = time.monotonic() - started
            self.assertLess(elapsed, 3.0)
            self.assertTrue(all(status is None for status in observed_polls))
            pids = json.loads(pid_file.read_text())
            self.assert_process_gone(pids["leader"])
            self.assert_process_gone(pids["grandchild"])
            self.assertFalse(FRONTIER.group_has_members(pids["leader"]))

    def test_sigterm_abort_tears_down_active_worker_process_groups(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            catalog = root / "catalog.jsonl"
            catalog.write_text(
                json.dumps(catalog_record(normalized_rom_sha256="a" * 64, stable_id="a")) + "\n"
                + json.dumps(catalog_record(normalized_rom_sha256="b" * 64, stable_id="b")) + "\n"
            )
            rom_dir = root / "roms"
            rom_dir.mkdir()
            (rom_dir / "alpha.z64").write_bytes(b"a")
            (rom_dir / "beta.z64").write_bytes(b"b")
            pid_dir = root / "pids"
            pid_dir.mkdir()
            executable = root / "discover"
            executable.write_text(
                f"#!{sys.executable}\n"
                "import json, os, pathlib, signal, subprocess, sys, time\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                "rom_name = pathlib.Path(sys.argv[1]).stem\n"
                f"pid_dir = pathlib.Path({str(pid_dir)!r})\n"
                "ready = pid_dir / f'{rom_name}.ready'\n"
                "child = subprocess.Popen(\n"
                "    [sys.executable, '-c', "
                "f'import pathlib, signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); pathlib.Path({str(ready)!r}).write_text(\"1\"); time.sleep(60)']\n"
                ")\n"
                "while not ready.exists():\n"
                "    time.sleep(0.005)\n"
                "record = pid_dir / f'{rom_name}.json'\n"
                "tmp = pid_dir / f'{rom_name}.tmp'\n"
                "tmp.write_text(json.dumps({'leader': os.getpid(), 'grandchild': child.pid}))\n"
                "tmp.replace(record)\n"
                "time.sleep(60)\n"
            )
            executable.chmod(0o755)
            output = root / "frontier.jsonl"
            sweep = subprocess.Popen(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--catalog",
                    str(catalog),
                    "--binary",
                    str(executable),
                    "--rom-dir",
                    str(rom_dir),
                    "--output",
                    str(output),
                    "--jobs",
                    "2",
                    "--timeout-seconds",
                    "30",
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            recorded: list[dict[str, int]] = []
            try:
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    files = sorted(pid_dir.glob("*.json"))
                    if len(files) == 2:
                        recorded = [json.loads(item.read_text()) for item in files]
                        break
                    time.sleep(0.01)
                self.assertEqual(len(recorded), 2, "workers did not start both children")
                sweep.send_signal(signal.SIGTERM)
                stdout, stderr = sweep.communicate(timeout=10)
            finally:
                if sweep.poll() is None:
                    sweep.kill()
                    sweep.communicate()
            self.assertEqual(sweep.returncode, 128 + int(signal.SIGTERM), stderr)
            self.assertEqual(stdout, "")
            self.assertIn("aborted by SIGTERM", stderr)
            self.assertNotIn("Traceback", stderr)
            self.assertFalse(output.exists())
            for entry in recorded:
                self.assert_process_gone(entry["leader"])
                self.assert_process_gone(entry["grandchild"])
                self.assertFalse(FRONTIER.group_has_members(entry["leader"]))

    def test_fast_child_avoids_one_second_sleep_and_post_exit_ps(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            executable = root / "discover"
            emitted_summary = {
                "schema_version": 2,
                "normalized_rom_sha256": "a" * 64,
                "owner_proof": owner_proof(),
            }
            encoded_summary = json.dumps(
                emitted_summary, separators=(",", ":"), ensure_ascii=False
            )
            receipt = json.dumps(
                {
                    "summary": emitted_summary,
                    "receipt_sha256": hashlib.sha256(encoded_summary.encode()).hexdigest(),
                },
                separators=(",", ":"),
            )
            executable.write_text(f"#!/bin/sh\nprintf '%s\\n' '{receipt}'\n")
            executable.chmod(0o755)
            observed_polls: list[int | None] = []
            original_sample = FRONTIER.sample_rss_bytes

            def recording_sample(pid: int) -> int | None:
                active = FRONTIER._ACTIVE_PROCESSES.get(pid)
                observed_polls.append(None if active is None else active.poll())
                return original_sample(pid)

            with mock.patch.object(
                FRONTIER, "sample_rss_bytes", side_effect=recording_sample
            ) as mocked_rss:
                started = time.monotonic()
                result = FRONTIER.run_discovery(executable, root / "sample.z64", 5)
                elapsed = time.monotonic() - started
            self.assertLess(elapsed, 0.8)
            self.assertTrue(all(status is None for status in observed_polls))
            if result["wall_seconds"] < FRONTIER.FAST_EXIT_WAIT_SECONDS * 0.8:
                self.assertEqual(mocked_rss.call_count, 0)


class ParallelismTests(unittest.TestCase):
    def test_summaries_key_on_digest_so_completion_order_cannot_reorder_output(self) -> None:
        # Discovery fans out across cores, so results arrive in completion
        # order rather than ROM order. Rows are keyed by normalized digest and
        # the join walks the catalog, so output order follows the catalog and
        # is unaffected by which subprocess finishes first.
        catalog = [
            catalog_record(normalized_rom_sha256="a" * 64, internal_name="FIRST"),
            catalog_record(normalized_rom_sha256="b" * 64, internal_name="SECOND"),
        ]
        forward = {"a" * 64: summary("a" * 64), "b" * 64: summary("b" * 64)}
        reversed_completion = {"b" * 64: summary("b" * 64), "a" * 64: summary("a" * 64)}
        self.assertEqual(
            [row["internal_name"] for row in FRONTIER.join(catalog, forward)],
            [row["internal_name"] for row in FRONTIER.join(catalog, reversed_completion)],
        )


class CatalogLoadTests(unittest.TestCase):
    def test_binary_digest_is_streamed_from_exact_bytes(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "discover"
            path.write_bytes(b"exact executable bytes")
            self.assertEqual(
                FRONTIER.sha256_file(path),
                "135a9af43260004bfc617b97f806fcc6600e211fe0219d6c4311ef8cc6d59b48",
            )

    def test_wrong_schema_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "catalog.jsonl"
            path.write_text(json.dumps({"schema": "fn64.something-else.v1"}) + "\n")
            with self.assertRaises(FRONTIER.FrontierError):
                FRONTIER.load_catalog(path)

    def test_empty_catalog_is_loud(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "catalog.jsonl"
            path.write_text("\n")
            with self.assertRaises(FRONTIER.FrontierError):
                FRONTIER.load_catalog(path)

    def test_blank_lines_are_tolerated(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "catalog.jsonl"
            path.write_text(json.dumps(catalog_record()) + "\n\n")
            self.assertEqual(len(FRONTIER.load_catalog(path)), 1)


class OutputTests(unittest.TestCase):
    def test_relative_destination_is_refused(self) -> None:
        with self.assertRaises(FRONTIER.FrontierError):
            FRONTIER.validate_output_destination("relative.jsonl")

    def test_publish_writes_canonical_jsonl(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "frontier.jsonl"
            FRONTIER.publish_records(path, [{"b": 2, "a": 1}])
            self.assertEqual(path.read_bytes(), b'{"a":1,"b":2}\n')

    def test_empty_failure_output_is_supported(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "failures.jsonl"
            FRONTIER.publish_records(path, [])
            self.assertEqual(path.read_bytes(), b"")

    def test_all_failed_roms_are_published_only_to_explicit_failure_output(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            catalog = root / "catalog.jsonl"
            catalog.write_text(json.dumps(catalog_record()) + "\n")
            rom_dir = root / "roms"
            rom_dir.mkdir()
            (rom_dir / "failed.z64").write_bytes(b"")
            executable = root / "discover"
            executable.write_text("#!/bin/sh\nexit 3\n")
            executable.chmod(0o755)
            failures = root / "failures.jsonl"
            output = root / "frontier.jsonl"
            argv = [
                str(SCRIPT),
                "--catalog",
                str(catalog),
                "--binary",
                str(executable),
                "--rom-dir",
                str(rom_dir),
                "--output",
                str(output),
                "--failures-output",
                str(failures),
                "--jobs",
                "1",
            ]
            with mock.patch.object(sys, "argv", argv):
                self.assertEqual(FRONTIER.main(), 1)
            self.assertFalse(output.exists())
            record = json.loads(failures.read_text())
            self.assertEqual(record["schema"], FRONTIER.FAILURE_SCHEMA)
            self.assertEqual(record["input_name"], "failed.z64")
            self.assertEqual(
                record["identity_scope"], "path_free_basename_not_verified_digest"
            )


class CheckpointTests(unittest.TestCase):
    @staticmethod
    def _synthetic_z64(seed: bytes) -> tuple[bytes, str]:
        payload = struct.pack(">I", FRONTIER.MAGIC_Z64) + seed.ljust(
            FRONTIER.MIN_NORMALIZED_ROM_BYTES - 4, b"\x00"
        )
        return payload, hashlib.sha256(payload).hexdigest()

    @staticmethod
    def _write_mock_discover(
        executable: Path,
        log_path: Path,
        *,
        proven_ranges: int,
    ) -> str:
        proof = owner_proof()
        proof["executable_ranges"]["proven_range_count"] = proven_ranges
        proof["banks"][0]["executable_ranges"]["proven_range_count"] = proven_ranges
        template = summary(schema_version=2, owner_proof=proof)
        executable.write_text(
            f"#!{sys.executable}\n"
            f"# binary-marker-proven-ranges={proven_ranges}\n"
            "import hashlib, json, pathlib, sys\n"
            "rom_path = pathlib.Path(sys.argv[1])\n"
            f"log_path = pathlib.Path({str(log_path)!r})\n"
            "with log_path.open('a', encoding='utf-8') as handle:\n"
            "    handle.write(rom_path.name + '\\n')\n"
            "raw = rom_path.read_bytes()\n"
            "if raw[:4] == b'\\x37\\x80\\x40\\x12':\n"
            "    raw = b''.join(raw[i:i+2][::-1] for i in range(0, len(raw), 2))\n"
            "digest = hashlib.sha256(raw).hexdigest()\n"
            f"summary_obj = json.loads({json.dumps(template)!r})\n"
            "summary_obj['normalized_rom_sha256'] = digest\n"
            "encoded_summary = json.dumps(summary_obj, separators=(',', ':'), ensure_ascii=False)\n"
            "receipt = {\n"
            "    'summary': summary_obj,\n"
            "    'receipt_sha256': hashlib.sha256(encoded_summary.encode('utf-8')).hexdigest(),\n"
            "}\n"
            "print(json.dumps(receipt, separators=(',', ':'), ensure_ascii=False))\n"
        )
        executable.chmod(0o755)
        return FRONTIER.sha256_file(executable)

    def test_checkpoint_rejects_relative_and_in_repo_paths(self) -> None:
        with self.assertRaises(FRONTIER.FrontierError):
            FRONTIER.validate_checkpoint_path("relative-checkpoint.jsonl")
        in_repo = FRONTIER.REPO_ROOT.resolve() / "checkpoint-inside-repo.jsonl"
        with self.assertRaisesRegex(FRONTIER.FrontierError, "outside the repository"):
            FRONTIER.validate_checkpoint_path(str(in_repo))

    def test_checkpoint_rejects_malformed_or_nonfinite_records(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            ckpt = root / "bad.jsonl"
            valid_summary = summary(
                digest="a" * 64, schema_version=2, owner_proof=owner_proof()
            )
            base = {
                "schema": FRONTIER.CHECKPOINT_SCHEMA,
                "normalized_rom_sha256": "a" * 64,
                "discovery_binary_sha256": "b" * 64,
                "summary": valid_summary,
                "wall_seconds": 0.5,
                "sampled_peak_rss_bytes": None,
            }
            ckpt.write_text(
                json.dumps(base).replace("0.5", "NaN") + "\n", encoding="utf-8"
            )
            with self.assertRaisesRegex(FRONTIER.FrontierError, "non-finite"):
                FRONTIER.CheckpointStore.load(ckpt, "b" * 64)

            ckpt.write_text(
                '{"schema":"fn64.rom-frontier-checkpoint.v1","schema":"dup"}\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(FRONTIER.FrontierError, "duplicate field"):
                FRONTIER.CheckpointStore.load(ckpt, "b" * 64)

    def test_checkpoint_resumes_completed_roms_and_invalidates_on_binary_change(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            rom_dir = root / "roms"
            rom_dir.mkdir()
            alpha_bytes, alpha_digest = self._synthetic_z64(b"ALPHA-ROM")
            beta_z64, beta_digest = self._synthetic_z64(b"BETA-ROM")
            # Store beta as byte-swapped .v64 to prove normalized-digest matching too.
            beta_v64 = b"".join(
                beta_z64[index : index + 2][::-1]
                for index in range(0, len(beta_z64), 2)
            )
            (rom_dir / "alpha.z64").write_bytes(alpha_bytes)
            (rom_dir / "beta.v64").write_bytes(beta_v64)

            catalog_path = root / "catalog.jsonl"
            catalog_path.write_text(
                json.dumps(
                    catalog_record(
                        normalized_rom_sha256=alpha_digest,
                        stable_id="alpha",
                        internal_name="ALPHA",
                    )
                )
                + "\n"
                + json.dumps(
                    catalog_record(
                        normalized_rom_sha256=beta_digest,
                        stable_id="beta",
                        internal_name="BETA",
                    )
                )
                + "\n"
            )

            invocations = root / "invocations.log"
            executable = root / "discover"
            binary_v1_sha = self._write_mock_discover(
                executable, invocations, proven_ranges=1
            )
            checkpoint_path = root / "frontier-checkpoint.jsonl"

            def run_cli(out_name: str, extra: list[str] | None = None) -> Path:
                out_path = root / out_name
                argv = [
                    str(SCRIPT),
                    "--catalog",
                    str(catalog_path),
                    "--binary",
                    str(executable),
                    "--rom-dir",
                    str(rom_dir),
                    "--checkpoint",
                    str(checkpoint_path),
                    "--output",
                    str(out_path),
                    "--jobs",
                    "2",
                    *(extra or []),
                ]
                with (
                    mock.patch.object(sys, "argv", argv),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(FRONTIER.main(), 0)
                return out_path

            # 1. Partial run (--limit 1): discovers alpha only and checkpoints it.
            out_partial = run_cli("out-partial.jsonl", ["--limit", "1"])
            self.assertEqual(invocations.read_text().splitlines(), ["alpha.z64"])
            self.assertEqual(len(out_partial.read_text().splitlines()), 1)
            ckpt_text = checkpoint_path.read_text()
            self.assertNotIn("alpha.z64", ckpt_text)
            self.assertNotIn(str(root), ckpt_text)

            # 2. Resume full corpus with same binary: skips alpha, runs only beta.v64.
            invocations.write_text("")
            out_resumed = run_cli("out-resumed.jsonl")
            self.assertEqual(invocations.read_text().splitlines(), ["beta.v64"])
            resumed_rows = [
                json.loads(line) for line in out_resumed.read_text().splitlines()
            ]
            self.assertEqual(
                [row["internal_name"] for row in resumed_rows], ["ALPHA", "BETA"]
            )
            self.assertEqual(
                [row["measurement_source"] for row in resumed_rows],
                ["checkpoint", "live"],
            )
            for row in resumed_rows:
                self.assertEqual(row["discovery_binary_sha256"], binary_v1_sha)
                self.assertEqual(
                    row["owner_proof"]["executable_ranges"]["proven_range_count"], 1
                )

            # 3. Full rerun with same binary: skips both completed ROMs (0 invocations).
            invocations.write_text("")
            out_cached = run_cli("out-cached.jsonl")
            self.assertEqual(invocations.read_text().splitlines(), [])
            self.assertEqual(len(out_cached.read_text().splitlines()), 2)

            # 4. Change binary digest: invalidates stale checkpoint rows and re-runs all ROMs.
            invocations.write_text("")
            binary_v2_sha = self._write_mock_discover(
                executable, invocations, proven_ranges=2
            )
            self.assertNotEqual(binary_v1_sha, binary_v2_sha)
            out_rebuilt = run_cli("out-rebuilt.jsonl")
            self.assertEqual(
                sorted(invocations.read_text().splitlines()),
                ["alpha.z64", "beta.v64"],
            )
            rebuilt_rows = [
                json.loads(line) for line in out_rebuilt.read_text().splitlines()
            ]
            self.assertEqual(len(rebuilt_rows), 2)
            for row in rebuilt_rows:
                self.assertEqual(row["discovery_binary_sha256"], binary_v2_sha)
                self.assertEqual(
                    row["owner_proof"]["executable_ranges"]["proven_range_count"], 2
                )
            ckpt_rows = [
                json.loads(line) for line in checkpoint_path.read_text().splitlines()
            ]
            self.assertEqual(len(ckpt_rows), 2)
            self.assertTrue(
                all(row["discovery_binary_sha256"] == binary_v2_sha for row in ckpt_rows)
            )
            self.assertNotIn("alpha.z64", checkpoint_path.read_text())
            self.assertNotIn("beta.v64", checkpoint_path.read_text())

    def test_abort_signal_while_main_holds_supervisor_lock_does_not_deadlock(
        self,
    ) -> None:
        # Regression test for B1: main thread holding _SUPERVISOR_LOCK when
        # SIGTERM arrives must not self-deadlock inside _handle_abort.
        with FRONTIER.install_abort_handlers():
            with self.assertRaises(FRONTIER.FrontierSignalAbort) as raised:
                with FRONTIER._SUPERVISOR_LOCK:
                    os.kill(os.getpid(), signal.SIGTERM)
        self.assertEqual(raised.exception.signum, int(signal.SIGTERM))

    def test_sighup_aborts_sweep_and_tears_down_session_isolated_children(
        self,
    ) -> None:
        if not hasattr(signal, "SIGHUP"):
            self.skipTest("SIGHUP unavailable")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            rom_dir = root / "roms"
            rom_dir.mkdir()
            rom_bytes, digest = self._synthetic_z64(b"SIGHUP-ROM")
            (rom_dir / "alpha.z64").write_bytes(rom_bytes)
            catalog_path = root / "catalog.jsonl"
            catalog_path.write_text(
                json.dumps(
                    catalog_record(
                        normalized_rom_sha256=digest,
                        stable_id="alpha",
                        internal_name="ALPHA",
                    )
                )
                + "\n"
            )
            pid_file = root / "child.pid"
            executable = root / "slow-discover"
            executable.write_text(
                "#!/usr/bin/env python3\n"
                "import os, pathlib, signal, subprocess, sys, time\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                "gc = subprocess.Popen([sys.executable, '-c', 'import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(60)'])\n"
                f"pathlib.Path({str(pid_file)!r}).write_text(f'{{os.getpid()}} {{gc.pid}}')\n"
                "time.sleep(60)\n"
            )
            executable.chmod(0o755)
            output = root / "out.jsonl"
            sweep = subprocess.Popen(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--catalog",
                    str(catalog_path),
                    "--binary",
                    str(executable),
                    "--rom-dir",
                    str(rom_dir),
                    "--output",
                    str(output),
                    "--jobs",
                    "1",
                    "--timeout-seconds",
                    "30",
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            leader_pid = grandchild_pid = 0
            try:
                deadline = time.monotonic() + 10.0
                while time.monotonic() < deadline and not pid_file.exists():
                    time.sleep(0.02)
                self.assertTrue(pid_file.exists(), "child did not record PIDs")
                leader_pid, grandchild_pid = (
                    int(part) for part in pid_file.read_text().split()
                )
                sweep.send_signal(signal.SIGHUP)
                _out, err = sweep.communicate(timeout=10)
            finally:
                if sweep.poll() is None:
                    sweep.kill()
                    sweep.communicate()
                for pid in (leader_pid, grandchild_pid):
                    if pid > 1:
                        try:
                            os.kill(pid, signal.SIGKILL)
                        except OSError:
                            pass
            self.assertEqual(sweep.returncode, 128 + int(signal.SIGHUP), err)
            self.assertIn("aborted by SIGHUP", err)
            self.assertFalse(output.exists())
            self.assertFalse(FRONTIER.group_has_members(leader_pid))

    def test_checkpoint_rejects_case_variant_inside_repo_and_detects_binary_swap(
        self,
    ) -> None:
        # Case-variant check on case-insensitive filesystems (APFS) via (st_dev, st_ino).
        repo_path = FRONTIER.REPO_ROOT.resolve()
        swapped = Path(str(repo_path).swapcase())
        if swapped.exists() and swapped.stat().st_ino == repo_path.stat().st_ino:
            with self.assertRaisesRegex(
                FRONTIER.FrontierError, "outside the repository"
            ):
                FRONTIER.validate_checkpoint_path(str(swapped / "ckpt.jsonl"))

        # Mid-sweep binary swap must fail loudly before publishing output.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            rom_dir = root / "roms"
            rom_dir.mkdir()
            alpha_bytes, alpha_digest = self._synthetic_z64(b"SWAP-ROM")
            (rom_dir / "alpha.z64").write_bytes(alpha_bytes)
            catalog_path = root / "catalog.jsonl"
            catalog_path.write_text(
                json.dumps(
                    catalog_record(
                        normalized_rom_sha256=alpha_digest,
                        stable_id="alpha",
                        internal_name="ALPHA",
                    )
                )
                + "\n"
            )
            invocations = root / "invocations.log"
            executable = root / "discover"
            self._write_mock_discover(executable, invocations, proven_ranges=1)
            real_run = FRONTIER.run_discovery

            def run_then_swap(binary: Path, rom_path: Path, timeout_seconds: int | float):
                res = real_run(binary, rom_path, timeout_seconds)
                self._write_mock_discover(executable, invocations, proven_ranges=2)
                return res

            out_path = root / "out-swapped.jsonl"
            argv = [
                str(SCRIPT),
                "--catalog",
                str(catalog_path),
                "--binary",
                str(executable),
                "--rom-dir",
                str(rom_dir),
                "--output",
                str(out_path),
                "--jobs",
                "1",
            ]
            stderr_buf = io.StringIO()
            with (
                mock.patch.object(FRONTIER, "run_discovery", side_effect=run_then_swap),
                mock.patch.object(sys, "argv", argv),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(stderr_buf),
            ):
                rc = FRONTIER.main()
            self.assertEqual(rc, 1)
            self.assertIn("binary changed during sweep", stderr_buf.getvalue())
            self.assertFalse(out_path.exists())


if __name__ == "__main__":
    unittest.main()
