#!/usr/bin/env python3
"""Unit tests for scripts/clean-ip-bundle-audit.py (including Layer 1 & Layer 2 clean-IP gates)."""

from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT_PATH = Path(__file__).with_name("clean-ip-bundle-audit.py")
SPEC = importlib.util.spec_from_file_location("clean_ip_bundle_audit", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
AUDIT = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(AUDIT)

REPO_ROOT = SCRIPT_PATH.parent.parent
VALID_LAYER2_NOTICES = (
    "fn64 Notices\n"
    "MIT License\n"
    "Apache License\n"
    "Apache-2.0 WITH LLVM-exception\n"
    "ZPL-2.1\n"
)


class CleanIpAotPackAuditTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def _make_clean_layer1(self, name: str = "layer1") -> Path:
        stage = self.root / name
        (stage / "target/release/deps").mkdir(parents=True)
        (stage / "fn64-discover").write_bytes(b"discover")
        (stage / "shell.jsonl").write_text('{"reason":"build-finished","success":true}\n', encoding="utf-8")
        (stage / "engine.json").write_text('{"schema":"fn64.aot-engine.v2"}\n', encoding="utf-8")
        (stage / "target/release/deps/libfn64_shell_play-abc.rlib").write_bytes(b"rlib")
        (stage / "THIRD-PARTY-NOTICES.txt").write_text(VALID_LAYER2_NOTICES, encoding="utf-8")
        return stage

    def _make_clean_layer2_gnullvm(self, name: str = "layer2-gnullvm") -> Path:
        stage = self.root / name
        triple = "x86_64-pc-windows-gnullvm"
        (stage / "bin").mkdir(parents=True)
        (stage / f"lib/rustlib/{triple}/bin/gcc-ld").mkdir(parents=True)
        (stage / f"lib/rustlib/{triple}/lib/self-contained").mkdir(parents=True)
        (stage / "bin/rustc.exe").write_bytes(b"rustc")
        (stage / "bin/rustc_driver-abc.dll").write_bytes(b"driver")
        (stage / f"lib/rustlib/{triple}/bin/gcc-ld/ld.lld.exe").write_bytes(b"lld")
        (stage / f"lib/rustlib/{triple}/lib/libstd-123.rlib").write_bytes(b"std")
        (stage / f"lib/rustlib/{triple}/lib/self-contained/crt2.o").write_bytes(b"crt2")
        (stage / f"lib/rustlib/{triple}/lib/self-contained/libkernel32.a").write_bytes(b"k32")
        for stub in (
            "libadvapi32.a",
            "libbcrypt.a",
            "libcfgmgr32.a",
            "libcomdlg32.a",
            "libcrypt32.a",
            "libd3d12.a",
            "libd3dcompiler_47.a",
            "libdwmapi.a",
            "libdxgi.a",
            "libdxguid.a",
            "libgdi32.a",
            "libhid.a",
            "libimm32.a",
            "libole32.a",
            "liboleaut32.a",
            "libopengl32.a",
            "libpropsys.a",
            "libsecur32.a",
            "libsetupapi.a",
            "libshcore.a",
            "libshell32.a",
            "libucrt.a",
            "libucrtbase.a",
            "libuuid.a",
            "libuxtheme.a",
            "libversion.a",
            "libwinmm.a",
        ):
            (stage / f"lib/rustlib/{triple}/lib/self-contained/{stub}").write_bytes(b"zpl-stub")
        (stage / "THIRD-PARTY-NOTICES.txt").write_text(VALID_LAYER2_NOTICES, encoding="utf-8")
        return stage

    def test_clean_layer1_and_layer2_bundles_pass(self) -> None:
        l1 = self._make_clean_layer1()
        ok, violations = AUDIT.scan_aot_layer1_bundle(l1)
        self.assertTrue(ok, violations)
        self.assertEqual(violations, [])

        l2 = self._make_clean_layer2_gnullvm()
        ok, violations = AUDIT.scan_aot_layer2_bundle(l2)
        self.assertTrue(ok, violations)
        self.assertEqual(violations, [])

        # Rust's own MIT/Apache std-<hash>.dll.lib in windows-msvc rust-std is allowed.
        msvc = self.root / "layer2-msvc"
        (msvc / "bin").mkdir(parents=True)
        (msvc / "lib/rustlib/x86_64-pc-windows-msvc/lib").mkdir(parents=True)
        (msvc / "bin/rustc.exe").write_bytes(b"rustc")
        (msvc / "lib/rustlib/x86_64-pc-windows-msvc/lib/std-389636fd4dca543a.dll.lib").write_bytes(b"std")
        (msvc / "lib/rustlib/x86_64-pc-windows-msvc/lib/libstd-389636fd4dca543a.rlib").write_bytes(b"rlib")
        (msvc / "THIRD-PARTY-NOTICES.txt").write_text(
            (REPO_ROOT / "THIRD-PARTY-NOTICES.txt").read_text(encoding="ascii"),
            encoding="ascii",
        )
        ok, violations = AUDIT.scan_aot_layer2_bundle(msvc)
        self.assertTrue(ok, violations)

    def test_rejects_proprietary_msvc_and_windows_sdk_files(self) -> None:
        forbidden_cases = [
            "lib/msvcrt.lib",
            "lib/UCRT.LIB",
            "lib/kernel32.lib",
            "lib/user32.lib",
            "lib/libcmt.lib",
            "lib/vcruntime.lib",
            "bin/link.exe",
            "bin/LINK.EXE",
            "bin/cl.exe",
            "bin/lib.exe",
            "bin/rc.exe",
            "bin/vcruntime140.dll",
            "bin/msvcp140.dll",
            "bin/ucrtbase.dll",
            "Windows Kits/10/Lib/custom.dat",
            "Microsoft Visual Studio/2022/BuildTools/file.dat",
        ]
        for idx, rel in enumerate(forbidden_cases):
            with self.subTest(file=rel):
                stage = self._make_clean_layer2_gnullvm(f"msvc-{idx}")
                target = stage / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(b"proprietary")
                ok, violations = AUDIT.scan_aot_layer2_bundle(stage)
                self.assertFalse(ok, f"expected rejection for {rel}")
                self.assertTrue(
                    any("MSVC/Windows SDK" in v or "Microsoft/Windows SDK" in v for v in violations),
                    violations,
                )

    def test_rejects_gpl_toolchain_binaries_and_libgcc(self) -> None:
        forbidden_cases = [
            "bin/gcc",
            "bin/gcc.exe",
            "bin/GCC.EXE",
            "bin/g++",
            "bin/g++.exe",
            "bin/x86_64-w64-mingw32-gcc.exe",
            "bin/x86_64-w64-mingw32-g++.exe",
            "bin/x86_64-w64-mingw32-ld.exe",
            "bin/gcc-13",
            "bin/ld.bfd",
            "bin/ld.bfd.exe",
            "bin/ld.gold",
            "bin/cc1.exe",
            "bin/collect2.exe",
            "lib/libgcc.a",
            "lib/libgcc_eh.a",
            "lib/libgcc_s.a",
            "lib/libgcc_s_seh-1.dll",
            "lib/libgcc-unwind.o",
            "lib/libstdc++.a",
            "lib/libstdc++-6.dll",
        ]
        for idx, rel in enumerate(forbidden_cases):
            with self.subTest(file=rel):
                stage = self._make_clean_layer2_gnullvm(f"gpl-{idx}")
                target = stage / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(b"gpl-binary")
                ok, violations = AUDIT.scan_aot_layer2_bundle(stage)
                self.assertFalse(ok, f"expected GPL rejection for {rel}")
                self.assertTrue(
                    any("GPL toolchain" in v for v in violations),
                    violations,
                )

    def test_requires_third_party_notices_in_layer1_and_layer2(self) -> None:
        l1 = self._make_clean_layer1("l1-no-notices")
        (l1 / "THIRD-PARTY-NOTICES.txt").unlink()
        ok, violations = AUDIT.scan_aot_layer1_bundle(l1)
        self.assertFalse(ok)
        self.assertTrue(any("THIRD-PARTY-NOTICES" in v for v in violations), violations)

        l2 = self._make_clean_layer2_gnullvm("l2-no-notices")
        (l2 / "THIRD-PARTY-NOTICES.txt").unlink()
        ok, violations = AUDIT.scan_aot_layer2_bundle(l2)
        self.assertFalse(ok)
        self.assertTrue(any("THIRD-PARTY-NOTICES" in v for v in violations), violations)

        # Empty notice file must fail.
        (l2 / "THIRD-PARTY-NOTICES.txt").write_text("   \n", encoding="utf-8")
        ok, violations = AUDIT.scan_aot_layer2_bundle(l2)
        self.assertFalse(ok)
        self.assertTrue(any("empty" in v for v in violations), violations)

        # Layer 2 notices missing ZPL-2.1 or LLVM-exception markers must fail.
        (l2 / "THIRD-PARTY-NOTICES.txt").write_text("MIT License\nApache License\n", encoding="utf-8")
        ok, violations = AUDIT.scan_aot_layer2_bundle(l2)
        self.assertFalse(ok)
        self.assertTrue(any("LLVM-exception" in v for v in violations), violations)
        self.assertTrue(any("ZPL-2.1" in v for v in violations), violations)

    def test_rejects_any_symlink_and_forbidden_rom_extensions_in_aot_packs(self) -> None:
        l1 = self._make_clean_layer1("l1-symlink")
        os.symlink("fn64-discover", l1 / "fn64-discover-link")
        ok, violations = AUDIT.scan_aot_layer1_bundle(l1)
        self.assertFalse(ok)
        self.assertTrue(any("symlinks are forbidden" in v for v in violations), violations)

        l2 = self._make_clean_layer2_gnullvm("l2-rom")
        (l2 / "payload.z64").write_bytes(b"rom")
        ok, violations = AUDIT.scan_aot_layer2_bundle(l2)
        self.assertFalse(ok)
        self.assertTrue(any("forbidden ROM/archive/save" in v for v in violations), violations)

    def test_cli_layer1_layer2_and_self_test_exit_codes(self) -> None:
        self_test = subprocess.run(
            [sys.executable, str(SCRIPT_PATH), "--self-test"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(self_test.returncode, 0, self_test.stderr)

        l1 = self._make_clean_layer1("cli-l1")
        ok_res = subprocess.run(
            [sys.executable, str(SCRIPT_PATH), "--aot-layer1", "--bundle", str(l1)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(ok_res.returncode, 0, ok_res.stderr)

        l2 = self._make_clean_layer2_gnullvm("cli-l2")
        ok_l2 = subprocess.run(
            [sys.executable, str(SCRIPT_PATH), "--aot-layer2", "--bundle", str(l2)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(ok_l2.returncode, 0, ok_l2.stderr)

        (l2 / "lib/ucrt.lib").write_bytes(b"sdk")
        fail_l2 = subprocess.run(
            [sys.executable, str(SCRIPT_PATH), "--aot-layer2", "--bundle", str(l2)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(fail_l2.returncode, 1)
        self.assertIn("MSVC/Windows SDK", fail_l2.stderr)


if __name__ == "__main__":
    unittest.main()
