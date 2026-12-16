"""Game families: ROMs that share a header game code, told apart by what actually differs.

The N64 cartridge header (public hardware documentation, n64brew "ROM Header") carries a three-character
game code at 0x3B (category and game id), a country code at 0x3E and a revision at 0x3F. A family is every
ROM with the same game code. Within it each ROM gets one role, decided from the header and from the bytes
(after normalizing the dump to big-endian, so a .v64 or .n64 of the same ROM compares equal):

    primary   the family's representative: the lowest revision of the preferred country (USA first)
    padded    the same image as another ROM, only longer: the shorter dump is an exact prefix and the extra
              bytes are one repeated value, a repeat of the image, or other trailing data. A duplicate in
              everything but its hash
    region    a different country code than the representative
    revision  the same country, a different revision
    modified  the same header version as another ROM but different bytes: a hack, a patch, a bad dump or
              a decompilation build. Evidence is the byte count that differs, not a verdict

Which of several differing images with one header version is the stock one is not knowable from bytes
alone. The reference is the group's only dump carrying a verified-dump marker in its file name
(`[!]` or `(!)`), else its only shortest image; with neither, nothing is called stock and the family's
roles say so in their note. Notes name other ROMs by 12-hex id only. Everything here is local; the file
names that feed the marker never leave the private index.
"""
from __future__ import annotations

import re
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

HEADER_LEN = 0x40
MAGIC_BYTE_ORDERS = {bytes.fromhex("80371240"): "z64", bytes.fromhex("37804012"): "v64", bytes.fromhex("40123780"): "n64"}
GAME_CODE_RE = re.compile(r"[A-Z0-9]{3}")
VERIFIED_RE = re.compile(r"\[!\]|\(!\)")
CHUNK = 1 << 16
MAX_COUNTED_DIFFS = 4096
TAIL_TEXT = {"uniform": "one repeated byte", "repeat": "the image again", "data": "other trailing data"}
ROLES = ("primary", "padded", "region", "revision", "modified")
PREFERRED_COUNTRY = "E"


class FamilyError(ValueError):
    pass


def normalize(data: bytes) -> bytes:
    """A dump in z64 (big-endian), v64 (16-bit swapped) or n64 (32-bit swapped) order, as big-endian."""
    order = MAGIC_BYTE_ORDERS.get(data[:4])
    if order is None:
        raise FamilyError(f"unknown byte order, first bytes {data[:4].hex()}")
    out = bytearray(data)
    if order == "v64":
        out[0::2], out[1::2] = data[1::2], data[0::2]
    elif order == "n64":
        out[0::4], out[1::4], out[2::4], out[3::4] = data[3::4], data[2::4], data[1::4], data[0::4]
    return bytes(out)


@dataclass(frozen=True)
class Header:
    game_code: str  # category and game id, e.g. three characters
    country: str
    revision: int
    size: int
    name: str = ""  # the 20-byte internal name at 0x20, trimmed


def parse_header(head: bytes, size: int) -> Header:
    """The header fields of the first 0x40 bytes of a dump in any byte order."""
    if len(head) < HEADER_LEN:
        raise FamilyError("file is shorter than the 64-byte header")
    big = normalize(head[:HEADER_LEN])
    return Header(big[0x3B:0x3E].decode("ascii", "replace"), chr(big[0x3E]), big[0x3F], size, big[0x20:0x34].decode("ascii", "replace").replace("\x00", " ").strip())


def read_header(path: Path) -> Header:
    with path.open("rb") as f:
        head = f.read(HEADER_LEN)
    return parse_header(head, path.stat().st_size)


@dataclass(frozen=True)
class Member:
    key: str
    header: Header
    path: str  # local ROM path; read for the byte comparison, never stored
    verified: bool  # the file name carries a verified-dump marker

    @property
    def id(self) -> str:
        return self.key[:12]


def is_verified_name(path: str) -> bool:
    return VERIFIED_RE.search(Path(path).name) is not None


@dataclass(frozen=True)
class Relation:
    """How the longer of two dumps relates to the shorter, over the shorter one's length."""
    ndiff: int | None  # differing bytes in the overlap; None when more than MAX_COUNTED_DIFFS
    tail: str  # what follows the shorter dump: "none", "uniform" (one repeated byte), "repeat" (the image again) or "data"

    @property
    def same_image(self) -> bool:
        return self.ndiff == 0


