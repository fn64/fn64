#!/usr/bin/env python3
"""Synthetic Windows package and negative controls. No Windows loader required."""

import importlib.util
import json
import os
from pathlib import Path
import shlex
import shutil
import struct
import subprocess
import tempfile
import unittest
from unittest.mock import patch
import zipfile

spec = importlib.util.spec_from_file_location("package_windows", Path(__file__).with_name("package-windows.py"))
pack = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pack)


def synthetic_pe(dll: bytes = b"KERNEL32.dll", *, delayed: bool = False) -> bytes:
    image = bytearray(1024)
    image[:2] = b"MZ"
    struct.pack_into("<I", image, 60, 128)
    struct.pack_into("<4sH", image, 128, b"PE\0\0", 0x8664)
    struct.pack_into("<H", image, 152, 0x20B)
    struct.pack_into("<H", image, 220, 2)
    struct.pack_into("<H", image, 134, 1)
    struct.pack_into("<H", image, 148, 240)
    struct.pack_into("<I", image, 152 + 108, 16)
    struct.pack_into("<II", image, 152 + 112 + 8, 4096, 40)
    struct.pack_into("<IIII", image, 392 + 8, 512, 4096, 512, 512)
    struct.pack_into("<I", image, 512 + 12, 4096 + 128)
    if delayed:
        struct.pack_into("<II", image, 152 + 112 + 13 * 8, 4096 + 48, 64)
        struct.pack_into("<II", image, 512 + 48, 1, 4096 + 192)
        image[704:704 + len(dll)] = dll
        dll = b"KERNEL32.dll"
    image[640:640 + len(dll)] = dll
    return bytes(image)


class WindowsWorkflowTests(unittest.TestCase):
    def test_release_maps_native_and_rust_sources_and_pdb(self):
        workflow = (pack.ROOT / ".github/workflows/release-windows.yml").read_text(encoding="utf-8")
        self.assertIn("run: python scripts/build-windows.py", workflow)
        build = pack.load_script("build-windows")
        with patch.dict(os.environ, {"CARGO_HOME": r"C:\Build Root\registry", "FN64_RECOMP": "test"}):
            env = build.release_environment()
        self.assertFalse("FN64_RECOMP" in env)
        self.assertEqual(env["CC_SHELL_ESCAPED_FLAGS"], "1")
        rust = env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
        self.assertIn("-Ctarget-feature=+crt-static", rust)
        self.assertIn("-Clink-arg=/PDBALTPATH:%_PDB%", rust)
        self.assertIn(r"--remap-path-prefix=C:\Build Root\registry=/cargo", rust)
        for compiler, flags in (("CC", "CFLAGS"), ("CXX", "CXXFLAGS")):
            self.assertEqual(env[compiler + "_x86_64_pc_windows_msvc"], "clang-cl")
            native = shlex.split(env[flags + "_x86_64_pc_windows_msvc"])
            for root in (r"C:\Build Root\registry", "C:/Build Root/registry"):
                self.assertIn(f"/clang:-ffile-prefix-map={root}=/cargo", native)

    @unittest.skipUnless(shutil.which("clang-cl"), "requires clang-cl")
    def test_native_file_macro_omits_registry_root(self):
        build = pack.load_script("build-windows")
        with tempfile.TemporaryDirectory() as temp:
            registry = Path(temp).resolve() / "fixture registry"
            registry.mkdir()
            source = registry / "probe.c"
            source.write_text("const char *source_name(void) { return __FILE__; }\n")
            with patch.dict(os.environ, {"CARGO_HOME": str(registry)}):
                env = build.release_environment()
            obj = registry / "probe.obj"
            compiler = env["CC_x86_64_pc_windows_msvc"]
            flags = shlex.split(env["CFLAGS_x86_64_pc_windows_msvc"])
            for options, leaked in (([], True), (flags, False)):
                cmd = [
                    compiler, f"--target={build.TARGET}", "/c", "/O2", f"/Fo{obj}",
                    *options, "--", str(source),
                ]
                result = subprocess.run(cmd, capture_output=True)
                self.assertEqual(result.returncode, 0, "native filename probe failed")
                data = obj.read_bytes().replace(b"\\", b"/")
                self.assertEqual(registry.as_posix().encode() in data, leaked)
                if not leaked:
                    self.assertTrue(b"/cargo/probe.c" in data)

    def test_artifact_upload_requires_explicit_opt_in(self):
        workflow = (pack.ROOT / ".github/workflows/release-windows.yml").read_text(encoding="utf-8")
        # Pin the dispatch and step shapes without requiring a YAML package on the runner.
        self.assertIn(
            "  workflow_dispatch:\n    inputs:\n      upload:\n"
            "        type: boolean\n        default: false\n",
            workflow,
        )
        self.assertEqual(workflow.casefold().count("actions/upload-artifact"), 1)
        self.assertRegex(
            workflow,
            r"(?m)^      - uses: actions/upload-artifact@\S+\n        if: inputs\.upload$",
        )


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

    def test_vc_runtime_imports_fail_before_execution(self):
        for dll in (b"VCRUNTIME140.dll", b"msvcp140_1.DLL", b"api-ms-win-crt-runtime-l1-1-0.dll"):
            for delayed in (False, True):
                with self.subTest(dll=dll, delayed=delayed):
                    self.binary.write_bytes(synthetic_pe(dll, delayed=delayed))
                    with self.assertRaisesRegex(ValueError, "runtime"):
                        self.package()
        self.run.assert_not_called()
        self.assertFalse(self.output.exists())

    def test_bad_import_pointer_is_not_an_empty_import_list(self):
        data = bytearray(synthetic_pe())
        struct.pack_into("<I", data, 512 + 12, 0xffffffff)
        with self.assertRaises(ValueError):
            pack.check_pe(data)

    def test_build_info_must_explicitly_report_unlinked_and_unstamped(self):
        for field, value in [("linked_title", "synthetic"), ("engine_revision", "test"), ("features", [])]:
            with patch.dict(self.info, {field: value}), self.assertRaises(ValueError):
                self.package()
        del self.info["linked_title"]
        with self.assertRaises(ValueError):
            self.package()
        self.assertFalse(self.output.exists())

    def test_narrow_and_wide_paths_fail_without_echoing_the_value(self):
        for text, category in [
            (r"C:\Users\privatebuilder\src", "user profile"),
            ("c:/USERS/privatebuilder/", "user profile"),
            (str(pack.ROOT), "repo"),
            (str(Path.home()), "home"),
            ("/home/privatebuilder/", "user profile"),
        ]:
            for encoding in ("utf-8", "utf-16le"):
                self.binary.write_bytes(synthetic_pe() + b"!" + text.encode(encoding))
                with self.assertRaises(ValueError) as error:
                    self.package()
                self.assertIn("fn64.exe", str(error.exception))
                self.assertIn(category, str(error.exception))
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
