#!/usr/bin/env python3
"""Read saved pictures, check a recipe on them, and run one live (README.md, "Recipes").

  recipe_lab.py read  --out ROWS.jsonl RUNS/<key>/driven/snap-01800.png ...
  recipe_lab.py check --recipe GAME.toml [--intended LABELS.json] --out REPORT.json ROWS.jsonl ...
  recipe_lab.py run   --recipe GAME.toml --start START.json --rom ROM --out NEW-DIR --seconds 180

A lab tool: no scorer accepts these runs. Recipes, words read from games and pictures are private;
keep every path here out of git.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import tomllib
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import recipe as recipes  # noqa: E402
import stage_d  # noqa: E402

RESULT_SCHEMA = "fn64.stage-d.recipe-result.v1"
RUN_SCHEMA = "fn64.stage-d.recipe-run.v1"
# Less than the 60 s after which the probe gives up on its reader.
READ_SECS = 30
# More than any screen's words or any look takes.
MAX_LINE = 1 << 20
KEY = re.compile(r"[0-9a-f]{12}")
# How the probe's harness failure begins when it could not make a picture.
NO_PICTURE = "the picture was not written"


class Failed(Exception):
    """The lab, not the recipe, went wrong. `what` is one of a few fixed words."""

    def __init__(self, what: str, why: str):
        super().__init__(why)
        self.what = what


READER, PROBE, ENCODER, GAME = "reader failed", "probe failed", "picture encoder failed", "wrong game"


class Lines:
    """The lines another program sends, each whole and in time."""

    def __init__(self, fd: int):
        self.fd, self.rest = fd, b""

    def next(self, until: float) -> bytes | None:
        """The one line that is due by `until`, or None when the program has ended."""
        while b"\n" not in self.rest:
            if len(self.rest) > MAX_LINE:
                raise ValueError("a line without an end")
            left = until - time.monotonic()
            if left <= 0 or not select.select([self.fd], [], [], left)[0]:
                raise TimeoutError
            more = os.read(self.fd, 1 << 16)
            if not more:
                if self.rest:
                    raise ValueError("half a line")
                return None
            self.rest += more
        line, self.rest = self.rest.split(b"\n", 1)
        if self.rest:
            raise ValueError("more than was asked for")
        return line


def number(value) -> bool:
    return type(value) in (int, float) and math.isfinite(value)


class Reader:
    """The compiled `tools/corpus-reel/ocr.swift`: a path in, its text lines out."""

    def __init__(self, binary: Path, stderr=subprocess.DEVNULL):
        """`stderr` must be private: it can name the pictures and where they are."""
        binary.open("rb").close()
        # Unbuffered, so that a question it never took is not sent again when this is closed.
        self.proc = subprocess.Popen(["nice", "-n", "10", str(binary)], bufsize=0, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=stderr)
        self.lines = Lines(self.proc.stdout.fileno())
        self.last: tuple[str | None, list[dict]] = (None, [])

    def read(self, path: str | None, limit: float = math.inf) -> list[dict]:
        """The probe names a picture again when it has not changed."""
        if path != self.last[0]:
            self.last = (path, self.ask(path, limit) if path else [])
        return self.last[1]

    def ask(self, path: str, limit: float = math.inf) -> list[dict]:
        try:
            self.proc.stdin.write(path.encode() + b"\n")
            self.proc.stdin.flush()
            line = self.lines.next(min(limit, time.monotonic() + READ_SECS))
            if line is None:
                raise Failed(READER, "it ended")
            answer = json.loads(line)
        except TimeoutError:
            raise Failed(READER, "no answer in time") from None
        except OSError:
            raise Failed(READER, "it ended") from None
        except ValueError:
            raise Failed(READER, "its answer is malformed") from None
        if isinstance(answer, dict) and set(answer) == {"path", "error"} and answer["path"] == path:
            raise Failed(READER, "it could not read a picture")
        if not (isinstance(answer, dict) and set(answer) == {"path", "lines"} and answer["path"] == path
                and isinstance(answer["lines"], list) and all(
                    isinstance(found, dict) and set(found) == {"text", "conf", "x", "y", "w", "h"}
                    and isinstance(found["text"], str) and all(number(found[k]) for k in ("conf", "x", "y", "w", "h"))
                    for found in answer["lines"])):
            raise Failed(READER, "its answer is malformed")
        return answer["lines"]

    def close(self) -> None:
        self.proc.kill()
        self.proc.wait()
        self.proc.stdin.close()
        self.proc.stdout.close()


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def reader_of(binary: Path) -> dict:
    """What decides how a picture is read: Apple's recognizer changes with the system."""
    return {"sha256": sha256(binary), "system": f"{platform.system()} {platform.mac_ver()[0] or platform.release()}"}


