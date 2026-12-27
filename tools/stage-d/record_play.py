#!/usr/bin/env python3
"""Stage a private batch of launchers, or run exactly one of them."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

import field_scripts
import save_manifest
from script_from_flight import Refused, convert, need, prefix_length, read

KEY = re.compile(r"[0-9a-f]{12}")
ROM_SUFFIXES = (".z64", ".n64", ".v64")
MAP = ".n64-pad.map"
CLOSE = "Close the game window when you are done."
TOOLS = ("record_play.py", "script_from_flight.py", "script_from_run.py", "field_scripts.py",
         "stage_d.py", "save_manifest.py")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def game(root, old, key):
    need(isinstance(key, str) and KEY.fullmatch(key), "invalid game code")
    local = root/"roms"/key
    if local.exists() or local.is_symlink():
        need(not local.parent.is_symlink() and not local.is_symlink() and local.is_dir(), "the lab folder changed")
        files = [p for p in local.iterdir() if p.suffix.lower() in ROM_SUFFIXES]
        need(len(files) == 1, "expected one game file")
        need(not files[0].is_symlink(), "the lab file changed")
    else:
        files = [p for p in (old/".roms"/key).iterdir() if p.suffix.lower() in ROM_SUFFIXES]
    need(len(files) == 1 and files[0].is_file(), "expected one game file")
    raw = files[0].read_bytes()
    digest = sha(save_manifest.normalize_rom(raw))
    raw_digest = sha(raw)
    need(key in (digest[:12], raw_digest[:12]), "the game file changed")
    return files[0], dict(raw=raw_digest, rom=digest)


def instructions(entry, choice):
    need(isinstance(choice, dict) and set(choice) == {"rom_sha256", "pak", "lines"}
         and choice["rom_sha256"] == entry["rom"], "the game does not match the plan")
    need(choice["pak"] in ("controller", "rumble"), "unknown controller pak choice")
    lines = choice["lines"]
    need(isinstance(lines, list) and 1 <= len(lines) <= 2
         and all(isinstance(line, str) and line.isprintable() and line.strip() for line in lines),
         "expected one or two lines of instructions")
    return choice["pak"] == "controller", [line for line in lines if line != CLOSE] + [CLOSE]


def check_tools(root):
    tools = root/"bin"
    for folder in (root, tools, root/"profile", root/"recordings", root/"logs"):
        need(folder.is_dir() and not folder.is_symlink(), "the private folder changed")
    manifest = (tools/"batch.json").read_bytes()
    pins = json.loads(manifest)
    for name in ("fn64", MAP, *TOOLS):
        need(sha((tools/name).read_bytes()) == pins[name], "the lab build or controls changed")
    return sha(manifest), pins


def check_binary(binary, expected_rom=None, sandbox_parent=None):
    with tempfile.TemporaryDirectory(dir=sandbox_parent) as sandbox:
        info = subprocess.run([str(binary), "--profile-dir", sandbox, "--print-build-info"],
                              cwd=sandbox, env=environment(sandbox, ""), capture_output=True)
        need(info.returncode == 0, "expected a lab build with play-recording")
        payload = json.loads(info.stdout)
        need(isinstance(payload, dict) and "play-recording" in payload.get("features", ()),
             "expected a lab build with play-recording")
        native_rom = payload.get("native_rom")
        if expected_rom is not None and native_rom is not None:
            need(native_rom == expected_rom, "native build is for another game")
        return payload


def find_aot_binary(aot_cache, key, rom):
    candidates = (
        aot_cache/rom/f"fn64-{rom}",
        aot_cache/f"fn64-{rom}",
        aot_cache/f"fn64-{key}",
    )
    found = [p for p in candidates if p.exists() or p.is_symlink()]
    if not found:
        return None
    need(len(found) == 1 and not found[0].is_symlink() and found[0].is_file(),
         "expected one native build file")
    return found[0]


def install(root, old, binary):
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if any(p.name != "roms" for p in root.iterdir()):
        raise FileExistsError
    for folder in ("bin", "profile", "recordings", "logs"):
        (root/folder).mkdir(mode=0o700)
    tools = root/"bin"
    shutil.copy2(binary, tools/"fn64")
    check_binary(tools/"fn64", sandbox_parent=root)
    shutil.copyfile(old/MAP, tools/MAP)
    for name in TOOLS:
        shutil.copyfile(Path(__file__).with_name(name), tools/name)
    with (tools/"batch.json").open("x") as manifest:
        json.dump({name: sha((tools/name).read_bytes()) for name in ("fn64", MAP, *TOOLS)}, manifest)


def stage(root, old, binary, keys, plan=None, aot_cache=None):
    need(1 <= len(keys) <= 10 and len(set(keys)) == len(keys), "select one to ten different games")
    need(binary is not None or plan is not None, "--add requires --plan")
    need(not root.is_symlink(), "the private folder changed")
    if aot_cache is not None:
        need(aot_cache.is_dir() and not aot_cache.is_symlink(), "native build folder is missing")
    config = tomllib.loads((old/".profile/config/fn64.toml").read_text()) if plan is None else {}
    games = {}
    for key in keys:
        _, entry = game(root, old, key)
        pin = root/"bin"/f"{key}.json"
        command = root/f"{key}.command"
        runner_dst = root/"bin"/f"fn64-{key}"
        if any(p.exists() or p.is_symlink() for p in (pin, command, runner_dst)):
            raise FileExistsError
        if plan is None:
            settings = config.get("game", {}).get(entry["rom"], {}).get("settings", {})
            pak = settings.get("controller-pak")
            need(pak is None or type(pak) is bool, "unknown controller pak choice")
            lines = ["Get through the menus and play for about 10 seconds.", CLOSE]
        else:
            need(isinstance(plan, dict) and key in plan, "missing game in the plan")
            pak, lines = instructions(entry, plan[key])
        aot_src = find_aot_binary(aot_cache, key, entry["rom"]) if aot_cache is not None else None
        if aot_src is not None:
            check_binary(aot_src, expected_rom=entry["rom"])
        games[key] = (entry | dict(pak=pak), lines, pin, command, aot_src)
    if binary is not None:
        install(root, old, binary)
    batch, _ = check_tools(root)
    for key, (entry, lines, pin, command, aot_src) in games.items():
        if aot_src is not None:
            runner_name = f"fn64-{key}"
            runner_dst = root/"bin"/runner_name
            shutil.copy2(aot_src, runner_dst)
            entry = entry | dict(runner=runner_name, runner_sha256=sha(runner_dst.read_bytes()))
        manifest = json.dumps(entry | dict(batch=batch)).encode()
        with pin.open("xb") as output:
            output.write(manifest)
        with command.open("x") as output:
            output.write(f"""#!/bin/zsh
