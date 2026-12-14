"""ROM keys: the sha256 of a ROM image in big-endian (.z64) byte order, the way
crates/fn64-discover-core/src/rom.rs `normalize` computes it. The same game
dumped as .n64 or .v64 hashes differently on disk and identically here."""
from __future__ import annotations

import hashlib
from pathlib import Path

HEADER_LEN = 0x40
_ORDER = {0x80371240: "z64", 0x40123780: "n64", 0x37804012: "v64"}
_CHUNK = 1 << 20


class RomKeyError(Exception):
    pass


def _to_big_endian(chunk: bytes, order: str) -> bytes:
    if order == "z64":
        return chunk
    out = bytearray(len(chunk))
    if order == "n64":
        out[0::4], out[1::4], out[2::4], out[3::4] = chunk[3::4], chunk[2::4], chunk[1::4], chunk[0::4]
    else:
        out[0::2], out[1::2] = chunk[1::2], chunk[0::2]
    return bytes(out)


def normalized_sha256(path: Path) -> tuple[str, str, str]:
    """(sha256 of the big-endian image, the byte order found on disk, sha256 of
    the bytes as stored). Refuses what rom.rs refuses: short, not
    word-aligned, or unknown header magic."""
    size = path.stat().st_size
    if size < HEADER_LEN:
        raise RomKeyError(f"{size} bytes, smaller than a ROM header")
    if size % 4:
        raise RomKeyError(f"{size} bytes, not word-aligned")
    h, raw = hashlib.sha256(), hashlib.sha256()
    with path.open("rb") as f:
        first = f.read(4)
        order = _ORDER.get(int.from_bytes(first, "big"))
        if order is None:
            raise RomKeyError(f"unknown header magic 0x{first.hex()}")
        f.seek(0)
        while chunk := f.read(_CHUNK):
            raw.update(chunk)
            h.update(_to_big_endian(chunk, order))
    return h.hexdigest(), order, raw.hexdigest()
