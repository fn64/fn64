"""Cohorts: the ledger's per-ROM checklist for a small set of ROMs, and the impact queue that ranks blocking signatures.

The ledger lane writes two kinds of file into `<ledger dir>/cohort/` and the grid only reads them:

    cohort-<N>.json     fn64.corpus-cohort.v1: {"name", "generated_at", "fn64_sha"?, "roms": [{"rom", "checks", "vi_rate_pct"?,
                        "evidence"?, "signatures"?}]}. `rom` is the 12-hex ROM id or the 64-hex ledger key; `checks` maps
                        each name in CHECKS to true, false or null (not measured). A signature is a string as
                        tools/corpus-ledger/signature.py writes it (no titles, hashes or host paths), or an object
                        {"signature", "impact_rank"?, "roms_unblocked"?, "owner"?} as of `generated_at`. Keys this module does
                        not know are ignored: the ledger carries its own selection notes in the same file.
    impact-queue.json   fn64.corpus-impact-queue.v1: {"generated_at", "queue": [{"rank", "signature", "roms"}]}, read from
                        `<ledger dir>/nightly/` (the nightly rewrites it) and, when that is absent, from `cohort/`.

A check the file omits or sets to null is "unknown", never a pass. `full_speed` is the one derived value: when it is
null and `vi_rate_pct` is a number, it passes at 100 or more. A file that does not parse is reported in `problems`
and left out, so the grid says so instead of showing a half-read cohort. "Manually verified" is not here: it is a person's
verdict and lives in the reel's approvals.jsonl (approvals.ApprovalStore.verified).
"""
from __future__ import annotations

import json
import re
from dataclasses import dataclass, field
from pathlib import Path

COHORT_SCHEMA = "fn64.corpus-cohort.v1"
QUEUE_SCHEMA = "fn64.corpus-impact-queue.v1"
QUEUE_FILE = "impact-queue.json"
COHORT_FILE_RE = re.compile(r"cohort-[A-Za-z0-9_.-]+\.json")
ID_RE = re.compile(r"[0-9a-f]{12}")
KEY_RE = re.compile(r"[0-9a-f]{64}")
FULL_SPEED_PCT = 100.0
CHECKS = (
    ("boots", "boots"),
    ("in_game", "in-game"),
    ("play_10min", "10-min play, no hang"),
    ("full_speed", "full speed (VI ≥ 100%)"),
    ("audio_correct", "audio correct"),
    ("saves_persist", "saves persist"),
)
CHECK_IDS = tuple(c for c, _ in CHECKS)


class CohortError(ValueError):
    pass


@dataclass(frozen=True)
class CohortRom:
    checks: dict[str, bool | None]
    vi_rate_pct: float | None = None
    evidence: dict[str, str] = field(default_factory=dict)
    signatures: tuple[dict, ...] = ()  # {"signature", "rank", "roms", "owner"}: the last three as the cohort file gave them, else None
    derived: tuple[str, ...] = ()

    def to_dict(self) -> dict:
        return {"checks": self.checks, "vi_rate_pct": self.vi_rate_pct, "evidence": self.evidence,
                "signatures": list(self.signatures), "derived": list(self.derived)}


@dataclass(frozen=True)
class Cohort:
    name: str
    generated_at: str
    fn64_sha: str
    roms: dict[str, CohortRom]


def _expect(ok: bool, message: str) -> None:
    if not ok:
        raise CohortError(message)


def _is_number(v) -> bool:
    return isinstance(v, (int, float)) and not isinstance(v, bool)


def rom_id(value) -> str:
    _expect(isinstance(value, str) and (ID_RE.fullmatch(value) or KEY_RE.fullmatch(value)) is not None,
            "rom must be a 12-hex id or a 64-hex key")
    return value[:12]


def _count(v) -> bool:
    return v is None or (isinstance(v, int) and not isinstance(v, bool))


def parse_signatures(rid: str, raw) -> tuple[dict, ...]:
    _expect(isinstance(raw, list), f"{rid}: signatures must be a list")
    out: dict[str, dict] = {}
    for item in raw:
        if isinstance(item, str):
            item = {"signature": item}
        _expect(isinstance(item, dict) and isinstance(item.get("signature"), str) and item["signature"], f"{rid}: a signature must be a string or an object with a signature")
        _expect(_count(item.get("impact_rank")) and _count(item.get("roms_unblocked")), f"{rid}: impact_rank and roms_unblocked must be counts")
        owner = item.get("owner")
        _expect(owner is None or isinstance(owner, str), f"{rid}: owner must be text")
        out.setdefault(item["signature"], {"signature": item["signature"], "rank": item.get("impact_rank"), "roms": item.get("roms_unblocked"), "owner": owner})
    return tuple(out.values())