def private(path: Path) -> Path:
    """Where words and pictures of a game may be written: outside every checkout."""
    path = path.expanduser().absolute()
    if stage_d.in_checkout(path):
        raise SystemExit("recipe_lab: --out is inside a git checkout; words and pictures of a game stay out of git")
    return path


def write_private(path: Path, text: str) -> None:
    try:
        with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
            f.write(text)
    except FileExistsError:
        raise SystemExit("recipe_lab: --out already exists; give a new file") from None


def load_recipe(path: Path) -> tuple[recipes.Recipe, str]:
    try:
        data = path.read_bytes()
        return recipes.Recipe(data.decode()), hashlib.sha256(data).hexdigest()
    except OSError as e:
        raise SystemExit(f"recipe_lab: the recipe is unreadable: {e.strerror}") from None
    except UnicodeDecodeError:
        raise SystemExit("recipe_lab: the recipe is not text") from None
    except recipes.RecipeError as e:
        raise SystemExit(f"recipe_lab: recipe: {e}") from None


def look_of(line: bytes, due: int, rom: str) -> dict:
    """The probe's look, which must be the one that was asked for."""
    try:
        look = json.loads(line)
    except ValueError:
        look = None
    if not (isinstance(look, dict) and set(look) == {"rom", "field", "picture", "changes", "reads", "sound"}
            and isinstance(look["rom"], str) and (look["picture"] is None or isinstance(look["picture"], str))
            and all(type(look[k]) is int and look[k] >= 0 for k in ("field", "changes", "reads")) and type(look["sound"]) is bool):
        raise Failed(PROBE, "its look is malformed")
    if look["field"] != due:
        raise Failed(PROBE, f"it looked at field {look['field']}, and field {due} was due")
    if look["rom"] != rom:
        raise Failed(GAME, "the ROM is not the recipe's")
    return look


def answer(conn, recipe: recipes.Recipe, reader: Reader, log, result: dict, limit: float) -> list[tuple[int, dict]]:
    """Play `recipe` against a probe's looks until the run or the recipe ends, and keep in `result` how
    far it got. Every look is logged with what was read, which screens that is, and the reply. Returns
    the replies, each with the field of its look."""
    def note(what: str, screen: str | None) -> None:
        if what == "finished":
            result["steps_done"] = True
        else:
            notes.append(screen)

    playing, looks, due, replies = recipes.play(recipe, note), Lines(conn.fileno()), stage_d.FPS, []
    next(playing)
    while True:
        conn.settimeout(max(limit - time.monotonic(), 0.001))
        notes: list[str | None] = []
        try:
            line = looks.next(limit)
        except ValueError as e:
            raise Failed(PROBE, f"it sent {e}") from None
        except ConnectionError:
            line = None
        if line is None:
            return replies  # The run is over, or the probe is gone; its record, or its exit code, says which.
        lines, reply, failure = [], {"stop": {}}, None
        look = {"field": due, "picture": None}
        try:
            look = look_of(line, due, recipe.rom)
            lines = reader.read(look["picture"], limit)
            reply = playing.send(recipes.Look(look["field"], [found["text"] for found in lines], look["changes"],
                                              look["reads"], look["sound"]))
        except recipes.Stopped as stop:
            result |= {"stopped": stop.reason, "screen": stop.screen, "detail": stop.detail}
        except Failed as e:
            failure = e
        [(kind, body)] = reply.items()
        replies.append((look["field"], reply))
        result["field"] = look["field"]
        result["presses"] += body.get("hold", 0) > 0
        log.write(json.dumps(look | {
            "picture": look["picture"] and Path(look["picture"]).name, "lines": lines, "recognised": notes, "reply": reply,
            "matches": recipe.matches([found["text"] for found in lines])}) + "\n")
        log.flush()
        try:
            conn.sendall(json.dumps({kind: {"field": look["field"]} | body}).encode() + b"\n")
        except ConnectionError:
            pass  # As above, on the next line.
        if failure:
            raise failure
        if kind == "stop":
            return replies
        due = look["field"] + body["look"]


