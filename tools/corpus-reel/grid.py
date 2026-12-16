#!/usr/bin/env python3
"""Private thumbnail grid of the whole corpus, with one-click human flags.

    grid.py build [--root DIR]      extract frames from existing captures, write library.json
    grid.py serve [--root DIR] [--port N] [--lan]
    grid.py status [--root DIR]     tile count and how many tiles lack a frame
    grid.py capture-missing --bin B capture live-VI ROMs that have no frame (then run `build` again)

The grid is a web UI over the library index (`library.py`): it reads `library.json` and `flags.jsonl`
and never touches the ledger or the captures. One tile per distinct ROM, labelled by its 12-hex sha
prefix; the title shows only in the enlarged view. Filters, a sort, a frame strip, and a flag button
with preset tags and a note. A flag click appends one event to `<root>/flags.jsonl` (the root
defaults to `~/.local/state/pm/fn64-corpus-audit/reel/`): the latest event per ROM wins and `clear`
withdraws it. Flags are human labels for the Stage D accuracy calibration.

Everything stays private. Frames, the index and flags live under the root (dirs 0700, files 0600),
the server binds 127.0.0.1 unless `--lan`, and every request needs the access token in `<root>/token`
(startup prints redacted URLs only).
"""
from __future__ import annotations

import argparse
import hashlib
import hmac
import http.server
import json
import os
import re
import secrets
import socket
import subprocess
import sys
import traceback
import threading
import urllib.parse
from http.cookies import SimpleCookie
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import analysis  # noqa: E402
import approvals  # noqa: E402
import audio  # noqa: E402
import cohort  # noqa: E402
import library  # noqa: E402
import titletrace  # noqa: E402
import pins  # noqa: E402
import screens  # noqa: E402
import titletags  # noqa: E402
from approvals import ApprovalError, ApprovalStore  # noqa: E402
from library import FlagError, FlagStore, FrameRef, LibraryEntry  # noqa: E402
from pins import PinError, PinStore  # noqa: E402
from titles import TitleError, TitleStore  # noqa: E402

store = library.store
DEFAULT_PORT = 8764
IMG_ROUTE = re.compile(r"/img/([0-9a-f]{%d})/([a-z]-[a-z0-9]{1,8})\.jpg" % library.ID_LEN)
FRAME_RE = re.compile(r"[a-z]-[a-z0-9]{1,8}")
CROP_ROUTE = re.compile(r"/crop/(pin-[0-9a-f]{8})\.jpg")
APPROVED_ROUTE = re.compile(r"/approved/(appr-[0-9a-f]{8})\.jpg")
MAX_BATCH = 400
TOKEN_IN_TEXT = re.compile(r"(?<![A-Za-z0-9_])k=[^&\s\"']+")


# --- server ---------------------------------------------------------------------------------------

def load_token(root: Path) -> str:
    path = root / "token"
    if path.is_file():
        return path.read_text(encoding="utf-8").strip()
    token = secrets.token_urlsafe(18)
    store.write_private(path, token + "\n")
    return token


AUTO_POSITION = {"bottom_half_blank": (0.5, 0.75)}


def auto_pins(entries: list[LibraryEntry]) -> list[dict]:
    """The analysis flags as pin-shaped records (`source: "auto"`, kind `auto`). They live in the library index,
    are recomputed by `build`, and are never written to the pin log, so a person's pins are never touched."""
    out = []
    for e in entries:
        for f in e.auto_flags:
            ref = e.frame(f["frame"])
            x, y = f.get("at") or AUTO_POSITION.get(f["flag"], (0.5, 0.5))
            out.append({"id": f"auto-{f['flag']}-{e.id}", "source": "auto", "rom_sha12": e.id, "capture": ref.source if ref else "",
                        "frame": f["frame"], "field": ref.field if ref else -1, "x": x, "y": y, "kind": "auto",
                        "payload": {"flag": f["flag"], "score": f["score"], "note": f["note"]}, "created_at": None, "status": "open"})
    return out


