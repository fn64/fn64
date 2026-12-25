#!/usr/bin/env python3
"""Run a K10 pair sequentially and retain the first differing pump."""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import subprocess
import sys
from itertools import zip_longest
from pathlib import Path
from typing import Iterator

ROOT = Path(__file__).resolve().parents[1]
TRACE_KEYS = ("pump", "field", "vi", "sim", "pi", "si", "ai", "sp", "gfx", "aud", "presents", "present_hash", "rdram")
# --cpu-trace. See tools/k10-probe/src/cpu_trace.rs.
CPU_KEYS = tuple(f"cpu_{name}" for name in ("flow", "gpr", "fpu", "exc", "sys", "random", "irq", "icache"))
CODE_ORIGINS = ("proven_resident", "proven_overlay", "resident_gap", "boot_capture", "play_observed")
MODES = ("dynamic", "aot")
WIRE = ROOT / "crates/fn64-runtime/src/multiplayer/wire.rs"


def simulation_protocol(source: Path = WIRE) -> int:
    """This checkout's SIMULATION_PROTOCOL_VERSION, which its probe puts in every record."""
    try:
        found = re.findall(r"^pub const SIMULATION_PROTOCOL_VERSION: u16 = ([0-9]+);$", source.read_text(), re.M)
    except (OSError, UnicodeDecodeError) as exc:
        raise SystemExit(f"cannot read the simulation protocol from {source}: {exc}") from None
    if len(found) != 1:
        raise SystemExit(f"{source} has {len(found)} readable SIMULATION_PROTOCOL_VERSION lines, not one")
    return int(found[0])


PROTOCOL = simulation_protocol()


def play_clock(source: str) -> str:
    """The name of the clock play uses, from fn64-runtime's timing.rs."""
    selected = re.search(r"pub const PLAY: Self = Self::(\w+);", source)
    name = selected and re.search(rf'Self::{selected[1]} => "([^"]+)"', source)
    if not name:
        raise ValueError("timing.rs no longer names the play clock where this script reads it")
    return name[1]


PLAY_CLOCK = play_clock((ROOT / "crates/fn64-runtime/src/timing.rs").read_text())


def cpu_keys(args: argparse.Namespace) -> tuple[str, ...]:
    return CPU_KEYS if getattr(args, "cpu_trace", False) else ()


HEADER = ("timing_stamp", "input_provenance", "file_sha256", "rom_sha256")


def trace_rows(path: Path, keys: tuple[str, ...] = TRACE_KEYS, record: dict | None = None) -> Iterator[dict[str, str]]:
    # K10 writes each row immediately. Retain the prefix if the process dies mid-row.
    with path.open("rb") as stream:
        # Keep old and partial traces readable for diagnosis only.
        if stream.peek(1).startswith(b"{"):
            header = json.loads(stream.readline())
            if record is not None and header != {k: record.get(k) for k in HEADER}:
                record["trace_error"] = "trace header does not match run record"
        elif record is not None:
            record["trace_error"] = "unstamped trace"
        for index, line in enumerate(stream, 1):
            parts = line.decode("ascii").split()
            row = dict(part.split("=", 1) for part in parts)
            if (not line.endswith(b"\n") or len(parts) != len(keys)
                    or set(row) != set(keys) or row["pump"] != str(index)):
                raise ValueError(f"invalid trace row {index}")
            for key, value in row.items():
                pattern = r"[0-9a-f]{16}" if key in ("present_hash", "rdram", *CPU_KEYS) else r"[0-9]{1,20}"
                if not re.fullmatch(pattern, value):
                    raise ValueError(f"invalid {key} at pump {index}")
            yield row


def first_difference(dynamic: list[dict], aot: list[dict], keys: tuple[str, ...]) -> dict | None:
    for index, (left, right) in enumerate(zip_longest(dynamic, aot), 1):
        if left is None or right is None:
            return {"pump": index, "missing": "dynamic" if left is None else "aot"}
        differences = {key: [left[key], right[key]] for key in keys if left[key] != right[key]}
        if differences:
            return {"pump": index, "dynamic_vs_aot": differences}
    return None


