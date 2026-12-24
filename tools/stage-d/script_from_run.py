#!/usr/bin/env python3
"""Turn saved driven records into fixed input scripts and the `--field-scripts` table that plays them.

    python3 tools/stage-d/script_from_run.py --out PRIVATE/scripts [--starting-file SAVE]... RUNS/<key>/driven/run.json ...

Row N of a script is the pad the player held during field N of that run, so the same build should
play the same run again. The table carries the run's timing stamp, so a build with another guest
clock or boot policy refuses it. Records, scripts and saves of real games are private; keep `--out`
out of git.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import field_scripts  # noqa: E402
import stage_d  # noqa: E402

NEUTRAL = [0, 0, 0]
# A `--pad-from` run. It has no score, but its pad can become a script that gets one.
RECIPE_RUN = "fn64.stage-d.recipe-run.v1"
# A record with one of these set was not a whole run, or not one a script can repeat from power-on.
UNREPEATABLE = {
    stage_d.HARNESS_FAILURE: "it did not play its input",
    "crash": "it crashed",
    "timed_out": "it was cut short by its time limit",
    "stopped_by": "it was stopped early",
    "save_binding": "it used declared save hardware",
}
# These hold a field number, and 0 is one.
CUT_SHORT = {"stopped_by_reader": "its recipe stopped", "stopped_at_divergence": "it stopped at a divergence", "mute_from": "its input was muted"}


class Refused(ValueError):
    """Never quotes a path: those are private and can hold a game's title."""


def need(ok: bool, what: str) -> None:
    if not ok:
        raise Refused(what)


def whole(value, low: int, high: int) -> bool:
    return type(value) is int and low <= value <= high


def rows(run: dict) -> list[list[int]]:
    """The pad of every field: the record's holds, neutral between them."""
    if not (isinstance(run, dict) and run.get("schema") == RECIPE_RUN and run.get("diag_clock_shift") is None):
        stage_d.known_run(run, "it")
    for key, why in UNREPEATABLE.items():
        need(run.get(key) is None or run[key] is False, why)
    for key, why in CUT_SHORT.items():
        need(run.get(key) is None, why)
    fields = run.get("target_fields")
    need(whole(fields, 1, field_scripts.MAX_FIELDS), f"its length is outside 1..={field_scripts.MAX_FIELDS}")
    trace = run.get("trace")
    need(isinstance(trace, dict) and isinstance(trace.get("frame"), list) and isinstance(trace.get("holds"), list),
         "it has no trace")
    need(whole(run.get("vi_fields"), fields, fields) and len(trace["frame"]) == fields, "it did not reach its last field")
    return pads_from_holds(trace["holds"], fields)


def pads_from_holds(holds: list, fields: int) -> list[list[int]]:
    """Expand verified-length replay input independently of the run schema."""
    need(isinstance(holds, list), "missing pad holds")
    pads = [NEUTRAL] * fields
    free = 0
    for hold in holds:
        need(isinstance(hold, dict), "a hold is malformed")
        start, end, buttons, stick = (hold.get(k) for k in ("from", "to", "buttons", "stick"))
        need(whole(start, free, fields - 1) and whole(end, start + 1, sys.maxsize), "a hold is empty or out of order")
        need(whole(buttons, 0, 0xffff) and isinstance(stick, list) and len(stick) == 2
             and all(whole(v, -128, 127) for v in stick), "a hold's pad is out of range")
        # The last hold keeps the length the player planned for it.
        free = min(end, fields)
        pads[start:free] = [[buttons, *stick]] * (free - start)
    return pads


def start_of(run: dict, files: dict[str, Path]) -> dict:
    """The table's `start` for what the run began with. `files` holds the given saves by digest."""
    began = run.get("power_on")
    need(isinstance(began, dict) and set(began) == {"save_type", "save", "accessory"}
         and isinstance(began["save_type"], str) and began["save_type"] in field_scripts.DEVICES, "it does not say what it began with")
    start = {"save_type": field_scripts.DEVICES[began["save_type"]]}
    for key, what in (("save", "save"), ("accessory", "Controller Pak")):
        held = began[key]
        if isinstance(held, dict):
            digest = held.get("sha256")
            need(isinstance(digest, str) and digest in files,
                 f"it began with a {what} that no --starting-file holds; give a copy from before the run")
            held = {"path": str(files[digest]), "sha256": digest}
        start[key] = held
    return start


