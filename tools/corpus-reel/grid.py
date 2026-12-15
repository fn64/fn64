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
the server binds 127.0.0.1 unless `--lan`, and every request needs the access token it prints.
"""
from __future__ import annotations

import argparse
import hmac
import http.server
import json
import os
import re
import secrets
import socket
import sys
import threading
import urllib.parse
from http.cookies import SimpleCookie
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import library  # noqa: E402
from library import FlagError, FlagStore, LibraryEntry  # noqa: E402

store = library.store
DEFAULT_PORT = 8764
IMG_ROUTE = re.compile(r"/img/([0-9a-f]{%d})/([a-z]-[a-z0-9]{1,8})\.jpg" % library.ID_LEN)


# --- server ---------------------------------------------------------------------------------------

def load_token(root: Path) -> str:
    path = root / "token"
    if path.is_file():
        return path.read_text(encoding="utf-8").strip()
    token = secrets.token_urlsafe(18)
    store.write_private(path, token + "\n")
    return token


class App:
    def __init__(self, root: Path):
        self.root = store.private_dir(root)
        self.token = load_token(self.root)
        self.flags = FlagStore(self.root / "flags.jsonl")
        self.html = (HERE / "grid.html").read_bytes()
        self._entries: list[LibraryEntry] = []
        self._stamp: tuple[int, int] | None = None
        self._lock = threading.Lock()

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
            pass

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
                self.send(403, b"forbidden: open the URL the server printed\n", "text/plain")
                return False
            if set_cookie:
                self.send(302, b"", "text/plain", {"Location": urllib.parse.urlparse(self.path).path,
                                                   "Set-Cookie": f"reel_k={app.token}; Path=/; HttpOnly; SameSite=Strict"})
                return False
            return True

        def do_GET(self) -> None:
            url = urllib.parse.urlparse(self.path)
            if not self.gate(urllib.parse.parse_qs(url.query)):
                return
            if url.path == "/":
                self.send(200, app.html, "text/html; charset=utf-8")
            elif url.path == "/api/tiles":
                try:
                    self.send_json(200, app.payload())
                except (OSError, ValueError, SystemExit) as err:
                    self.send_json(500, {"error": str(err)})
            elif m := IMG_ROUTE.fullmatch(url.path):
                path = app.root / "thumbs" / m.group(1) / f"{m.group(2)}.jpg"
                if path.is_file():
                    self.send(200, path.read_bytes(), "image/jpeg")
                else:
                    self.send(404, b"no such frame\n", "text/plain")
            else:
                self.send(404, b"not found\n", "text/plain")

        def do_POST(self) -> None:
            url = urllib.parse.urlparse(self.path)
            if not self.gate({}):
                return
            if url.path != "/api/flag":
                return self.send(404, b"not found\n", "text/plain")
            if self.headers.get_content_type() != "application/json":
                return self.send_json(415, {"error": "send application/json"})
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not 0 < length <= 16 * 1024:
                    raise FlagError("body must be 1 to 16384 bytes")
                payload = json.loads(self.rfile.read(length))
                if not isinstance(payload, dict):
                    raise FlagError("body must be an object")
                self.send_json(200, {"event": app.set_flag(payload)})
            except (FlagError, ValueError) as err:
                self.send_json(400, {"error": str(err)})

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
    stage_d = library.scan_stage_d([Path(p) for p in args.stage_d_root or library.STAGE_D_ROOTS], table.ids)
    entries = library.build_entries(table, reel, stage_d, root, ffmpeg, args.limit)
    library.write_library(root, entries)
    print(summary_line(entries))
    return 0


def cmd_status(args) -> int:
    root = Path(args.root)
    entries = library.read_library(root)
    print(summary_line(entries) + f"; {len(FlagStore(root / 'flags.jsonl').current())} flagged")
    return 0


MAX_CAPTURE_SLOTS = 2
CAPTURE_FIELDS = 1800
CAPTURE_CAP_SECS = 120


def cmd_capture_missing(args) -> int:
    """Capture the missing ROMs with a cached capture binary, through reel.py's run-pool wrapper: no builds."""
    from concurrent.futures import ThreadPoolExecutor

    import reel

    binary = Path(args.bin)
    if not binary.is_file():
        raise SystemExit(f"no capture binary at {binary}; get a cached one from scripts/probe-at-main.sh --tool corpus-reel --no-fetch --ref SHA")
    root = Path(args.root)
    table = library.rom_table(Path(args.ledger_dir), Path(args.index))
    out_root = store.private_dir(root / "captures")
    todo = library.missing_captures(library.read_library(root), library.captured_ids(out_root))
    reel.BIN = binary
    commit = {"commit": binary.parent.name, "dirty": False}

    def one(entry: LibraryEntry) -> str:
        library.wait_for_load()
        rom = {"rom_id": entry.id, "sha256": entry.key, "path": table.paths[entry.key], "cart_id": None,
               "selected_as": "grid-missing", "sweep_outcome": "none", "save_retry": None}
        rec = reel.capture_one(rom, "play", out_root, CAPTURE_FIELDS, commit, cap_secs=CAPTURE_CAP_SECS)
        return f"{entry.id}: stage {rec['stage']}, {rec['frames_captured']} frames"

    jobs = max(1, min(args.jobs, MAX_CAPTURE_SLOTS))
    print(f"{len(todo)} ROMs to capture, {jobs} at a time", flush=True)
    with ThreadPoolExecutor(max_workers=jobs) as pool:
        for line in pool.map(one, todo):
            print(line, flush=True)
    return 0


def cmd_serve(args) -> int:
    app = App(Path(args.root))
    app.entries()
    host = "0.0.0.0" if args.lan else "127.0.0.1"
    server = http.server.ThreadingHTTPServer((host, args.port), make_handler(app))
    urls = [f"http://127.0.0.1:{args.port}/?k={app.token}"]
    if args.lan and (addr := lan_address()):
        urls.append(f"http://{addr}:{args.port}/?k={app.token}")
    print("corpus-reel grid: " + "  ".join(urls), flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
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
    b.set_defaults(fn=cmd_build)
    sub.add_parser("status", help="tile and frame counts").set_defaults(fn=cmd_status)
    c = sub.add_parser("capture-missing", help="capture live-VI ROMs that have no frame, with a cached corpus-reel binary")
    c.add_argument("--bin", required=True, help="a cached fn64-corpus-reel binary (scripts/probe-at-main.sh --tool corpus-reel --no-fetch --ref SHA)")
    c.add_argument("--jobs", type=int, default=MAX_CAPTURE_SLOTS, help=f"captures at once, at most {MAX_CAPTURE_SLOTS}")
    c.set_defaults(fn=cmd_capture_missing)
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
