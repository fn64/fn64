#!/usr/bin/env python3
"""Synthetic Windows package and negative controls. No Windows loader required."""

import importlib.util
import json
from pathlib import Path
import struct
import subprocess
import tempfile
import unittest
from unittest.mock import patch
import zipfile

spec = importlib.util.spec_from_file_location("package_windows", Path(__file__).with_name("package-windows.py"))
pack = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pack)


def synthetic_pe() -> bytes:
    image = bytearray(512)
    image[:2] = b"MZ"
    struct.pack_into("<I", image, 60, 128)
    struct.pack_into("<4sH", image, 128, b"PE\0\0", 0x8664)
    struct.pack_into("<H", image, 152, 0x20B)
    struct.pack_into("<H", image, 220, 2)
    return bytes(image)


class WindowsPackageTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.binary = self.root / "fn64.exe"
        self.binary.write_bytes(synthetic_pe())
        self.output = self.root / "candidate.zip"
        self.info = dict(linked_title=None, engine_revision=None, features=["runtime-rom"])
        self.run = self.enterContext(patch.object(subprocess, "run"))
        self.denylist = self.enterContext(patch.object(pack.desktop, "scan_bundle_for_title_denylist"))
        self.denylist.return_value = (True, 0)

    def package(self, **kwargs):
        self.run.return_value.stdout = json.dumps(self.info).encode()
        pack.package(self.binary, self.output, **kwargs)

    def test_zip_contains_only_the_audited_files(self):
        (self.root / "capture.png").write_bytes(b"synthetic")
        self.package()
        with zipfile.ZipFile(self.output) as archive:
            self.assertEqual(archive.namelist(), ["fn64.exe", "LICENSE-MIT", "LICENSE-APACHE"])
            self.assertEqual(archive.read("fn64.exe"), synthetic_pe())
        self.run.assert_called_once()
        self.assertEqual(self.run.call_args.args[0][1], "--print-build-info")

    def test_wrong_machine_magic_or_subsystem_is_rejected_before_execution(self):
        for offset in (0, 60, 128, 132, 152, 220):
            data = bytearray(synthetic_pe())
            data[offset] ^= 1
            self.binary.write_bytes(data)
            with self.assertRaises(ValueError):
                self.package()
        self.run.assert_not_called()
        self.assertFalse(self.output.exists())

    def test_build_info_must_explicitly_report_unlinked_and_unstamped(self):
        for field, value in [("linked_title", "synthetic"), ("engine_revision", "test"), ("features", [])]:
            with patch.dict(self.info, {field: value}), self.assertRaises(ValueError):
                self.package()
        del self.info["linked_title"]
        with self.assertRaises(ValueError):
            self.package()
        self.assertFalse(self.output.exists())

    def test_narrow_and_wide_paths_fail_without_echoing_the_value(self):
        for text in [r"C:\Users\privatebuilder\src", "c:/USERS/privatebuilder/", str(pack.ROOT), "/home/privatebuilder/"]:
            for encoding in ("utf-8", "utf-16le"):
                self.binary.write_bytes(synthetic_pe() + b"!" + text.encode(encoding))
                with self.assertRaises(ValueError) as error:
                    self.package()
                self.assertNotIn(text, str(error.exception))
        self.assertFalse(self.output.exists())

    def test_staged_capture_is_rejected(self):
        def inject_capture(argv, **kwargs):
            Path(argv[0]).with_name("capture.png").write_bytes(b"synthetic")
            return subprocess.CompletedProcess(argv, 0, stdout=json.dumps(self.info).encode())
        self.run.side_effect = inject_capture
        with self.assertRaises(ValueError):
            self.package()
        self.assertFalse(self.output.exists())

    @patch.dict("os.environ", {"GITHUB_ACTIONS": "true"})
    def test_only_ci_preview_can_lack_the_private_list_and_hits_always_fail(self):
        self.denylist.return_value = (True, 1)
        with self.assertRaises(ValueError):
            self.package(ci_preview=True)
        self.denylist.return_value = (False, 0)
        with self.assertRaises(ValueError):
            self.package()
        self.assertFalse(self.output.exists())
        with patch("builtins.print") as warning:
            self.package(ci_preview=True)
            self.assertIn("::warning::", warning.call_args.args[0])


if __name__ == "__main__":
    unittest.main()