class App:
    def __init__(self, root: Path):
        self.root = store.private_dir(root)
        self.token = load_token(self.root)
        self.flags = FlagStore(self.root / "flags.jsonl")
        self.html = (HERE / "grid.html").read_bytes()
        self.pins = PinStore(self.root / "pins.jsonl")
        self.approvals = ApprovalStore(self.root / "approvals.jsonl")
        self.titles = TitleStore(self.root / "titles.jsonl")
        self.cohort_dir = Path(os.environ.get("FN64_COHORT_DIR", self.root.parent / "cohort"))
        self.ffmpeg = os.environ.get("FN64_REEL_FFMPEG", "ffmpeg")
        self._phashes: dict[tuple[str, int, int], str] = {}
        self._looks: dict[tuple, float | None] = {}
        self._similar: dict[str, list] = {}
        self._similar_stamp: tuple[int, int] | None = None
        self._vision: Path | None = None
        self._vision_tried = False
        self._entries: list[LibraryEntry] = []
        self._stamp: tuple[int, int] | None = None
        self._lock = threading.Lock()
        self._log_lock = threading.Lock()

    def redact(self, text: str) -> str:
        """Scrub `k=<...>` query params and the raw access token from log lines and error responses."""
        cleaned = TOKEN_IN_TEXT.sub("k=<token>", text)
        if self.token:
            cleaned = cleaned.replace(self.token, "<token>")
        return cleaned

    def log(self, text: str) -> None:
        """One line (or a traceback) appended to `<root>/serve.log`, a private file. Never put the token in `text`."""
        cleaned = self.redact(text)
        with self._log_lock:
            fd = os.open(self.root / "serve.log", os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
            with os.fdopen(fd, "a", encoding="utf-8") as f:
                f.write(f"{library.now_iso()} {cleaned.rstrip()}\n")

    def entries(self) -> list[LibraryEntry]:
        """The library index, re-read whenever `build` replaces it."""
        path = self.root / "library.json"
        with self._lock:
            stat = path.stat() if path.is_file() else None
            stamp = (stat.st_mtime_ns, stat.st_size) if stat else None
            if stamp is None or stamp != self._stamp:
                self._entries = library.read_library(self.root)
                self._stamp = stamp
            return self._entries

    def payload(self) -> dict:
        return {"tiles": library.with_flags(self.entries(), self.flags.current()), "tags": list(library.PRESET_TAGS),
                "generated_at": library.now_iso()}

    def set_flag(self, payload: dict) -> dict:
        entries = {e.key: e for e in self.entries()}
        rom = payload.get("rom")
        if rom not in entries:
            raise FlagError("unknown ROM")
        return self.flags.record(set(entries), payload, library.flag_context(entries[rom]))

    def frame_of(self, rom_sha12: str, frame: str) -> tuple[LibraryEntry, FrameRef]:
        entry = next((e for e in self.entries() if e.id == rom_sha12), None)
        ref = entry.frame(frame) if entry else None
        if entry is None or ref is None or not (self.root / ref.path).is_file():
            raise ValueError(f"no frame {frame} for {rom_sha12}")
        return entry, ref

    def entry_of(self, key: object) -> LibraryEntry:
        entry = next((e for e in self.entries() if e.key == key), None)
        if entry is None:
            raise ValueError("unknown ROM")
        return entry

    # pins

    def pins_payload(self) -> dict:
        human = [{**p.to_dict(), "source": "human"} for p in self.pins.current().values()]
        return {"pins": human + auto_pins(self.entries()), "kinds": list(pins.KINDS),
                "buttons": list(pins.BUTTONS), "categories": list(pins.CATEGORIES), "severities": list(pins.SEVERITIES),
                "statuses": list(pins.STATUSES)}

    def with_crop(self, payload: object, kind: str, rom_sha12: str, frame: str, pin_id: str) -> object:
        """An expect payload with its region cropped out of the frame; the client never supplies the crop."""
        if kind != "expect":
            return payload
        if not isinstance(payload, dict):
            raise PinError("payload must be an object")
        payload = {**payload, "crop": None}
        if payload.get("region") is not None:
            region = pins.Region.parse(payload["region"])
            _, ref = self.frame_of(rom_sha12, frame)
            pins.make_crop(self.ffmpeg, self.root / ref.path, region, self.root / "pins" / "crops" / f"{pin_id}.jpg")
            payload["crop"] = f"pins/crops/{pin_id}.jpg"
        return payload

    def pin_op(self, body: dict) -> dict:
        op = body.get("op")
        if op == "create":
            entry = self.entry_of(body.get("rom"))
            _, ref = self.frame_of(entry.id, str(body.get("frame")))
            pin_id = pins.new_id()
            payload = self.with_crop(body.get("payload"), body.get("kind"), entry.id, ref.name, pin_id)
            pin = self.pins.create(pin_id, {"rom_sha12": entry.id, "capture": ref.source, "frame": ref.name, "field": ref.field,
                                            "x": body.get("x"), "y": body.get("y"), "kind": body.get("kind"), "payload": payload})
            return {"pin": {**pin.to_dict(), "source": "human"}}
        if str(body.get("id")).startswith("auto-"):
            raise PinError("automatic flags are read-only; add a pin of your own")
        pin = self.pins.current().get(str(body.get("id")))
        if pin is None:
            raise PinError("no such pin")
        if op == "update":
            changes = body.get("changes")
            if isinstance(changes, dict) and "payload" in changes:
                changes = {**changes, "payload": self.with_crop(changes["payload"], pin.kind, pin.rom_sha12, pin.frame, pin.id)}
            return {"pin": {**self.pins.update(pin.id, changes).to_dict(), "source": "human"}}
        if op == "delete":
            self.pins.delete(pin.id)
            return {"deleted": pin.id}
        raise PinError("op must be create, update or delete")

    # approvals

    def phash_of(self, path: Path) -> str:
        stat = path.stat()
        key = (str(path), stat.st_mtime_ns, stat.st_size)
        if key not in self._phashes:
            self._phashes[key] = approvals.image_phash(self.ffmpeg, path)
        return self._phashes[key]

    def cohort_payload(self) -> dict:
        return {**cohort.payload(self.cohort_dir), "verified": self.approvals.verified()}

    def verify(self, body: dict) -> dict:
        rom, on = body.get("rom"), body.get("verified")
        if not isinstance(on, bool):
            raise ApprovalError("verified must be true or false")
        if not any(e.id == rom for e in self.entries()):
            raise ApprovalError("no such ROM")
        self.approvals.set_verified(rom, on)
        return {"rom": rom, "verified": on}

    def approvals_payload(self) -> dict:
        """Every approval with its status; an approved one also says whether the library's frame has changed since."""
        out = []
        for a in self.approvals.current():
            d = a.to_dict()
            if a.status == "approved":
                entry = next((e for e in self.entries() if e.id == a.rom_sha12), None)
                ref = entry.frame(a.frame) if entry else None
                path = self.root / ref.path if ref else None
                if path is None or not path.is_file():
                    d.update(changed=True, current=None)
                else:
                    sha = hashlib.sha256(path.read_bytes()).hexdigest()
                    d.update(changed=sha != a.content_sha256, current={"capture": ref.source, "field": ref.field, "fn64_sha": ref.fn64_sha})
                    if d["changed"]:
                        d["phash_distance"] = approvals.hamming(self.phash_of(path), a.phash)
                        d["look_distance"] = self.look_distance(self.root / "approvals" / f"{a.id}.jpg", path)
                        d["look_same"] = d["look_distance"] is not None and d["look_distance"] <= analysis.FP_SAME
            out.append(d)
        return {"approvals": out}

    def approve(self, body: dict) -> dict:
        items = body.get("items")
        if not isinstance(items, list) or not 0 < len(items) <= MAX_BATCH:
            raise ApprovalError(f"items must be a list of 1 to {MAX_BATCH}")
        planned = []
        for item in items:
            entry = self.entry_of(item.get("rom") if isinstance(item, dict) else None)
            _, ref = self.frame_of(entry.id, str(item.get("frame")))
            planned.append((entry, ref))
        made = []
        for entry, ref in planned:
            path = self.root / ref.path
            data = path.read_bytes()
            approval_id = approvals.new_id()
            library.write_bytes_private(self.root / "approvals" / f"{approval_id}.jpg", data)
            made.append(self.approvals.approve(approval_id, {
                "rom_sha12": entry.id, "capture": ref.source, "fn64_sha": ref.fn64_sha, "frame": ref.name, "field": ref.field,
                "content_sha256": hashlib.sha256(data).hexdigest(), "phash": self.phash_of(path), "d_tier": entry.d_tier}).to_dict())
        return {"approvals": made}

    def similar_payload(self, rom: str, frame: str) -> dict:
        """The frames of other game families that look like this one (feature prints, `analysis/similar.json`)."""
        path = self.root / "analysis" / "similar.json"
        stamp = (path.stat().st_mtime_ns, path.stat().st_size) if path.is_file() else None
        if stamp != self._similar_stamp:
            self._similar = json.loads(path.read_text()) if stamp else {}
            self._similar_stamp = stamp
        return {"similar": [{"rom_sha12": other.split("/")[0], "frame": other.split("/")[1], "distance": d}
                            for other, d in self._similar.get(f"{rom}/{frame}", [])]}

    def vision(self) -> Path | None:
        """The compiled Vision wrapper, or None where the Swift toolchain is missing; compiled once per process."""
        if not self._vision_tried:
            self._vision_tried = True
            try:
                self._vision = analysis.compile_vision(self.root)
            except (RuntimeError, OSError, subprocess.SubprocessError) as err:
                self.log(f"feature-print distances unavailable: {err}")
        return self._vision

    def look_distance(self, approved: Path, current: Path) -> float | None:
        binary = self.vision()
        if binary is None:
            return None
        key = (str(approved), approved.stat().st_mtime_ns, str(current), current.stat().st_mtime_ns)
        if key not in self._looks:
            try:
                self._looks[key] = round(analysis.vision_distance(binary, approved, current), 3)
            except (RuntimeError, OSError, subprocess.SubprocessError, ValueError) as err:
                self.log(f"feature-print distance failed: {err}")
                self._looks[key] = None
        return self._looks[key]

    def titles_payload(self) -> dict:
        return {"titles": [t.to_dict() for t in self.titles.current().values()]}

    def approve_once(self, entry: LibraryEntry, ref: FrameRef) -> str:
        """The id of an unchanged approval of this frame, made now if there is none."""
        sha = hashlib.sha256((self.root / ref.path).read_bytes()).hexdigest()
        same = next((a for a in self.approvals.current() if a.status == "approved" and (a.rom_sha12, a.frame, a.content_sha256) == (entry.id, ref.name, sha)), None)
        return same.id if same else self.approve({"items": [{"rom": entry.key, "frame": ref.name}]})["approvals"][0]["id"]

    def title_op(self, body: dict) -> dict:
        """T, 1/2/3, 0 in the review. The server decides the frame from its own candidate list and the client says which frame it
        showed, so a rebuild between the page and the key press is a 400 and not a label on the wrong frame."""
        entry = self.entry_of(body.get("rom"))
        action = body.get("action")
        if action == "clear":
            self.titles.clear(entry.id)
            return {"cleared": entry.id}
        offered = [c["frame"] for c in entry.title_candidates]
        if action == "none":
            result, rank = "none", None
        elif action == "confirm":
            result, rank = "confirmed", 1
        elif action == "pick":
            result, rank = "picked", body.get("rank")
        else:
            raise TitleError("action must be confirm, pick, none or clear")
        if result == "confirmed" and entry.title_confidence == "low":
            raise TitleError("a low-confidence title is picked from the candidates, not confirmed")
        frame = None
        if rank is not None:
            if not isinstance(rank, int) or isinstance(rank, bool) or not 1 <= rank <= len(offered):
                raise TitleError("rank must name one of the offered candidates")
            frame = offered[rank - 1]
            if body.get("frame") != frame:
                raise TitleError("the candidates changed since the page loaded; reload")
        approval_id = None
        if frame is not None:
            _, ref = self.frame_of(entry.id, frame)
            approval_id = self.approve_once(entry, ref)
        top = entry.title_candidates[rank - 1] if rank else None
        label = self.titles.label({"rom_sha12": entry.id, "result": result, "frame": frame, "rank": rank,
                                   "confidence": entry.title_confidence, "score": top["score"] if top else None,
                                   "candidates": offered, "approval_id": approval_id})
        return {"label": label.to_dict()}

    def revoke(self, body: dict) -> dict:
        self.approvals.revoke(str(body.get("id")))
        return {"revoked": body.get("id")}

    def post(self, path: str, body: dict) -> dict | None:
        routes = {"/api/flag": lambda b: {"event": self.set_flag(b)}, "/api/pin": self.pin_op,
                  "/api/approve": self.approve, "/api/revoke": self.revoke, "/api/verify": self.verify, "/api/title": self.title_op}
        return routes[path](body) if path in routes else None

    def authorized(self, query: dict, headers) -> tuple[bool, bool]:
        """(ok, set_cookie): the token in the URL or in the cookie."""
        given = (query.get("k") or [""])[0]
        if given and hmac.compare_digest(given, self.token):
            return True, True
        jar = SimpleCookie(headers.get("Cookie", ""))
        cookie = jar["reel_k"].value if "reel_k" in jar else ""
        return bool(cookie) and hmac.compare_digest(cookie, self.token), False


def make_handler(app: App):
    class Handler(http.server.BaseHTTPRequestHandler):
        server_version = "corpus-reel-grid"

        def log_message(self, fmt, *args):
            app.log(f"{self.address_string()} {fmt % args}")

        def log_request(self, code="-", size="-"):
            path = urllib.parse.urlparse(getattr(self, "path", "")).path  # a malformed request line has no path yet
            if str(code) == "200" and path.startswith("/img/"):
                return
            app.log(f"{self.address_string()} {getattr(self, 'command', None)} {path} {code}")

        def guarded(self, handle) -> None:
            """A handler that raises still answers: 500 with the error's name, the traceback in serve.log."""
            try:
                handle()
            except (BrokenPipeError, ConnectionResetError):
                app.log(f"{self.command} {urllib.parse.urlparse(self.path).path}: the client went away")
            except Exception as err:
                app.log(f"{self.command} {urllib.parse.urlparse(self.path).path}: unhandled\n{traceback.format_exc()}")
                try:
                    self.send_json(500, {"error": app.redact(f"{type(err).__name__}: {err} (traceback in serve.log)")})
                except OSError:
                    pass

        def do_GET(self) -> None:
            self.guarded(self.handle_get)

        def do_POST(self) -> None:
            self.guarded(self.handle_post)

        def send(self, code: int, body: bytes, ctype: str, extra: dict[str, str] | None = None) -> None:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store" if ctype != "image/jpeg" else "private, max-age=300")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Referrer-Policy", "no-referrer")
            for k, v in (extra or {}).items():
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(body)

        def send_json(self, code: int, data) -> None:
            self.send(code, json.dumps(data).encode(), "application/json")

        def gate(self, query: dict) -> bool:
            ok, set_cookie = app.authorized(query, self.headers)
            if not ok:
                self.send(403, b"forbidden: open the URL with ?k=<token> from <root>/token\n", "text/plain")
                return False
            if set_cookie:
                self.send(302, b"", "text/plain", {"Location": urllib.parse.urlparse(self.path).path,
                                                   "Set-Cookie": f"reel_k={app.token}; Path=/; HttpOnly; SameSite=Strict"})
                return False
            return True

        def handle_get(self) -> None:
            url = urllib.parse.urlparse(self.path)
            if not self.gate(urllib.parse.parse_qs(url.query)):
                return
            if url.path == "/":
                self.send(200, app.html, "text/html; charset=utf-8")
            elif url.path in ("/api/tiles", "/api/pins", "/api/approvals", "/api/titles", "/api/cohort"):
                feed = {"/api/tiles": app.payload, "/api/pins": app.pins_payload, "/api/approvals": app.approvals_payload,
                        "/api/titles": app.titles_payload, "/api/cohort": app.cohort_payload}[url.path]
                try:
                    self.send_json(200, feed())
                except (OSError, ValueError, SystemExit) as err:
                    self.send_json(500, {"error": app.redact(str(err))})
            elif url.path == "/api/similar":
                query = urllib.parse.parse_qs(url.query)
                rom, frame = (query.get("rom") or [""])[0], (query.get("frame") or [""])[0]
                if not (library.ID_RE.fullmatch(rom) and FRAME_RE.fullmatch(frame)):
                    return self.send_json(400, {"error": "rom must be 12 hex characters and frame a frame name"})
                self.send_json(200, app.similar_payload(rom, frame))
            elif (m := CROP_ROUTE.fullmatch(url.path)) or (m := APPROVED_ROUTE.fullmatch(url.path)):
                folder = Path("pins/crops") if m.re is CROP_ROUTE else Path("approvals")
                path = app.root / folder / f"{m.group(1)}.jpg"
                if path.is_file():
                    self.send(200, path.read_bytes(), "image/jpeg")
                else:
                    self.send(404, b"no such image\n", "text/plain")
            elif m := IMG_ROUTE.fullmatch(url.path):
                try:
                    _, ref = app.frame_of(m.group(1), m.group(2))
                except ValueError:
                    self.send(404, b"no such frame\n", "text/plain")
                    return
                path = (app.root / ref.path).resolve()
                if path.parent == app.root.resolve() / "thumbs" / m.group(1) and path.suffix == ".jpg":
                    self.send(200, path.read_bytes(), "image/jpeg")
                else:
                    self.send(404, b"no such frame\n", "text/plain")
            else:
                self.send(404, b"not found\n", "text/plain")

        def handle_post(self) -> None:
            url = urllib.parse.urlparse(self.path)
            if not self.gate({}):
                return
            if self.headers.get_content_type() != "application/json":
                return self.send_json(415, {"error": "send application/json"})
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not 0 < length <= 16 * 1024:
                    raise FlagError("body must be 1 to 16384 bytes")
                payload = json.loads(self.rfile.read(length))
                if not isinstance(payload, dict):
                    raise FlagError("body must be an object")
                result = app.post(url.path, payload)
                if result is None:
                    return self.send(404, b"not found\n", "text/plain")
                self.send_json(200, result)
            except ValueError as err:
                self.send_json(400, {"error": app.redact(str(err))})

    return Handler


