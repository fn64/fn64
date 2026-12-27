"""A script's `start` block. `start-cases.json` is shared with src/field_scripts/start/tests.rs."""

import hashlib
import json
import os
import tempfile
import unittest
from pathlib import Path

import field_scripts
from field_scripts import Start, TableError

HERE = Path(__file__).resolve().parent
ROM = "0123456789abcdef" * 4
PRIVATE = "private-name"


class StartingSave(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix=PRIVATE)
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def start(self, save_type="neutral", save="blank", pak="none") -> Start:
        return Start({"save_type": save_type, "save": save, "accessory": pak}, ROM)

    def file(self, data: bytes, digest: str | None = None) -> dict:
        path = self.dir / "contents"
        path.write_bytes(data)
        return {"path": str(path), "sha256": digest or hashlib.sha256(data).hexdigest()}

    def refused(self, start: Start, why: str) -> None:
        with self.assertRaisesRegex(TableError, why) as caught:
            start.check_files()
        self.assertNotIn(PRIVATE, str(caught.exception))

    def test_both_readers_accept_and_record_the_same_forms(self):
        cases = json.loads((HERE / "start-cases.json").read_text())
        self.assertGreater(len(cases), 25)
        for case in cases:
            with self.subTest(case=case):
                try:
                    record = Start(case["start"], ROM).record
                except TableError:
                    record = None
                self.assertEqual(record, case.get("record"))

    def test_only_file_contents_count_as_starting_from_a_save(self):
        from_save = lambda start: field_scripts.starts_from_save(start.record)  # noqa: E731
        self.assertFalse(from_save(self.start()))
        self.assertFalse(from_save(self.start("flash", pak="blank")))
        self.assertTrue(from_save(self.start("eeprom4k", save=self.file(b"\1" * 512))))
        self.assertTrue(from_save(self.start(pak=self.file(b"\1" * field_scripts.PAK_BYTES))))

    def test_a_file_must_fit_its_device_exactly(self):
        sizes = {"sram": 32768, "eeprom4k": 512, "eeprom16k": 2048, "flash": 131072}
        self.assertEqual(set(field_scripts.SAVE_BYTES), {"neutral", "none", *sizes})
        for save_type, size in sizes.items():
            self.start(save_type, save=self.file(b"\1" * size)).check_files()
            for wrong in (0, size - 1, size + 1):
                with self.subTest(save_type=save_type, wrong=wrong):
                    self.refused(self.start(save_type, save=self.file(b"\1" * wrong)), f"{wrong} bytes, but the device has")
        size = 32768
        self.start(pak=self.file(b"\1" * size)).check_files()
        self.refused(self.start(pak=self.file(b"\1" * 2 * size)), "Controller Pak .* bytes, but the device has")

    def test_a_changed_blank_missing_or_linked_file_is_refused(self):
        self.refused(self.start("eeprom4k", save=self.file(b"\1" * 512, "a" * 64)), "starting save .* not the table's")
        self.refused(self.start(pak=self.file(b"\1" * field_scripts.PAK_BYTES, "a" * 64)), "not the table's")
        self.refused(self.start("eeprom4k", save=self.file(b"\xff" * 512)), "blank device")
        entry = self.file(b"\1" * 512)
        os.rename(entry["path"], self.dir / "moved")
        self.refused(self.start("eeprom4k", save=entry), "unreadable")
        os.symlink(self.dir / "moved", entry["path"])
        self.refused(self.start("eeprom4k", save=entry), "symlink")


if __name__ == "__main__":
    unittest.main()