def pad_as_told(holds: list[dict], replies: list[tuple[int, dict]], played: int) -> bool:
    """Whether the pad the probe recorded, buttons and stick, is what the replies say: the recipe's
    presses, whatever the generic player did while it had the pad, and otherwise at rest."""
    presses, handed = [], []
    for field, reply in replies:
        [(kind, body)] = reply.items()
        if kind == "play":
            since = handed.pop()[0] if handed and handed[-1][1] == field else field
            handed.append((since, field + body["look"]))
        elif body.get("hold"):
            presses.append((field, min(field + body["hold"], played), body["pad"], "recipe"))
    recorded = [(hold["from"], hold["to"], [hold["buttons"], *hold["stick"]], hold["reason"]) for hold in holds]
    return presses == [hold for hold in recorded if not any(since <= hold[0] and hold[1] <= until for since, until in handed)]


def outcome_of(run, result: dict, fields: int, replies: list[tuple[int, dict]]) -> str:
    """What the recipe came to, if the probe's own record says the same. Raises `Failed` otherwise."""
    if isinstance(run, dict) and isinstance(why := run.get(stage_d.HARNESS_FAILURE), str):
        raise Failed(ENCODER if why.startswith(NO_PICTURE) else PROBE, why)
    if not isinstance(run, dict) or run.get("schema") != RUN_SCHEMA or run.get("rom_sha256") != result["rom"]:
        raise Failed(PROBE, "it left no record of this run; see stderr.log")
    played, stopped = run.get("vi_fields"), result["stopped"]
    trace = run.get("trace")
    if run.get("crash") is not None or run.get("timed_out") is not False or run.get("stopped_by") is not None \
            or run.get("stopped_at_divergence") is not None or result["exit"] != 0:
        raise Failed(PROBE, "the run crashed, ran out of time or was cut off; see its record")
    if run.get("target_fields") != fields or not isinstance(trace, dict) or len(trace.get("frame", [])) != played \
            or played != (result["field"] if stopped else fields) or run.get("stopped_by_reader") != (played if stopped else None):
        raise Failed(PROBE, "its record does not end where this recipe did")
    if not isinstance(trace.get("holds"), list) or not pad_as_told(trace["holds"], replies, played):
        raise Failed(PROBE, "the pad it recorded is not the one it was told to hold")
    return stopped or ("finished" if result["steps_done"] else "run ended first")


def cmd_run(args) -> None:
    recipe, digest = load_recipe(args.recipe)
    if recipe.policy not in (None, tomllib.loads(args.policy.read_text()).get("name")):
        raise SystemExit("recipe_lab: the recipe plays on with another generic player than --policy")
    if not args.ffmpeg:
        raise SystemExit("recipe_lab: ffmpeg not found; give --ffmpeg")
    out = private(args.out)
    cap = stage_d.default_cap_secs(args.seconds)
    slot = stage_d.run_slot_prefix()
    result = {"schema": RESULT_SCHEMA, "rom": recipe.rom, "recipe_sha256": digest, "reader": reader_of(args.ocr),
              "outcome": "lab failed", "steps_done": False, "stopped": None, "screen": None, "detail": "", "field": 0,
              "presses": 0, "exit": None, "run": None}
    try:
        out.mkdir(mode=0o700, parents=True)
    except FileExistsError:
        raise SystemExit("recipe_lab: --out already exists; give a new directory") from None
    failed = True
    try:
        play(args, recipe, result, out, cap, slot)
        failed = False
    except Failed as e:
        result |= {"outcome": e.what, "detail": str(e)}
    finally:
        # Also after an error nobody thought of: a run without a result looks like one still going.
        write_private(out / "result.json", json.dumps(result, indent=1) + "\n")
    print(f"{recipe.rom[:12]}: {result['outcome']}, {result['presses']} presses, exit {result['exit']}")
    if failed:
        raise SystemExit(1)