def run_probe(args: argparse.Namespace, mode: str, *, traced: bool) -> tuple[dict, list[dict]]:
    folder = args.out / (mode if traced else f"{mode}-timed")
    folder.mkdir()
    trace, record, log = (folder / name for name in ("fields.trace", "record.json", "probe.log"))
    command = [
        str(getattr(args, mode).resolve()), "--rom", str(args.rom),
        "--fields", str(args.fields), "--timeout-secs", str(args.timeout_secs),
        "--press-a-at", "60", "--record", str(record),
    ]
    if traced:
        command.extend(["--field-trace", str(trace)])
        if cpu_keys(args):
            command.append("--cpu-trace")
    env = dict(os.environ, FN64_MPROTECT_BARRIER="1", FN64_ABSENT_N64DD="1")
    for variable in ("FN64_DISPATCH_CENSUS", "FN64_EXECUTOR_YIELD_CENSUS"):
        if traced:
            env[variable] = "1"
        else:
            env.pop(variable, None)
    # Start the watchdog only after admission. Queue time is not probe time.
    timeout = args.timeout_secs + 120
    if args.run_slot is not None:
        command = [
            "node", str(args.run_slot), "exec", "--pool", "run", "--holder", f"fn64-fields-{mode}",
            "--wait-sec", "7200", "--", sys.executable, str(Path(__file__).resolve()),
            "--admitted-probe", str(timeout), *command,
        ]
        timeout = None
    with log.open("xb") as stream:
        try:
            rc = subprocess.run(command, env=env, stdout=stream, stderr=subprocess.STDOUT,
                                timeout=timeout).returncode
        except subprocess.TimeoutExpired:
            rc = 124
        except OSError as exc:
            stream.write(f"cannot launch probe (errno {exc.errno})\n".encode())
            rc = 127
    lines = log.read_text(errors="replace").splitlines()
    try:
        data = json.loads(record.read_bytes())
        if not isinstance(data, dict):
            raise ValueError
    except (OSError, ValueError):
        data = {"record_error": "missing or malformed K10 record"}
    rows = []
    if traced:
        try:
            rows.extend(trace_rows(trace, TRACE_KEYS + cpu_keys(args), data))
        except (OSError, ValueError):
            data["trace_error"] = f"missing or malformed trace at pump {len(rows) + 1}"
    # Ledger aliases. A uniform final frame can follow a non-uniform delivery.
    first_nonuniform = data.get("first_nonuniform_field")
    data.update(
        non_uniform=first_nonuniform >= 0 if type(first_nonuniform) is int else None,
        fields_per_s=data.get("fields_per_second"),
        rc=rc,
        run_kind=f"{mode}-{args.fields}f",
        traced=traced,
        diag=next((line.partition("diag: ")[2] for line in lines if "[fn64-k10-probe] diag: " in line), None),
        census=[line for line in lines if "census" in line],
    )
    (folder / "run.json").write_text(json.dumps(data) + "\n")
    return data, rows


def current(record: dict) -> bool:
    stamp = record.get("timing_stamp")
    return (
        isinstance(stamp, dict)
        and set(stamp) == {"protocol", "timing_revision", "policy_digest", "raw_file_key"}
        and type(stamp["protocol"]) is int and stamp["protocol"] == PROTOCOL
        and stamp["timing_revision"] == PLAY_CLOCK
        and isinstance(record.get("file_sha256"), str)
        and stamp["raw_file_key"] == record["file_sha256"][:12]
        and all(isinstance(v, str) and re.fullmatch(r"[0-9a-f]{64}", v)
                for v in (stamp["policy_digest"], record.get("paired_policy")))
        and record.get("input_provenance") == "built-in"
    )


def valid_native_by_origin(record: dict) -> bool:
    by_origin = record.get("native_by_origin")
    charged = record.get("generated_instructions")
    if not isinstance(by_origin, dict) or type(charged) is not int:
        return False
    if set(by_origin) != set(CODE_ORIGINS):
        return False
    total = 0
    for origin in CODE_ORIGINS:
        entry = by_origin.get(origin)
        if not isinstance(entry, dict):
            return False
        if "instructions" not in entry or "staged_words" not in entry:
            return False
        instructions = entry["instructions"]
        staged_words = entry["staged_words"]
        if (type(instructions) is not int or instructions < 0
                or type(staged_words) is not int or staged_words < 0):
            return False
        total += instructions
    return total == charged


