#!/usr/bin/env python3
"""Pin annotations on grid frames: typed records, an append-only log, crops, and the triage export.

    pins.py export [--kind K] [--status S] [--out FILE] [--root DIR]
    reel.py pins export --kind visual_bug --status open      (the same command)

A pin marks a point on one frame of one capture and says what a person saw there:

    press       a controller button to press, optionally after N seconds or when this screen shows
    expect      text or a pattern to look for; an optional drag-box region is cropped and kept
    visual_bug  a category and a severity
    note        free text

Pins append to `<root>/pins.jsonl` (default `~/.local/state/pm/fn64-corpus-audit/reel/`): create,
update and delete events; the current pins are the fold of the log, parsed into the typed records below.
Crops go under `<root>/pins/crops/`. Pins can hold on-screen text and titles, so none of this is for git.
Press and expect pins are test-harness hints; nothing here feeds Stage D.
"""
from __future__ import annotations

import argparse
import json
import re
import secrets
import subprocess
import sys
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Union

sys.path.insert(0, str(Path(__file__).resolve().parent))
import library  # noqa: E402
from library import EventLog, LibraryEntry, now_iso  # noqa: E402

PIN_SCHEMA = "fn64.corpus-reel.pin.v1"
QUEUE_SCHEMA = "fn64.corpus-reel.triage-queue.v1"
KINDS = ("press", "expect", "visual_bug", "note")
STATUSES = ("open", "routed", "resolved")
BUTTONS = ("A", "B", "Z", "Start", "D-up", "D-down", "D-left", "D-right", "C-up", "C-down", "C-left", "C-right",
           "L", "R", "Stick-up", "Stick-down", "Stick-left", "Stick-right")
CATEGORIES = ("wrong-colour", "missing-texture", "garbled-geometry", "black-or-flicker", "wrong-size-or-position", "other")
SEVERITIES = ("low", "medium", "high")
TEXT_LIMIT = 2000
MAX_AFTER_S = 3600.0
PIN_ID_RE = re.compile(r"pin-[0-9a-f]{8}")
UPDATABLE = ("x", "y", "payload", "status")


class PinError(ValueError):
    pass


def _check(cond: bool, message: str) -> None:
    if not cond:
        raise PinError(message)


def _unit(value, name: str) -> float:
    _check(isinstance(value, (int, float)) and not isinstance(value, bool) and 0.0 <= value <= 1.0, f"{name} must be a number from 0 to 1")
    return float(value)


def _text(value, name: str, required: bool = False) -> str:
    _check(isinstance(value, str) and len(value) <= TEXT_LIMIT, f"{name} must be text of at most {TEXT_LIMIT} characters")
    value = value.strip()
    _check(bool(value) or not required, f"{name} is required")
    return value


def _exact_keys(data, allowed: set[str], what: str) -> None:
    _check(isinstance(data, dict), f"{what} must be an object")
    extra = sorted(set(data) - allowed)
    _check(not extra, f"{what} has unknown field {extra[0] if extra else ''}")


@dataclass(frozen=True)
class Region:
    x0: float
    y0: float
    x1: float
    y1: float

    @classmethod
    def parse(cls, data) -> Region:
        _exact_keys(data, {"x0", "y0", "x1", "y1"}, "region")
        r = cls(*(_unit(data.get(k), k) for k in ("x0", "y0", "x1", "y1")))
        _check(r.x0 < r.x1 and r.y0 < r.y1, "region must have positive width and height")
        return r


@dataclass(frozen=True)
class PressPayload:
    button: str
    after_s: float | None
    when_screen_shows: bool

    @classmethod
    def parse(cls, d: dict) -> PressPayload:
        _exact_keys(d, {"button", "after_s", "when_screen_shows"}, "press payload")
        _check(d.get("button") in BUTTONS, f"button must be one of {', '.join(BUTTONS)}")
        after = d.get("after_s")
        _check(after is None or (isinstance(after, (int, float)) and not isinstance(after, bool) and 0 <= after <= MAX_AFTER_S),
               f"after_s must be empty or 0 to {MAX_AFTER_S:g}")
        when = d.get("when_screen_shows", False)
        _check(isinstance(when, bool), "when_screen_shows must be true or false")
        return cls(d["button"], None if after is None else float(after), when)


@dataclass(frozen=True)
class ExpectPayload:
    text: str
    region: Region | None
    crop: str | None  # path of the kept crop, relative to the library root

    @classmethod
    def parse(cls, d: dict) -> ExpectPayload:
        _exact_keys(d, {"text", "region", "crop"}, "expect payload")
        region = d.get("region")
        crop = d.get("crop")
        _check(crop is None or (isinstance(crop, str) and re.fullmatch(r"pins/crops/pin-[0-9a-f]{8}\.jpg", crop) is not None), "crop is not a pin crop path")
        _check(region is not None or crop is None, "a crop needs a region")
        return cls(_text(d.get("text", ""), "text", required=True), None if region is None else Region.parse(region), crop)


