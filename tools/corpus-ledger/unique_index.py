"""Project a validated private index to one entry per normalized ROM key."""
from __future__ import annotations

import re
from collections.abc import Mapping
from copy import deepcopy
from dataclasses import dataclass

HEX64 = re.compile(r"[0-9a-f]{64}")


@dataclass(frozen=True)
class IndexMember:
    position: int
    entry: dict
    order: str


@dataclass(frozen=True)
class IndexGroup:
    selected_sha256: str
    members: tuple[IndexMember, ...]


def project_index(
    index: dict,
    measurements: Mapping[str, tuple[str, str] | list[str]],
) -> tuple[dict, dict[str, IndexGroup]]:
    """Return the new index and all original entries grouped by normalized key.

    Measurements map each index sha256 to (normalized sha256, measured order).
    The caller verifies the files and ledger aliases. Members retain their
    original positions and metadata so the caller can reconstruct the index.
    """
    if not isinstance(index, dict) or not isinstance(index.get("entries"), list):
        raise ValueError("expected an index object with an entries list")
    entries = index["entries"]
    indexed: set[str] = set()
    for entry in entries:
        if not isinstance(entry, dict):
            raise ValueError("expected an index entry object")
        raw, path = entry.get("sha256"), entry.get("path")
        if not isinstance(raw, str) or not HEX64.fullmatch(raw):
            raise ValueError("invalid index sha256")
        if raw in indexed:
            raise ValueError("duplicate index sha256")
        if not isinstance(path, str) or not path or "\0" in path or type(entry.get("is_new")) is not bool:
            raise ValueError("expected an index path and a boolean is_new flag")
        if "in_compat_33" in entry and type(entry["in_compat_33"]) is not bool:
            raise ValueError("expected a boolean in_compat_33 flag")
        indexed.add(raw)

    new_count = sum(entry["is_new"] for entry in entries)
    counts = {"total": len(entries), "prev_222": len(entries) - new_count, "newly_added": new_count}
    for field, expected in counts.items():
        if type(index.get(field)) is not int or index[field] != expected:
            raise ValueError(f"index {field} does not match entries")

    if not isinstance(measurements, Mapping) or measurements.keys() != indexed:
        raise ValueError("measurements must cover exactly the index keys")
    groups: dict[str, list[IndexMember]] = {}
    by_path: dict[str, tuple[str, str]] = {}
    for position, entry in enumerate(entries):
        raw, path = entry["sha256"], entry["path"]
        measurement = measurements[raw]
        if not isinstance(measurement, (tuple, list)) or len(measurement) != 2:
            raise ValueError("expected a normalized sha256 and measured byte order")
        key, order = measurement
        if not isinstance(key, str) or not HEX64.fullmatch(key) or order not in ("z64", "n64", "v64"):
            raise ValueError("invalid normalized sha256 or measured byte order")
        if order == "z64" and key != raw:
            raise ValueError("big-endian index sha256 must match its normalized sha256")
        if by_path.setdefault(path, (key, order)) != (key, order):
            raise ValueError("one index path has conflicting measurements")
        groups.setdefault(key, []).append(IndexMember(position, deepcopy(entry), order))
    for key in groups.keys() & indexed:
        if measurements[key][0] != key:
            raise ValueError("normalized index keys must not alias elsewhere")

    selected: dict[int, dict] = {}
    receipts: dict[str, IndexGroup] = {}
    for key, members in groups.items():
        best = min(members, key=lambda member: (
            member.order != "z64",
            not member.entry["path"].lower().endswith(".z64"),
            # A swapped file can be indexed under both its on-disk and normalized keys.
            member.entry["sha256"] == key,
            member.entry["sha256"],
        ))
        winner = deepcopy(best.entry)
        winner["is_new"] = all(member.entry["is_new"] for member in members)
        if any("in_compat_33" in member.entry for member in members):
            winner["in_compat_33"] = any(member.entry.get("in_compat_33", False) for member in members)
        selected[best.position] = winner
        receipts[key] = IndexGroup(winner["sha256"], tuple(members))

    projected = deepcopy({field: value for field, value in index.items() if field != "entries"})
    projected_entries = [selected[position] for position in sorted(selected)]
    new_count = sum(entry["is_new"] for entry in projected_entries)
    projected.update(entries=projected_entries, total=len(projected_entries),
                     prev_222=len(projected_entries) - new_count, newly_added=new_count)
    return projected, receipts
