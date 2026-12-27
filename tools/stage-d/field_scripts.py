"""The `--field-scripts` table: which fixed input script each ROM plays.

`src/field_scripts.rs` decides what a run plays and reads the rows. This module makes the same
checks on the table, so a bad one fails before anything is captured, and says what each record
must then carry. Tables and scripts for real games are private; keep them out of git.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import stat
from pathlib import Path

SCHEMA = "fn64.field-scripts.v2"
UNSTAMPED_SCHEMA = "fn64.field-scripts.v1"
FIELD_CLOCK = "stage-d"
MAX_FILE_BYTES = 1 << 20
MAX_FIELDS = 54_000
FPS = 60
ENTRY_FIELDS = {"field_clock", "path", "sha256", "fields", "start"}
# The parts of a timing stamp that are text; its fourth, `protocol`, is a 16-bit number.
STAMP_TEXT = {"timing_revision": re.compile(r"[a-z0-9-]{1,32}"), "policy_digest": re.compile(r"[0-9a-f]{64}"),
              "raw_file_key": re.compile(r"[0-9a-f]{12}")}
# What a `start` may name, with the exact size of a file for it. "neutral" is the boot's own choice;
# "none" is explicitly no cartridge save chip.
SAVE_BYTES = {"neutral": None, "none": None, "sram": 32 << 10, "eeprom4k": 512, "eeprom16k": 2 << 10, "flash": 128 << 10}
PAK_BYTES = 32 << 10
# The save devices as a record and as a `start` name them. "neutral" may be any of them.
DEVICES = {"None": "none", "SramBanked": "sram", "Eeprom4k": "eeprom4k", "Eeprom16k": "eeprom16k", "FlashRam": "flash"}
HEX64 = re.compile(r"[0-9a-f]{64}")


class TableError(ValueError):
    """A refused table, script or ROM. Says which by its ROM's key, never by its path, which is
    private and can hold a game's title."""


def need(ok: bool, what: str) -> None:
    if not ok:
        raise TableError(what)


def read_bounded(path: Path, what: str) -> bytes:
    """The type and size are checked before the file is opened. A symlink is refused."""
    try:
        found = path.lstat()
        need(stat.S_ISREG(found.st_mode), f"{what} is a symlink or not a regular file")
        need(found.st_size <= MAX_FILE_BYTES, f"{what} is over {MAX_FILE_BYTES} bytes")
        with path.open("rb") as f:
            data = f.read(MAX_FILE_BYTES + 1)
    except OSError as e:
        raise TableError(f"{what} is unreadable: {e.strerror}") from None
    need(len(data) <= MAX_FILE_BYTES, f"{what} is over {MAX_FILE_BYTES} bytes")
    return data


def usable(path) -> bool:
    """An absolute path that a file could have, and that the probe's JSON reader accepts."""
    try:
        return isinstance(path, str) and Path(path).is_absolute() and b"\0" not in path.encode()
    except UnicodeEncodeError:
        return False


def unique(pairs):
    need(len({k for k, _ in pairs}) == len(pairs), "repeated key")
    return dict(pairs)


def is_stamp(stamp) -> bool:
    return (isinstance(stamp, dict) and set(stamp) == {"protocol", *STAMP_TEXT}
            and type(stamp["protocol"]) is int and 0 <= stamp["protocol"] <= 0xffff
            and all(isinstance(stamp[part], str) and form.fullmatch(stamp[part]) for part, form in STAMP_TEXT.items()))


class Table:
    def __init__(self, data: bytes):
        need(len(data) <= MAX_FILE_BYTES, f"over {MAX_FILE_BYTES} bytes")
        try:
            # json.loads would guess UTF-16 and UTF-32 and skip a BOM if given bytes; the probe does not.
            doc = json.loads(data.decode("utf-8"), object_pairs_hook=unique)
        except (ValueError, RecursionError) as e:
            raise TableError(str(e)) from None
        need(isinstance(doc, dict), f"schema is not {SCHEMA}")
        need(doc.get("schema") != UNSTAMPED_SCHEMA,
             f"{UNSTAMPED_SCHEMA} has no timing stamps; make {SCHEMA} from a run of this build")
        need(doc.get("schema") == SCHEMA, f"schema is not {SCHEMA}")
        need(set(doc) == {"schema", "scripts"} and isinstance(doc["scripts"], dict), "unknown or missing field")
        for rom, entry in doc["scripts"].items():
            need(HEX64.fullmatch(rom) is not None, "a key is not a lowercase SHA-256")
            key = rom[:12]
            need(isinstance(entry, dict) and set(entry) - {"timing_stamp"} == ENTRY_FIELDS,
                 f"{key}: unknown or missing field")
            need(entry["field_clock"] == FIELD_CLOCK, f"{key}: field_clock is not {FIELD_CLOCK}")
            need(usable(entry["path"]), f"{key}: the path is not absolute or cannot name a file")
            need(isinstance(entry["sha256"], str) and HEX64.fullmatch(entry["sha256"]) is not None,
                 f"{key}: sha256 is not a lowercase SHA-256")
            need(type(entry["fields"]) is int and 1 <= entry["fields"] <= MAX_FIELDS, f"{key}: fields")
            need(entry.get("timing_stamp") is None or is_stamp(entry["timing_stamp"]), f"{key}: the timing stamp is malformed")
        self.digest = hashlib.sha256(data).hexdigest()
        self.scripts: dict[str, dict] = doc["scripts"]
        self.starts = {rom: Start(entry["start"], rom) for rom, entry in self.scripts.items()}

    def expect(self, rom: str, least_fields: int) -> dict:
        """The `field_script` every record of the ROM with this normalized digest must carry. The
        driven run is as long as the script, which needs whole seconds because scoring counts them."""
        entry = self.scripts.get(rom)
        need(entry is not None, f"no script for ROM {rom[:12]}")
        need(entry["fields"] >= least_fields and entry["fields"] % FPS == 0,
             f"{rom[:12]}: a script of {entry['fields']} fields; a run needs at least {least_fields}, in whole seconds")
        # Only the probe knows its build's stamp, so only it can refuse another one.
        need(entry.get("timing_stamp") is not None,
             f"{rom[:12]}: the script has no timing stamp; make it again from a run of this build")
        return {"table_sha256": self.digest, "script_sha256": entry["sha256"], "input_digest": rom,
                "field_clock": FIELD_CLOCK, "fields": entry["fields"], "timing_stamp": entry["timing_stamp"],
                "start": self.starts[rom].record}

    def check_files(self, rom: str) -> None:
        """The files are the ones the table names. The probe checks this again on what it plays."""
        entry = self.scripts[rom]
        found = hashlib.sha256(read_bounded(Path(entry["path"]), f"script {rom[:12]}")).hexdigest()
        need(found == entry["sha256"], f"{rom[:12]}: the script's SHA-256 is {found}, not the table's")
        self.starts[rom].check_files()


