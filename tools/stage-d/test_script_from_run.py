"""Unit tests for the record-to-script converter: python3 -m unittest tools/stage-d/test_script_from_run.py"""

import contextlib
import hashlib
import io
import json
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import field_scripts  # noqa: E402
import script_from_run  # noqa: E402
import stage_d  # noqa: E402

ROM = "ab" * 32
BLANK = {"save_type": "SramBanked", "save": "blank", "accessory": "none"}
FIELDS = 120
STAMP = {"protocol": 5, "timing_revision": "block", "policy_digest": "1" * 64, "raw_file_key": "a" * 12}


def hold(start, end, buttons=0x8000, stick=(0, 0)):
    return {"from": start, "to": end, "buttons": buttons, "stick": list(stick), "reason": "wander", "reads": 1}


def record(holds=(), fields=FIELDS, **change):
    return {
        "schema": stage_d.RUN_SCHEMA, "rom_sha256": ROM, "target_fields": fields, "vi_fields": fields,
        "mute_from": None, "timed_out": False, "stopped_at_divergence": None, "crash": None, "save": None,
        "trace": {"frame": ["0"] * fields, "holds": list(holds)}, "timing_stamp": STAMP, "power_on": BLANK,
    } | change


class ScriptFromRun(unittest.TestCase):
    # Part of every path here. No message may repeat it.
    PRIVATE = "private-name"

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve() / self.PRIVATE
        self.tmp.mkdir()
        self.out = self.tmp / "scripts"

    def save(self, name, run):
        path = self.tmp / name
        path.write_text(run if isinstance(run, str) else json.dumps(run))
        return path

    def convert(self, *paths):
        said = io.StringIO()
        with contextlib.redirect_stdout(said):
            script_from_run.main(["--out", str(self.out), *map(str, paths)])
        return said.getvalue()

    def refusal(self, *paths):
        with self.assertRaises(SystemExit) as stop:
            self.convert(*paths)
        self.assertNotIn(self.PRIVATE, str(stop.exception))
        return str(stop.exception)

    def test_a_whole_recipe_run_can_become_a_script_but_is_never_scored(self):
        run = record([hold(3, 9, 0x4000)], schema=script_from_run.RECIPE_RUN)
        self.assertEqual(script_from_run.rows(run)[3], [0x4000, 0, 0])
        with self.assertRaises(stage_d.UnknownRun):
            stage_d.known_run(run, "it")
        self.assertIn("its recipe stopped", self.refusal(self.save("stopped.json", run | {"stopped_by_reader": 0})))
        self.assertIn("is not a", self.refusal(self.save("shifted.json", run | {"diag_clock_shift": {"ticks": 0}})))

    def test_each_field_gets_the_pad_that_was_held(self):
        rows = script_from_run.rows(record([hold(0, 2), hold(2, 4, 0x1000), hold(10, 11, 0, (-128, 127))]))
        self.assertEqual(rows[:5], [[0x8000, 0, 0]] * 2 + [[0x1000, 0, 0]] * 2 + [[0, 0, 0]])
        self.assertEqual(rows[9:12], [[0, 0, 0], [0, -128, 127], [0, 0, 0]])
        self.assertEqual((len(rows), rows[11:]), (FIELDS, [[0, 0, 0]] * (FIELDS - 11)))

    def test_a_hold_still_open_at_the_end_is_cut_there(self):
        rows = script_from_run.rows(record([hold(FIELDS - 2, FIELDS + 30)]))
        self.assertEqual((len(rows), rows[-3:]), (FIELDS, [[0, 0, 0]] + [[0x8000, 0, 0]] * 2))

    def test_the_runner_accepts_what_it_writes(self):
        other = "cd" * 32
        said = self.convert(self.save("a.json", record([hold(5, 9)])),
                            self.save("b.json", record(rom_sha256=other, fields=60, timing_stamp=STAMP | {"protocol": 6})))
        table = field_scripts.Table((self.out / "table.json").read_bytes())
        self.assertEqual(set(table.scripts), {ROM, other})
        for rom, fields in ((ROM, FIELDS), (other, 60)):
            self.assertEqual(table.expect(rom, fields)["fields"], fields)
            table.check_files(rom)
        # Each script keeps the stamp of its own run.
        self.assertEqual([table.scripts[rom]["timing_stamp"]["protocol"] for rom in (ROM, other)], [5, 6])
        script = self.out / f"{ROM[:12]}.json"
        self.assertEqual(json.loads(script.read_text()), script_from_run.rows(record([hold(5, 9)])))
        self.assertIn(hashlib.sha256(script.read_bytes()).hexdigest()[:12], said)
        self.assertNotIn(self.PRIVATE, said)
        self.assertEqual(stat.S_IMODE(self.out.stat().st_mode), 0o700)
        for path in self.out.iterdir():
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)

    def test_a_run_a_script_cannot_repeat_is_refused(self):
        for change, why in [
            ({"crash": {"location": "a.rs:1"}}, "crashed"), ({"timed_out": True}, "time limit"),
            ({"mute_from": 0}, "muted"), ({"stopped_at_divergence": 0}, "divergence"),
            ({"stopped_by": "exception_storm"}, "stopped early"), ({"harness_failure": "x"}, "did not play"),
            ({"save_binding": {"a": 1}}, "save hardware"), ({"power_on": None}, "what it began with"),
            ({"power_on": BLANK | {"save_type": "ControllerPak"}}, "what it began with"),
            ({"power_on": BLANK | {"save_type": []}}, "what it began with"),
            ({"power_on": {"save_type": "SramBanked", "save": "blank"}}, "what it began with"),
            ({"power_on": BLANK | {"accessory": None}}, "Controller Pak"),
            ({"power_on": BLANK | {"save": {"sha256": "0" * 64}}}, "a save that no --starting-file holds"),
            ({"power_on": BLANK | {"accessory": {"sha256": "0" * 64}}}, "a Controller Pak that no --starting-file"),
            ({"schema": "fn64.stage-d.clock-shifted-run.v1"}, "not a fn64.stage-d.run.v1 record"),
            ({"vi_fields": float(FIELDS)}, "last field"), ({"vi_fields": FIELDS - 1}, "last field"),
            ({"target_fields": FIELDS + 1}, "last field"), ({"target_fields": 0, "vi_fields": 0}, "length"),
            ({"target_fields": field_scripts.MAX_FIELDS + 1}, "length"), ({"target_fields": True}, "length"),
            ({"trace": None}, "no trace"), ({"schema": None}, "not a fn64.stage-d.run.v1 record"),
            ({"timing_stamp": None}, "no timing stamp"), ({"timing_stamp": STAMP | {"protocol": "5"}}, "stamp is malformed"),
            ({"schema": "fn64.stage-d.unchecked-stamp-run.v1"}, "not a fn64.stage-d.run.v1 record"),
            ({"rom_sha256": None}, "name its ROM"), ({"rom_sha256": ROM.upper()}, "name its ROM"),
        ]:
            with self.subTest(change):
                self.assertIn(why, self.refusal(self.save("run.json", record(**change))))
                self.assertFalse(self.out.exists())

    def start(self, *argv, **began):
        """The table's `start` for a run that began with this."""
        shutil.rmtree(self.out, ignore_errors=True)
        self.convert(*argv, self.save("run.json", record(power_on=BLANK | began)))
        return field_scripts.Table((self.out / "table.json").read_bytes()).scripts[ROM]["start"]

    def test_a_script_begins_with_what_its_run_did(self):
        blank = {"save_type": "sram", "save": "blank", "accessory": "none"}
        self.assertEqual(self.start(), blank)
        for held in ("blank", "rumble"):
            self.assertEqual(self.start(accessory=held), blank | {"accessory": held})
        for booted, named in (
            ("None", "none"),
            ("Eeprom4k", "eeprom4k"),
            ("Eeprom16k", "eeprom16k"),
            ("FlashRam", "flash"),
        ):
            self.assertEqual(self.start(save_type=booted), blank | {"save_type": named})
        save, pak = self.tmp / "a.sav", self.tmp / "a.mpk"
        save.write_bytes(b"\1" * 512)
        pak.write_bytes(b"\2" * field_scripts.PAK_BYTES)
        digests = [hashlib.sha256(path.read_bytes()).hexdigest() for path in (save, pak)]
        given = ("--starting-file", save, "--starting-file", pak)
        began = {"save_type": "Eeprom4k", "save": {"sha256": digests[0]}, "accessory": {"sha256": digests[1]}}
        self.assertEqual(self.start(*given, **began), {
            "save_type": "eeprom4k", "save": {"path": str(save), "sha256": digests[0]},
            "accessory": {"path": str(pak), "sha256": digests[1]}})
        # A file no run began with is not attached to one.
        self.assertEqual(self.start(*given), blank)

    def test_a_starting_file_must_be_the_one_and_fit(self):
        save = self.tmp / "a.sav"
        save.write_bytes(b"\1" * 512)
        began = record(power_on=BLANK | {"save": {"sha256": hashlib.sha256(save.read_bytes()).hexdigest()}})
        run = self.save("run.json", began)
        self.assertIn("512 bytes, but the device has 32768", self.refusal("--starting-file", save, run))
        save.write_bytes(b"\2" * 512)
        self.assertIn("no --starting-file holds", self.refusal("--starting-file", save, run))
        self.assertIn("starting file 1: it is unreadable", self.refusal("--starting-file", self.tmp / "absent", run))
        self.assertFalse(self.out.exists())

    def test_holds_that_cannot_be_one_run_are_refused(self):
        for holds in ([hold(5, 9), hold(8, 12)], [hold(9, 12), hold(5, 7)], [hold(5, 5)], [hold(-1, 3)],
                      [hold(FIELDS, FIELDS + 1)], [hold(1, 2, 0x10000)], [hold(1, 2, -1)], [hold(1, 2, 1, (128, 0))],
                      [hold(1, 2, 1, (0, -129))], [hold(1, 2, 1, (0,))], [hold(1, 2, 1.0)], [7]):
            with self.subTest(holds), self.assertRaises(script_from_run.Refused):
                script_from_run.rows(record(holds))

    def test_nothing_is_written_unless_every_record_converts(self):
        good = self.save("good.json", record())
        self.assertIn("record 2: it crashed", self.refusal(good, self.save("bad.json", record(crash={"a": 1}))))
        self.assertIn("record 2: its ROM was already given", self.refusal(good, good))
        self.assertIn("record 1 is not JSON", self.refusal(self.save("text.json", "{")))
        self.assertIn("record 1 is not JSON", self.refusal(self.save("empty.json", "")))
        self.assertIn("record 1 is unreadable", self.refusal(self.tmp / "absent.json"))
        self.assertFalse(self.out.exists())

    def test_a_repeated_key_cannot_hide_an_earlier_one(self):
        text = json.dumps(record())[:-1] + ', "crash": null}'
        self.assertIn("repeated key", self.refusal(self.save("run.json", text)))

    def test_two_roms_with_one_short_key_are_refused_before_anything_is_written(self):
        other = ROM[:12] + "f" * 52
        why = self.refusal(self.save("a.json", record()), self.save("b.json", record(rom_sha256=other)))
        self.assertIn("record 2: its ROM's short key", why)
        self.assertFalse(self.out.exists())

    def test_an_output_error_names_no_path(self):
        run = self.save("run.json", record())
        (self.tmp / "file").write_text("")
        tool = Path(script_from_run.__file__)
        got = subprocess.run([sys.executable, str(tool), "--out", str(self.tmp / "file" / "scripts"), str(run)],
                             capture_output=True, text=True)
        self.assertEqual((got.returncode, got.stdout), (1, ""))
        self.assertIn("cannot write --out: Not a directory", got.stderr)
        self.assertNotIn(self.PRIVATE, got.stderr)
        self.assertEqual(got.stderr.count("\n"), 1, got.stderr)
        full = OSError(28, "No space left on device", str(self.out / "x.json"))
        with mock.patch.object(script_from_run, "write_new", side_effect=full):
            self.assertIn("No space left on device; it may be incomplete", self.refusal(run))

    def test_an_existing_directory_is_never_written_into(self):
        self.out.mkdir()
        self.assertIn("already exists", self.refusal(self.save("run.json", record())))
        self.assertEqual(list(self.out.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