@dataclass(frozen=True)
class VisualBugPayload:
    category: str
    severity: str
    note: str

    @classmethod
    def parse(cls, d: dict) -> VisualBugPayload:
        _exact_keys(d, {"category", "severity", "note"}, "visual_bug payload")
        _check(d.get("category") in CATEGORIES, f"category must be one of {', '.join(CATEGORIES)}")
        _check(d.get("severity") in SEVERITIES, f"severity must be one of {', '.join(SEVERITIES)}")
        return cls(d["category"], d["severity"], _text(d.get("note", ""), "note"))


@dataclass(frozen=True)
class NotePayload:
    text: str

    @classmethod
    def parse(cls, d: dict) -> NotePayload:
        _exact_keys(d, {"text"}, "note payload")
        return cls(_text(d.get("text", ""), "text", required=True))


Payload = Union[PressPayload, ExpectPayload, VisualBugPayload, NotePayload]
PAYLOADS = {"press": PressPayload, "expect": ExpectPayload, "visual_bug": VisualBugPayload, "note": NotePayload}


@dataclass(frozen=True)
class Pin:
    id: str
    rom_sha12: str
    capture: str  # the capture key (run directory) of the frame
    frame: str  # frame name in the library entry
    field: int  # VI field of the frame
    x: float  # normalized, 0 to 1 across the frame
    y: float
    kind: str
    payload: Payload
    created_at: str
    status: str

    def to_dict(self) -> dict:
        return asdict(self)

    @classmethod
    def from_dict(cls, d: dict) -> Pin:
        _exact_keys(d, {f for f in cls.__dataclass_fields__}, "pin")
        _check(isinstance(d.get("id"), str) and PIN_ID_RE.fullmatch(d["id"]) is not None, "bad pin id")
        _check(isinstance(d.get("rom_sha12"), str) and library.ID_RE.fullmatch(d["rom_sha12"]) is not None, "rom_sha12 must be 12 hex characters")
        _check(isinstance(d.get("capture"), str) and d["capture"], "capture is required")
        _check(isinstance(d.get("frame"), str) and re.fullmatch(r"[a-z]-[a-z0-9]{1,8}", d["frame"]) is not None, "bad frame name")
        _check(isinstance(d.get("field"), int) and not isinstance(d["field"], bool) and d["field"] >= -1, "field must be an integer")
        _check(d.get("kind") in KINDS, f"kind must be one of {', '.join(KINDS)}")
        _check(d.get("status") in STATUSES, f"status must be one of {', '.join(STATUSES)}")
        _check(isinstance(d.get("created_at"), str) and d["created_at"], "created_at is required")
        return cls(d["id"], d["rom_sha12"], d["capture"], d["frame"], d["field"], _unit(d.get("x"), "x"), _unit(d.get("y"), "y"),
                   d["kind"], PAYLOADS[d["kind"]].parse(d.get("payload")), d["created_at"], d["status"])


def new_id() -> str:
    return "pin-" + secrets.token_hex(4)


class PinStore:
    """The pin log: events in, typed pins out."""

    def __init__(self, path: Path):
        self.log = EventLog(path)

    def current(self) -> dict[str, Pin]:
        pins: dict[str, Pin] = {}
        for event in self.log.read():
            _check(event.get("schema") == PIN_SCHEMA, f"pin log event has schema {event.get('schema')!r}")
            op = event.get("op")
            if op == "create":
                pin = Pin.from_dict(event["pin"])
                _check(pin.id not in pins, f"pin log creates {pin.id} twice")
                pins[pin.id] = pin
            elif op == "update":
                _check(event.get("id") in pins, "pin log updates an unknown pin")
                pins[event["id"]] = merge(pins[event["id"]], event["changes"])
            elif op == "delete":
                _check(event.get("id") in pins, "pin log deletes an unknown pin")
                del pins[event["id"]]
            else:
                raise PinError(f"pin log has unknown op {op!r}")
        return pins

    def create(self, pin_id: str, fields: dict) -> Pin:
        pin = Pin.from_dict({**fields, "id": pin_id, "created_at": now_iso(), "status": "open"})
        _check(pin_id not in self.current(), "pin id already exists")
        self.log.append({"schema": PIN_SCHEMA, "op": "create", "ts": pin.created_at, "pin": pin.to_dict()})
        return pin

    def update(self, pin_id: str, changes: dict) -> Pin:
        _check(isinstance(changes, dict) and changes, "changes must be a non-empty object")
        pin = merge(self.current().get(pin_id) or _missing(pin_id), changes)
        self.log.append({"schema": PIN_SCHEMA, "op": "update", "ts": now_iso(), "id": pin_id, "changes": changes})
        return pin

    def delete(self, pin_id: str) -> None:
        _check(pin_id in self.current(), f"no pin {pin_id}")
        self.log.append({"schema": PIN_SCHEMA, "op": "delete", "ts": now_iso(), "id": pin_id})