def lan_address() -> str | None:
    """The address the default route would use; connecting a UDP socket sends nothing."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        try:
            sock.connect(("192.0.2.1", 9))
            return sock.getsockname()[0]
        except OSError:
            return None


# --- CLI ------------------------------------------------------------------------------------------

def summary_line(entries: list[LibraryEntry]) -> str:
    states = [e.frame_state for e in entries]
    return (f"{len(entries)} tiles; {states.count('frame')} with a frame, {states.count('blank')} blank-only capture, "
            f"{states.count('none')} no frame")


def cmd_build(args) -> int:
    root = store.private_dir(Path(args.root))
    ffmpeg = os.environ.get("FN64_REEL_FFMPEG", "ffmpeg")
    table = library.rom_table(Path(args.ledger_dir), Path(args.index))
    reel = library.scan_reel(Path(args.reel_root), table.ids, [root / "captures"])
    roots = [library.stage_d_root(Path(p)) for p in args.stage_d_root] if args.stage_d_root else library.default_stage_d_roots()
    stage_d = library.scan_stage_d(roots, table.ids)
    entries = library.build_entries(table, reel, stage_d, root, ffmpeg, args.limit, family=library.family_fields(table),
                                    hunts=library.scan_hunts(root / "captures", table.ids))
    ocr_binary = None
    if not args.no_ocr:
        try:
            ocr_binary = analysis.compile_ocr(root)
        except (RuntimeError, OSError, subprocess.SubprocessError) as err:
            print(f"title-screen detection skipped: {err}", file=sys.stderr)
    vision_binary = None
    if not args.no_vision:
        try:
            vision_binary = analysis.compile_vision(root)
        except (RuntimeError, OSError, subprocess.SubprocessError) as err:
            print(f"Vision feature prints skipped (the pixel rules stand in): {err}", file=sys.stderr)
    results = analysis.analyze_library(entries, root, ffmpeg, {e.key: e.header_name for e in entries}, ocr_binary=ocr_binary, vision_binary=vision_binary)
    entries = analysis.apply_analysis(entries, results)
    if not args.no_audio:
        try:
            entries = audio.apply_audio(entries, audio.analyze_audio(reel, root, ffmpeg, audio.compile_audio(root)))
        except (RuntimeError, OSError, subprocess.SubprocessError) as err:
            print(f"audio classification skipped: {err}", file=sys.stderr)
    if not args.no_screens and ocr_binary is not None:
        try:
            entries = screens.apply_screens(entries, screens.label_library(entries, root, screens.compile_screens(root)))
        except (screens.ScreensUnavailable, OSError, subprocess.SubprocessError) as err:
            print(f"screen labelling skipped: {err}", file=sys.stderr)
    library.write_library(root, entries)
    clusters = analysis.logo_clusters(entries)
    store.write_private(store.private_dir(root / "triage") / "logo-clusters.json",
                        json.dumps({"schema": "fn64.corpus-reel.logo-clusters.v1", "clusters": clusters}, indent=1) + "\n")
    print(f"logo frames: {sum(len(e.logo_frames) for e in entries)} in {sum(1 for e in entries if e.logo_frames)} ROMs; "
          f"{len(clusters)} clusters ({', '.join(f'{len(c['frames'])} frames/{c['games']} games' for c in clusters)})")
    tags = titletags.summarize(entries)
    print(f"regions: {tags['regions']}; from the header {tags['region_source'].get('header', 0)}, from the name {tags['region_source'].get('name', 0)}, "
          f"none {tags['region_source'].get('none', 0)}; header and name disagree on {len(tags['mismatched'])} ROMs {tags['mismatched']}")
    print(f"dump status: {tags['dump_status']}; {tags['with_revision']} ROMs with a revision")
    heard = [e.audio_alive for e in entries if e.audio_alive is not None]
    if heard:
        print(f"audio: {heard.count(True)} audible, {heard.count(False)} silent, {sum(1 for e in entries if e.audio_alive is None)} with no capture or no track")
    seen = sum(len(e.screen_labels) for e in entries)
    if seen:
        print(f"screen labels: {seen} frames of {sum(1 for e in entries if e.screen_labels)} ROMs")
    if vision_binary is not None:
        similar = analysis.similar_frames(entries, root, vision_binary)
        store.write_private(store.private_dir(root / "analysis") / "similar.json", json.dumps(similar, sort_keys=True))
        print(f"{len(similar)} frames have a look-alike in another game")
    print(summary_line(entries))
    return 0


def cmd_bug_groups(args) -> int:
    """Group the frames people and the auto flags call bugs by how they look, across games: a private triage file."""
    root = Path(args.root)
    entries = {e.id: e for e in library.read_library(root)}
    vision_cache = analysis.Cache(root / "analysis" / "vision.json")
    wanted: dict[str, str] = {}
    for pin in PinStore(root / "pins.jsonl").current().values():
        if pin.kind == "visual_bug" or (pin.kind == "note" and analysis.mentions(analysis.vars_of(pin), "bottom half")):
            wanted.setdefault(f"{pin.rom_sha12}/{pin.frame}", f"pin {pin.kind}")
    for e in entries.values():
        for f in e.auto_flags:
            if f["flag"] in ("bottom_half_blank", "lopsided"):
                wanted.setdefault(f"{e.id}/{f['frame']}", f"auto {f['flag']}")
    items = []
    for key, source in sorted(wanted.items()):
        rom, frame = key.split("/")
        ref = entries[rom].frame(frame) if rom in entries else None
        look = vision_cache.data.get(ref.path) if ref else None
        if look:
            items.append({"id": key, "group": entries[rom].family, "fp": look["fp"], "source": source})
    groups = analysis.bug_groups(items, analysis.compile_vision(root))
    out = store.private_dir(root / "triage") / "bug-groups.json"
    store.write_private(out, json.dumps({"schema": "fn64.corpus-reel.bug-groups.v1", "frames": len(items), "groups": groups}, indent=1) + "\n")
    print(f"{len(items)} bug frames, {len(groups)} groups of look-alikes across games -> {out}")
    return 0


def cmd_families(args) -> int:
    root = store.private_dir(Path(args.root))
    table = library.rom_table(Path(args.ledger_dir), Path(args.index))
    report = library.family_report(table, library.family_fields(table), library.normalized_hashes(table) if args.hash else None)
    out = Path(args.out) if args.out else root / "triage" / "families.json"
    store.private_dir(out.parent)
    store.write_private(out, json.dumps(report, indent=1, sort_keys=True) + "\n")
    print(f"{report['roms']} ROMs in {report['families']} families; roles {report['roles']}; "
          f"{report['index_entries']} index entries folded into {report['roms']} ROMs by the ledger ({len(report['same_rom_in_several_index_entries'])} ROMs had several)"
          + (f"; {len(report['normalized_hash_collisions'])} normalized-hash collisions" if args.hash else "") + f" -> {out}")
    return 0


def cmd_calibrate(args) -> int:
    root = Path(args.root)
    approved = {a.rom_sha12 for a in ApprovalStore(root / "approvals.jsonl").current() if a.status == "approved"}
    entries = library.read_library(root)
    pin_list = list(PinStore(root / "pins.jsonl").current().values())
    labels = list(TitleStore(root / "titles.jsonl").current().values())
    report = analysis.calibrate(entries, pin_list, approved, labels)
    report["screens"] = screens.report(entries, pin_list, labels)
    report["logos"] = analysis.logo_report(entries, pin_list, labels, {(e.id, f) for e in entries for f, (lab, conf) in e.screen_labels.items() if screens.effective(lab, conf) == "logo"})
    report["audio"] = audio.report(entries)
    print(json.dumps(report, indent=1, sort_keys=True))
    return 0


def cmd_status(args) -> int:
    root = Path(args.root)
    entries = library.read_library(root)
    print(summary_line(entries) + f"; {len(FlagStore(root / 'flags.jsonl').current())} flagged")
    return 0


MAX_CAPTURE_SLOTS = 2
CAPTURE_FIELDS = 1800
CAPTURE_CAP_SECS = 120


def capture_binary(path: str | None) -> Path:
    binary = Path(path or "")
    if not path or not binary.is_file():
        raise SystemExit(f"no capture binary at {path}; get a cached one from scripts/probe-at-main.sh --tool corpus-reel --no-fetch --ref SHA")
    return binary


def capture(todo: list[LibraryEntry], binary: Path, table, out_root: Path, jobs: int) -> None:
    """Capture `todo` with a cached capture binary, through reel.py's run-pool wrapper: no builds. The
    cache directory names the binary's commit."""
    from concurrent.futures import ThreadPoolExecutor

    import reel

    reel.BIN = binary
    commit = {"commit": binary.parent.name, "dirty": False}

    def one(entry: LibraryEntry) -> str:
        library.wait_for_load()
        rom = {"rom_id": entry.id, "sha256": entry.key, "path": table.paths[entry.key], "cart_id": None,
               "selected_as": "grid-missing", "sweep_outcome": "none", "save_retry": None}
        rec = reel.capture_one(rom, "play", out_root, CAPTURE_FIELDS, commit, cap_secs=CAPTURE_CAP_SECS)
        return f"{entry.id}: stage {rec['stage']}, {rec['frames_captured']} frames"

    print(f"{len(todo)} ROMs to capture, {jobs} at a time", flush=True)
    with ThreadPoolExecutor(max_workers=jobs) as pool:
        for line in pool.map(one, todo):
            print(line, flush=True)


