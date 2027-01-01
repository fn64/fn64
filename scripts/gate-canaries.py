#!/usr/bin/env python3
"""Run `gate-rom-recompile` on the pinned AOT canary set and write a receipt.

ROM identities never enter git (clean-room rule). The canary set lives in a
local JSON file that is passed in with ``--canaries`` or ``FN64_GATE_CANARIES``.
Schema ``fn64.gate-canaries.v1``::

    {"schema": "fn64.gate-canaries.v1",
     "rom_index": "<local JSON with entries[].sha256/.path>",
     "selection": "<how the set was chosen>",
     "canaries": [{"role": "small" | "median" | "p90",
                   "sha256": "<normalized ROM sha256>",
                   "expected_runner_sha256": "<runner_sha256 when pinned>"}]}

The three roles are cold Stage A passes (no boot-capture receipt), ordered by
emitted pack words: the smallest, the median and the 90th percentile.

The script exits 2 when the file is missing, malformed, lacks a role or names
one ROM for two roles, or when a ROM or the binary cannot be resolved. Exit
status is 1 when any canary fails its gate: a nonzero exit, a missing or
unreadable report, or unsupported destinations other than exactly zero. A runner digest that differs
from ``expected_runner_sha256`` is reported in the receipt as drift but does
not fail the run, because codegen commits change runner bytes legitimately.

The receipt records the sha256 of the canary file, so a silently edited
canary set shows up as a receipt diff.

Each gate compiles generated Rust. On shared hosts, wrap the whole run in the
build-slot pool, e.g. ``scripts/pipeline-slot.sh -- python3
scripts/gate-canaries.py ...``.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SCHEMA = "fn64.gate-canaries.v1"
RECEIPT_SCHEMA = "fn64.gate-canaries-receipt.v1"
ROLES = ("small", "median", "p90")


class CanaryError(Exception):
    pass


def is_sha256(value: object) -> bool:
    return isinstance(value, str) and len(value) == 64 and all(c in "0123456789abcdef" for c in value)


def read_json(path: Path, what: str) -> object:
    try:
        return json.loads(path.read_bytes().decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise CanaryError(f"{what} {path} is not UTF-8 JSON: {error}") from error


def load_canaries(path: Path) -> tuple[dict, str]:
    if not path.is_file():
        raise CanaryError(f"canary set {path} does not exist")
    raw = path.read_bytes()
    doc = read_json(path, "canary set")
    if not isinstance(doc, dict) or doc.get("schema") != SCHEMA:
        found = doc.get("schema") if isinstance(doc, dict) else type(doc).__name__
        raise CanaryError(f"canary set {path} has schema {found!r}, expected {SCHEMA!r}")
    canaries = doc.get("canaries")
    if not isinstance(canaries, list) or not all(isinstance(entry, dict) for entry in canaries):
        raise CanaryError(f"canary set {path} needs a list of canary objects")
    roles = [entry.get("role") for entry in canaries]
    if not all(isinstance(role, str) for role in roles) or sorted(roles) != sorted(ROLES):
        raise CanaryError(f"canary set {path} must hold exactly the roles {ROLES}, found {roles}")
    for entry in canaries:
        if not is_sha256(entry.get("sha256")):
            raise CanaryError(f"canary {entry['role']} has a malformed sha256")
        expected = entry.get("expected_runner_sha256")
        if expected is not None and not is_sha256(expected):
            raise CanaryError(f"canary {entry['role']} has a malformed expected_runner_sha256")
    if len({entry["sha256"] for entry in canaries}) != len(canaries):
        raise CanaryError(f"canary set {path} names the same ROM for more than one role")
    return doc, hashlib.sha256(raw).hexdigest()


def resolve_roms(doc: dict, index_override: Path | None) -> dict[str, Path]:
    index_value = doc.get("rom_index")
    if index_value is not None and not (isinstance(index_value, str) and index_value):
        raise CanaryError("rom_index in the canary set must be a non-empty path string")
    index_path = index_override or (Path(index_value) if index_value else None)
    if index_path is None:
        raise CanaryError("no ROM index: pass --rom-index or set rom_index in the canary set")
    if not index_path.is_file():
        raise CanaryError(f"ROM index {index_path} does not exist")
    index = read_json(index_path, "ROM index")
    entries = index.get("entries") if isinstance(index, dict) else None
    if not isinstance(entries, list):
        raise CanaryError(f"ROM index {index_path} has no entries list")
    by_sha = {}
    for entry in entries:
        if isinstance(entry, dict) and isinstance(entry.get("sha256"), str) and isinstance(entry.get("path"), str):
            by_sha[entry["sha256"]] = Path(entry["path"])
    resolved = {}
    for canary in doc["canaries"]:
        rom = by_sha.get(canary["sha256"])
        if rom is None or not rom.is_file():
            raise CanaryError(f"canary {canary['role']} is not present in the ROM index or on disk")
        resolved[canary["role"]] = rom
    return resolved


def read_report(report_path: Path) -> tuple[dict, str | None]:
    if not report_path.is_file():
        return {}, "gate wrote no report"
    try:
        report = json.loads(report_path.read_bytes().decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        return {}, f"unreadable report: {error}"
    if not isinstance(report, dict):
        return {}, "report is not a JSON object"
    return report, None


def run_gate(binary: Path, rom: Path, cargo_artifacts: Path, jobs: str | None) -> dict:
    with tempfile.TemporaryDirectory(prefix="fn64-canary-") as scratch:
        report_path = Path(scratch) / "report.json"
        env = dict(os.environ)
        env.pop("FN64_BOOT_CAPTURE_RECEIPT", None)
        env.update(
            FN64_DISCOVER_ROM=str(rom),
            FN64_CARGO_ARTIFACTS=str(cargo_artifacts),
            FN64_RECOMPILE_REPORT=str(report_path),
        )
        if jobs is not None:
            env["FN64_RECOMPILE_JOBS"] = jobs
        started = time.monotonic()
        process = subprocess.run(
            [str(binary), "gate-rom-recompile"],
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        report, report_error = read_report(report_path)
        stderr_tail = (process.stderr.strip().splitlines() or [""])[-1][:300]
        unsupported = report.get("unsupported_destinations")
        return {
            "exit_code": process.returncode,
            "seconds": round(time.monotonic() - started, 1),
            # bool is an int subclass; a JSON `false` must not read as zero.
            "unsupported_destinations": unsupported if type(unsupported) is int else None,
            "runner_sha256": report.get("runner_sha256"),
            "report_error": report_error,
            "stderr_tail": stderr_tail,
        }


def git_head() -> str | None:
    process = subprocess.run(
        ["git", "rev-parse", "HEAD"], capture_output=True, text=True, encoding="utf-8", errors="replace"
    )
    return process.stdout.strip() if process.returncode == 0 else None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--canaries", default=os.environ.get("FN64_GATE_CANARIES"))
    parser.add_argument("--rom-index", type=Path)
    parser.add_argument("--binary", type=Path, required=True, help="the fn64-discover binary to gate with")
    parser.add_argument("--cargo-artifacts", type=Path, required=True,
                        help="cargo --message-format=json output from building --binary")
    parser.add_argument("--jobs", help="FN64_RECOMPILE_JOBS for each gate")
    parser.add_argument("--out", type=Path, required=True, help="receipt JSON path")
    args = parser.parse_args()
    if not args.canaries:
        raise CanaryError("no canary set: pass --canaries or set FN64_GATE_CANARIES")
    if not args.binary.is_file():
        raise CanaryError(f"gate binary {args.binary} does not exist")

    doc, canaries_sha256 = load_canaries(Path(args.canaries))
    roms = resolve_roms(doc, args.rom_index)
    results = []
    for canary in sorted(doc["canaries"], key=lambda entry: ROLES.index(entry["role"])):
        outcome = run_gate(args.binary, roms[canary["role"]], args.cargo_artifacts, args.jobs)
        expected = canary.get("expected_runner_sha256")
        outcome.update(
            role=canary["role"],
            sha256=canary["sha256"],
            passed=outcome["exit_code"] == 0
            and outcome["report_error"] is None
            and outcome["unsupported_destinations"] == 0,
            runner_drift=expected is not None and outcome["runner_sha256"] != expected,
        )
        results.append(outcome)
        print(
            f"canary {canary['role']}: {'PASS' if outcome['passed'] else 'FAIL'} "
            f"unsupported={outcome['unsupported_destinations']} "
            f"runner_drift={outcome['runner_drift']} ({outcome['seconds']}s)",
            flush=True,
        )

    receipt = {
        "schema": RECEIPT_SCHEMA,
        "canaries_file_sha256": canaries_sha256,
        "git_head": git_head(),
        "passed": all(result["passed"] for result in results),
        "results": results,
    }
    # Corpus-audit evidence is owner-only (0600), including on overwrite.
    fd = os.open(args.out, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as out:
        os.chmod(args.out, 0o600)
        out.write(json.dumps(receipt, indent=1) + "\n")
    return 0 if receipt["passed"] else 1


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        sys.exit(subprocess.call([sys.executable, Path(__file__).with_name("test-gate-canaries.py")]))
    try:
        sys.exit(main())
    except CanaryError as error:
        print(f"gate-canaries: {error}", file=sys.stderr)
        sys.exit(2)
