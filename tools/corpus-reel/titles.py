"""Title-frame labels: what a person decided about each ROM's title screen in the grid's review.

A label ties one ROM to the frame the person confirmed as its title screen, or says none of the offered
candidates was one. Labels append to `<root>/titles.jsonl` (`fn64.corpus-reel.title-label.v1`) as `label`
and `clear` events and are never edited; the latest event per ROM is its label. Each label records the
automatic confidence, score and candidate list the person saw, so `grid.py calibrate` can measure how often
a confidence level was right. A confirmation also approves the frame (an entry in `approvals.jsonl`), and
the label points at that approval. Private and local; none of it is for git.

    confirmed  the top candidate was the title screen (the T key)
    picked     the title screen was another candidate (the 1, 2 or 3 key)
    none       no offered candidate was the title screen (the 0 key)
"""
from __future__ import annotations

import re
import secrets
import sys
from dataclasses import asdict, dataclass
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import library  # noqa: E402
from library import EventLog, now_iso  # noqa: E402

TITLE_SCHEMA = "fn64.corpus-reel.title-label.v1"
RESULTS = ("confirmed", "picked", "none")
CONFIDENCES = ("high", "medium", "low")
LABEL_ID_RE = re.compile(r"title-[0-9a-f]{8}")


class TitleError(ValueError):
    pass


@dataclass(frozen=True)
class TitleLabel:
    id: str
    rom_sha12: str
    result: str
    frame: str | None  # the confirmed or picked frame; None for `none`
    rank: int | None  # 1 to 3: its place in the candidate list the person saw
    confidence: str | None  # the automatic confidence at the time
    score: float | None  # the confirmed candidate's automatic score
    candidates: list[str]  # the frames offered, best first
    approval_id: str | None  # the approval the confirmation made or reused
    labelled_at: str

    def to_dict(self) -> dict:
        return asdict(self)

    @classmethod
    def from_dict(cls, d: dict) -> TitleLabel:
        fields = set(cls.__dataclass_fields__)
        if set(d) != fields:
            raise TitleError(f"title label fields are {sorted(set(d) ^ fields)} off")
        picked = d["result"] in ("confirmed", "picked")
        checks = (
            (isinstance(d["id"], str) and LABEL_ID_RE.fullmatch(d["id"]), "bad title label id"),
            (isinstance(d["rom_sha12"], str) and library.ID_RE.fullmatch(d["rom_sha12"]), "rom_sha12 must be 12 hex characters"),
            (d["result"] in RESULTS, f"result must be one of {', '.join(RESULTS)}"),
            (picked == (isinstance(d["frame"], str) and bool(d["frame"])), "a confirmed or picked label names its frame and a none label has none"),
            (d["rank"] is None or (isinstance(d["rank"], int) and not isinstance(d["rank"], bool) and 1 <= d["rank"] <= 3), "rank must be 1 to 3"),
            (d["confidence"] is None or d["confidence"] in CONFIDENCES, "confidence must be high, medium, low or null"),
            (isinstance(d["candidates"], list) and all(isinstance(c, str) for c in d["candidates"]), "candidates must be a list of frame names"),
        )
        for ok, message in checks:
            if not ok:
                raise TitleError(message)
        return cls(**d)


def new_id() -> str:
    return "title-" + secrets.token_hex(4)


class TitleStore:
    def __init__(self, path: Path):
        self.log = EventLog(path)

    def current(self) -> dict[str, TitleLabel]:
        out: dict[str, TitleLabel] = {}
        for event in self.log.read():
            if event.get("schema") != TITLE_SCHEMA:
                raise TitleError(f"title log event has schema {event.get('schema')!r}")
            if event.get("op") == "label":
                label = TitleLabel.from_dict(event["label"])
                out[label.rom_sha12] = label
            elif event.get("op") == "clear":
                out.pop(str(event.get("rom_sha12")), None)
            else:
                raise TitleError(f"title log has unknown op {event.get('op')!r}")
        return out

    def label(self, fields: dict) -> TitleLabel:
        label = TitleLabel.from_dict({**fields, "id": new_id(), "labelled_at": now_iso()})
        self.log.append({"schema": TITLE_SCHEMA, "op": "label", "ts": label.labelled_at, "label": label.to_dict()})
        return label

    def clear(self, rom_sha12: str) -> None:
        if rom_sha12 not in self.current():
            raise TitleError("that ROM has no title label")
        self.log.append({"schema": TITLE_SCHEMA, "op": "clear", "ts": now_iso(), "rom_sha12": rom_sha12})
