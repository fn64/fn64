#!/usr/bin/env python3
"""Write the `--save-manifest` document from ares's cartridge database (ISC).

  save_manifest.py generate --source nintendo-64.cpp --out PRIVATE/save-manifest.json
  save_manifest.py check MANIFEST.json      # prints its manifest_digest and source_digest

The source is `mia/medium/nintendo-64.cpp` at PINNED_COMMIT. The output lists cartridge IDs, so
it stays out of git (docs/CLEAN-ROOM.md#no-retail-titles-in-git). README.md documents the format.

The database is C++ statements over `id`, `region_code` and `revision`. This parses that subset
and evaluates it for every header in the domain; anything outside the subset is an error.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import operator
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path

SCHEMA = "fn64.stage-d.save-manifest.v1"
PINNED_COMMIT = "433d07fbdb90b02e6a0947b9de0fe5670378c375"
PINNED_SOURCE_SHA256 = "78dd779ccf6d7adcfc3fdcbf7dbf6016093b20b5390ce18c573f6773e8b73d4d"
DEFAULT_MAX_REVISION = 7
SAVE_DEVICES = ("eeprom", "sram", "flash")
CAPACITIES = {"none": {0}, "eeprom": {512, 2048}, "sram": {32 << 10, 96 << 10}, "flash": {128 << 10}}
COMPARE = {"==": operator.eq, "!=": operator.ne, "<": operator.lt, "<=": operator.le,
           ">": operator.gt, ">=": operator.ge}


class SourceError(ValueError):
    """The source or manifest is not in the form this script understands."""


# ---------------------------------------------------------------- C++ subset

TOKEN = re.compile(r"""\s*(?:(?P<num>\d+(?:_KiB)?\b)|(?P<name>[A-Za-z_]\w*)|(?P<str>"[^"\\\n]*")|(?P<chr>'[^'\\\n]')
                       |(?P<op>&&|\|\||[=!<>]=|[-+*/%<>=(){};,.!&|\[\]]))""", re.X)
COMMENT_OR_LITERAL = re.compile(r"""//[^\n]*|/\*.*?\*/|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'""", re.S)
TYPES = {"u32", "bool", "string"}


def strip_comments(text: str) -> str:
    return COMMENT_OR_LITERAL.sub(lambda m: " " if m[0].startswith("/") else m[0], text)


def tokenize(text: str) -> list[tuple[str, str]]:
    text, out, at = text.rstrip(), [], 0
    while at < len(text):
        m = TOKEN.match(text, at)
        if m is None:
            raise SourceError(f"unexpected text {text[at:at + 40]!r}")
        out.append((m.lastgroup, m[m.lastgroup]))
        at = m.end()
    return out


@dataclass(frozen=True)
class Test:
    var: str
    op: str
    value: str | int


@dataclass(frozen=True)
class Assign:
    var: str
    value: object


@dataclass(frozen=True)
class If:
    tests: tuple[Test, ...]
    then: tuple
    orelse: tuple


