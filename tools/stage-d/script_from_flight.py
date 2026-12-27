#!/usr/bin/env python3
"""Convert a private desktop play trace and compare an independent Stage D replay."""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import field_scripts as fs  # noqa: E402
from script_from_run import Refused, need, whole, start_of, write_scripts, stage_d  # noqa: E402

ENGINES = ("dynamic", "aot")
REASONS = {"settings": "settings opened", "save": "a state was saved",
           "load": "a state was loaded", "rewind": "the timeline changed", "pak": "the pak changed",
           "second_controller": "a second controller joined", "restart": "the game restarted",
           "video": "the picture settings changed", "error": "the game stopped unexpectedly"}


@dataclass
class Play:
    header: dict
    fields: int = 0
    limited: bool = False
    pads: list = field(default_factory=list)
    frame: list = field(default_factory=list)
    polls: list = field(default_factory=list)
    checks: list = field(default_factory=list)

    def script(self):
        return json.dumps(self.pads, separators=(",", ":")).encode()


def pad(value):
    return (isinstance(value, list) and len(value) == 3 and whole(value[0], 0, 65535)
            and all(whole(v, -128, 127) for v in value[1:]))


def prefix_length(stream):
    """Count contiguous complete writes for the cut-short message only."""
    fields = vi = 0
    for line in stream:
        if not line.endswith(b"\n"):
            break
        try:
            row = json.loads(line, object_pairs_hook=fs.unique)
            if not fields and row.get("schema") == "fn64.play.v1":
                continue
            if row.get("field") != fields or row.get("vi_begin") != vi or not whole(row.get("vi_end"), vi, 2**64-1):
                break
            fields += max(1, row["vi_end"] - vi)
            vi = row["vi_end"]
        except (ValueError, AttributeError, RecursionError):
            break
    return min(fields, fs.MAX_FIELDS)


def read(stream):
    def records():
        for line in stream:
            need(line.endswith(b"\n"), "the last write was interrupted")
            obj = json.loads(line, object_pairs_hook=fs.unique)
            need(isinstance(obj, dict), "invalid recording")
            yield obj

    rows = records()
    header = next(rows, {})
    need(header.get("schema") == "fn64.play.v1" and header.get("field_clock") == fs.FIELD_CLOCK
         and header.get("engine") in ENGINES and header.get("vi_edge_blanking") is False,
         "incompatible recording or picture settings")
    need(re.fullmatch("[a-f0-9]{40}", header.get("engine_revision", "")) and
         fs.HEX64.fullmatch(header.get("rom_sha256", "")) and fs.is_stamp(header.get("timing_stamp")),
         "missing build, game or timing information")
    start = start_of(header, {})
    need(start["save"] == "blank" and start["accessory"] in ("blank", "rumble"), "unexpected starting save or pak")
    data = Play(header)
    vi = 0
    played = False
    last_start = 0
    for row in rows:
        if "end" in row:
            if row["end"] == "limit":
                need(last_start < fs.MAX_FIELDS <= data.fields, "wrong field limit")
                data.fields = fs.MAX_FIELDS
                data.limited = True
            else:
                need(row["end"] == "complete", REASONS.get(row["end"], "unknown stop reason"))
            need(data.fields > 0 and whole(row.get("fields"), data.fields, data.fields)
                 and next(rows, None) is None, "missing or extra fields")
            need(played, "the game received no button or stick input")
            need(any(data.frame), "no picture was captured")
            return data
        last_start = i = data.fields
        end = row.get("vi_end")
        need(whole(row.get("field"), i, i) and whole(row.get("vi_begin"), vi, vi)
             and whole(end, vi, 2**64-1), f"broken field boundary at field {i}")
        held, reads, frame, state = (row.get(k) for k in ("pad", "reads", "frame", "state"))
        need(pad(held) and isinstance(reads, list) and len(reads) <= 65535
             and all(pad(r) and r == held for r in reads), f"unreplayable input at field {i}")
        need(isinstance(frame, str) and (not frame or re.fullmatch("[a-f0-9]{16}", frame))
             and isinstance(state, dict) and fs.HEX64.fullmatch(state.get("rdram_sha256", ""))
             and whole(state.get("sim_time"), 0, 2**64-1), f"missing evidence at field {i}")
        count = max(1, end - vi)
        take = min(count, fs.MAX_FIELDS - len(data.pads))
        if take:
            played |= bool(reads and any(held))
            data.pads.extend([held]*take)
            data.frame.extend([frame]*take)
            data.polls.extend([len(reads)]+[0]*(take-1))
            data.checks.append(dict(field=i, fields=take, vi_begin=vi, vi_end=end, state=state))
        vi = end
        data.fields += count
    raise Refused("the game closed before the recording finished")