def tail_kind(short: bytes, tail: bytes) -> str:
    if not tail:
        return "none"
    if len(set(tail)) == 1:
        return "uniform"
    if tail == (short * (len(tail) // len(short) + 1))[:len(tail)]:
        return "repeat"
    return "data"


def relate(short: bytes, long: bytes) -> Relation:
    if len(short) > len(long):
        raise FamilyError("relate wants the shorter dump first")
    ndiff: int | None = 0
    for start in range(0, len(short), CHUNK):
        a, b = short[start:start + CHUNK], long[start:start + CHUNK]
        if a != b:
            ndiff += sum(x != y for x, y in zip(a, b))
            if ndiff > MAX_COUNTED_DIFFS:
                ndiff = None
                break
    return Relation(ndiff, tail_kind(short, long[len(short):]) if ndiff == 0 else "n/a")


@dataclass(frozen=True)
class Variant:
    key: str
    role: str
    of: str | None  # the ROM this one is a variant of: the representative, or the group's reference
    note: str


class Images:
    """The normalized bytes of each member, loaded once per classification."""

    def __init__(self, members: list[Member], load: Callable[[str], bytes]):
        self.paths = {m.key: m.path for m in members}
        self.load = load
        self.cache: dict[str, bytes] = {}

    def __call__(self, key: str) -> bytes:
        if key not in self.cache:
            self.cache[key] = normalize(self.load(self.paths[key]))
        return self.cache[key]


def pair_relation(images: Images, a: Member, b: Member) -> Relation:
    first, second = sorted((a, b), key=lambda m: (m.header.size, m.key))
    return relate(images(first.key), images(second.key))


def clusters_of(group: list[Member], images: Images) -> list[list[Member]]:
    """Members of one header version whose shorter dump is an exact prefix of the longer one, shortest first."""
    clusters: list[list[Member]] = []
    for member in sorted(group, key=lambda m: (m.header.size, m.key)):
        for cluster in clusters:
            if pair_relation(images, cluster[0], member).same_image:
                cluster.append(member)
                break
        else:
            clusters.append([member])
    return clusters


def group_reference(clusters: list[list[Member]]) -> list[Member] | None:
    """The cluster taken as the stock image: the only one with a verified-dump name, else the only shortest."""
    if len(clusters) == 1:
        return clusters[0]
    verified = [c for c in clusters if any(m.verified for m in c)]
    if len(verified) == 1:
        return verified[0]
    if not verified:
        smallest = min(c[0].header.size for c in clusters)
        shortest = [c for c in clusters if c[0].header.size == smallest]
        if len(shortest) == 1:
            return shortest[0]
    return None


def describe(rel: Relation, other: Member) -> str:
    if rel.ndiff is None:
        return f"differs widely from {other.id}"
    unit = "byte" if rel.ndiff == 1 else "bytes"
    return f"differs from {other.id} by {rel.ndiff} {unit}"


def classify_family(members: list[Member], load: Callable[[str], bytes]) -> dict[str, Variant]:
    """One Variant per member of a family (the ROMs sharing a game code)."""
    if len({m.key for m in members}) != len(members):
        raise FamilyError("a family lists a ROM twice")
    if len(members) == 1:
        return {members[0].key: Variant(members[0].key, "primary", None, "")}
    images = Images(members, load)
    groups: dict[tuple[str, int], list[Member]] = {}
    for m in members:
        groups.setdefault((m.header.country, m.header.revision), []).append(m)
    order = sorted(groups, key=lambda g: (g[0] != PREFERRED_COUNTRY, g[1], g[0]))
    clusters = {g: clusters_of(groups[g], images) for g in order}
    reference = {g: group_reference(clusters[g]) for g in order}
    lead = order[0]
    rep = (reference[lead] or min(clusters[lead], key=lambda c: (c[0].header.size, c[0].key)))[0]
    rep_is_guess = reference[lead] is None
    out: dict[str, Variant] = {}
    for g in order:
        ref = reference[g]
        for cluster in clusters[g]:
            head = cluster[0]
            if head is rep:
                out[head.key] = Variant(head.key, "primary", None, "stock image not identifiable; shortest taken" if rep_is_guess else "")
            elif g != lead and (ref is cluster or ref is None):
                role = "region" if g[0] != rep.header.country else "revision"
                what = f"country {g[0]} vs {rep.header.country}" if role == "region" else f"revision {g[1]} vs {rep.header.revision}"
                extra = f"; {len(clusters[g])} differing images share this header" if ref is None else ""
                out[head.key] = Variant(head.key, role, rep.key, f"{what} of {rep.id}{extra}")
            else:
                anchor = rep if ref is None else ref[0]
                out[head.key] = Variant(head.key, "modified", anchor.key, describe(pair_relation(images, anchor, head), anchor))
            for padded in cluster[1:]:
                kind = pair_relation(images, head, padded).tail
                out[padded.key] = Variant(padded.key, "padded", head.key,
                                          f"same image as {head.id}, {padded.header.size - head.header.size} bytes longer ({TAIL_TEXT[kind]})")
    return out


def classify(members: list[Member], load: Callable[[str], bytes]) -> dict[str, Variant]:
    """Every member's Variant. A ROM whose header has no valid game code is a family of one."""
    families: dict[str, list[Member]] = {}
    for m in members:
        families.setdefault(m.header.game_code if GAME_CODE_RE.fullmatch(m.header.game_code) else f"?{m.key}", []).append(m)
    out: dict[str, Variant] = {}
    for fam in families.values():
        out.update(classify_family(fam, load))
    return out
