#!/usr/bin/env python3
"""Replay the rows of forensics_replays.toml once each with exception forensics on.

  forensics_replay.py list                     # what would run, with field counts; reads no ROM
  forensics_replay.py run --index INDEX.json --binary BIN --out DIR --window-granted
  forensics_replay.py report --out DIR         # a summary; each row's samples go to DIR/<key>/samples.txt,
                                               # its machine snapshots to DIR/<key>/snapshots/

A replay is an ordinary Stage D driven capture (same policy, seed and save binding), so its
frames must match a saved driven capture of the same ROM at the same commit; --baseline compares
them, and says so when they do not cover every field of the row. Rows run one at a time.
`run` refuses to start without --window-granted, because the machine's replay window has an owner.

Samples hold guest instructions and memory. They are never printed: DIR must be outside every git
checkout and readable by its owner only (it is made so when it does not exist).
A row that a killed replay left unfinished is refused, not written into; move its folder away.
Nothing here prints a ROM path or title: rows are 12-digit keys.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import secrets
import subprocess
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

import save_manifest
import stage_d

HERE = Path(__file__).resolve().parent
LIST = HERE / "forensics_replays.toml"
SCHEMA = "fn64.stage-d.forensics-replays.v1"
KEY_DIGITS = 12


@dataclass(frozen=True)
class Replay:
    key: str
    fields: int
    secs: int
    ram_watch: str
    declared_save: bool
    seen: str
    question: str


def load_list(path: Path = LIST) -> list[Replay]:
    doc = tomllib.loads(path.read_text())
    if doc.get("schema") != SCHEMA:
        raise SystemExit(f"forensics_replay: {path.name} is not {SCHEMA}")
    replays = []
    for row in doc["replay"]:
        row = {"declared_save": False, **doc["defaults"], **row}
        if len(row["key"]) != KEY_DIGITS or set(row["key"]) - set("0123456789abcdef"):
            raise SystemExit(f"forensics_replay: {row['key']!r} is not a {KEY_DIGITS}-digit key")
        if row["fields"] <= 0 or row["secs"] <= 0:
            raise SystemExit(f"forensics_replay: {row['key']}: fields and secs must be positive")
        replays.append(Replay(**row))
    if len({r.key for r in replays}) != len(replays):
        raise SystemExit("forensics_replay: a key is listed twice")
    return replays


def choose(replays: list[Replay], keys: list[str] | None) -> list[Replay]:
    if not keys:
        return replays
    unknown = set(keys) - {r.key for r in replays}
    if unknown:
        raise SystemExit(f"forensics_replay: not in the list: {sorted(unknown)}")
    return [r for r in replays if r.key in keys]


def rom_paths(index: Path, replays: list[Replay]) -> dict[str, Path]:
    """Key to ROM path, from an authorized index (`{"entries": [{"sha256", "path"}]}`)."""
    entries = json.loads(index.read_text())["entries"]
    paths = {}
    for replay in replays:
        found = [e for e in entries if e["sha256"].startswith(replay.key)]
        if len(found) != 1:
            raise SystemExit(f"forensics_replay: {replay.key}: {len(found)} index entries, expected 1")
        paths[replay.key] = Path(found[0]["path"])
    return paths


def command(replay: Replay, binary: Path, rom: Path, out: Path, cap_secs: int, manifest: Path | None) -> list[str]:
    cmd = [str(binary), "--rom", str(rom), "--out-dir", str(out), "--policy", str(HERE / "policy" / "explore.toml"),
           "--seconds", str(replay.fields / stage_d.FPS), "--timeout-secs", str(cap_secs), "--diag-census"]
    if replay.declared_save:
        if manifest is None:
            raise SystemExit(f"forensics_replay: {replay.key} was seen with a declared save; give --save-manifest")
        cmd += ["--save-manifest", str(manifest)]
    return cmd


def environment(replay: Replay, base: dict[str, str], snapshots: Path) -> dict[str, str]:
    """`base` without its FN64_* names, which could change the run, plus this row's switches."""
    env = {k: v for k, v in base.items() if not k.startswith("FN64_") or k == "FN64_RUN_SLOT_CLI"}
    return env | {
        "FN64_EXC_RAM_WATCH": replay.ram_watch,
        "FN64_EXC_VECTOR_WATCH": "1",
        "FN64_EXC_STORM_CUTOFF": "1",
        "FN64_EXC_SNAPSHOTS": str(snapshots),
    }