def cmd_capture_missing(args) -> int:
    binary = capture_binary(args.bin)
    root = Path(args.root)
    table = library.rom_table(Path(args.ledger_dir), Path(args.index))
    out_root = store.private_dir(root / "captures")
    todo = library.missing_captures(library.read_library(root), library.captured_ids(out_root))
    capture(todo, binary, table, out_root, max(1, min(args.jobs, MAX_CAPTURE_SLOTS)))
    return 0


HUNT_FIELDS = titletrace.HUNT_SECONDS * titletrace.FPS
HUNT_CAP_SECS = 600  # CPU seconds for a 7200-field run; CAPTURE_CAP_SECS is for 1800


def cmd_title_hunt(args) -> int:
    """Boot each live-VI ROM for 120 s of game time under the generic input schedule (titletrace.schedule_toml), once per
    commit, and write its trace next to the capture. Run it in the nightly window: a hunt is four times a 30 s capture."""
    import reel

    binary = capture_binary(args.bin)
    commit = binary.parent.name
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise SystemExit(f"{binary}: not in a probe-at-main cache directory named for its commit")
    root = Path(args.root)
    table = library.rom_table(Path(args.ledger_dir), Path(args.index))
    out_root = store.private_dir(root / "captures")
    text = titletrace.schedule_toml()
    script = out_root / "title-hunt.toml"
    store.write_private(script, text)
    presses = titletrace.read_script(text)
    reel.BIN, reel.INPUT_HUNT = binary, script
    todo = sorted((e for e in library.read_library(root) if e.stages["B"] is True and e.hunt.get("fn64_commit") != commit), key=lambda e: e.id)
    todo = todo[:args.limit] if args.limit else todo
    git_info = {"commit": commit, "dirty": False}

    def one(entry: LibraryEntry) -> str:
        library.wait_for_load()
        rom = {"rom_id": entry.id, "sha256": entry.key, "path": table.paths[entry.key], "cart_id": None,
               "selected_as": "title-hunt", "sweep_outcome": "none", "save_retry": None}
        rec = reel.capture_one(rom, "hunt", out_root, HUNT_FIELDS, git_info, cap_secs=HUNT_CAP_SECS)
        hunt = out_root / "roms" / entry.id / "hunt"
        try:
            hashes = titletrace.read_hashes(hunt / "frame-hashes.json")
        except (OSError, ValueError) as err:
            return f"{entry.id}: no trace ({err}); stage {rec['stage']}"
        tr = titletrace.trace(hashes, presses, rec.get("crash_reason") or None)
        tr.stall = titletrace.stall_of(tr)
        store.write_private(hunt / library.TRACE_FILE, json.dumps({"schema": titletrace.TRACE_SCHEMA, "fn64_commit": commit,
                            "script_sha256": hashlib.sha256(text.encode()).hexdigest(), "trace": tr.to_dict()}, sort_keys=True))
        return f"{entry.id}: {len(hashes)} fields, first answer {tr.first_response and tr.first_response['kind']}, if no title: {tr.stall}"

    print(f"{len(todo)} ROMs to hunt at {commit[:12]}, {args.jobs} at a time", flush=True)
    from concurrent.futures import ThreadPoolExecutor
    with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        for line in pool.map(one, todo):
            print(line, flush=True)
    return 0