set -eu
umask 077
printf '%s\\n' {key} {shlex.join(lines)}
cd "${{0:A:h}}"
if [[ ! -r ./bin/record_play.py ]]; then
    echo '{key}  0 fields  cut short. The launcher is missing.'
    exit 1
fi
exec {shlex.quote(sys.executable)} -B -E -s ./bin/record_play.py --play {key} --batch {sha(manifest)}
""")
        command.chmod(0o700)


def environment(cwd, mapping):
    env = {k: os.environ[k] for k in ("PATH", "LANG", "TMPDIR", "LC_ALL") if k in os.environ}
    env.update(HOME=str(cwd), CFFIXED_USER_HOME=str(cwd), SDL_GAMECONTROLLERCONFIG=mapping)
    return env


def play(root, old, key, batch):
    fields = 0
    raw = None
    try:
        tools = root/"bin"
        need(isinstance(key, str) and KEY.fullmatch(key), "invalid game code")
        shared, pins = check_tools(root)
        manifest = (tools/f"{key}.json").read_bytes()
        need(sha(manifest) == batch, "the game settings changed")
        entry = json.loads(manifest)
        need(entry["batch"] == shared, "the batch settings changed")
        path, identity = game(root, old, key)
        need(all(entry[k] == v for k, v in identity.items()), "wrong game file")
        mapping = (tools/MAP).read_text().strip()
        need(mapping, "controller mapping is missing")
        need(shutil.disk_usage(root).free >= 256 << 20, "check free space")
        runner_name = entry.get("runner")
        if runner_name is not None:
            need(runner_name == f"fn64-{key}", "the game settings changed")
            runner = tools/runner_name
            need(not runner.is_symlink() and runner.is_file(), "the lab build or controls changed")
            runner_sha = sha(runner.read_bytes())
            need(runner_sha == entry.get("runner_sha256"), "the lab build or controls changed")
        else:
            runner = tools/"fn64"
            runner_sha = pins["fn64"]
        session = Path(tempfile.mkdtemp(prefix=key+"-", dir=root/"recordings"))
        profile = root/"profile"/session.name
        need(not profile.exists() and not profile.is_symlink(), "a fresh profile is required")
        raw = session/"play.jsonl"
        args = [str(runner), "--rom", str(path), "--profile-dir", str(profile), "--record-flight", str(raw)]
        if entry["pak"] is not None:
            args += ["--record-controller-pak", str(entry["pak"]).lower()]
        with (root/"logs"/(session.name+".log")).open("xb") as log:
            result = subprocess.run(args, cwd=session, env=environment(session, mapping),
                                    stdout=log, stderr=subprocess.STDOUT)
        if result.returncode == 78 and not raw.exists():
            raise Refused("connect only one controller and try again")
        need(raw.is_file(), "could not start with the pinned profile, settings or storage")
        with raw.open("rb") as stream:
            data = read(stream)
        fields = data.fields
        needs_check = result.returncode != 0
        need(data.header["rom_sha256"] == entry["rom"] and
             data.header["timing_stamp"]["raw_file_key"] == entry["raw"][:12], "game identity changed")
        if entry["pak"] is not None:
            need((data.header["power_on"]["accessory"] == "blank") == entry["pak"], "wrong pak")
        convert(data, session/"scripts")
        with (session/"session.json").open("x") as receipt:
            json.dump(dict(status="needs_check" if needs_check else "pending_replay", shell_sha256=runner_sha,
                           engine=data.header["engine"], recording_sha256=sha(raw.read_bytes())), receipt)
        if needs_check:
            print(f"{key}  {fields} fields  saved, needs a check. The game exited with an error.")
            return 1
        print(f"{key}  {fields} fields  saved. Recording complete. Replay pending.")
        return 0
    except (OSError, ValueError, KeyError, TypeError, RecursionError, KeyboardInterrupt) as err:
        if raw and not fields:
            try:
                with raw.open("rb") as stream:
                    fields = prefix_length(stream)
            except OSError:
                pass
        why = str(err) if isinstance(err, Refused) else "check the lab files and free space"
        if isinstance(err, KeyboardInterrupt):
            why = "recording interrupted"
        print(f"{key}  {fields} fields  cut short. Not usable. {why}.")
        return 1


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--stage", type=Path, metavar="LAB_BINARY")
    mode.add_argument("--add", action="store_true", help="add keys to an existing lab")
    mode.add_argument("--play", metavar="KEY")
    parser.add_argument("--plan", type=Path, help="private JSON with one pak and instructions per key")
    parser.add_argument("--aot-cache", type=Path, help="private directory of per-ROM Static AOT builds")
    parser.add_argument("--batch")
    parser.add_argument("keys", nargs="*")
    args = parser.parse_args()
    old = Path.home()/"fn64-stuck-games"
    if args.play:
        need(KEY.fullmatch(args.play) and not args.keys and args.aot_cache is None, "choose one game code")
        return play(Path(__file__).resolve().parents[1], old, args.play, args.batch)
    try:
        plan = json.loads(args.plan.read_bytes(), object_pairs_hook=field_scripts.unique) if args.plan else None
    except field_scripts.TableError:
        raise Refused("The plan repeats a key. Use each key once.") from None
    stage(Path.home()/"fn64-lab/1067", old, args.stage, args.keys, plan, aot_cache=args.aot_cache)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit("Interrupted. Check the last recording before trying again.")
    except (OSError, ValueError, TypeError, KeyError) as err:
        sys.exit(str(err) if isinstance(err, Refused) else "Check the batch, lab binary and new folder.")
