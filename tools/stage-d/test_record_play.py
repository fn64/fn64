import hashlib
import io
import json
import os
import subprocess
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
        self.batch = lab.sha((self.lab/"bin/batch.json").read_bytes())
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