class Parser:
    def __init__(self, tokens: list[tuple[str, str]]):
        self.tokens, self.at = tokens, 0

    def peek(self) -> str | None:
        return self.tokens[self.at][1] if self.at < len(self.tokens) else None

    def take(self, *kinds: str) -> str:
        kind, text = self.tokens[self.at] if self.at < len(self.tokens) else ("end", "end of input")
        if kinds and kind not in kinds:
            raise SourceError(f"expected {'/'.join(kinds)}, found {text!r} (token {self.at})")
        self.at += 1
        return text

    def expect(self, *texts: str) -> None:
        for text in texts:
            got = self.take()
            if got != text:
                raise SourceError(f"expected {text!r}, found {got!r} (token {self.at - 1})")

    def program(self) -> tuple:
        out = []
        while self.peek() is not None:
            out += self.statement()
        return tuple(out)

    def statement(self) -> tuple:
        if self.peek() == "{":
            self.expect("{")
            out = []
            while self.peek() != "}":
                out += self.statement()
            self.expect("}")
            return tuple(out)
        if self.peek() == "if":
            self.expect("if", "(")
            tests = [self.test()]
            while self.peek() == "&&":
                self.expect("&&")
                tests.append(self.test())
            self.expect(")")
            then, orelse = self.statement(), ()
            if self.peek() == "else":
                self.expect("else")
                orelse = self.statement()
            return (If(tuple(tests), then, orelse),)
        if self.peek() in TYPES:
            return self.declaration()
        var = self.take("name")
        self.expect("=")
        return self.finish_assign(var)

    def declaration(self) -> tuple:
        kind, name = self.take(), self.take("name")
        if kind == "string" and self.peek() == ";":
            self.expect(";")
            return ()
        self.expect("=")
        if (kind, name) == ("bool", "dd"):  # a 64DD cartridge ID, no save device
            self.expect("id", ".", "beginsWith", "(", '"C"', ")", ";")
            return ()
        (assign,) = self.finish_assign(name)
        if assign.value not in (0, False):
            raise SourceError(f"{name} does not start empty")
        return ()

    def finish_assign(self, var: str) -> tuple:
        text = self.take("num", "name", "str")
        if text.startswith('"'):
            value = text[1:-1]
        elif text in ("true", "false"):
            value = text == "true"
        else:
            value = number(text)
        self.expect(";")
        return (Assign(var, value),)

    def test(self) -> Test:
        var, op = self.take("name"), self.take("op")
        kind = {"id": "str", "region_code": "chr", "revision": "num"}.get(var)
        if kind is None or op not in COMPARE or (var != "revision" and op != "=="):
            raise SourceError(f"unsupported predicate {var} {op}")
        text = self.take(kind)
        if kind == "num":
            return Test(var, op, number(text))
        if kind == "chr":
            return Test(var, op, ord(text[1:-1]))
        return Test(var, op, text[1:-1])


def number(text: str) -> int:
    digits, _, unit = text.partition("_")
    if not digits.isdigit() or (digits != "0" and digits.startswith("0")):  # a leading 0 is octal
        raise SourceError(f"unsupported number {text!r}")
    return int(digits) * (1024 if unit else 1)


# ---------------------------------------------------------------- the database

HEADER_READS = (
    "char region_code = data[0x3e];",
    "id.append((char)data[0x3b]);",
    "id.append((char)data[0x3c]);",
    "id.append((char)data[0x3d]);",
    "u8 revision = data[0x3f];",
)
TABLE_END = "bool cpaks[4]"
HOMEBREW = "if(id(1) == 'E' && id(2) == 'D')"
SAVE_WRITE = re.compile(r"\b(?:eeprom|sram|flash)\s*=(?!=)")


@dataclass(frozen=True)
class Database:
    statements: tuple
    codes: tuple[str, ...]
    regions: tuple[int, ...]
    top_revision: int


def tests_in(statements: tuple):
    for s in statements:
        if isinstance(s, If):
            yield from s.tests
            yield from tests_in(s.then)
            yield from tests_in(s.orelse)


def braced(text: str, start: int) -> int:
    """The end of the brace block that opens at or after `start`."""
    depth = 0
    for i in range(text.index("{", start), len(text)):
        depth += (text[i] == "{") - (text[i] == "}")
        if depth == 0:
            return i + 1
    raise SourceError("unbalanced braces")


def parse_database(source: str) -> Database:
    text = strip_comments(source)
    at = 0
    for read in HEADER_READS:
        if text.count(read) != 1 or text.index(read) < at:
            raise SourceError(f"header read missing, repeated or out of order: {read}")
        at = text.index(read) + len(read)
    if text.count(TABLE_END) != 1 or text.count(HOMEBREW) != 1:
        raise SourceError("the end of the save table or the homebrew block was not found once")
    end = text.index(TABLE_END)
    homebrew = text.index(HOMEBREW)
    # Homebrew headers put a device config in the revision byte, so they are no database rows.
    # No other code may set a save device.
    outside = text[:at] + text[end:homebrew] + text[braced(text, homebrew):]
    if end < at or homebrew < end or SAVE_WRITE.search(outside):
        raise SourceError("a save device is set outside the save table")

    statements = Parser(tokenize(text[at:end])).program()
    tests = list(tests_in(statements))
    codes = sorted({t.value for t in tests if t.var == "id"})
    if not codes:
        raise SourceError("the save table names no id")
    for code in codes:
        if len(code) != 3 or not all("!" <= c <= "~" for c in code) or code[1:] == "ED":
            raise SourceError("an id is not 3 printable bytes, or is a homebrew header")
    switch = text.index("switch(region_code)")
    cases = re.findall(r"\bcase\s+(?:'(.)'|(\d+))\s*:", text[switch:braced(text, switch)])
    regions = {ord(c) if c else int(n) for c, n in cases} | {t.value for t in tests if t.var == "region_code"}
    return Database(statements, tuple(codes), tuple(sorted(regions)),
                    max((t.value for t in tests if t.var == "revision"), default=0))