def _missing(pin_id: str):
    raise PinError(f"no pin {pin_id}")


def merge(pin: Pin, changes: dict) -> Pin:
    """The pin with `changes` applied and the result re-parsed: kind, frame and ids never change."""
    _exact_keys(changes, set(UPDATABLE), "changes")
    return Pin.from_dict({**pin.to_dict(), **changes})


# --- crops ----------------------------------------------------------------------------------------

def crop_cmd(ffmpeg: str, src: Path, region: Region, dst: Path) -> list[str]:
    w, h = region.x1 - region.x0, region.y1 - region.y0
    box = f"crop=iw*{w:.5f}:ih*{h:.5f}:iw*{region.x0:.5f}:ih*{region.y0:.5f}"
    return [ffmpeg, "-v", "error", "-y", "-i", str(src), "-vf", box, "-frames:v", "1", "-q:v", "3", str(dst)]


def make_crop(ffmpeg: str, src: Path, region: Region, dst: Path) -> None:
    """Crop `region` out of the frame image `src` into `dst` (a private file)."""
    library.store.private_dir(dst.parent)
    tmp = dst.with_name(f".{dst.stem}.part.jpg")
    run = subprocess.run(["nice", "-n", "10", *crop_cmd(ffmpeg, src, region, tmp)], capture_output=True, text=True, timeout=120)
    if run.returncode != 0 or not tmp.is_file() or tmp.stat().st_size == 0:
        tmp.unlink(missing_ok=True)
        raise PinError(f"could not crop the region: {run.stderr.strip()[-200:]}")
    tmp.chmod(0o600)
    tmp.replace(dst)


# --- export ---------------------------------------------------------------------------------------

def export_queue(pins: list[Pin], entries: list[LibraryEntry], root: Path, kind: str | None, status: str | None) -> dict:
    """A triage queue: the matching pins, oldest first, each with the frame and crop paths and the
    ledger fields a triager starts from. Titles are left out."""
    by_id = {e.id: e for e in entries}
    items = []
    for pin in sorted(pins, key=lambda p: (p.created_at, p.id)):
        if (kind and pin.kind != kind) or (status and pin.status != status):
            continue
        entry = by_id.get(pin.rom_sha12)
        frame = entry.frame(pin.frame) if entry else None
        payload = asdict(pin.payload)
        crop = payload.get("crop")
        items.append({
            "pin": pin.id, "rom_sha12": pin.rom_sha12, "rom_key": entry.key if entry else None, "kind": pin.kind,
            "status": pin.status, "capture": pin.capture, "frame": pin.frame, "field": pin.field,
            "fn64_sha": frame.fn64_sha if frame else None, "x": pin.x, "y": pin.y, "payload": payload,
            "frame_path": str(root / frame.path) if frame else None, "crop_path": str(root / crop) if crop else None,
            "stages": entry.stages if entry else None, "d_tier": entry.d_tier if entry else None,
            "blocker": entry.blocker if entry else None, "created_at": pin.created_at,
        })
    return {"schema": QUEUE_SCHEMA, "generated_at": now_iso(), "root": str(root), "filter": {"kind": kind, "status": status},
            "items": items}


def cmd_export(args) -> int:
    root = Path(args.root)
    queue = export_queue(list(PinStore(root / "pins.jsonl").current().values()), library.read_library(root), root, args.kind, args.status)
    out = Path(args.out) if args.out else root / "triage" / f"pins-{args.kind or 'all'}-{args.status or 'all'}.json"
    library.store.private_dir(out.parent)
    library.store.write_private(out, json.dumps(queue, indent=1, sort_keys=True) + "\n")
    print(f"{len(queue['items'])} pins -> {out}")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    ex = sub.add_parser("export", help="write a triage queue file of the matching pins")
    ex.add_argument("--root", default=str(library.DEFAULT_ROOT))
    ex.add_argument("--kind", choices=KINDS)
    ex.add_argument("--status", choices=STATUSES)
    ex.add_argument("--out", help="default: <root>/triage/pins-<kind>-<status>.json")
    ex.set_defaults(fn=cmd_export)
    args = ap.parse_args(argv)
    return args.fn(args)


if __name__ == "__main__":
    sys.exit(main())
