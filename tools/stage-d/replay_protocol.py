#!/usr/bin/env python3
"""Carry a complete protocol 4 desktop recording to protocol 5 by replaying every field."""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

import script_from_flight as flight
from script_from_run import Refused, need, pads_from_holds


def replay(data, probe, digest, rom, work, *, diagnostic):
    scripts, out = work/"scripts", work/"run"
    work.mkdir()
    flight.convert(data, scripts)
    table = flight.fs.Table((scripts/"table.json").read_bytes())
    table.check_files(data.header["rom_sha256"])
    command = [probe, "--rom", rom, "--out-dir", out, "--field-scripts", scripts/"table.json",
               "--seconds", str(data.fields / 60), "--timeout-secs", str(120 + data.fields // 10)]
    if diagnostic:
        command.append("--diag-unchecked-stamp")
    result = subprocess.run(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    need(result.returncode == 0, "replay failed. Use a Stage D probe built with play-checks")

    def load(name):
        return json.loads((out/name).read_bytes(), object_pairs_hook=flight.fs.unique)

    build = load("play-probe.json")
    revision = build.get("engine_revision")
    need(isinstance(revision, str) and re.fullmatch("[a-f0-9]{40}", revision)
         and build.get("probe_sha256") == digest, "unidentified replay build")
    run = load("run.json")
    stamp = run["timing_stamp"]
    if diagnostic:
        need(run.get("schema") == "fn64.stage-d.unchecked-stamp-run.v1"
             and run.get("policy") == "field-script+unchecked-stamp", "unexpected diagnostic mode")
        need(flight.fs.is_stamp(stamp) and stamp["protocol"] == 5
             and all(stamp[k] == data.header["timing_stamp"][k] for k in flight.fs.STAMP_TEXT),
             "need protocol 5 with identical timing, file and policy")
        flight.compare_fields(data, table, run, stamp)
    else:
        flight.check_build(data, build)
        flight.compare(data, table, run)
    need(pads_from_holds(run["trace"]["holds"], data.fields) == data.pads, "replay pad differs")
    with (out/"field-checks.jsonl").open("rb") as checks:
        flight.compare_states(data, checks)
    need(run["final_state"] == data.checks[-1]["state"], "final state differs")
    return revision, stamp


def migrate(recording, out, rom, probe):
    raw = recording.read_bytes()
    data = flight.read(io.BytesIO(raw))
    need(data.header["timing_stamp"]["protocol"] == 4, "expected a protocol 4 recording")
    last = data.checks[-1]
    need(data.fields == len(data.pads) and last["fields"] == max(1, last["vi_end"] - last["vi_begin"]),
         "need a complete, untruncated recording")
    need(not out.exists(), "destination exists")
    digest = hashlib.sha256(probe.read_bytes()).hexdigest()
    with tempfile.TemporaryDirectory(dir=out.parent) as name:
        work = Path(name)
        revision, stamp = replay(data, probe, digest, rom, work/"check", diagnostic=True)
        header = dict(data.header, engine_revision=revision, timing_stamp=stamp,
                      source_recording_sha256=hashlib.sha256(raw).hexdigest(),
                      replay_probe_sha256=digest)
        # Keep the exact observations. The original desktop's timing does not describe this replay.
        candidate = work/"play.jsonl"
        with os.fdopen(os.open(candidate, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as file:
            file.write(json.dumps(header, separators=(",", ":")).encode()+b"\n")
            file.writelines(raw.splitlines(keepends=True)[1:-1])
            file.write(json.dumps(dict(end="complete", fields=data.fields)).encode()+b"\n")
        with candidate.open("rb") as file:
            fresh = flight.read(file)
        replay(fresh, probe, digest, rom, work/"verify", diagnostic=False)
        os.link(candidate, out)
    return data.fields


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("recording", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--rom", type=Path, required=True)
    parser.add_argument("--probe", type=Path, required=True, help="trusted protocol 5 Stage D play-checks binary")
    args = parser.parse_args()
    fields = migrate(args.recording, args.out.absolute(), args.rom.absolute(), args.probe.absolute())
    print(f"Both replays matched all {fields} fields. Saved a new protocol 5 recording.")


if __name__ == "__main__":
    try:
        main()
    except Refused as error:
        sys.exit(f"No recording written. {error}.")
    except (OSError, ValueError, KeyError, TypeError, AttributeError, RecursionError):
        sys.exit("No recording written. Check the files, probe and destination.")