def inconclusive_origins(record: dict, build_record: dict | None = None) -> list[str]:
    """Origins with staged words compiled into the build but zero retired instructions."""
    if not valid_native_by_origin(record):
        return []
    by_origin = record["native_by_origin"]
    build_staged: dict[str, int] = {}
    if isinstance(build_record, dict):
        overlays = build_record.get("overlays")
        if isinstance(overlays, dict):
            if type(overlays.get("staged_words")) is int:
                build_staged["proven_overlay"] = overlays["staged_words"]
            if type(overlays.get("staged_gap_words")) is int:
                build_staged["resident_gap"] = overlays["staged_gap_words"]
        capture_report = build_record.get("capture_report")
        if isinstance(capture_report, dict) and type(capture_report.get("staged_words")) is int:
            build_staged["boot_capture"] = capture_report["staged_words"]
    unused = []
    for origin in CODE_ORIGINS:
        entry = by_origin[origin]
        staged = max(entry["staged_words"], build_staged.get(origin, 0))
        if staged > 0 and entry["instructions"] == 0:
            unused.append(origin)
    return unused


def unused_native_images(record: dict) -> dict | None:
    images = record.get("native_images")
    if not isinstance(images, list):
        return None
    unused = [img for img in images if isinstance(img, dict) and img.get("instructions") == 0]
    return {
        "count": len(unused),
        "total": len(images),
        "words": sum(img.get("words", 0) for img in unused if type(img.get("words")) is int),
    }


def complete(record: dict, rows: list[dict] | None, mode: str, fields: int) -> bool:
    requested = record.get("requested")
    charged = record.get("generated_instructions")
    fps = record.get("fields_per_second")
    profile = record.get("profile")
    elapsed = record.get("pump_elapsed_secs")
    hashes = record.get("frame_hashes")
    revision = record.get("fn64_sha")
    # Trace rows count all interrupts since boot. The timer starts at the first pump.
    total_vi = record.get("vi_irqs")
    return (
        current(record) and record.get("rc") == 0 and record.get("schema") == "fn64.k10-probe.run.v1"
        and record.get("path") == mode and record.get("timed_out") is False
        and record.get("outcome") == "completed" and record.get("unsupported_presents") == 0
        and all(isinstance(record.get(k), str) and re.fullmatch(r"[0-9a-f]{64}", record[k])
                for k in ("rom_sha256", "file_sha256"))
        and isinstance(requested, dict) and requested.get("fields") == fields
        and record.get("pumps") == record.get("vi_fields") == fields
        and type(total_vi) is int and total_vi >= fields
        and record.get("observed_vi") == fields
        and isinstance(revision, str) and bool(re.fullmatch(r"[0-9a-f]{40}", revision))
        and type(elapsed) in (int, float) and math.isfinite(elapsed) and elapsed > 0
        and type(fps) in (int, float) and math.isfinite(fps) and fps > 0
        and math.isclose(fps * elapsed, fields)
        and type(charged) is int and (charged > 0 if mode == "aot" else charged == 0)
        and (valid_native_by_origin(record) if mode == "aot" else True)
        and (isinstance(profile, str) and bool(profile) if mode == "aot" else profile is None)
        and "trace_error" not in record
        and (rows is None or (
            isinstance(hashes, list) and len(hashes) == len(rows) == fields
            and all(row["field"] == str(index) and row["vi"] == str(total_vi - fields + index)
                    and (frame is None or frame == row["present_hash"])
                    for index, (row, frame) in enumerate(zip(rows, hashes), 1))
        ))
    )


def same_inputs(left: dict, right: dict) -> bool:
    if not current(left) or not current(right):
        return False
    # Only this live pair deliberately changes lane. A repeated arm must
    # also match the native artifact included in its full policy digest.
    if left.get("path") == right.get("path") and left["timing_stamp"] != right["timing_stamp"]:
        return False
    return all(left.get(key) is not None and left[key] == right.get(key)
               for key in ("rom_sha256", "file_sha256", "fn64_sha", "dirty", "requested", "paired_policy"))


def cpu_comparable(record: dict) -> bool:
    # Two edits of one commit share its dirty stamp. HostKernel threads can stop
    # where their registers are not published.
    return record.get("dirty") == "false" and record.get("kernel_authority") == "guest"