def parse_rom(entry: dict) -> tuple[str, CohortRom]:
    _expect(isinstance(entry, dict), "a roms entry must be an object")
    rid = rom_id(entry.get("rom"))
    raw = entry.get("checks", {})
    _expect(isinstance(raw, dict), f"{rid}: checks must be an object")
    unknown = sorted(set(raw) - set(CHECK_IDS))
    _expect(not unknown, f"{rid}: unknown check {unknown[0] if unknown else ''}")
    for name, value in raw.items():
        _expect(value is None or isinstance(value, bool), f"{rid}: check {name} must be true, false or null")
    checks: dict[str, bool | None] = {c: raw.get(c) for c in CHECK_IDS}
    vi = entry.get("vi_rate_pct")
    _expect(vi is None or _is_number(vi), f"{rid}: vi_rate_pct must be a number or null")
    derived: list[str] = []
    if checks["full_speed"] is None and vi is not None:
        checks["full_speed"] = vi >= FULL_SPEED_PCT
        derived.append("full_speed")
    evidence = entry.get("evidence", {})
    _expect(isinstance(evidence, dict) and all(k in CHECK_IDS and isinstance(v, str) for k, v in evidence.items()),
            f"{rid}: evidence must map check names to text")
    return rid, CohortRom(checks, None if vi is None else float(vi), dict(evidence), parse_signatures(rid, entry.get("signatures", [])), tuple(derived))


def parse_cohort(data: dict, file_stem: str) -> Cohort:
    _expect(isinstance(data, dict) and data.get("schema") == COHORT_SCHEMA, f"schema must be {COHORT_SCHEMA}")
    roms: dict[str, CohortRom] = {}
    _expect(isinstance(data.get("roms"), list), "roms must be a list")
    for entry in data["roms"]:
        rid, rom = parse_rom(entry)
        _expect(rid not in roms, f"{rid} is listed twice")
        roms[rid] = rom
    name = data.get("name", file_stem)
    _expect(isinstance(name, str) and name, "name must be text")
    return Cohort(name, str(data.get("generated_at") or ""), str(data.get("fn64_sha") or ""), roms)


def parse_queue(data: dict) -> dict:
    _expect(isinstance(data, dict) and data.get("schema") == QUEUE_SCHEMA, f"schema must be {QUEUE_SCHEMA}")
    _expect(isinstance(data.get("queue"), list), "queue must be a list")
    ranks: dict[str, dict] = {}
    for item in data["queue"]:
        _expect(isinstance(item, dict) and isinstance(item.get("signature"), str) and item["signature"], "a queue item needs a signature")
        _expect(isinstance(item.get("rank"), int) and not isinstance(item["rank"], bool) and item["rank"] >= 1, f"rank of {item['signature'][:40]!r} must be a positive integer")
        _expect(item.get("roms") is None or (isinstance(item["roms"], int) and not isinstance(item["roms"], bool)), "roms must be a count")
        _expect(item["signature"] not in ranks, "a signature is queued twice")
        ranks[item["signature"]] = {"rank": item["rank"], "roms": item.get("roms")}
    return {"generated_at": str(data.get("generated_at") or ""), "ranks": ranks}


def _read(path: Path) -> dict:
    try:
        return json.loads(path.read_text())
    except json.JSONDecodeError as err:
        raise CohortError(f"not JSON: {err}") from err


def payload(directory: Path) -> dict:
    """What `/api/cohort` serves: every readable cohort, the queue, and one problem line per file that did not parse."""
    out: dict = {"checks": [{"id": c, "label": label} for c, label in CHECKS], "cohorts": [], "queue": None, "problems": []}
    for path in sorted(p for p in (directory.iterdir() if directory.is_dir() else []) if COHORT_FILE_RE.fullmatch(p.name)):
        try:
            cohort = parse_cohort(_read(path), path.stem)
        except (CohortError, OSError) as err:
            out["problems"].append({"file": path.name, "error": str(err)})
            continue
        out["cohorts"].append({"name": cohort.name, "file": path.name, "generated_at": cohort.generated_at, "fn64_sha": cohort.fn64_sha,
                               "roms": {rid: rom.to_dict() for rid, rom in cohort.roms.items()}})
    queue = next((p for p in (directory.parent / "nightly" / QUEUE_FILE, directory / QUEUE_FILE) if p.is_file()), None)
    if queue is not None:
        try:
            out["queue"] = parse_queue(_read(queue))
        except (CohortError, OSError) as err:
            out["problems"].append({"file": QUEUE_FILE, "error": str(err)})
    return out