def execute(statements: tuple, header: dict, state: dict) -> None:
    for s in statements:
        if isinstance(s, Assign):
            state[s.var] = s.value
        elif all(COMPARE[t.op](header[t.var], t.value) for t in s.tests):
            execute(s.then, header, state)
        else:
            execute(s.orelse, header, state)


def declared_save(db: Database, code: str, region: int, revision: int) -> dict | None:
    """The one save device of this header, `none` if the source describes the cartridge without
    one, or None if no statement applies to it."""
    state: dict = {}
    execute(db.statements, {"id": code, "region_code": region, "revision": revision}, state)
    if not state:
        return None
    saves = [{"device": d, "bytes": state[d]} for d in SAVE_DEVICES if state.get(d)]
    if len(saves) > 1:
        raise SourceError(f"conflicting saves for region {region} revision {revision}")
    return saves[0] if saves else {"device": "none", "bytes": 0}


def generate(source: bytes, max_revision: int = DEFAULT_MAX_REVISION) -> bytes:
    try:
        db = parse_database(source.decode())
    except UnicodeDecodeError as e:
        raise SourceError(str(e)) from None
    if not db.top_revision < max_revision <= 255:
        raise SourceError(f"--max-revision must be above {db.top_revision}, the highest the source tests, and at most 255")
    rows = []
    for code in db.codes:
        for region in db.regions:
            for revision in range(max_revision + 1):
                save = declared_save(db, code, region, revision)
                if save is not None:
                    rows.append({"code": code, "region": region, "revision": revision, "saves": [save]})
    head = json.dumps({"schema": SCHEMA, "source_digest": hashlib.sha256(source).hexdigest()})[:-1]
    out = (head + ', "rows": [\n' + ",\n".join(json.dumps(r) for r in rows) + "\n]}\n").encode()
    validate(out)
    return out


# ---------------------------------------------------------------- validation


def validate(data: bytes) -> dict:
    """The checks `src/save_manifest.rs` makes on parse, so a bad manifest fails before a run starts.
    That module decides what a run binds."""
    def need(ok: bool, what: str) -> None:
        if not ok:
            raise SourceError(what)

    def unique(pairs):
        need(len({k for k, _ in pairs}) == len(pairs), "repeated key")
        return dict(pairs)

    def byte(value) -> bool:
        return type(value) is int and 0 <= value <= 255

    def integer(text: str) -> int:
        need(not text.startswith("-"), "negative number")  # serde_json refuses -0 as an integer too
        return int(text)

    try:
        # json.loads would guess UTF-16 and UTF-32 and skip a BOM if given bytes; the probe does not.
        doc = json.loads(data.decode("utf-8"), object_pairs_hook=unique, parse_int=integer)
    except (ValueError, RecursionError) as e:
        raise SourceError(str(e)) from None
    need(isinstance(doc, dict) and doc.get("schema") == SCHEMA, f"schema is not {SCHEMA}")
    need(set(doc) == {"schema", "source_digest", "rows"} and isinstance(doc["rows"], list), "unknown or missing field")
    need(isinstance(doc["source_digest"], str) and re.fullmatch(r"[0-9a-f]{64}", doc["source_digest"]) is not None,
         "source_digest is not a lowercase SHA-256")
    seen = set()
    for i, row in enumerate(doc["rows"]):
        need(isinstance(row, dict) and set(row) == {"code", "region", "revision", "saves"}, f"row {i}: fields")
        code = row["code"]
        need(isinstance(code, str) and len(code) == 3 and all("!" <= c <= "~" for c in code), f"row {i}: code")
        need(byte(row["region"]) and byte(row["revision"]), f"row {i}: not a byte")
        need(isinstance(row["saves"], list) and len(row["saves"]) == 1, f"row {i}: must declare exactly one save")
        save = row["saves"][0]
        need(isinstance(save, dict) and set(save) == {"device", "bytes"} and isinstance(save["device"], str)
             and type(save["bytes"]) is int and save["bytes"] in CAPACITIES.get(save["device"], ()),
             f"row {i}: unsupported device or capacity")
        key = (code, row["region"], row["revision"])
        need(key not in seen, f"row {i}: tuple already declared")
        seen.add(key)
    return doc