def compare(args: argparse.Namespace) -> tuple[int, dict]:
    dynamic, left = run_probe(args, "dynamic", traced=True)
    aot, right = run_probe(args, "aot", traced=True)
    completed = {mode: complete(record, rows, mode, args.fields)
                 for mode, record, rows in (("dynamic", dynamic, left), ("aot", aot, right))}
    comparable = same_inputs(dynamic, aot)
    if cpu_keys(args):
        comparable = comparable and cpu_comparable(dynamic) and cpu_comparable(aot)
    # K10 preserves the last published hash across pumps. Its run record distinguishes
    # a repeated delivery from a pump with no new frame. Crashes may leave only text.
    delivery = ()
    if all(completed.values()):
        delivery = ("delivered_hash",)
        for rows, record in ((left, dynamic), (right, aot)):
            for row, frame in zip(rows, record["frame_hashes"], strict=True):
                row["delivered_hash"] = frame
    build_record = None
    build_record_path = getattr(args, "build_record", None)
    if build_record_path is not None:
        build_record = json.loads(Path(build_record_path).read_bytes())
    inconclusive = inconclusive_origins(aot, build_record) if completed["aot"] else []
    summary = {
        "timing_stamps": {mode: run.get("timing_stamp") for mode, run in (("dynamic", dynamic), ("aot", aot))},
        "complete": completed, "same_inputs": comparable,
        "fn64_sha": aot.get("fn64_sha"), "profile": aot.get("profile"),
        "native_by_origin": aot.get("native_by_origin"),
        "inconclusive_origins": inconclusive,
        "unused_native_images": unused_native_images(aot),
        "first_vi_or_frame_difference": first_difference(
            left, right, ("field", "vi", "presents", "present_hash") + delivery
        ),
        "first_trace_difference": first_difference(left, right, TRACE_KEYS + delivery),
        "traced_fields_per_second": {
            mode: record.get("fields_per_second") if completed[mode] else None
            for mode, record in (("dynamic", dynamic), ("aot", aot))
        },
    }
    if cpu_keys(args):
        # One known difference must not hide the others, so report every column.
        summary["first_cpu_differences"] = {
            key: difference["pump"] for key in CPU_KEYS
            if "dynamic_vs_aot" in (difference := first_difference(left, right, (key,)) or {})
        }
    if not comparable or not all(completed.values()):
        summary["verdict"] = "fail"
        return 2, summary
    if args.measure:
        rates = {}
        for mode in reversed(MODES):
            record, _ = run_probe(args, mode, traced=False)
            valid = (complete(record, None, mode, args.fields) and same_inputs(aot if mode == "aot" else dynamic, record)
                     and (mode != "aot" or record.get("profile") == aot["profile"]))
            rates[mode] = record["fields_per_second"] if valid else None
        summary["untraced_fields_per_second"] = rates
        if None in rates.values():
            summary["verdict"] = "fail"
            return 2, summary
    if summary["first_trace_difference"] is not None or bool(summary.get("first_cpu_differences")):
        summary["verdict"] = "mismatch"
        return 1, summary
    if inconclusive:
        summary["verdict"] = "inconclusive"
        return 3, summary
    summary["verdict"] = "pass"
    return 0, summary


def main() -> int:
    if sys.argv[1:2] == ["--admitted-probe"]:
        try:
            return subprocess.run(sys.argv[3:], timeout=int(sys.argv[2])).returncode
        except subprocess.TimeoutExpired:
            return 124
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run-slot", type=Path, help="Studio build-slot.mjs for per-probe run admission")
    for name in ("dynamic", "aot", "rom", "out"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--fields", type=int, default=600)
    parser.add_argument("--timeout-secs", type=int, default=300)
    parser.add_argument("--measure", action="store_true", help="repeat complete pairs without trace hashing")
    parser.add_argument("--cpu-trace", action="store_true", help="also compare the CPU state of every field")
    parser.add_argument("--build-record", type=Path, help="optional build-aot-probe JSON record for staged origin checks")
    args = parser.parse_args()
    if min(args.fields, args.timeout_secs) < 1 or args.out.resolve().is_relative_to(ROOT):
        parser.error("use positive limits and a new private output directory outside the workspace")
    os.umask(0o077)
    args.out.mkdir(parents=True)
    rc, summary = compare(args)
    (args.out / "comparison.json").write_text(json.dumps(summary, indent=2))
    print(json.dumps(summary))
    return rc


if __name__ == "__main__":
    raise SystemExit(main())
