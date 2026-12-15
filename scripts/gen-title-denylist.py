#!/usr/bin/env python3
"""Generate the private retail-title denylist used by lint-clean-room-names.py.

Reads the authorized ROM index (the `entries[].path` list the corpus ledger
uses) and, for each ROM, collects the internal header name and the file-name
title. The output stays outside git: titles must never enter the repository
(docs/CLEAN-ROOM.md). Only the first 0x40 header bytes of each ROM are read.

    gen-title-denylist.py [--index PATH] [--out PATH]

Default index: $FN64_AUTHORIZED_INDEX or the corpus-audit wave2 index.
Default out:   $FN64_TITLE_DENYLIST or ~/.local/state/pm/fn64-corpus-audit/clean-room/title-denylist.json
Common-word names that are not worth a lint hit go in title-exclusions.txt next to the
output (one normalized name per line, `#` comments), also private. The index's 4-character `cart_id`
values go in as `cart_ids`; the ones that are ordinary English words (found in /usr/share/dict/words)
or listed in cart-id-exclusions.txt are left out.
The file is written 0600 in a 0700 directory. Prints counts only, never names.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
from pathlib import Path

SCHEMA = "fn64.title-denylist.v1"
STATE = Path.home() / ".local" / "state" / "pm" / "fn64-corpus-audit"
DEFAULT_INDEX = STATE / "wave2" / "authorized-index-usa-full.json"
DEFAULT_OUT = STATE / "clean-room" / "title-denylist.json"
HEADER_NAME = slice(0x20, 0x34)
MIN_NORMALIZED = 6
TAG = re.compile(r"[\(\[][^\)\]]*[\)\]]")


def normalize(text: str) -> str:
    return re.sub(r"[^a-z0-9]", "", text.lower())


def header_name(path: Path) -> str | None:
    with path.open("rb") as handle:
        head = bytearray(handle.read(0x40))
    if len(head) < 0x40:
        return None
    if head[:4] == bytes.fromhex("80371240"):
        pass
    elif head[:4] == bytes.fromhex("37804012"):
        for i in range(0, 0x40, 2):
            head[i], head[i + 1] = head[i + 1], head[i]
    elif head[:4] == bytes.fromhex("40123780"):
        for i in range(0, 0x40, 4):
            head[i : i + 4] = head[i : i + 4][::-1]
    else:
        return None
    return bytes(head[HEADER_NAME]).decode("ascii", "ignore").strip("\x00 ")


def filename_title(path: Path) -> str:
    return TAG.sub("", path.stem).strip()


def load_exclusions(out: Path) -> set[str]:
    path = out.parent / "title-exclusions.txt"
    if not path.is_file():
        return set()
    lines = (line.split("#", 1)[0].strip() for line in path.read_text().splitlines())
    return {normalize(line) for line in lines if line}


def load_id_exclusions(out: Path) -> set[str]:
    path = out.parent / "cart-id-exclusions.txt"
    excluded: set[str] = set()
    if path.is_file():
        lines = (line.split("#", 1)[0].strip().upper() for line in path.read_text().splitlines())
        excluded = {line for line in lines if line}
    words = Path("/usr/share/dict/words")
    if words.is_file():
        excluded |= {w.strip().upper() for w in words.read_text(errors="ignore").splitlines() if len(w.strip()) == 4}
    return excluded


def build(index: Path, excluded: set[str], excluded_ids: set[str] = frozenset()) -> dict:
    entries = json.loads(index.read_text())["entries"]
    names: set[str] = set()
    cart_ids: set[str] = set()
    unreadable = 0
    for entry in entries:
        cart = str(entry.get("cart_id", ""))
        if re.fullmatch(r"[A-Za-z0-9]{4}", cart) and cart.upper() not in excluded_ids:
            cart_ids.add(cart.upper())
        path = Path(entry["path"])
        candidates = [filename_title(path)]
        try:
            internal = header_name(path)
        except OSError:
            internal = None
            unreadable += 1
        if internal:
            candidates.append(internal)
        for candidate in candidates:
            norm = normalize(candidate)
            if len(norm) >= MIN_NORMALIZED:
                names.add(norm)
    names -= excluded
    return {
        "schema": SCHEMA,
        "index_sha256": hashlib.sha256(index.read_bytes()).hexdigest(),
        "roms": len(entries),
        "unreadable": unreadable,
        "names": sorted(names),
        "cart_ids": sorted(cart_ids),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--index", default=os.environ.get("FN64_AUTHORIZED_INDEX", str(DEFAULT_INDEX)))
    parser.add_argument("--out", default=os.environ.get("FN64_TITLE_DENYLIST", str(DEFAULT_OUT)))
    args = parser.parse_args()
    index, out = Path(args.index), Path(args.out)
    if not index.is_file():
        print(f"authorized index not found: {index}", file=sys.stderr)
        return 2
    doc = build(index, load_exclusions(out), load_id_exclusions(out))
    out.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    fd = os.open(out, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as handle:
        json.dump(doc, handle, indent=1)
    os.chmod(out, 0o600)
    print(f"wrote {out}: {len(doc['names'])} names and {len(doc['cart_ids'])} cart IDs from {doc['roms']} ROMs ({doc['unreadable']} unreadable)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
