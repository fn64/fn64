#!/usr/bin/env python3
"""Read saved pictures, check a recipe on them, and run one live (README.md, "Recipes").

  recipe_lab.py read  --out ROWS.jsonl RUNS/<key>/driven/snap-01800.png ...
  recipe_lab.py check --recipe GAME.toml [--intended LABELS.json] ROWS.jsonl ...
  recipe_lab.py run   --recipe GAME.toml --start START.json --rom ROM --out NEW-DIR --seconds 180

A lab tool: no scorer accepts these runs. Recipes, words read from games and pictures are private;
keep every path here out of git.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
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


class ReaderFailed(Exception):
    pass


class Reader:
    """The compiled `tools/corpus-reel/ocr.swift`: a path in, its text lines out."""

    def __init__(self, binary: Path):
        self.proc = subprocess.Popen(["nice", "-n", "10", str(binary)], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.rest = b""
        self.last: tuple[str | None, list[dict]] = (None, [])

    def read(self, path: str | None) -> list[dict]:
        """The probe names a picture again when it has not changed."""
        if path != self.last[0]:
            self.last = (path, self.ask(path) if path else [])
        return self.last[1]

    def ask(self, path: str) -> list[dict]:
        try:
            self.proc.stdin.write(path.encode() + b"\n")
            self.proc.stdin.flush()
        except OSError:
            raise ReaderFailed("it ended") from None
        until = time.monotonic() + READ_SECS
        while b"\n" not in self.rest:
            if not select.select([self.proc.stdout], [], [], max(until - time.monotonic(), 0))[0]:
                raise ReaderFailed(f"no answer in {READ_SECS} s")
            more = os.read(self.proc.stdout.fileno(), 1 << 16)
            if not more:
                raise ReaderFailed("it ended")
            self.rest += more
        line, self.rest = self.rest.split(b"\n", 1)
        try:
            answer = json.loads(line)
            if answer["path"] != path or "error" in answer:
                raise ReaderFailed("it could not read a picture")
            return [dict(found) for found in answer["lines"] if isinstance(found["text"], str)]
        except (ValueError, KeyError, TypeError):
            raise ReaderFailed("its answer is malformed") from None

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


def write_private(path: Path, text: str) -> None:
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
        f.write(text)


def load_recipe(path: Path) -> tuple[recipes.Recipe, str]:
    try:
        data = path.read_bytes()
        return recipes.Recipe(data.decode()), hashlib.sha256(data).hexdigest()
    except OSError as e:
        raise SystemExit(f"recipe_lab: the recipe is unreadable: {e.strerror}") from None
    except (UnicodeDecodeError, recipes.RecipeError) as e:
        raise SystemExit(f"recipe_lab: recipe: {e}") from None


def answer(looks, conn, recipe: recipes.Recipe, reader: Reader, log) -> dict:
    """Play `recipe` against a probe's looks until the run or the recipe ends. Every look is logged
    with what was read, which screens that is, and the reply."""
    outcome: dict = {"outcome": "run ended first", "screen": None, "detail": "", "field": 0}

    def note(what: str, screen: str | None) -> None:
        if what == "finished":
            outcome["outcome"] = "finished"
        else:
            notes.append(screen)

    playing = recipes.play(recipe, note)
    next(playing)
    presses = 0
    for line in looks:
        look, notes = json.loads(line), []
        outcome["field"] = look["field"]
        lines: list[dict] = []
        try:
            if look["rom"] != recipe.rom:
                raise recipes.Stopped("another game", None, "the ROM is not the recipe's")
            lines = reader.read(look["picture"])
            seen = recipes.Look(look["field"], [found["text"] for found in lines], look["changes"], look["reads"],
                                look["sound"])
            reply = playing.send(seen)
            presses += reply.get("pad", {}).get("hold", 0) > 0
        except recipes.Stopped as stop:
            reply = {"stop": {}}
            outcome |= {"outcome": stop.reason, "screen": stop.screen, "detail": stop.detail}
        except ReaderFailed as e:
            reply = {"stop": {}}
            outcome |= {"outcome": "reader failed", "detail": str(e)}
        picture = look["picture"] and Path(look["picture"]).name
        log.write(json.dumps(look | {"picture": picture, "lines": lines, "recognised": notes, "reply": reply,
                                     "matches": recipe.matches([found["text"] for found in lines])}) + "\n")
        log.flush()
        try:
            conn.sendall(json.dumps(reply).encode() + b"\n")
        except ConnectionError:
            break  # The probe is gone; its record, or its exit code, says why.
        if "stop" in reply:
            break
    return outcome | {"presses": presses}


def cmd_run(args) -> None:
    recipe, digest = load_recipe(args.recipe)
    policy = tomllib.loads(args.policy.read_text())["name"]
    if recipe.policy not in (None, policy):
        raise SystemExit(f"recipe_lab: the recipe plays on with {recipe.policy}, and --policy is {policy}")
    if not args.ffmpeg:
        raise SystemExit("recipe_lab: ffmpeg not found; give --ffmpeg")
    cap = stage_d.default_cap_secs(args.seconds)
    slot = stage_d.run_slot_prefix()
    result = {"schema": RESULT_SCHEMA, "rom": recipe.rom, "recipe_sha256": digest, "reader": reader_of(args.ocr)}
    out = args.out.expanduser().absolute()
    try:
        out.mkdir(mode=0o700, parents=True)
    except FileExistsError:
        raise SystemExit("recipe_lab: --out already exists; give a new directory") from None
    shutil.copyfile(args.recipe, out / "recipe.toml")
    run_dir, proc, reader = out / "run", None, None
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
        limit = time.monotonic() + stage_d.capture_wall_secs(cap) + (2 * stage_d.RUN_SLOT_WAIT_SECS if slot else 0)
        try:
            reader = Reader(args.ocr)
            proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=err, start_new_session=True)
            conn = None
            while conn is None and proc.poll() is None and time.monotonic() < limit:
                try:
                    conn, _ = door.accept()
                except TimeoutError:
                    continue
            if conn is None:
                result |= {"outcome": "the probe never asked", "detail": "see stderr.log"}
            else:
                with conn:
                    conn.settimeout(max(limit - time.monotonic(), 1))
                    with conn.makefile("rb") as looks:
                        result |= answer(looks, conn, recipe, reader, log)
                    proc.wait(timeout=max(limit - time.monotonic(), 1))
        except (TimeoutError, subprocess.TimeoutExpired):
            result |= {"outcome": "the probe hung"}
        finally:
            if proc is not None and proc.poll() is None:
                stage_d.stop_capture(proc)
            if reader is not None:
                reader.close()
    run = stage_d.load_json(run_dir / "run.json") or {}
    result["exit"] = proc.returncode
    result["run"] = {key: run.get(key) for key in ("schema", "vi_fields", "crash", "timed_out", stage_d.HARNESS_FAILURE)}
    write_private(out / "result.json", json.dumps(result, indent=1) + "\n")
    print(f"{recipe.rom[:12]}: {result['outcome']}" + (f" at {result['screen']}" if result.get("screen") else "")
          + f", {result.get('presses', 0)} presses, exit {result['exit']}")


def cmd_read(args) -> None:
    """One row per picture. Equal pictures are read once."""
    digests = {path: sha256(path) for path in args.pictures}
    reader, read = Reader(args.ocr), {}
    try:
        for path, digest in digests.items():
            if digest not in read:
                read[digest] = reader.ask(str(path.absolute()))
    except ReaderFailed as e:
        raise SystemExit(f"recipe_lab: the reader failed: {e}") from None
    finally:
        reader.close()
    write_private(args.out, "".join(json.dumps(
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
    recipe, _ = load_recipe(args.recipe)
    rows = [json.loads(line) for path in args.rows for line in path.read_text().splitlines()]
    intended = json.loads(args.intended.read_text()) if args.intended else {}
    if not set(intended) <= {screen.name for screen in recipe.screens}:
        raise SystemExit("recipe_lab: --intended names a screen the recipe does not have")
    print(json.dumps(check(recipe, rows, intended), indent=1))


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
    {"read": cmd_read, "check": cmd_check, "run": cmd_run}[args.cmd](args)


if __name__ == "__main__":
    main()