def play(args, recipe: recipes.Recipe, result: dict, out: Path, cap: int, slot: list[str]) -> None:
    """One run in `out`. The probe and all it started are gone when this returns."""
    shutil.copyfile(args.recipe, out / "recipe.toml")
    run_dir, proc, reader, failure, replies = out / "run", None, None, None, []
    # For everything: the wait for a slot, the whole conversation, and the end of the probe.
    limit = time.monotonic() + stage_d.capture_wall_secs(cap) + (2 * stage_d.RUN_SLOT_WAIT_SECS if slot else 0)
    # A socket's path must be short, which --out may not be.
    with tempfile.TemporaryDirectory(prefix="fn64-", dir="/tmp") as short, \
            socket.socket(socket.AF_UNIX) as door, open(out / "looks.jsonl", "x") as log, \
            open(out / "stderr.log", "xb") as err:
        door.bind(f"{short}/reader")
        door.listen(1)
        door.settimeout(1)
        cmd = [*slot, "nice", "-n", str(args.nice), str(args.probe), "--rom", str(args.rom), "--out-dir", str(run_dir),
               "--policy", str(args.policy), "--seconds", str(args.seconds), "--timeout-secs", str(cap),
               "--start", str(args.start), "--ffmpeg", args.ffmpeg, "--pad-from", f"{short}/reader"]
        if args.clock_shift is not None:
            cmd += ["--diag-clock-shift", str(args.clock_shift)]
        try:
            reader = Reader(args.ocr, err)
            proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=err, start_new_session=True)
            conn = None
            while conn is None and proc.poll() is None and time.monotonic() < limit:
                try:
                    conn, _ = door.accept()
                except TimeoutError:
                    continue
            if conn is not None:
                with conn:
                    try:
                        replies = answer(conn, recipe, reader, log, result, limit)
                    except Failed as e:
                        failure = e
            # The probe was told to stop, or lost its reader; either way it still writes its record.
            proc.wait(timeout=max(limit - time.monotonic(), 0))
            if failure:
                raise failure
        except (TimeoutError, subprocess.TimeoutExpired):
            raise (failure or Failed(PROBE, "it did not end in time")) from None
        finally:
            if proc is not None:
                # Its group too, which can outlive it.
                proc.poll()
                stage_d.stop_capture(proc, drain_group=True)
                result["exit"] = proc.returncode
            if reader is not None:
                reader.close()
    try:
        run = stage_d.load_json(run_dir / "run.json")
    except ValueError:
        raise Failed(PROBE, "its record is not whole") from None
    if isinstance(run, dict):
        result["run"] = {key: run.get(key) for key in ("schema", "vi_fields", "stopped_by_reader", "crash", "timed_out",
                                                       stage_d.HARNESS_FAILURE)}
    result["outcome"] = outcome_of(run, result, args.seconds * stage_d.FPS, replies)


def cmd_read(args) -> None:
    """One row per picture. Equal pictures are read once."""
    out = private(args.out)
    names = [(path.absolute().parts[-3:-2], re.fullmatch(r"snap-([0-9]+)", path.stem)) for path in args.pictures]
    if not all(key and KEY.fullmatch(key[0]) and field for key, field in names):
        raise SystemExit("recipe_lab: a picture is not a RUNS/<key>/driven/snap-<field>.png")
    digests = {path: sha256(path) for path in args.pictures}
    reader, read = Reader(args.ocr), {}
    try:
        for path, digest in digests.items():
            if digest not in read:
                read[digest] = reader.ask(str(path.absolute()))
    except Failed as e:
        raise SystemExit(f"recipe_lab: {e.what}: {e}") from None
    finally:
        reader.close()
    write_private(out, "".join(json.dumps(
        {"key": path.absolute().parts[-3], "field": int(path.stem.split("-")[1]), "sha256": digest, "lines": read[digest]}
    ) + "\n" for path, digest in digests.items()))
    print(f"{len(digests)} pictures, {len(read)} different")