def title_hunt_report(entries: list[LibraryEntry]) -> dict:
    """How far the generic schedule got each hunted ROM, and the stalls it left, from the library (run `build` after a hunt).
    A ROM reached its title when the analysis found one on a hunt frame; the input it needed is the presses scripted up to that frame."""
    presses = titletrace.read_script(titletrace.schedule_toml())
    items = {}
    for e in entries:
        if not e.hunt:
            continue
        title = e.frame(e.title_frame) if e.title_detected and e.title_frame and e.title_frame.startswith("h-") else None
        items[e.id] = {"trace": e.hunt, "stall": e.hunt.get("stall") or "no_title_found", "screen": e.screen_label,
                       "reach": titletrace.reach_of(presses, title.field if title else None)}
    out = titletrace.cluster(items)
    reached = sum(n for k, n in out["reach"].items() if k != "not_reached")
    out["layers"] = {"L1_generic_schedule": reached, "L2_recipes": 0, "L3_unresolved": out["roms"] - reached}
    return out


def cmd_trace_report(args) -> int:
    root = Path(args.root)
    report = title_hunt_report(library.read_library(root))
    store.write_private(store.private_dir(root / "triage") / "title-hunt.json", json.dumps({"schema": "fn64.corpus-reel.title-hunt-report.v1", **report}, indent=1) + "\n")
    print(json.dumps({k: v for k, v in report.items() if k != "stalls"}, indent=1))
    for s in report["stalls"]:
        print(f"{s['roms']:3d} ROMs  {s['stall']}{'  <- shared: a generic policy step' if s['policy_step_candidate'] else ''}")
    return 0


