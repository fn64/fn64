"""Frame approvals: a person approves a frame as it is, and the grid notices when it later changes.

An approval ties one frame of one ROM (`rom_sha12`, frame name) to the exact bytes of that frame's
image, a small perceptual hash, the capture it came from, the fn64 commit that capture ran at, and the
Stage D tier at the time. Approvals append to `<root>/approvals.jsonl` (default
`~/.local/state/pm/fn64-corpus-audit/reel/`) as `approve` and `revoke` events; a line is never edited.
The status of each approval is derived from the log:

    approved    the latest approval of that ROM and frame, not revoked
    superseded  a later approval of the same ROM and frame replaced it
    revoked     a `revoke` event withdrew it

`verify` and `unverify` events are a different thing: a person's whole-ROM verdict for the cohort checklist ("Manually
verified"), tied to the ROM id and not to a frame. They never change an approval's status; `verified()` reads them.

The approved image is copied to `<root>/approvals/<id>.jpg`, so the grid can show it beside the
current frame after the library's own image has changed. Private and local; none of it is for git.
"""
from __future__ import annotations

import re
import secrets
import subprocess
from dataclasses import asdict, dataclass
from pathlib import Path

import library
from library import EventLog, now_iso

APPROVAL_SCHEMA = "fn64.corpus-reel.approval.v1"
STATUSES = ("approved", "superseded", "revoked")
VERIFY_OPS = ("verify", "unverify")
APPROVAL_ID_RE = re.compile(r"appr-[0-9a-f]{8}")
HASH_COLS, HASH_ROWS = 9, 8


class ApprovalError(ValueError):
    pass


@dataclass(frozen=True)
class Approval:
    id: str
    rom_sha12: str
    capture: str
    fn64_sha: str | None
    frame: str
    field: int
    content_sha256: str  # of the exact bytes of the approved frame image
    phash: str  # 64-bit difference hash, 16 hex characters
    d_tier: str | None  # the Stage D tier when it was approved
    approved_at: str
    status: str

    def to_dict(self) -> dict:
        return asdict(self)

    @classmethod
    def from_dict(cls, d: dict) -> Approval:
        fields = set(cls.__dataclass_fields__)
        if set(d) != fields:
            raise ApprovalError(f"approval fields are {sorted(set(d) ^ fields)} off")
        checks = (
            (isinstance(d["id"], str) and APPROVAL_ID_RE.fullmatch(d["id"]), "bad approval id"),
            (isinstance(d["rom_sha12"], str) and library.ID_RE.fullmatch(d["rom_sha12"]), "rom_sha12 must be 12 hex characters"),
            (isinstance(d["content_sha256"], str) and re.fullmatch(r"[0-9a-f]{64}", d["content_sha256"]), "content_sha256 must be 64 hex characters"),
            (isinstance(d["phash"], str) and re.fullmatch(r"[0-9a-f]{16}", d["phash"]), "phash must be 16 hex characters"),
            (isinstance(d["frame"], str) and re.fullmatch(r"[a-z]-[a-z0-9]{1,8}", d["frame"]), "bad frame name"),
            (isinstance(d["capture"], str) and d["capture"], "capture is required"),
            (isinstance(d["field"], int) and not isinstance(d["field"], bool), "field must be an integer"),
            (d["status"] in STATUSES, f"status must be one of {', '.join(STATUSES)}"),
        )
        for ok, message in checks:
            if not ok:
                raise ApprovalError(message)
        return cls(**d)


def new_id() -> str:
    return "appr-" + secrets.token_hex(4)