def convert(data, out):
    rom = data.header["rom_sha256"]
    entry = dict(timing_stamp=data.header["timing_stamp"], start=start_of(data.header, {}))
    write_scripts(out, {rom: data.script()}, {rom: entry})


def binding(data, table):
    rom = data.header["rom_sha256"]
    entry = table.scripts[rom]
    need(entry["sha256"] == hashlib.sha256(data.script()).hexdigest() and entry["fields"] == len(data.pads)
         and entry["timing_stamp"] == data.header["timing_stamp"] and entry["start"] == start_of(data.header, {}),
         "the table belongs to another recording")
    return dict(table_sha256=table.digest, script_sha256=entry["sha256"], input_digest=rom,
                field_clock=fs.FIELD_CLOCK, fields=len(data.pads), timing_stamp=entry["timing_stamp"],
                start=table.starts[rom].record)


def compare(data, table, run):
    stage_d.known_run(run, "replay")
    compare_fields(data, table, run, data.header["timing_stamp"])


def compare_fields(data, table, run, expected_stamp):
    n = len(data.pads)
    need(run.get("field_script") == binding(data, table) and run.get("target_fields") == run.get("vi_fields") == n
         and all(run.get(k) is None for k in ("crash","mute_from","stopped_by","stopped_at_divergence","harness_failure"))
         and run.get("timed_out") is False, "replay did not finish the same script")
    need(run.get("timing_stamp") == expected_stamp, "replay started differently")
    for key in ("rom_sha256", "power_on"):
        need(run.get(key) == data.header[key], "replay started differently")
    trace = run["trace"]
    need(isinstance(trace, dict) and all(isinstance(trace.get(k), list) and len(trace[k]) == n
                                        for k in ("frame", "polls")), "incomplete field evidence")
    for i in range(n):
        for k in ("frame", "polls"):
            expected = getattr(data, k)[i]
            need(type(trace[k][i]) is type(expected) and trace[k][i] == expected, f"{k} differs at field {i}")


def check_build(data, probe):
    need(isinstance(probe, dict) and set(probe) == {"engine_revision", "probe_sha256"} and
         probe.get("engine_revision") == data.header["engine_revision"] and
         fs.HEX64.fullmatch(probe.get("probe_sha256", "")),
         "different engine build. At most a menu script after visual review")


def compare_states(data, checks):
    for expected in data.checks:
        line = checks.readline()
        need(line.endswith(b"\n") and json.loads(line, object_pairs_hook=fs.unique) == expected,
             f"guest state or boundary differs at field {expected['field']}")
    need(not checks.read(1), "extra guest state")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("recording", type=Path)
    parser.add_argument("--out", type=Path, required=True, help="new script directory, or existing one for --compare")
    parser.add_argument("--compare", type=Path, help="Stage D play-checks replay directory")
    args = parser.parse_args()
    out = args.out.absolute()
    raw = args.recording.read_bytes()
    data = read(io.BytesIO(raw))
    n = len(data.pads)
    if args.compare:
        table = fs.Table(fs.read_bounded(out/"table.json", "table"))
        table.check_files(data.header["rom_sha256"])
        run = json.loads((args.compare/"run.json").read_bytes(), object_pairs_hook=fs.unique)
        probe = json.loads((args.compare/"play-probe.json").read_bytes(), object_pairs_hook=fs.unique)
        receipt = dict(fields=n, table_sha256=table.digest, recording_sha256=hashlib.sha256(raw).hexdigest())
        path = args.compare/"play-comparison.json"
        try:
            check_build(data, probe)
            compare(data, table, run)
            with (args.compare/"field-checks.jsonl").open("rb") as checks:
                compare_states(data, checks)
        except Refused as reason:
            with path.open("x") as report:
                json.dump(dict(status="unmatched", reason=str(reason), **receipt), report)
            raise
        with path.open("x") as report:
            json.dump(dict(status="matched", **probe, **receipt), report)
        print(f"Replay matched all {n} fields.")
    else:
        convert(data, out)
        print(f"Recording complete. Saved {data.fields} fields." + (f" Replay uses the first {n}." if n < data.fields else ""))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, RecursionError) as error:
        why = str(error) if isinstance(error, Refused) else {
            FileExistsError: "the output already exists", FileNotFoundError: "a required file is missing"
        }.get(type(error), "the recording or replay is damaged")
        sys.exit(f"Not usable. {why}.")