def cmd_refresh(args) -> int:
    """The nightly reel job: a build that takes tonight's Stage D snapshots, captures of the live-VI ROMs
    still without a usable frame by tonight's binary, plus those whose frame carries a render-blaming auto flag
    (bottom_half_blank, static, lopsided) that an older binary measured, then a build that takes their frames."""
    binary = capture_binary(args.bin)
    commit = binary.parent.name
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise SystemExit(f"{binary}: not in a probe-at-main cache directory named for its commit")
    root = Path(args.root)
    build = parser().parse_args(["--root", args.root, "--ledger-dir", args.ledger_dir, "--index", args.index, "build"])
    print(f"before: {summary_line(library.read_library(root)) if (root / 'library.json').is_file() else 'no library'}", flush=True)
    cmd_build(build)
    print(f"with tonight's Stage D: {summary_line(library.read_library(root))}", flush=True)
    table = library.rom_table(Path(args.ledger_dir), Path(args.index))
    out_root = store.private_dir(root / "captures")
    entries = library.read_library(root)
    todo = library.refresh_captures(entries, library.capture_records(out_root), commit)
    flagged = sum(1 for e in todo if e.frame_state == "frame")
    print(f"{len(todo)} ROMs to capture at {commit[:12]}: {len(todo) - flagged} without a usable frame, {flagged} with a render flag from an older binary", flush=True)
    capture(todo, binary, table, out_root, max(1, args.jobs))
    if todo:
        cmd_build(build)
    print(f"after: {summary_line(library.read_library(root))}", flush=True)
    return 0