def script_of(run: dict) -> tuple[str, bytes, dict]:
    """The normalized ROM digest, the script file and the run's timing stamp."""
    data = json.dumps(rows(run), separators=(",", ":")).encode()
    rom = run.get("rom_sha256")
    need(isinstance(rom, str) and field_scripts.HEX64.fullmatch(rom) is not None, "it does not name its ROM")
    need(len(data) <= field_scripts.MAX_FILE_BYTES, f"its script is over {field_scripts.MAX_FILE_BYTES} bytes")
    stamp = run.get("timing_stamp")
    need(stamp is not None, "it has no timing stamp; record it again with this build")
    need(field_scripts.is_stamp(stamp), "its timing stamp is malformed")
    return rom, data, stamp


def write_new(path: Path, data: bytes) -> None:
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as f:
        f.write(data)


def write_scripts(out: Path, scripts: dict[str, bytes], entries: dict[str, dict]) -> dict:
    table = {"schema": field_scripts.SCHEMA, "scripts": {
        rom: {"field_clock": field_scripts.FIELD_CLOCK, "path": str(out / f"{rom[:12]}.json"),
              "sha256": hashlib.sha256(data).hexdigest(), "fields": len(json.loads(data))} | entries[rom]
        for rom, data in scripts.items()}}
    encoded = json.dumps(table, indent=1).encode()
    field_scripts.Table(encoded)
    out.mkdir(mode=0o700, parents=True)
    for rom, data in scripts.items():
        write_new(out / f"{rom[:12]}.json", data)
    write_new(out / "table.json", encoded)
    return table


def main(argv: list[str] | None = None) -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", type=Path, required=True, help="a new private directory for the scripts and table.json")
    ap.add_argument("--starting-file", type=Path, action="append", default=[], metavar="SAVE",
                    help="a .sav or .mpk that a run began with; the table names it where it is, so keep it there")
    ap.add_argument("records", type=Path, nargs="+", metavar="run.json")
    args = ap.parse_args(argv)
    scripts: dict[str, bytes] = {}
    entries: dict[str, dict] = {}
    files: dict[str, Path] = {}
    for number, path in enumerate(args.starting_file, 1):
        path = path.expanduser().absolute()
        try:
            files[hashlib.sha256(field_scripts.read_bounded(path, "it")).hexdigest()] = path
        except field_scripts.TableError as e:
            raise SystemExit(f"script_from_run: starting file {number}: {e}") from None
    for number, path in enumerate(args.records, 1):
        try:
            run = json.loads(path.read_bytes(), object_pairs_hook=field_scripts.unique)
            rom, data, stamp = script_of(run)
            start = start_of(run, files)
            field_scripts.Start(start, rom).check_files()
            need(rom not in scripts, "its ROM was already given")
            need(all(rom[:12] != other[:12] for other in scripts), "its ROM's short key is another's too")
        except (Refused, stage_d.UnknownRun, field_scripts.TableError) as e:
            raise SystemExit(f"script_from_run: record {number}: {e}") from None
        except OSError as e:
            raise SystemExit(f"script_from_run: record {number} is unreadable: {e.strerror}") from None
        except ValueError:
            raise SystemExit(f"script_from_run: record {number} is not JSON") from None
        scripts[rom], entries[rom] = data, {"timing_stamp": stamp, "start": start}
    out = args.out.expanduser().absolute()
    try:
        table = write_scripts(out, scripts, entries)
    except FileExistsError:
        raise SystemExit("script_from_run: --out already exists; give a new directory") from None
    except OSError as e:
        raise SystemExit(f"script_from_run: cannot write --out: {e.strerror}; it may be incomplete") from None
    for rom, entry in table["scripts"].items():
        print(f"{rom[:12]}: {entry['fields']} fields, script {entry['sha256'][:12]}")


if __name__ == "__main__":
    main()
