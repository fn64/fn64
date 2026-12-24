"""The `--field-scripts` table: which fixed input script each ROM plays.

`src/field_scripts.rs` decides what a run plays and reads the rows. This module makes the same
checks on the table, so a bad one fails before anything is captured, and says what each record
must then carry. Tables and scripts for real games are private; keep them out of git.
"""

from __future__ import annotations

import hashlib
import json
import re
import stat
from pathlib import Path

SCHEMA = "fn64.field-scripts.v1"
FIELD_CLOCK = "stage-d"
MAX_FILE_BYTES = 1 << 20
MAX_FIELDS = 54_000
FPS = 60
ENTRY_FIELDS = {"field_clock", "path", "sha256", "fields"}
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


class Table:
    def __init__(self, data: bytes):
        need(len(data) <= MAX_FILE_BYTES, f"over {MAX_FILE_BYTES} bytes")
        try:
            # json.loads would guess UTF-16 and UTF-32 and skip a BOM if given bytes; the probe does not.
            doc = json.loads(data.decode("utf-8"), object_pairs_hook=unique)
        except (ValueError, RecursionError) as e:
            raise TableError(str(e)) from None
        need(isinstance(doc, dict) and doc.get("schema") == SCHEMA, f"schema is not {SCHEMA}")
        need(set(doc) == {"schema", "scripts"} and isinstance(doc["scripts"], dict), "unknown or missing field")
        for rom, entry in doc["scripts"].items():
            need(HEX64.fullmatch(rom) is not None, "a key is not a lowercase SHA-256")
            key = rom[:12]
            need(isinstance(entry, dict) and set(entry) == ENTRY_FIELDS, f"{key}: unknown or missing field")
            need(entry["field_clock"] == FIELD_CLOCK, f"{key}: field_clock is not {FIELD_CLOCK}")
            need(usable(entry["path"]), f"{key}: the path is not absolute or cannot name a file")
            need(isinstance(entry["sha256"], str) and HEX64.fullmatch(entry["sha256"]) is not None,
                 f"{key}: sha256 is not a lowercase SHA-256")
            need(type(entry["fields"]) is int and 1 <= entry["fields"] <= MAX_FIELDS, f"{key}: fields")
        self.digest = hashlib.sha256(data).hexdigest()
        self.scripts: dict[str, dict] = doc["scripts"]

    def expect(self, rom: str, least_fields: int) -> dict:
        """The `field_script` every record of the ROM with this normalized digest must carry. The
        driven run is as long as the script, which needs whole seconds because scoring counts them."""
        entry = self.scripts.get(rom)
        need(entry is not None, f"no script for ROM {rom[:12]}")
        need(entry["fields"] >= least_fields and entry["fields"] % FPS == 0,
             f"{rom[:12]}: a script of {entry['fields']} fields; a run needs at least {least_fields}, in whole seconds")
        return {"table_sha256": self.digest, "script_sha256": entry["sha256"], "input_digest": rom,
                "field_clock": FIELD_CLOCK, "fields": entry["fields"]}

    def check_script(self, rom: str) -> None:
        """The script file is the one the table names. The probe checks this again on what it plays."""
        entry = self.scripts[rom]
        found = hashlib.sha256(read_bounded(Path(entry["path"]), f"script {rom[:12]}")).hexdigest()
        need(found == entry["sha256"], f"{rom[:12]}: the script's SHA-256 is {found}, not the table's")