class ApprovalStore:
    def __init__(self, path: Path):
        self.log = EventLog(path)

    def current(self) -> list[Approval]:
        """Every approval ever made, oldest first, with its derived status."""
        records: dict[str, Approval] = {}
        for event in self.log.read():
            if event.get("schema") != APPROVAL_SCHEMA:
                raise ApprovalError(f"approval log event has schema {event.get('schema')!r}")
            op = event.get("op")
            if op == "approve":
                new = Approval.from_dict({**event["approval"], "status": "approved"})
                if new.id in records:
                    raise ApprovalError(f"approval log approves {new.id} twice")
                for old in list(records.values()):
                    if old.status == "approved" and (old.rom_sha12, old.frame) == (new.rom_sha12, new.frame):
                        records[old.id] = Approval(**{**old.to_dict(), "status": "superseded"})
                records[new.id] = new
            elif op == "revoke":
                old = records.get(event.get("id"))
                if old is None or old.status != "approved":
                    raise ApprovalError("approval log revokes an approval that is not approved")
                records[old.id] = Approval(**{**old.to_dict(), "status": "revoked"})
            elif op not in VERIFY_OPS:
                raise ApprovalError(f"approval log has unknown op {op!r}")
        return list(records.values())

    def verified(self) -> dict[str, str]:
        """ROM id -> when a person marked it verified (the cohort checklist's "Manually verified"); the latest verify or unverify wins."""
        out: dict[str, str] = {}
        for event in self.log.read():
            if event.get("schema") != APPROVAL_SCHEMA:
                raise ApprovalError(f"approval log event has schema {event.get('schema')!r}")
            if event.get("op") in VERIFY_OPS:
                rom = event.get("rom_sha12")
                if not (isinstance(rom, str) and library.ID_RE.fullmatch(rom)):
                    raise ApprovalError("approval log has a verify event without a 12-hex rom_sha12")
                if event["op"] == "verify":
                    out[rom] = event["ts"]
                else:
                    out.pop(rom, None)
        return out

    def set_verified(self, rom: str, verified: bool) -> None:
        if not library.ID_RE.fullmatch(rom):
            raise ApprovalError("rom must be a 12-hex id")
        self.log.append({"schema": APPROVAL_SCHEMA, "op": "verify" if verified else "unverify", "ts": now_iso(), "rom_sha12": rom})

    def approve(self, approval_id: str, fields: dict) -> Approval:
        approval = Approval.from_dict({**fields, "id": approval_id, "approved_at": now_iso(), "status": "approved"})
        self.log.append({"schema": APPROVAL_SCHEMA, "op": "approve", "ts": approval.approved_at, "approval": approval.to_dict()})
        return approval

    def revoke(self, approval_id: str) -> None:
        match = next((a for a in self.current() if a.id == approval_id), None)
        if match is None or match.status != "approved":
            raise ApprovalError(f"{approval_id} is not an approved approval")
        self.log.append({"schema": APPROVAL_SCHEMA, "op": "revoke", "ts": now_iso(), "id": approval_id})


# --- perceptual hash ------------------------------------------------------------------------------

def dhash(gray: bytes) -> str:
    """A 64-bit difference hash of a 9 by 8 grayscale image: one bit per row and neighbouring pair,
    set when the left pixel is brighter. Returned as 16 hex characters."""
    if len(gray) != HASH_COLS * HASH_ROWS:
        raise ApprovalError(f"dhash needs {HASH_COLS * HASH_ROWS} grayscale bytes, got {len(gray)}")
    bits = 0
    for row in range(HASH_ROWS):
        for col in range(HASH_COLS - 1):
            bits = (bits << 1) | (gray[row * HASH_COLS + col] > gray[row * HASH_COLS + col + 1])
    return f"{bits:016x}"


def hamming(a: str, b: str) -> int:
    return (int(a, 16) ^ int(b, 16)).bit_count()


def gray_cmd(ffmpeg: str, src: Path) -> list[str]:
    return [ffmpeg, "-v", "error", "-i", str(src), "-frames:v", "1", "-vf",
            f"scale={HASH_COLS}:{HASH_ROWS}:flags=area,format=gray", "-f", "rawvideo", "-"]


def image_phash(ffmpeg: str, src: Path) -> str:
    run = subprocess.run(["nice", "-n", "10", *gray_cmd(ffmpeg, src)], capture_output=True, timeout=60)
    if run.returncode != 0:
        raise ApprovalError(f"could not hash {src.name}: {run.stderr.decode(errors='replace').strip()[-200:]}")
    return dhash(run.stdout)
