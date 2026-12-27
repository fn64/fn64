import hashlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

import record_play as lab
from test_script_from_flight import HEADER, TRACE


class Launch(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        home = Path(temp.name)
        self.lab = home/"fn64-lab"/"1067"
        self.old = home/"fn64-stuck-games"
        image = bytes.fromhex("80371240") + bytes(64)
        self.digest = hashlib.sha256(image).hexdigest()
        self.key = self.digest[:12]
        self.rom = self.old/".roms"/self.key/"demo.z64"
        self.rom.parent.mkdir(parents=True)
        self.rom.write_bytes(image)
        config = self.old/".profile"/"config"
        config.mkdir(parents=True)
        (config/"fn64.toml").write_text(f"[game.{self.digest}.settings]\ncontroller-pak=true\n")
        (self.old/".n64-pad.map").write_text("test mapping\n")
        self.bin = home/"fn64"
        self.bin.write_text("""#!/bin/sh
if [ "$3" = --print-build-info ]; then
    echo '{"features":["play-recording"]}'
    exit 0
fi
exit 1
""")
        self.bin.chmod(0o700)
        lab.stage(self.lab, self.old, self.bin, [self.key])
        self.batch = lab.sha((self.lab/"bin"/f"{self.key}.json").read_bytes())
        self.sessions = []

    def game(self, args, *, cwd, env, **kwargs):
        self.assertNotIn("FN64_RENDER", env)
        self.assertEqual(env["SDL_GAMECONTROLLERCONFIG"], "test mapping")
        self.assertEqual(env["HOME"], str(cwd))
        self.assertEqual(args[args.index("--record-controller-pak")+1], "true")
        profile = Path(args[args.index("--profile-dir")+1])
        self.assertEqual(profile.parent, self.lab/"profile")
        self.assertFalse(profile.exists())
        profile.mkdir()
        log = Path(args[args.index("--record-flight")+1])
        self.sessions.append(log)
        header = HEADER | dict(rom_sha256=self.digest, timing_stamp=HEADER["timing_stamp"] | dict(raw_file_key=self.key),
                               power_on=HEADER["power_on"] | dict(accessory="blank"))
        log.write_text("".join(json.dumps(x)+"\n" for x in [header]+TRACE[1:]))
        return subprocess.CompletedProcess(args, 0)

    def launch(self, game):
        out = io.StringIO()
        with patch.dict(os.environ, FN64_RENDER="other"), patch("subprocess.run", game), redirect_stdout(out):
            lab.play(self.lab, self.old, self.key, self.batch)
        return out.getvalue().strip()

    def test_isolated_repeat_launch_and_crash(self):
        cmd = (self.lab/f"{self.key}.command").read_text()
        self.assertIn("Close the game window when you are done.", cmd)
        self.assertNotIn(self.rom.name, cmd)
        self.assertFalse(list(self.lab.rglob("*.z64")))
        for _ in range(2):
            self.assertIn(f"{self.key}  5 fields  saved", self.launch(self.game))
        self.assertNotEqual(*self.sessions)
        def crash(args, **kwargs):
            self.game(args, **kwargs)
            log = self.sessions[-1]
            log.write_bytes(log.read_bytes().split(b'{"end"')[0]+b'{"end"')
            return subprocess.CompletedProcess(args, -9)
        self.assertIn("5 fields  cut short", self.launch(crash))
        self.assertTrue(self.sessions[0].read_text().endswith('5}\n'))
        self.assertFalse((self.sessions[-1].parent/"scripts").exists())

    def test_fail_before_launch_if_pins_change(self):
        for path in [self.rom, self.lab/"bin"/"fn64", self.lab/"bin"/".n64-pad.map", self.lab/"bin/batch.json"]:
            original = path.read_bytes()
            path.write_bytes(b"changed")
            self.assertIn("cut short", self.launch(self.fail))
            path.write_bytes(original)
        with patch("shutil.disk_usage", return_value=type("Disk", (), dict(free=0))):
            self.assertIn("free space", self.launch(self.fail))
        with self.assertRaises(FileExistsError):
            lab.stage(self.lab, self.old, self.bin, [self.key])

    @unittest.skipUnless(Path("/bin/zsh").exists(), "the Mac launcher uses zsh")
    def test_command_runs_one_game_and_returns(self):
        command = self.lab/f"{self.key}.command"
        result = subprocess.run([str(command)], capture_output=True, text=True,
                                env=dict(HOME=str(self.old.parent), PATH=os.environ["PATH"]))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(result.stdout.splitlines()[0], self.key)
        self.assertIn("10 seconds", result.stdout)
        self.assertIn("cut short", result.stdout)
        self.assertEqual(len(list((self.lab/"logs").iterdir())), 1)

    def extra(self):
        image = self.rom.read_bytes() + bytes(4)
        digest = lab.sha(image)
        key = digest[:12]
        folder = self.lab/"roms"/key
        folder.mkdir(parents=True)
        rom = folder/f"{key}.z64"
        rom.write_bytes(image)
        return key, rom, {key: dict(rom_sha256=digest, pak="controller", lines=["Try a match."])}

    def test_add_pins_a_private_copy_and_preserves_trial(self):
        key, rom, plan = self.extra()
        self.launch(self.game)
        before = {p: p.read_bytes() for p in self.lab.rglob("*") if p.is_file()}
        lab.stage(self.lab, self.old, None, [key], plan)
        self.assertTrue(all(p.read_bytes() == data for p, data in before.items()))
        command = self.lab/f"{key}.command"
        self.assertIn("Try a match.", command.read_text())
        self.assertIn("Close the game window when you are done.", command.read_text())
        pin = (self.lab/"bin"/f"{key}.json").read_bytes()
        self.assertIs(json.loads(pin)["pak"], True)
        with self.assertRaises(FileExistsError):
            lab.stage(self.lab, self.old, None, [key], plan)
        self.assertIn("saved", self.launch(self.game))
        self.key, self.digest, self.batch = key, lab.sha(rom.read_bytes()), lab.sha(pin)
        def check(args, **kwargs):
            self.assertEqual(Path(args[args.index("--rom")+1]), rom)
            return self.game(args, **kwargs)
        self.assertIn("saved", self.launch(check))
        rom.write_bytes(b"changed")
        self.assertIn("cut short", self.launch(self.fail))

    def test_stage_around_existing_roms_and_reject_a_bad_plan(self):
        key, rom, plan = self.extra()
        root = self.lab.parent/"fresh"
        (root/"roms").mkdir(parents=True)
        rom.parent.rename(root/"roms"/key)
        for bad in [dict(rom_sha256="e"*64), dict(lines=["\n"]), dict(pak="unknown")]:
            with self.assertRaises(lab.Refused):
                lab.stage(root, self.old, self.bin, [key], {key: plan[key] | bad})
            self.assertFalse((root/"bin").exists())
        lab.stage(root, self.old, self.bin, [key], plan)
        self.assertTrue((root/f"{key}.command").exists())

    def test_existing_launcher_and_changed_tool_block_add(self):
        key, _, plan = self.extra()
        command = self.lab/f"{key}.command"
        command.write_text("preserve")
        with self.assertRaises(FileExistsError):
            lab.stage(self.lab, self.old, None, [key], plan)
        self.assertEqual(command.read_text(), "preserve")
        self.assertFalse((self.lab/"bin"/f"{key}.json").exists())
        command.unlink()
        self.bin = self.lab/"bin"/"fn64"
        self.bin.write_text("changed")
        with self.assertRaises(lab.Refused):
            lab.stage(self.lab, self.old, None, [key], plan)
        self.assertFalse(command.exists())

    @unittest.skipUnless(Path("/bin/zsh").exists(), "the Mac launcher uses zsh")
    def test_plan_text_prints_literally_and_add_keeps_the_old_command(self):
        key, _, plan = self.extra()
        line = "Don't expand $HOME or $(echo executed)."
        plan[key]["lines"] = [line]
        source = self.lab.parent/"plan.json"
        source.write_text(json.dumps(plan))
        home = self.old.parent
        env = dict(HOME=str(home), PATH=os.environ["PATH"])
        tool = self.lab/"bin"/"record_play.py"
        original = (self.lab/f"{self.key}.command").read_bytes()
        result = subprocess.run([sys.executable, "-B", str(tool), "--add", "--plan", str(source), key],
                                capture_output=True, text=True, env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        result = subprocess.run([str(self.lab/f"{key}.command")], capture_output=True, text=True, env=env)
        self.assertEqual(result.stdout.splitlines()[:2], [key, line])
        self.assertEqual(result.stdout.splitlines()[2], "Close the game window when you are done.")
        self.assertIn("cut short", result.stdout)
        self.assertEqual((self.lab/f"{self.key}.command").read_bytes(), original)

    def test_app_exit_after_footer_needs_check(self):
        def late_error(args, **kwargs):
            self.game(args, **kwargs)
            return subprocess.CompletedProcess(args, 1)
        self.assertIn("saved, needs a check", self.launch(late_error))
        session = self.sessions[-1].parent
        self.assertEqual(json.loads((session/"session.json").read_text())["status"], "needs_check")
        self.assertTrue((session/"scripts/table.json").exists())

    def test_interrupt_and_too_many_pads_are_plain(self):
        def interrupt(*args, **kwargs):
            raise KeyboardInterrupt
        def two_pads(args, **kwargs):
            return subprocess.CompletedProcess(args, 78)
        self.assertIn("interrupted", self.launch(interrupt))
        self.assertIn("one controller", self.launch(two_pads))

    @unittest.skipUnless(Path("/bin/zsh").exists(), "the Mac launcher uses zsh")
    def test_missing_launcher_helper(self):
        (self.lab/"bin/record_play.py").unlink()
        result = subprocess.run([str(self.lab/f"{self.key}.command")], capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stderr, "")
        self.assertIn("missing", result.stdout)

    def test_add_needs_plan_and_rejects_repeated_plan_keys(self):
        key, _, plan = self.extra()
        tool = self.lab/"bin/record_play.py"
        source = self.lab.parent/"duplicate.json"
        pair = json.dumps(plan)[1:-1]
        source.write_text("{" + pair + "," + pair + "}")
        for args in ([], ["--plan", str(source)]):
            result = subprocess.run([sys.executable, "-B", str(tool), "--add", *args, key],
                                    env=dict(HOME=str(self.old.parent), PATH=os.environ["PATH"]),
                                    capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("Traceback", result.stderr)
            self.assertFalse((self.lab/f"{key}.command").exists())

    def make_aot_bin(self, path, native_rom=None, features='["runtime-rom","play-recording"]'):
        path.parent.mkdir(parents=True, exist_ok=True)
        extra = f',"native_rom":"{native_rom}"' if native_rom is not None else ""
        path.write_text(f"""#!/bin/sh
if [ "$3" = --print-build-info ]; then
    echo '{{"features":{features}{extra}}}'
    exit 0
fi
exit 1
""")
        path.chmod(0o700)
        return path

    def test_accepts_n64_and_v64_roms_in_lab_and_source_dirs(self):
        z64 = bytes.fromhex("80371240") + bytes(range(64))
        v64 = bytearray(len(z64))
        v64[0::2], v64[1::2] = z64[1::2], z64[0::2]
        n64 = bytearray(len(z64))
        for i in range(4):
            n64[i::4] = z64[3 - i::4]
        digest = lab.sha(z64)
        key = digest[:12]

        for ext, payload, in_lab in [
            (".v64", bytes(v64), True),
            (".n64", bytes(n64), True),
            (".v64", bytes(v64), False),
            (".n64", bytes(n64), False),
        ]:
            with self.subTest(ext=ext, in_lab=in_lab), tempfile.TemporaryDirectory() as tmp:
                base = Path(tmp)
                root = base/"lab"
                old = base/"old"
                (old/".n64-pad.map").parent.mkdir(parents=True)
                (old/".n64-pad.map").write_text("test mapping\n")
                rom = (root/"roms"/key/f"{key}{ext}") if in_lab else (old/".roms"/key/f"cart{ext}")
                rom.parent.mkdir(parents=True)
                rom.write_bytes(payload)
                plan = {key: dict(rom_sha256=digest, pak="rumble", lines=["Test byte order."])}
                lab.stage(root, old, self.bin, [key], plan)
                pin = json.loads((root/"bin"/f"{key}.json").read_bytes())
                self.assertEqual(pin["rom"], digest)
                self.assertEqual(pin["raw"], lab.sha(payload))

                raw_key = pin["raw"][:12]
                def fake_aot(args, *, cwd, env, **kwargs):
                    self.assertEqual(Path(args[args.index("--rom")+1]), rom)
                    Path(args[args.index("--profile-dir")+1]).mkdir()
                    log = Path(args[args.index("--record-flight")+1])
                    header = HEADER | dict(
                        engine="aot", rom_sha256=digest,
                        timing_stamp=HEADER["timing_stamp"] | dict(raw_file_key=raw_key),
                        power_on=HEADER["power_on"] | dict(accessory="rumble"),
                    )
                    log.write_text("".join(json.dumps(x)+"\n" for x in [header]+TRACE[1:]))
                    return subprocess.CompletedProcess(args, 0)

                out = io.StringIO()
                batch = lab.sha((root/"bin"/f"{key}.json").read_bytes())
                with patch("subprocess.run", fake_aot), redirect_stdout(out):
                    rc = lab.play(root, old, key, batch)
                self.assertEqual(rc, 0, out.getvalue())
                self.assertIn("saved", out.getvalue())
                receipts = list((root/"recordings").glob("*/session.json"))
                self.assertEqual(len(receipts), 1)
                self.assertEqual(json.loads(receipts[0].read_text())["engine"], "aot")

    def test_stages_and_verifies_per_rom_static_aot_binaries_from_cache(self):
        key, rom, plan = self.extra()
        digest = plan[key]["rom_sha256"]
        cache = self.lab.parent/"aot-cache"
        wrong_bin = self.make_aot_bin(cache/digest/f"fn64-{digest}", native_rom="0"*64)
        with self.assertRaisesRegex(lab.Refused, "another game"):
            lab.stage(self.lab, self.old, None, [key], plan, aot_cache=cache)
        self.assertFalse((self.lab/"bin"/f"fn64-{key}").exists())

        no_rec_bin = self.make_aot_bin(wrong_bin, native_rom=digest, features='["runtime-rom"]')
        with self.assertRaisesRegex(lab.Refused, "play-recording"):
            lab.stage(self.lab, self.old, None, [key], plan, aot_cache=cache)
        self.assertFalse((self.lab/"bin"/f"fn64-{key}").exists())

        aot_bin = self.make_aot_bin(no_rec_bin, native_rom=digest)
        lab.stage(self.lab, self.old, None, [key], plan, aot_cache=cache)
        staged_aot = self.lab/"bin"/f"fn64-{key}"
        self.assertTrue(staged_aot.is_file())
        pin_bytes = (self.lab/"bin"/f"{key}.json").read_bytes()
        pin = json.loads(pin_bytes)
        self.assertEqual(pin["runner"], f"fn64-{key}")
        self.assertEqual(pin["runner_sha256"], lab.sha(aot_bin.read_bytes()))

        self.key, self.digest, self.batch = key, digest, lab.sha(pin_bytes)
        launched = []
        def run_aot(args, *, cwd, env, **kwargs):
            launched.append(Path(args[0]))
            Path(args[args.index("--profile-dir")+1]).mkdir()
            log = Path(args[args.index("--record-flight")+1])
            self.sessions.append(log)
            header = HEADER | dict(
                engine="aot", rom_sha256=digest,
                timing_stamp=HEADER["timing_stamp"] | dict(raw_file_key=key),
                power_on=HEADER["power_on"] | dict(accessory="blank"),
            )
            log.write_text("".join(json.dumps(x)+"\n" for x in [header]+TRACE[1:]))
            return subprocess.CompletedProcess(args, 0)

        self.assertIn("saved", self.launch(run_aot))
        self.assertEqual(launched, [staged_aot])
        receipt = json.loads((self.sessions[-1].parent/"session.json").read_text())
        self.assertEqual(receipt["engine"], "aot")
        self.assertEqual(receipt["shell_sha256"], pin["runner_sha256"])

        staged_aot.write_bytes(b"tampered")
        self.assertIn("cut short", self.launch(self.fail))

    def test_stage_direct_static_aot_binary(self):
        root = self.lab.parent/"direct-aot"
        aot_bin = self.make_aot_bin(self.lab.parent/"fn64-aot", native_rom=self.digest)
        lab.stage(root, self.old, aot_bin, [self.key])
        pin_bytes = (root/"bin"/f"{self.key}.json").read_bytes()
        def run_direct(args, *, cwd, env, **kwargs):
            self.assertEqual(Path(args[0]), root/"bin"/"fn64")
            Path(args[args.index("--profile-dir")+1]).mkdir()
            log = Path(args[args.index("--record-flight")+1])
            header = HEADER | dict(
                engine="aot", rom_sha256=self.digest,
                timing_stamp=HEADER["timing_stamp"] | dict(raw_file_key=self.key),
                power_on=HEADER["power_on"] | dict(accessory="blank"),
            )
            log.write_text("".join(json.dumps(x)+"\n" for x in [header]+TRACE[1:]))
            return subprocess.CompletedProcess(args, 0)
        out = io.StringIO()
        with patch("subprocess.run", run_direct), redirect_stdout(out):
            rc = lab.play(root, self.old, self.key, lab.sha(pin_bytes))
        self.assertEqual(rc, 0, out.getvalue())
        self.assertIn("saved", out.getvalue())