def check(recipe: recipes.Recipe, rows: list[dict], intended: dict[str, list[int]]) -> dict:
    """For each screen: the intended fields it was found at, missed, and found at without being
    intended, and every picture of another game it matches."""
    hits = [(row["key"], row["field"], recipe.matches([line["text"] for line in row["lines"]])) for row in rows]
    report = {}
    for screen in recipe.screens:
        there = [(key, field) for key, field, found in hits if screen.name in found]
        own, meant = {field for key, field in there if key == recipe.rom[:12]}, set(intended.get(screen.name, []))
        report[screen.name] = {
            "found": sorted(own & meant), "missed": sorted(meant - own), "not intended": sorted(own - meant),
            "other games": sorted([key, field] for key, field in there if key != recipe.rom[:12])}
    return report


def cmd_check(args) -> None:
    out = private(args.out)
    recipe, _ = load_recipe(args.recipe)
    rows = [json.loads(line) for path in args.rows for line in path.read_text().splitlines()]
    intended = json.loads(args.intended.read_text()) if args.intended else {}
    if not set(intended) <= {screen.name for screen in recipe.screens}:
        raise SystemExit("recipe_lab: --intended names a screen the recipe does not have")
    report = check(recipe, rows, intended)
    write_private(out, json.dumps(report, indent=1) + "\n")
    print(", ".join(f"{sum(len(screen[what]) for screen in report.values())} {what}"
                    for what in ("found", "missed", "not intended", "other games")))


def main(argv: list[str] | None = None) -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    read, chk, run = (sub.add_parser(name) for name in ("read", "check", "run"))
    for p in (read, run):
        p.add_argument("--ocr", type=Path, required=True, help="the compiled tools/corpus-reel/ocr.swift")
    read.add_argument("--out", type=Path, required=True)
    read.add_argument("pictures", type=Path, nargs="+")
    for p in (chk, run):
        p.add_argument("--recipe", type=Path, required=True)
    chk.add_argument("--intended", type=Path, help='{"screen": [field, ...]} for the recipe\'s own game')
    chk.add_argument("--out", type=Path, required=True, help="the report, which names the recipe's screens")
    chk.add_argument("rows", type=Path, nargs="+")
    run.add_argument("--rom", type=Path, required=True)
    run.add_argument("--start", type=Path, required=True, help="what the save devices hold, as in a script table")
    run.add_argument("--out", type=Path, required=True, help="a new private directory")
    run.add_argument("--seconds", type=int, required=True)
    run.add_argument("--policy", type=Path, default=stage_d.DEFAULT_POLICY)
    run.add_argument("--probe", type=Path, default=stage_d.BIN)
    run.add_argument("--ffmpeg", default=shutil.which("ffmpeg"))
    run.add_argument("--nice", type=int, default=15)
    run.add_argument("--clock-shift", type=int, metavar="TICKS", help="the probe's --diag-clock-shift")
    args = ap.parse_args(argv)
    # What this and the probe write is the owner's only.
    before = os.umask(0o077)
    try:
        {"read": cmd_read, "check": cmd_check, "run": cmd_run}[args.cmd](args)
    except OSError as e:
        raise SystemExit(f"recipe_lab: a file it was given cannot be used: {e.strerror}") from None
    except (ValueError, KeyError, TypeError) as e:
        raise SystemExit(f"recipe_lab: a file it was given is malformed ({type(e).__name__})") from None
    finally:
        os.umask(before)


if __name__ == "__main__":
    main()