def cmd_serve(args) -> int:
    app = App(Path(args.root))
    app.entries()
    app.log(f"starting on port {args.port} ({'lan' if args.lan else 'loopback'}) from {HERE}")
    host = "0.0.0.0" if args.lan else "127.0.0.1"
    server = http.server.ThreadingHTTPServer((host, args.port), make_handler(app))
    urls = [f"http://127.0.0.1:{args.port}/?k=<token>"]
    if args.lan and (addr := lan_address()):
        urls.append(f"http://{addr}:{args.port}/?k=<token>")
    print(f"corpus-reel grid: {'  '.join(urls)}  (token in {app.root / 'token'})", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


def parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root", default=os.environ.get("FN64_REEL_GRID_ROOT", str(library.DEFAULT_ROOT)))
    ap.add_argument("--ledger-dir", default=os.environ.get("FN64_LEDGER_DIR", str(store.DEFAULT_DIR)))
    ap.add_argument("--index", default=os.environ.get("FN64_LEDGER_INDEX", str(library.DEFAULT_INDEX)))
    sub = ap.add_subparsers(dest="cmd", required=True)
    b = sub.add_parser("build", help="extract frames from existing captures and write the library index")
    b.add_argument("--reel-root", default=str(library.REEL_ROOT))
    b.add_argument("--stage-d-root", action="append", help="Stage D run directory, newest first (repeatable)")
    b.add_argument("--limit", type=int, help="extract at most this many new frames")
    b.add_argument("--no-ocr", action="store_true", help="skip title-screen detection (title_detected stays unset)")
    b.add_argument("--no-audio", action="store_true", help="skip the audio classification of the captures")
    b.add_argument("--no-screens", action="store_true", help="skip the on-device language model's screen labels")
    b.add_argument("--no-vision", action="store_true", help="skip Vision feature prints and saliency (the pixel rules stand in)")
    b.set_defaults(fn=cmd_build)
    f = sub.add_parser("families", help="write a private report of game families, variant roles and byte-order twins")
    f.add_argument("--hash", action="store_true", help="also hash every ROM normalized to big-endian and list collisions (reads every ROM)")
    f.add_argument("--out", help="default: <root>/triage/families.json")
    f.set_defaults(fn=cmd_families)
    sub.add_parser("calibrate", help="precision and recall of the automatic flags and title detection against the human pins and approvals").set_defaults(fn=cmd_calibrate)
    sub.add_parser("bug-groups", help="group the bug-flagged frames by how they look, across games (needs a build with Vision)").set_defaults(fn=cmd_bug_groups)
    sub.add_parser("status", help="tile and frame counts").set_defaults(fn=cmd_status)
    c = sub.add_parser("capture-missing", help="capture live-VI ROMs that have no frame, with a cached corpus-reel binary")
    c.add_argument("--bin", required=True, help="a cached fn64-corpus-reel binary (scripts/probe-at-main.sh --tool corpus-reel --no-fetch --ref SHA)")
    c.add_argument("--jobs", type=int, default=MAX_CAPTURE_SLOTS, help=f"captures at once, at most {MAX_CAPTURE_SLOTS}")
    c.set_defaults(fn=cmd_capture_missing)
    r = sub.add_parser("refresh", help="the nightly reel job: frames from the finished Stage D runs, then captures by one commit's binary of the live-VI ROMs with no usable frame")
    r.add_argument("--bin", default=os.environ.get("FN64_NIGHTLY_BIN_CORPUS_REEL"), help="a cached fn64-corpus-reel binary (default: the night's, $FN64_NIGHTLY_BIN_CORPUS_REEL)")
    r.add_argument("--jobs", type=int, default=int(os.environ.get("FN64_NIGHTLY_SLOTS") or MAX_CAPTURE_SLOTS), help="captures at once (default: the night's slots, $FN64_NIGHTLY_SLOTS)")
    r.set_defaults(fn=cmd_refresh)
    h = sub.add_parser("title-hunt", help="boot live-VI ROMs for 120 s under the generic input schedule and trace how they answered (nightly window only)")
    h.add_argument("--bin", default=os.environ.get("FN64_NIGHTLY_BIN_CORPUS_REEL"), help="a cached fn64-corpus-reel binary")
    h.add_argument("--jobs", type=int, default=int(os.environ.get("FN64_NIGHTLY_SLOTS") or MAX_CAPTURE_SLOTS))
    h.add_argument("--limit", type=int, help="hunt at most this many ROMs (smallest ids first)")
    h.set_defaults(fn=cmd_title_hunt)
    sub.add_parser("trace-report", help="reach and stall clusters of the title hunts in the library (run `build` after a hunt)").set_defaults(fn=cmd_trace_report)
    s = sub.add_parser("serve", help="serve the grid")
    s.add_argument("--port", type=int, default=DEFAULT_PORT)
    s.add_argument("--lan", action="store_true", help="listen on all interfaces, not just 127.0.0.1")
    s.set_defaults(fn=cmd_serve)
    return ap


def main(argv: list[str] | None = None) -> int:
    args = parser().parse_args(argv)
    return args.fn(args)


if __name__ == "__main__":
    sys.exit(main())
