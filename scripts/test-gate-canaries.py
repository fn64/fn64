#!/usr/bin/env python3
"""ROM-free regression tests for gate-canaries.py."""

from __future__ import annotations

import importlib.util
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock


SCRIPT = Path(__file__).resolve().with_name("gate-canaries.py")
SPEC = importlib.util.spec_from_file_location("gate_canaries", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
CANARIES = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = CANARIES
SPEC.loader.exec_module(CANARIES)

ROLES = ("small", "median", "p90")


def fake_digest(role: str) -> str:
    return (role.encode().hex() * 64)[:64]


class FakeGate:
    """Stands in for `fn64-discover gate-rom-recompile` and `git rev-parse`."""

    def __init__(
        self,
        unsupported: dict[str, object],
        exit_codes: dict[str, int] | None = None,
        raw_reports: dict[str, str | None] | None = None,
    ):
        self.unsupported = unsupported
        self.exit_codes = exit_codes or {}
        self.raw_reports = raw_reports or {}
        self.envs: list[dict[str, str]] = []

    def __call__(self, argv, **kwargs):
        if argv[:2] == ["git", "rev-parse"]:
            return subprocess.CompletedProcess(argv, 0, stdout="0" * 40 + "\n", stderr="")
        env = kwargs["env"]
        self.envs.append(env)
        role = Path(env["FN64_DISCOVER_ROM"]).stem
        report = {"unsupported_destinations": self.unsupported.get(role, 0), "runner_sha256": "a" * 64}
        raw = self.raw_reports.get(role, json.dumps(report))
        if raw is not None:
            Path(env["FN64_RECOMPILE_REPORT"]).write_text(raw)
        return subprocess.CompletedProcess(argv, self.exit_codes.get(role, 0), stdout="", stderr="tail\n")


class GateCanariesTest(unittest.TestCase):
    def setUp(self) -> None:
        self.scratch = tempfile.TemporaryDirectory(prefix="fn64-test-canaries-")
        self.root = Path(self.scratch.name)
        entries = []
        for role in ROLES:
            rom = self.root / f"{role}.z64"
            rom.write_bytes(b"\0" * 16)
            entries.append({"sha256": fake_digest(role), "path": str(rom)})
        self.index = self.root / "index.json"
        self.index.write_text(json.dumps({"entries": entries}))
        self.canaries = self.root / "canaries.json"
        self.write_set(
            [
                {"role": role, "sha256": fake_digest(role), "expected_runner_sha256": "a" * 64}
                for role in ROLES
            ]
        )
        self.out = self.root / "receipt.json"
        self.binary = self.root / "fn64-discover"
        self.binary.write_bytes(b"")

    def tearDown(self) -> None:
        self.scratch.cleanup()

    def write_set(self, canaries: list[dict], schema: str = "fn64.gate-canaries.v1") -> None:
        doc = {"schema": schema, "rom_index": str(self.index), "canaries": canaries}
        self.canaries.write_text(json.dumps(doc))

    def run_main(self, gate: FakeGate, *extra: str) -> int:
        argv = [
            "gate-canaries.py",
            "--canaries", str(self.canaries),
            "--binary", str(self.binary),
            "--cargo-artifacts", str(self.root / "artifacts.jsonl"),
            "--out", str(self.out),
            *extra,
        ]
        env = {key: value for key, value in os.environ.items() if key != "FN64_GATE_CANARIES"}
        env["FN64_BOOT_CAPTURE_RECEIPT"] = "/must/not/reach/the/gate"
        with mock.patch.object(sys, "argv", argv), mock.patch.dict(os.environ, env, clear=True), \
                mock.patch.object(CANARIES.subprocess, "run", gate), \
                mock.patch("builtins.print"):
            return CANARIES.main()

    def test_all_canaries_pass_and_receipt_records_the_set_digest(self) -> None:
        gate = FakeGate({role: 0 for role in ROLES})
        self.assertEqual(self.run_main(gate, "--jobs", "6"), 0)
        receipt = json.loads(self.out.read_text())
        self.assertTrue(receipt["passed"])
        self.assertEqual([result["role"] for result in receipt["results"]], list(ROLES))
        self.assertEqual(receipt["canaries_file_sha256"], CANARIES.load_canaries(self.canaries)[1])
        self.assertFalse(any(result["runner_drift"] for result in receipt["results"]))
        for env in gate.envs:
            self.assertNotIn("FN64_BOOT_CAPTURE_RECEIPT", env)
            self.assertEqual(env["FN64_RECOMPILE_JOBS"], "6")

    @unittest.skipIf(os.name == "nt", "POSIX permission bits only")
    def test_receipt_is_owner_only_even_when_overwriting(self) -> None:
        self.out.write_text("{}")
        self.out.chmod(0o644)
        self.run_main(FakeGate({role: 0 for role in ROLES}))
        self.assertEqual(stat.S_IMODE(self.out.stat().st_mode), 0o600)

    def test_unsupported_destinations_or_exit_code_fail_the_run(self) -> None:
        self.assertEqual(self.run_main(FakeGate({"small": 0, "median": 2, "p90": 0})), 1)
        self.assertFalse(json.loads(self.out.read_text())["passed"])
        self.assertEqual(self.run_main(FakeGate({role: 0 for role in ROLES}, {"p90": 101})), 1)

    def test_runner_drift_is_reported_without_failing(self) -> None:
        self.write_set(
            [
                {"role": role, "sha256": fake_digest(role), "expected_runner_sha256": "b" * 64}
                for role in ROLES
            ]
        )
        self.assertEqual(self.run_main(FakeGate({role: 0 for role in ROLES})), 0)
        self.assertTrue(all(result["runner_drift"] for result in json.loads(self.out.read_text())["results"]))

    def test_malformed_sets_fail_loudly(self) -> None:
        with self.assertRaisesRegex(CANARIES.CanaryError, "does not exist"):
            CANARIES.load_canaries(self.root / "missing.json")
        self.write_set([{"role": "small", "sha256": fake_digest("small")}])
        with self.assertRaisesRegex(CANARIES.CanaryError, "exactly the roles"):
            CANARIES.load_canaries(self.canaries)
        self.write_set([{"role": role, "sha256": "ABC"} for role in ROLES])
        with self.assertRaisesRegex(CANARIES.CanaryError, "malformed sha256"):
            CANARIES.load_canaries(self.canaries)
        self.write_set([], schema="fn64.gate-canaries.v0")
        with self.assertRaisesRegex(CANARIES.CanaryError, "schema"):
            CANARIES.load_canaries(self.canaries)

    def test_a_gate_without_a_clean_zero_report_fails_and_still_writes_a_receipt(self) -> None:
        cases = [
            FakeGate({}, raw_reports={"median": None}),
            FakeGate({}, raw_reports={"median": '{"unsupported_destinations": 0'}),
            FakeGate({}, raw_reports={"median": "[]"}),
            FakeGate({"median": None}),
            FakeGate({"median": False}),
        ]
        for gate in cases:
            self.out.unlink(missing_ok=True)
            self.assertEqual(self.run_main(gate), 1)
            results = {result["role"]: result for result in json.loads(self.out.read_text())["results"]}
            self.assertFalse(results["median"]["passed"])
            self.assertTrue(results["small"]["passed"] and results["p90"]["passed"])

    def test_malformed_shapes_are_canary_errors(self) -> None:
        bad_sets = [
            ([{"role": "small", "sha256": fake_digest("small")}] * 2
             + [{"role": "p90", "sha256": fake_digest("p90")}], "exactly the roles"),
            ([{"sha256": fake_digest(role)} for role in ROLES], "exactly the roles"),
            ([{"role": role, "sha256": ["0"] * 64} for role in ROLES], "malformed sha256"),
            ([{"role": role, "sha256": fake_digest("small")} for role in ROLES], "same ROM"),
            ([{"role": role, "sha256": fake_digest(role), "expected_runner_sha256": 7} for role in ROLES],
             "malformed expected_runner_sha256"),
            ([role for role in ROLES], "canary objects"),
            ([{"role": [role], "sha256": fake_digest(role)} for role in ROLES], "exactly the roles"),
            ([{"role": {}, "sha256": fake_digest(role)} for role in ROLES], "exactly the roles"),
        ]
        for canaries, message in bad_sets:
            self.write_set(canaries)
            with self.assertRaisesRegex(CANARIES.CanaryError, message):
                CANARIES.load_canaries(self.canaries)
        for raw, message in (("[]", "schema"), ("{", "not UTF-8 JSON"), (b"\xff", "not UTF-8 JSON")):
            self.canaries.write_bytes(raw if isinstance(raw, bytes) else raw.encode())
            with self.assertRaisesRegex(CANARIES.CanaryError, message):
                CANARIES.load_canaries(self.canaries)

    def test_malformed_rom_index_is_a_canary_error(self) -> None:
        doc, _ = CANARIES.load_canaries(self.canaries)
        for value in (123, ["/path"], ""):
            with self.assertRaisesRegex(CANARIES.CanaryError, "rom_index"):
                CANARIES.resolve_roms({**doc, "rom_index": value}, None)
        for raw in ("{", "[]", '{"entries": 3}', '{"entries": [{"sha256": 1, "path": 2}]}'):
            self.index.write_text(raw)
            with self.assertRaises(CANARIES.CanaryError):
                CANARIES.resolve_roms(doc, None)

    def test_cli_exits_2_on_a_canary_error(self) -> None:
        env = {key: value for key, value in os.environ.items() if key != "FN64_GATE_CANARIES"}
        for canaries in ("", str(self.root / "missing.json")):
            process = subprocess.run(
                [sys.executable, str(SCRIPT), "--canaries", canaries, "--binary", str(self.binary),
                 "--cargo-artifacts", "a", "--out", str(self.out)],
                env=env, capture_output=True, text=True,
            )
            self.assertEqual(process.returncode, 2, process.stderr)
            self.assertIn("gate-canaries:", process.stderr)
        self.assertFalse(self.out.exists())

    def test_missing_binary_fails_before_any_gate_runs(self) -> None:
        self.binary.unlink()
        gate = FakeGate({})
        with self.assertRaisesRegex(CANARIES.CanaryError, "gate binary"):
            self.run_main(gate)
        self.assertEqual(gate.envs, [])

    def test_unresolvable_rom_fails_before_any_gate_runs(self) -> None:
        (self.root / "median.z64").unlink()
        gate = FakeGate({role: 0 for role in ROLES})
        with self.assertRaisesRegex(CANARIES.CanaryError, "canary median"):
            self.run_main(gate)
        self.assertEqual(gate.envs, [])
        self.assertFalse(self.out.exists())

    def test_missing_set_is_an_error_not_a_skip(self) -> None:
        argv = ["gate-canaries.py", "--binary", "b", "--cargo-artifacts", "a", "--out", str(self.out)]
        env = {key: value for key, value in os.environ.items() if key != "FN64_GATE_CANARIES"}
        with mock.patch.object(sys, "argv", argv), mock.patch.dict(os.environ, env, clear=True):
            with self.assertRaisesRegex(CANARIES.CanaryError, "no canary set"):
                CANARIES.main()


if __name__ == "__main__":
    unittest.main()
