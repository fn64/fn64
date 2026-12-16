"""Dump-naming tags in a ROM's display name, as typed fields.

Preservation-scene file names carry facts in brackets: a region `(USA)` `(J)`, a revision `(Rev A)` `(V1.1)`,
language lists `(En,Fr,De)`, and dump flags `[!]` `[b1]` `[o1]` `[h1]`. `parse` splits a name into a clean title
and those facts. The header country byte is the authority for the region; the file name's tag is only the
fallback, and the two use different letters (header `U` is Australia, a name's `(U)` is the USA), so each has its
own table in `title_tags.json`. Groups this module does not recognise stay in the title. Everything here is local.
"""
from __future__ import annotations

import json
import re
from dataclasses import dataclass
from functools import lru_cache
from pathlib import Path

TAGS_SCHEMA = "fn64.corpus-reel.title-tags.v1"
DUMP_STATUSES = ("good", "bad", "overdump", "hack", "unknown")
REGION_SOURCES = ("header", "name", "")
GROUP_RE = re.compile(r"\s*(\([^()]*\)|\[[^\[\]]*\])")
REVISION_RE = re.compile(r"(?:rev(?:ision)?\.?\s*([0-9A-Za-z]{1,3})|v(?:er(?:sion)?)?\.?\s*(\d+(?:\.\d+)*))", re.IGNORECASE)
REVISION_FULL_RE = re.compile(rf"^{REVISION_RE.pattern}$", re.IGNORECASE)
FLAG_RE = re.compile(r"^(!|[abfhopxt](?:\d+[A-Z]{0,2})?|T[+-].*|Trad.*)$")
LANGUAGES_RE = re.compile(r"^[A-Za-z]{2}(?:\s*,\s*[A-Za-z]{2})+$")
COUNT_RE = re.compile(r"^M\d+$|^\d+$")


@lru_cache(maxsize=1)
def tables() -> dict:
    data = json.loads((Path(__file__).with_name("title_tags.json")).read_text())
    if data.get("schema") != TAGS_SCHEMA:
        raise ValueError(f"title_tags.json has schema {data.get('schema')!r}, expected {TAGS_SCHEMA}")
    return data


def region_codes() -> dict[str, str]:
    return dict(tables()["regions"])


@dataclass(frozen=True)
class ParsedName:
    title: str  # the name without the tags it recognised
    region_tag: str  # the name's own region as normalized codes, "JP/US" for several; "" when it has none
    revision_tag: str  # "Rev A" or "v1.1"; "" when it has none
    dump_tags: tuple[str, ...]  # the flags as written, "!" or "b1"
    dump_status: str  # DUMP_STATUSES


def strip_extension(name: str) -> str:
    stem, dot, ext = name.rpartition(".")
    return stem if dot and ext.lower() in tables()["extensions"] else name


def _region_of(group: str) -> str | None:
    table = tables()["name_region"]
    parts = [p.strip().upper() for p in group.split(",")]
    codes = [table.get(p) for p in parts]
    if not parts or any(c is None for c in codes):
        return None
    return "/".join(dict.fromkeys(codes))


def _revision_of(group: str) -> str | None:
    m = REVISION_FULL_RE.match(group.strip())
    if not m:
        return None
    letter, number = m.group(1), m.group(2)
    if number:
        return f"v{number}"
    return f"Rev {letter.upper()}"


def _is_language_list(group: str) -> bool:
    if not LANGUAGES_RE.match(group):
        return False
    known = set(tables()["languages"])
    return all(p.strip().upper() in known for p in group.split(","))


def dump_status_of(flags: tuple[str, ...]) -> str:
    table = tables()["dump_flags"]
    found = set()
    for flag in flags:
        key = "!" if flag == "!" else next((k for k in sorted(table, key=len, reverse=True) if flag.startswith(k)), None)
        if key is not None and table[key]:
            found.add(table[key])
    return next((s for s in tables()["dump_precedence"] if s in found), "unknown")


def parse(name: str) -> ParsedName:
    """`SUPER GAME (U) (Rev A) [!].z64` -> title `SUPER GAME`, region `US`, revision `Rev A`, flag `!`, good."""
    name = strip_extension(name.strip())
    region = revision = ""
    flags: list[str] = []
    pieces: list[tuple[int, int]] = []
    for m in GROUP_RE.finditer(name):
        body = m.group(1)[1:-1].strip()
        square = m.group(1)[0] == "["
        if square and FLAG_RE.match(body):
            flags.append(body)
        elif not square and body == "!":
            flags.append("!")
        elif not square and (codes := _region_of(body)) is not None:
            region = region or codes
        elif not square and (rev := _revision_of(body)) is not None:
            revision = revision or rev
        elif not square and (_is_language_list(body) or COUNT_RE.match(body)):
            pass
        else:
            continue
        pieces.append(m.span())
    kept, at = [], 0
    for start, end in pieces:
        kept.append(name[at:start])
        at = end
    kept.append(name[at:])
    title = re.sub(r"\s{2,}", " ", "".join(kept)).strip(" -_")
    return ParsedName(title or name, region, revision, tuple(flags), dump_status_of(tuple(flags)))


def region_from_header(country: str) -> str:
    """The region code for a header country byte, "" when the byte is not a country (Gateway 64, beta, unreadable)."""
    return tables()["header_country"].get(country.upper(), "") if country else ""


def typed_fields(raw_name: str, header_country: str, header_revision: int) -> dict:
    """The `LibraryEntry` fields a display name and a ROM header give: the clean title, the region (header first, then
    the name), the revision and the dump status."""
    p = parse(raw_name)
    header = region_from_header(header_country)
    region, source = (header, "header") if header else (("MULTI" if "/" in p.region_tag else p.region_tag), "name") if p.region_tag else ("", "")
    label = p.revision_tag or (f"v1.{header_revision}" if header_revision > 0 else "")
    return {"title": p.title, "title_raw": raw_name, "region": region, "region_source": source, "region_tag": p.region_tag,
            "revision_tag": p.revision_tag, "revision_label": label, "dump_status": p.dump_status, "dump_tags": list(p.dump_tags)}


def summarize(entries) -> dict:
    """Counts for the build log: where each region came from, the ROMs whose header and file name disagree (by
    12-hex id only), the dump statuses and the revision labels."""
    from collections import Counter
    mismatched = sorted(e.id for e in entries if e.region_source == "header" and e.region_tag and e.region not in e.region_tag.split("/"))
    return {"region_source": dict(sorted(Counter(e.region_source or "none" for e in entries).items())),
            "regions": dict(sorted(Counter(e.region or "unknown" for e in entries).items())),
            "mismatched": mismatched,
            "dump_status": dict(sorted(Counter(e.dump_status for e in entries).items())),
            "with_revision": sum(1 for e in entries if e.revision_label)}
