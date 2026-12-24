#!/usr/bin/env python3
"""Turn saved driven records into fixed input scripts and the `--field-scripts` table that plays them.

    python3 tools/stage-d/script_from_run.py --out PRIVATE/scripts RUNS/<key>/driven/run.json ...

Row N of a script is the pad the player held during field N of that run, so the same build should
play the same run again. Another build refuses it: the table carries the run's timing stamp. Records and scripts of real games are private; keep `--out` out of git.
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
# A record with one of these set was not a whole run, or not one a script can repeat from power-on.
UNREPEATABLE = {
    stage_d.HARNESS_FAILURE: "it did not play its input",
    "crash": "it crashed",
    "timed_out": "it was cut short by its time limit",
    "stopped_by": "it was stopped early",
    "save": "it used a save directory",
    "save_type_override": "its save type was forced",
    "save_binding": "it used declared save hardware",
    "accessory": "it used a declared accessory",
}
# These hold a field number, and 0 is one.
CUT_SHORT = {"stopped_at_divergence": "it stopped at a divergence", "mute_from": "its input was muted"}


class Refused(ValueError):
    """Never quotes a path: those are private and can hold a game's title."""


def need(ok: bool, what: str) -> None:
    if not ok:
        raise Refused(what)


def whole(value, low: int, high: int) -> bool:
    return type(value) is int and low <= value <= high


def rows(run: dict) -> list[list[int]]:
    """The pad of every field: the record's holds, neutral between them."""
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
    pads = [NEUTRAL] * fields
    free = 0
    for hold in trace["holds"]:
        need(isinstance(hold, dict), "a hold is malformed")
        start, end, buttons, stick = (hold.get(k) for k in ("from", "to", "buttons", "stick"))
        need(whole(start, free, fields - 1) and whole(end, start + 1, sys.maxsize), "a hold is empty or out of order")
        need(whole(buttons, 0, 0xffff) and isinstance(stick, list) and len(stick) == 2
             and all(whole(v, -128, 127) for v in stick), "a hold's pad is out of range")
        # The last hold keeps the length the player planned for it.
        free = min(end, fields)
        pads[start:free] = [[buttons, *stick]] * (free - start)
    return pads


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


def main(argv: list[str] | None = None) -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", type=Path, required=True, help="a new private directory for the scripts and table.json")
    ap.add_argument("records", type=Path, nargs="+", metavar="run.json")
    args = ap.parse_args(argv)
    scripts: dict[str, bytes] = {}
    stamps: dict[str, dict] = {}
    for number, path in enumerate(args.records, 1):
        try:
            rom, data, stamp = script_of(json.loads(path.read_bytes(), object_pairs_hook=field_scripts.unique))
            need(rom not in scripts, "its ROM was already given")
            need(all(rom[:12] != other[:12] for other in scripts), "its ROM's short key is another's too")
        except (Refused, stage_d.UnknownRun, field_scripts.TableError) as e:
            raise SystemExit(f"script_from_run: record {number}: {e}") from None
        except OSError as e:
            raise SystemExit(f"script_from_run: record {number} is unreadable: {e.strerror}") from None
        except ValueError:
            raise SystemExit(f"script_from_run: record {number} is not JSON") from None
        scripts[rom], stamps[rom] = data, stamp
    out = args.out.expanduser().absolute()
    table = {"schema": field_scripts.SCHEMA, "scripts": {
        rom: {"field_clock": field_scripts.FIELD_CLOCK, "path": str(out / f"{rom[:12]}.json"),
              "sha256": hashlib.sha256(data).hexdigest(), "fields": len(json.loads(data)),
              "timing_stamp": stamps[rom]}
        for rom, data in scripts.items()}}
    encoded = json.dumps(table, indent=1).encode()
    field_scripts.Table(encoded)
    try:
        out.mkdir(mode=0o700, parents=True)
        for rom, data in scripts.items():
            write_new(out / f"{rom[:12]}.json", data)
        write_new(out / "table.json", encoded)
    except FileExistsError:
        raise SystemExit("script_from_run: --out already exists; give a new directory") from None
    except OSError as e:
        raise SystemExit(f"script_from_run: cannot write --out: {e.strerror}; it may be incomplete") from None
    for rom, entry in table["scripts"].items():
        print(f"{rom[:12]}: {entry['fields']} fields, script {entry['sha256'][:12]}")


if __name__ == "__main__":
    main()