# ---------------------------------------------------------------- what a run must bind

# `fn64_runtime::SaveType` names. A declaration not listed here has none, so the probe refuses it.
PROFILES = {("eeprom", 512): "Eeprom4k", ("eeprom", 2048): "Eeprom16k", ("sram", 32 << 10): "SramBanked",
            ("flash", 128 << 10): "FlashRam"}
NEUTRAL_PROFILES = ("SramBanked", "FlashRam")


def normalize_rom(data: bytes) -> bytes:
    """Big-endian bytes, as fn64_discover_core::rom::normalize."""
    swap = {b"\x80\x37\x12\x40": None, b"\x37\x80\x40\x12": 2, b"\x40\x12\x37\x80": 4}
    if data[:4] not in swap or len(data) % 4:
        raise SourceError("not a ROM image")
    width = swap[data[:4]]
    if not width:
        return data
    out = bytearray(len(data))
    for i in range(width):
        out[i::width] = data[width - 1 - i::width]
    return bytes(out)


@dataclass(frozen=True)
class Expected:
    """The `save_binding` one ROM's records must carry under one manifest. `fields` is None when the
    probe must refuse the ROM instead."""
    fields: dict | None

    def accepts(self, binding, crashed: bool) -> bool:
        """Every field, by value and JSON type. Only the boot knows the neutral profile, so that one
        is checked for being a neutral profile; it is null only when the boot itself then fails."""
        if self.fields is None or not isinstance(binding, dict):
            return False
        neutral = binding.get("neutral_profile")
        if not (neutral is None and crashed) and not (isinstance(neutral, str) and neutral in NEUTRAL_PROFILES):
            return False
        want = {"effective_profile": neutral} | self.fields | {"neutral_profile": neutral}
        # As text, because in Python True == 1 == 1.0.
        return json.dumps(binding, sort_keys=True) == json.dumps(want, sort_keys=True)


class Manifest:
    def __init__(self, data: bytes):
        doc = validate(data)
        self.digest, self.source_digest = hashlib.sha256(data).hexdigest(), doc["source_digest"]
        self.rows = {(r["code"].encode(), r["region"], r["revision"]): r["saves"][0] for r in doc["rows"]}

    def expect(self, rom: bytes) -> Expected:
        """`rom` is normalized."""
        if len(rom) < 0x40:
            raise SourceError("shorter than a ROM header")
        code, region, revision = rom[0x3b:0x3e], rom[0x3e], rom[0x3f]
        fields = {"source_digest": self.source_digest, "manifest_digest": self.digest,
                  "input_digest": hashlib.sha256(rom).hexdigest()}
        save = self.rows.get((code, region, revision))
        if save is None:
            return Expected(fields | {"matched_tuple": None, "resolution_state": "unresolved"})
        profile = PROFILES.get((save["device"], save["bytes"]))
        if profile is None:
            return Expected(None)
        return Expected(fields | {"matched_tuple": [list(code), region, revision], "resolution_state": "declared",
                                  "effective_profile": profile})


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    g = sub.add_parser("generate")
    g.add_argument("--source", type=Path, required=True)
    g.add_argument("--out", type=Path, required=True)
    g.add_argument("--source-sha256", default=PINNED_SOURCE_SHA256, help="accept another revision of the source")
    g.add_argument("--max-revision", type=int, default=DEFAULT_MAX_REVISION, help="last revision byte to list")
    c = sub.add_parser("check")
    c.add_argument("manifest", type=Path)
    args = ap.parse_args(argv)
    try:
        if args.cmd == "generate":
            source = args.source.read_bytes()
            digest = hashlib.sha256(source).hexdigest()
            if digest != args.source_sha256:
                raise SourceError(f"source SHA-256 is {digest}, expected {args.source_sha256}")
            data = generate(source, args.max_revision)
            tmp = args.out.with_name(args.out.name + ".tmp")
            with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "wb") as f:
                f.write(data)
            tmp.replace(args.out)
        else:
            data = args.manifest.read_bytes()
        doc = validate(data)
    except (SourceError, OSError) as e:
        print(f"save_manifest: {e}", file=sys.stderr)
        return 1
    print(json.dumps({"manifest_digest": hashlib.sha256(data).hexdigest(), "source_digest": doc["source_digest"],
                      "rows": len(doc["rows"])}, indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