def held(value, words: tuple[str, ...], what: str):
    """What a record says a device held: one of `words`, or the digest of the file it came from."""
    if isinstance(value, str):
        need(value in words, f"{what} is unknown")
        return value
    need(isinstance(value, dict) and set(value) == {"path", "sha256"}, f"{what}: unknown or missing field")
    need(usable(value["path"]), f"{what}: the path is not absolute or cannot name a file")
    need(isinstance(value["sha256"], str) and HEX64.fullmatch(value["sha256"]) is not None,
         f"{what}: sha256 is not a lowercase SHA-256")
    return {"sha256": value["sha256"]}


def starts_from_save(record: dict) -> bool:
    """Does a run with this `start` begin with anything written earlier? Such a pass is counted apart."""
    return any(isinstance(record[key], dict) for key in ("save", "accessory"))


def is_output(file: Path, out: Path, folders: list[Path]) -> bool:
    """Would writing to a run's files write over `file`? It is under `out`, or a name already in one
    of `folders` leads to the same file."""
    if file.resolve().is_relative_to(out.resolve()):
        return True
    try:
        same = file.stat()
    except FileNotFoundError:
        return False
    for folder in folders:
        for name in folder.iterdir() if folder.is_dir() else ():
            if name.exists() and os.path.samestat(name.stat(), same):
                return True
    return False


def began_as(power_on, start: dict) -> bool:
    """Does a record's `power_on` say what its script's `start` record says?"""
    if not isinstance(power_on, dict) or not isinstance(power_on.get("save_type"), str):
        return False
    device = DEVICES.get(power_on["save_type"])
    return (device is not None and start["save_type"] in ("neutral", device)
            and all(power_on.get(key) == start[key] for key in ("save", "accessory")))


class Start:
    """A script's `start`: what the cartridge save holds and what is in port 1 at power-on.
    `src/field_scripts/start.rs` makes the same checks and loads the files."""

    def __init__(self, start, rom: str):
        self.rom = rom[:12]
        need(isinstance(start, dict) and set(start) == {"save_type", "save", "accessory"},
             f"{self.rom}: start: unknown or missing field")
        need(isinstance(start["save_type"], str) and start["save_type"] in SAVE_BYTES,
             f"{self.rom}: save_type is unknown")
        self.start = start
        self.record = {
            "save_type": start["save_type"],
            "save": held(start["save"], ("blank",), f"starting save {self.rom}"),
            "accessory": held(start["accessory"], ("none", "rumble", "blank"), f"Controller Pak {self.rom}"),
        }
        need(start["save_type"] not in ("neutral", "none") or self.record["save"] == "blank",
             f"starting save {self.rom}: a file needs a save_type other than neutral or none")

    def check_apart_from(self, out: Path, folders: list[Path]) -> None:
        for key, what in (("save", "starting save"), ("accessory", "Controller Pak")):
            if not isinstance(self.start[key], dict):
                continue
            try:
                found = is_output(Path(self.start[key]["path"]), out, folders)
            except OSError as e:
                raise TableError(f"{what} {self.rom} is unreadable: {e.strerror}") from None
            need(not found, f"{what} {self.rom}: the file is in --out, or is the same file as one there")

    def check_files(self) -> None:
        """Each file is the one named and fits its device. The probe checks this again on the bytes
        it plays, and also refuses a pak that is blank or declares another size."""
        for key, what, size in (("save", "starting save", SAVE_BYTES[self.start["save_type"]]),
                                ("accessory", "Controller Pak", PAK_BYTES)):
            if not isinstance(self.start[key], dict):
                continue
            what = f"{what} {self.rom}"
            data = read_bounded(Path(self.start[key]["path"]), what)
            need(len(data) == size, f"{what}: {len(data)} bytes, but the device has {size}")
            found = hashlib.sha256(data).hexdigest()
            need(found == self.start[key]["sha256"], f"{what}: its SHA-256 is {found}, not the table's")
            need(key != "save" or data.strip(b"\xff"), f'{what}: the file is a blank device; the table must say "blank"')