def private_dir(path: Path) -> Path:
    """`path`, created for its owner only; refused inside a git checkout or when others can read it."""
    path = path.resolve()
    for folder in (path, *path.parents):
        if (folder / ".git").exists():
            raise SystemExit(f"forensics_replay: --out {path} is inside a git checkout; samples hold guest data")
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    if path.stat().st_mode & 0o077:
        raise SystemExit(f"forensics_replay: --out {path} is readable by others; chmod 700 it")
    return path


def row_dir(root: Path, key: str) -> Path:
    """The folder of one row: like any output folder, and no link to somewhere else."""
    if (root / key).is_symlink():
        raise SystemExit(f"forensics_replay: {root / key} is a link")
    return private_dir(root / key)


def fresh_file(folder: Path, name: str):
    """A new owner-only file at `folder/name`. What had that name, a link included, is replaced, not written."""
    at = os.open(folder, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        new = f".{name}.{secrets.token_hex(4)}"
        opened = os.open(new, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=at)
        os.replace(new, name, src_dir_fd=at, dst_dir_fd=at)
    finally:
        os.close(at)
    return os.fdopen(opened, "wb")


@contextlib.contextmanager
def owner_only():
    """New files, a capture's included, are for their owner only."""
    before = os.umask(0o077)
    try:
        yield
    finally:
        os.umask(before)


def baseline_verdict(run: dict, baseline: dict, fields: int) -> str:
    """How the frames of the row's `fields` compare with `baseline`, and over how many of them."""
    mine, theirs = run["trace"]["frame"][:fields], baseline["trace"]["frame"][:fields]
    compared = min(len(mine), len(theirs))
    differs = next((i for i in range(compared) if mine[i] != theirs[i]), None)
    if differs is not None:
        return f"DIFFER from field {differs}"
    if compared < fields:
        so_far = ", identical so far" if compared else ""
        return f"INCOMPLETE: {compared} of {fields} fields compared{so_far}"
    verdict = f"identical over all {fields} fields"
    presented = {frame for frame in mine if frame}
    if len(presented) > 1:
        return verdict
    return f"{verdict} (weak: " + ("1 distinct frame)" if presented else "no frame was ever presented)")


def snapshot_summary(folder: Path) -> str:
    """Which machine snapshots a replay left, and at which field; a run that ended by itself has an `end`."""
    taken = [json.loads(path.read_text()) for path in sorted(folder.glob("*.json"))]
    kinds = [f"{s['kind']} at field {s['field']}{' with RDRAM' if s['rdram_image'] else ''}" for s in taken]
    missing = "" if any(s["kind"] == "end" for s in taken) else "; NO END SNAPSHOT"
    return f"{len(taken)} machine snapshots: {', '.join(kinds) or 'none'}{missing}"


def saved_run(roots: list[Path], key: str) -> dict | None:
    """The saved driven capture of `key` under a Stage D `runs/`, paired or forensics directory."""
    for root in roots:
        named = [root / key / "driven" / "run.json", root / key / "run.json"]
        for path in named + sorted(root.glob("*/driven/run.json")):
            run = stage_d.load_run(path)
            if run and (run.get("rom_sha256") or "").startswith(key):
                return run
    return None


def cmd_list(args) -> None:
    replays = choose(load_list(), args.key)
    for r in replays:
        print(f"{r.key}  {r.fields:5} fields ({r.fields / stage_d.FPS:5.1f} s emulated)  about {r.secs} s  "
              f"watch {r.ram_watch}{'  declared save' if r.declared_save else ''}")
        print(f"    seen: {r.seen}\n    asks: {r.question}")
    print(f"{len(replays)} replays, about {sum(r.secs for r in replays) / 60:.0f} min in all, one at a time")


def cmd_run(args) -> None:
    if not args.window_granted:
        raise SystemExit("forensics_replay: the replay window is not yours until its owner says so; "
                         "pass --window-granted then")
    replays = choose(load_list(), args.key)
    args.out = private_dir(args.out)
    paths = rom_paths(args.index, replays)
    if args.save_manifest is not None:
        save_manifest.validate(args.save_manifest.read_bytes())
    slot = stage_d.run_slot_prefix()
    todo = []
    for replay in replays:
        out = row_dir(args.out, replay.key)
        if (out / "run.json").exists():
            print(f"{replay.key}: kept (run.json exists)", flush=True)
        elif any(out.iterdir()):
            # The capture opens its files by name, so an old link there would lead it out of the folder.
            raise SystemExit(f"forensics_replay: {out} holds an unfinished replay; move it away first")
        else:
            todo.append((replay, out))
    for replay, out in todo:
        cmd = command(replay, args.binary, paths[replay.key], out, args.cap_secs, args.save_manifest)
        if os.name == "posix":
            cmd = ["nice", "-n", "10"] + cmd
        env = environment(replay, dict(os.environ), private_dir(out / "snapshots"))
        with owner_only(), fresh_file(out, "stderr.log") as err:
            rc = subprocess.run(slot + cmd, stdout=subprocess.DEVNULL, stderr=err, env=env, check=False).returncode
        print(f"{replay.key}: exit {rc}", flush=True)
    cmd_report(args)


def cmd_report(args) -> None:
    args.out = private_dir(args.out)
    for replay in choose(load_list(), args.key):
        if not os.path.lexists(args.out / replay.key):
            print(f"\n{replay.key}: no record")
            continue
        out = row_dir(args.out, replay.key)
        run = stage_d.load_run(out / "run.json")
        census_path = out / "diag-census.json"
        if run is None or not census_path.exists():
            print(f"\n{replay.key}: no record")
            continue
        census = json.loads(census_path.read_text())
        forensics = census.get("exception_forensics")
        if forensics is None or "ram_writes" not in forensics:
            raise SystemExit(f"forensics_replay: {replay.key}: the RAM watch was not armed in this record")
        print(f"\n{replay.key}: {run['vi_fields']}/{replay.fields} fields, {run.get('wall_secs', 0):.0f} s, "
              f"crash {bool(run.get('crash'))}, storm {forensics.get('storm') is not None}, "
              f"{forensics['ram_writes']['total']} watched writes")
        if args.baseline:
            saved = saved_run(args.baseline, replay.key)
            verdict = "none saved" if saved is None else baseline_verdict(run, saved, replay.fields)
            print(f"  baseline frames: {verdict}")
        print(f"  asks: {replay.question}")
        samples = [e["id"] for e in census["entries"] if e["id"].startswith("exc.sample:")]
        with fresh_file(out, "samples.txt") as kept:
            kept.write("".join(f"{sample}\n" for sample in samples).encode())
        print(f"  {len(samples)} samples in {out / 'samples.txt'}")
        print(f"  {snapshot_summary(out / 'snapshots')}")


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    listing = sub.add_parser("list")
    listing.set_defaults(func=cmd_list)
    run = sub.add_parser("run")
    run.add_argument("--index", type=Path, required=True)
    run.add_argument("--binary", type=Path, default=stage_d.BIN)
    run.add_argument("--save-manifest", type=Path)
    run.add_argument("--cap-secs", type=int, default=1800, help="emulation-thread CPU seconds per replay")
    run.add_argument("--window-granted", action="store_true")
    run.set_defaults(func=cmd_run)
    report = sub.add_parser("report")
    report.set_defaults(func=cmd_report)
    for command_parser in (run, report):
        command_parser.add_argument("--out", type=Path, required=True)
        command_parser.add_argument("--baseline", type=Path, action="append",
                                    help="a directory of saved captures; repeatable")
    for command_parser in (listing, run, report):
        command_parser.add_argument("--key", action="append", help="only this row; repeatable")
    args = parser.parse_args(argv)
    args.func(args)


if __name__ == "__main__":
    main(sys.argv[1:])
