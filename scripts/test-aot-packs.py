#!/usr/bin/env python3
"""Unit tests for Layer 1 & Layer 2 deterministic AOT packagers, verifiers, and CI workflows."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS_DIR.parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import aot_pack_common as common  # noqa: E402


def _load(name: str):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), SCRIPTS_DIR / f"{name}.py")
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


layer1 = _load("package-aot-layer1")
layer2 = _load("package-aot-layer2")

TEST_REV = "0123456789abcdef0123456789abcdef01234567"
REPO_NOTICES_TEXT = (REPO_ROOT / "THIRD-PARTY-NOTICES.txt").read_text(encoding="ascii")


def create_staged_layer1(
    stage_dir: Path,
    pack_id: str,
    revision: str = TEST_REV,
    *,
    toolchain_root: str | None = None,
    toolchain_bin: str | None = None,
    rlib_dir: str = "target/release/build",
) -> Path:
    target = common.get_target(pack_id)
    discover_name = f"fn64-discover{target.exe_suffix}"
    rlib_out = stage_dir / rlib_dir / "fn64_shell_play" / "abc123" / "out"
    cpu_out = stage_dir / rlib_dir / "fn64_cpu_runtime" / "def456" / "out"
    abi_out = stage_dir / rlib_dir / "fn64_abi" / "ghi789" / "out"
    rlib_out.mkdir(parents=True, exist_ok=True)
    cpu_out.mkdir(parents=True, exist_ok=True)
    abi_out.mkdir(parents=True, exist_ok=True)
    discover_path = stage_dir / discover_name
    discover_path.write_bytes(b"synthetic-fn64-discover-binary")
    if target.os_name != "windows":
        discover_path.chmod(0o755)
    (cpu_out / "libfn64_cpu_runtime-def456.rlib").write_bytes(b"synthetic-cpu-rlib")
    (abi_out / "libfn64_abi-ghi789.rlib").write_bytes(b"synthetic-abi-rlib")
    (rlib_out / "libfn64_shell_play-abc123.rlib").write_bytes(b"synthetic-rlib-bytes")
    records = [
        {
            "reason": "compiler-artifact",
            "manifest_path": "crates/fn64-cpu-runtime/Cargo.toml",
            "target": {"name": "fn64-cpu-runtime", "kind": ["lib"]},
            "filenames": [f"{rlib_dir}/fn64_cpu_runtime/def456/out/libfn64_cpu_runtime-def456.rlib"],
            "executable": None,
            "features": ["default"],
        },
        {
            "reason": "compiler-artifact",
            "manifest_path": "crates/fn64-abi/Cargo.toml",
            "target": {"name": "fn64-abi", "kind": ["lib"]},
            "filenames": [f"{rlib_dir}/fn64_abi/ghi789/out/libfn64_abi-ghi789.rlib"],
            "executable": None,
            "features": ["default"],
        },
        {
            "reason": "build-script-executed",
            "package_id": "path+file:///src/crates/fn64-shell/play#0.1.0",
            "linked_paths": [f"native={rlib_dir}/fn64_shell_play/abc123/out"],
        },
        {
            "reason": "compiler-artifact",
            "manifest_path": "crates/fn64-shell/play/Cargo.toml",
            "target": {"name": "fn64_shell_play", "kind": ["lib"]},
            "filenames": [f"{rlib_dir}/fn64_shell_play/abc123/out/libfn64_shell_play-abc123.rlib"],
            "executable": None,
            "features": ["default"],
        },
        {"reason": "build-finished", "success": True},
    ]
    (stage_dir / "shell.jsonl").write_text(
        "\n".join(json.dumps(rec) for rec in records) + "\n",
        encoding="utf-8",
    )
    (stage_dir / "engine.json").write_text(
        json.dumps(
            {
                "schema": "fn64.aot-engine.v2",
                "revision": revision,
                "discover_bin": discover_name,
                "shell_jsonl": "shell.jsonl",
                "rlib_dir": rlib_dir,
                "toolchain_root": toolchain_root,
                "toolchain_bin": toolchain_bin,
            }
        )
        + "\n",
        encoding="utf-8",
    )
    (stage_dir / "THIRD-PARTY-NOTICES.txt").write_text(REPO_NOTICES_TEXT, encoding="ascii")
    (stage_dir / "LICENSE-MIT").write_text((REPO_ROOT / "LICENSE-MIT").read_text(encoding="ascii"), encoding="ascii")
    (stage_dir / "LICENSE-APACHE").write_text((REPO_ROOT / "LICENSE-APACHE").read_text(encoding="ascii"), encoding="ascii")
    return stage_dir


def create_staged_layer2(stage_dir: Path, pack_id: str) -> Path:
    target = common.get_target(pack_id)
    (stage_dir / "bin").mkdir(parents=True, exist_ok=True)
    rustc = stage_dir / f"bin/rustc{target.exe_suffix}"
    rustc.write_bytes(b"synthetic-rustc-1.100.0")
    if target.os_name != "windows":
        rustc.chmod(0o755)
    std_lib = stage_dir / "lib" / "rustlib" / target.target_triple / "lib"
    std_lib.mkdir(parents=True, exist_ok=True)
    (std_lib / "libstd-123456.rlib").write_bytes(b"synthetic-std-rlib")
    if target.bundles_linker:
        bin_dir = stage_dir / "lib" / "rustlib" / target.target_triple / "bin"
        lld_dir = bin_dir / "gcc-ld"
        lld_dir.mkdir(parents=True, exist_ok=True)
        (bin_dir / "rust-lld.exe").write_bytes(b"synthetic-rust-lld")
        (lld_dir / "ld.lld.exe").write_bytes(b"synthetic-lld")
        sc_dir = std_lib / "self-contained"
        sc_dir.mkdir(parents=True, exist_ok=True)
        (sc_dir / "crt2.o").write_bytes(b"synthetic-crt2")
        (sc_dir / "dllcrt2.o").write_bytes(b"synthetic-dllcrt2")
        (sc_dir / "libkernel32.a").write_bytes(b"synthetic-libkernel32")
        for stub in layer2.WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS:
            (sc_dir / stub).write_bytes(f"synthetic-{stub}".encode("ascii"))
    (stage_dir / "THIRD-PARTY-NOTICES.txt").write_text(REPO_NOTICES_TEXT, encoding="ascii")
    (stage_dir / "LICENSE-MIT").write_text((REPO_ROOT / "LICENSE-MIT").read_text(encoding="ascii"), encoding="ascii")
    (stage_dir / "LICENSE-APACHE").write_text((REPO_ROOT / "LICENSE-APACHE").read_text(encoding="ascii"), encoding="ascii")
    return stage_dir


class Layer1PackagingTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def test_pack_manifest_verify_extract_and_determinism_all_four_targets(self) -> None:
        out_dir = self.root / "dist"
        archives: list[Path] = []
        for pack_id in sorted(common.PACK_TARGETS):
            stage = create_staged_layer1(self.root / f"stage-{pack_id}", pack_id)
            meta = layer1.pack_layer1(stage, pack_id=pack_id, revision=TEST_REV, output_dir=out_dir)
            archive_path = out_dir / layer1.layer1_archive_name(TEST_REV, pack_id)
            self.assertTrue(archive_path.is_file())
            self.assertTrue((out_dir / f"{archive_path.name}.sha256").is_file())
            self.assertEqual(meta["pack_id"], pack_id)
            self.assertEqual(meta["extract_subdir"], f"aot-engine/{TEST_REV}")
            self.assertEqual(meta["engine_manifest_schema"], "fn64.aot-engine.v2")
            self.assertEqual(meta["rustc_version"], common.read_pinned_rustc_version())
            archives.append(archive_path)

        # Determinism check: re-packing macos-arm64 from another directory with different mtime is byte-identical.
        alt_stage = create_staged_layer1(self.root / "alt-stage-macos", "macos-arm64")
        os.utime(alt_stage / "fn64-discover", (1_700_000_000, 1_700_000_000))
        alt_out = self.root / "alt-dist"
        alt_meta = layer1.pack_layer1(alt_stage, pack_id="macos-arm64", revision=TEST_REV, output_dir=alt_out)
        orig_sha = common.sha256_file(out_dir / f"aot-engine-{TEST_REV}-macos-arm64.tar.zst")
        self.assertEqual(alt_meta["sha256"], orig_sha)

        # Build full 4-target manifest and verify.
        manifest_path, sha_path, doc = layer1.build_layer1_manifest(
            TEST_REV,
            archives,
            output_dir=out_dir,
            base_url="https://fn64.app/aot",
            require_all_targets=True,
        )
        self.assertTrue(manifest_path.is_file())
        self.assertTrue(sha_path.is_file())
        self.assertEqual(doc["schema"], "fn64.aot-engine-packs.v1")
        self.assertEqual(sorted(doc["artifacts"].keys()), sorted(common.PACK_TARGETS.keys()))
        for pack_id, entry in doc["artifacts"].items():
            expected_url = f"https://fn64.app/aot/aot-engine-{TEST_REV}-{pack_id}.tar.zst"
            self.assertEqual(entry["url"], expected_url)
            self.assertEqual(
                common.validate_pack_download_url(entry["url"], expected_filename=entry["filename"]),
                expected_url,
            )

        verified_doc = layer1.verify_layer1_manifest(manifest_path, out_dir, expected_revision=TEST_REV)
        self.assertEqual(verified_doc["revision"], TEST_REV)

        # Reject redirecting GitHub / non-fn64.app / non-HTTPS --base-url on manifest build.
        for bad_base in (
            "https://github.com/fn64/fn64/releases/download/preview",
            "https://objects.githubusercontent.com/aot",
            "http://fn64.app/aot",
            "https://fn64.app:8443/aot",
            "https://127.0.0.1/aot",
            "https://evil.example.com/aot",
            "https://fn64.app/other",
            "https://fn64.app/aot/../escape",
            "https://fn64.app/aot?redirect=1",
            "https://user@fn64.app/aot",
        ):
            with self.subTest(bad_base=bad_base):
                with self.assertRaises(ValueError):
                    layer1.build_layer1_manifest(
                        TEST_REV,
                        archives,
                        output_dir=self.root / "bad-base-l1",
                        base_url=bad_base,
                        require_all_targets=True,
                    )

        # Reject tampered manifest carrying a redirecting GitHub URL during verify.
        tampered_dir = self.root / "tampered-url-l1"
        tampered_dir.mkdir(parents=True)
        for archive_path in archives:
            (tampered_dir / archive_path.name).write_bytes(archive_path.read_bytes())
        tampered_doc = json.loads(manifest_path.read_text(encoding="utf-8"))
        tampered_doc["artifacts"]["macos-arm64"]["url"] = (
            f"https://github.com/fn64/fn64/releases/download/preview/aot-engine-{TEST_REV}-macos-arm64.tar.zst"
        )
        tampered_manifest = tampered_dir / manifest_path.name
        tampered_manifest.write_text(json.dumps(tampered_doc, indent=2) + "\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "disallowed"):
            layer1.verify_layer1_manifest(tampered_manifest, tampered_dir, expected_revision=TEST_REV)

        # Safe extraction places files cleanly at <dest>/aot-engine/<rev>/engine.json.
        extracted = common.extract_verified_tar_zst(
            out_dir / f"aot-engine-{TEST_REV}-macos-arm64.tar.zst",
            self.root / "extracted",
            expected_prefix=f"aot-engine/{TEST_REV}",
            expected_sha256=orig_sha,
        )
        self.assertTrue((extracted / "engine.json").is_file())
        self.assertTrue((extracted / "THIRD-PARTY-NOTICES.txt").is_file())
        self.assertTrue((extracted / "fn64-discover").is_file())

    def test_layer1_rejects_bad_engine_json_and_non_relocatable_shell_jsonl(self) -> None:
        out_dir = self.root / "bad-dist"

        # 1. Non-null toolchain_bin must fail (Layer 1 must be decoupled).
        s_tc = create_staged_layer1(self.root / "bad-tc", "macos-arm64", toolchain_bin="/opt/rust/bin")
        with self.assertRaisesRegex(ValueError, "toolchain_bin"):
            layer1.pack_layer1(s_tc, pack_id="macos-arm64", revision=TEST_REV, output_dir=out_dir)

        # 2. Wrong revision in engine.json.
        s_rev = create_staged_layer1(self.root / "bad-rev", "macos-arm64", revision="deadbeef00000000")
        with self.assertRaisesRegex(ValueError, "revision mismatch"):
            layer1.pack_layer1(s_rev, pack_id="macos-arm64", revision=TEST_REV, output_dir=out_dir)

        # 3. Path traversal in engine.json.
        s_trav = create_staged_layer1(self.root / "bad-trav", "macos-arm64")
        eng = json.loads((s_trav / "engine.json").read_text(encoding="utf-8"))
        eng["discover_bin"] = "../outside"
        (s_trav / "engine.json").write_text(json.dumps(eng), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "traversal"):
            layer1.pack_layer1(s_trav, pack_id="macos-arm64", revision=TEST_REV, output_dir=out_dir)

        # 4. Mid-path colon in engine.json.
        s_colon = create_staged_layer1(self.root / "bad-colon", "macos-arm64")
        eng = json.loads((s_colon / "engine.json").read_text(encoding="utf-8"))
        eng["rlib_dir"] = "sub/C:/x"
        (s_colon / "engine.json").write_text(json.dumps(eng), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "colon"):
            layer1.pack_layer1(s_colon, pack_id="macos-arm64", revision=TEST_REV, output_dir=out_dir)

        # 5. Absolute path leaked in shell.jsonl.
        s_abs = create_staged_layer1(self.root / "bad-abs-jsonl", "linux-x64")
        (s_abs / "shell.jsonl").write_text(
            json.dumps(
                {
                    "reason": "compiler-artifact",
                    "manifest_path": "/home/runner/work/fn64/Cargo.toml",
                    "filenames": ["target/release/build/fn64_shell_play/abc123/out/libfn64_shell_play-abc123.rlib"],
                }
            )
            + "\n",
            encoding="utf-8",
        )
        with self.assertRaisesRegex(ValueError, "non-relocatable"):
            layer1.pack_layer1(s_abs, pack_id="linux-x64", revision=TEST_REV, output_dir=out_dir)

        # 6. Missing THIRD-PARTY-NOTICES.txt.
        s_not = create_staged_layer1(self.root / "bad-notices", "windows-gnullvm")
        (s_not / "THIRD-PARTY-NOTICES.txt").unlink()
        with self.assertRaisesRegex(ValueError, "THIRD-PARTY-NOTICES"):
            layer1.pack_layer1(s_not, pack_id="windows-gnullvm", revision=TEST_REV, output_dir=out_dir)

    def test_windows_gnullvm_build_env_uses_clang_lld_and_never_target_cpu_native(self) -> None:
        env = layer1._scrubbed_build_env(
            {"RUSTFLAGS": "-Ctarget-cpu=native", "FN64_RECOMP": "leak"},
            repo_root=REPO_ROOT,
            target_dir=self.root / "target",
            revision=TEST_REV,
            target=common.get_target("windows-gnullvm"),
            embed_bitcode_no=True,
        )
        self.assertEqual(env["CC_x86_64_pc_windows_gnullvm"], "clang")
        self.assertEqual(env["AR_x86_64_pc_windows_gnullvm"], "llvm-ar")
        self.assertEqual(env["CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER"], "clang")
        self.assertNotIn("FN64_RECOMP", env)
        flags = env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
        self.assertIn("-Cembed-bitcode=no", flags)
        self.assertIn("-Clink-arg=-fuse-ld=lld", flags)
        self.assertNotIn("-Ctarget-cpu=native", flags)

    def test_strip_foreign_shell_jsonl_stages_only_approved_gnullvm_windows_archives(self) -> None:
        # Simulate Linux system dir, unrelated vendor dir, and real windows_x86_64_gnullvm crate dir.
        sys_linux_lib = self.root / "usr" / "lib" / "x86_64-linux-gnu"
        sys_linux_lib.mkdir(parents=True)
        for name in ("libasound.a", "libc.a", "libz.a"):
            (sys_linux_lib / name).write_bytes(b"system-archive")

        vendor_lib = self.root / "vendor-foo" / "lib"
        vendor_lib.mkdir(parents=True)
        for name in ("setupapi.lib", "unrelated.lib", "libunrelated.a"):
            (vendor_lib / name).write_bytes(b"vendor-archive")

        ext_crate_lib = self.root / "cargo-reg" / "windows_x86_64_gnullvm-0.52.6" / "lib"
        ext_crate_lib.mkdir(parents=True)
        (ext_crate_lib / "libwindows.0.52.0.a").write_bytes(b"win-import-archive")
        (ext_crate_lib / "libother.a").write_bytes(b"non-allowlisted")
        (ext_crate_lib / "ucrt.lib").write_bytes(b"forbidden-sdk")
        (ext_crate_lib / "libgcc.a").write_bytes(b"forbidden-gpl")

        record = {
            "reason": "build-script-executed",
            "package_id": "registry+https://github.com/rust-lang/crates.io-index#mixed@0.1.0",
            "linked_paths": [
                f"native={sys_linux_lib}",
                f"native={vendor_lib}",
                f"native={ext_crate_lib}",
            ],
        }

        # Non-gnullvm packs (linux-x64, macos-arm64, windows-msvc) must stage ZERO external archives.
        for pack_id in ("linux-x64", "macos-arm64", "windows-msvc"):
            stage = self.root / f"stage-ext-{pack_id}"
            stage.mkdir(parents=True)
            jsonl = stage / "shell.jsonl"
            jsonl.write_text(json.dumps(record) + "\n", encoding="utf-8")
            layer1._strip_foreign_shell_jsonl_paths(jsonl, stage, REPO_ROOT, pack_id=pack_id)
            self.assertFalse((stage / "target/native-libs").exists(), f"unexpected harvest on {pack_id}")
            rewritten = json.loads(jsonl.read_text(encoding="utf-8").strip())
            self.assertEqual(rewritten["linked_paths"], [])
            layer1.validate_shell_jsonl_relocatable(jsonl.read_bytes())

        # windows-gnullvm stages ONLY `libwindows.0.52.0.a` from `windows_x86_64_gnullvm-*`.
        stage = self.root / "stage-ext-windows-gnullvm"
        stage.mkdir(parents=True)
        jsonl = stage / "shell.jsonl"
        jsonl.write_text(json.dumps(record) + "\n", encoding="utf-8")
        layer1._strip_foreign_shell_jsonl_paths(jsonl, stage, REPO_ROOT, pack_id="windows-gnullvm")
        staged_files = sorted(p.name for p in (stage / "target/native-libs").iterdir())
        self.assertEqual(staged_files, ["libwindows.0.52.0.a"])
        rewritten = json.loads(jsonl.read_text(encoding="utf-8").strip())
        self.assertEqual(rewritten["linked_paths"], ["native=target/native-libs"])
        layer1.validate_shell_jsonl_relocatable(jsonl.read_bytes())


class Layer2PackagingTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.rustc_ver = common.read_pinned_rustc_version()

    def test_stage_sysroot_filters_bloat_and_stages_clean_gnullvm(self) -> None:
        fake_sysroot = self.root / "fake-sysroot"
        triple = "x86_64-pc-windows-gnullvm"
        (fake_sysroot / "bin").mkdir(parents=True)
        (fake_sysroot / "bin/rustc.exe").write_bytes(b"rustc")
        (fake_sysroot / "bin/rustc_driver-abc.dll").write_bytes(b"driver")
        (fake_sysroot / "bin/cargo.exe").write_bytes(b"should-be-excluded")
        (fake_sysroot / "bin/rustdoc.exe").write_bytes(b"should-be-excluded")
        (fake_sysroot / "share/doc/rust").mkdir(parents=True)
        (fake_sysroot / "share/doc/rust/index.html").write_text("<html/>", encoding="utf-8")
        (fake_sysroot / f"lib/rustlib/{triple}/bin/gcc-ld").mkdir(parents=True)
        (fake_sysroot / f"lib/rustlib/{triple}/bin/rust-lld.exe").write_bytes(b"rust-lld")
        (fake_sysroot / f"lib/rustlib/{triple}/bin/gcc-ld/ld.lld.exe").write_bytes(b"lld")
        (fake_sysroot / f"lib/rustlib/{triple}/lib/self-contained").mkdir(parents=True)
        (fake_sysroot / f"lib/rustlib/{triple}/lib/libstd-1.rlib").write_bytes(b"std")
        (fake_sysroot / f"lib/rustlib/{triple}/lib/self-contained/crt2.o").write_bytes(b"crt2")
        (fake_sysroot / f"lib/rustlib/{triple}/lib/self-contained/libkernel32.a").write_bytes(b"rust-mingw-k32")

        # Bare rust-mingw sysroot without --mingw-lib-dir must fail loudly on missing Win32 stubs.
        with self.assertRaisesRegex(ValueError, "required Win32 mingw-w64 import stub"):
            layer2.stage_sysroot_layer2(
                fake_sysroot,
                self.root / "staged-bare-gnullvm",
                pack_id="windows-gnullvm",
                verify_rustc_binary=False,
            )

        # Populate a mock MSYS2 clang64/lib directory containing all required + optional Win32 stubs,
        # PLUS forbidden GPL/SDK/DLL/EXE files that --mingw-lib-dir MUST ignore/exclude!
        mingw_lib = self.root / "clang64-lib"
        mingw_lib.mkdir(parents=True)
        for stub in (*layer2.WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS, "libxinput1_4.a"):
            (mingw_lib / stub).write_bytes(f"zpl-{stub}".encode("ascii"))
        # Existing rust-mingw libkernel32.a must NOT be overwritten.
        (mingw_lib / "libkernel32.a").write_bytes(b"should-not-overwrite")
        # Forbidden/unrelated files in clang64/lib must NEVER be copied.
        (mingw_lib / "libgcc.a").write_bytes(b"gpl-libgcc")
        (mingw_lib / "libstdc++.a").write_bytes(b"gpl-libstdcxx")
        (mingw_lib / "ucrt.lib").write_bytes(b"proprietary-sdk")
        (mingw_lib / "unrelated.dll").write_bytes(b"dll")
        (mingw_lib / "tool.exe").write_bytes(b"exe")
        (mingw_lib / "libunrelated_huge.a").write_bytes(b"unlisted")

        staged = layer2.stage_sysroot_layer2(
            fake_sysroot,
            self.root / "staged-gnullvm",
            pack_id="windows-gnullvm",
            mingw_lib_dir=mingw_lib,
            verify_rustc_binary=False,
        )
        sc = staged / f"lib/rustlib/{triple}/lib/self-contained"
        self.assertTrue((staged / "bin/rustc.exe").is_file())
        self.assertTrue((staged / "THIRD-PARTY-NOTICES.txt").is_file())
        self.assertEqual((sc / "libkernel32.a").read_bytes(), b"rust-mingw-k32")
        self.assertTrue((sc / "libadvapi32.a").is_file())
        self.assertTrue((sc / "libole32.a").is_file())
        self.assertTrue((sc / "libd3d12.a").is_file())
        self.assertTrue((sc / "libxinput1_4.a").is_file())
        self.assertFalse((sc / "libgcc.a").exists())
        self.assertFalse((sc / "libstdc++.a").exists())
        self.assertFalse((sc / "ucrt.lib").exists())
        self.assertFalse((sc / "unrelated.dll").exists())
        self.assertFalse((sc / "tool.exe").exists())
        self.assertFalse((sc / "libunrelated_huge.a").exists())
        self.assertFalse((staged / "bin/cargo.exe").exists())
        self.assertFalse((staged / "bin/rustdoc.exe").exists())
        self.assertFalse((staged / "share").exists())

    def test_pack_manifest_verify_and_determinism_all_four_targets(self) -> None:
        out_dir = self.root / "dist-l2"
        archives: list[Path] = []
        for pack_id in sorted(common.PACK_TARGETS):
            target = common.get_target(pack_id)
            stage = create_staged_layer2(self.root / f"l2-{pack_id}", pack_id)
            meta = layer2.pack_layer2(stage, pack_id=pack_id, output_dir=out_dir)
            archive_path = out_dir / layer2.layer2_archive_name(self.rustc_ver, pack_id)
            self.assertTrue(archive_path.is_file())
            self.assertEqual(
                meta["extract_subdir"],
                f"toolchains/rustc-{self.rustc_ver}-{target.target_triple}",
            )
            self.assertEqual(meta["bundles_linker"], pack_id == "windows-gnullvm")
            archives.append(archive_path)

        manifest_path, sha_path, doc = layer2.build_layer2_manifest(
            archives,
            output_dir=out_dir,
            base_url="https://fn64.app/aot",
            require_all_targets=True,
        )
        self.assertTrue(manifest_path.is_file())
        self.assertTrue(sha_path.is_file())
        self.assertEqual(doc["schema"], "fn64.aot-toolchain-packs.v1")
        self.assertEqual(doc["rustc_version"], self.rustc_ver)
        self.assertEqual(sorted(doc["artifacts"].keys()), sorted(common.PACK_TARGETS.keys()))
        for pack_id, entry in doc["artifacts"].items():
            expected_url = f"https://fn64.app/aot/toolchain-{self.rustc_ver}-{pack_id}.tar.zst"
            self.assertEqual(entry["url"], expected_url)
            self.assertEqual(
                common.validate_pack_download_url(entry["url"], expected_filename=entry["filename"]),
                expected_url,
            )

        verified = layer2.verify_layer2_manifest(manifest_path, out_dir)
        self.assertEqual(verified["rustc_version"], self.rustc_ver)

        # Reject redirecting GitHub / non-fn64.app / non-HTTPS --base-url on manifest build.
        for bad_base in (
            f"https://github.com/fn64/fn64/releases/download/toolchain-{self.rustc_ver}",
            "http://fn64.app/aot",
            "https://fn64.app:8443/aot",
            "https://fn64.app/wrong-prefix",
        ):
            with self.subTest(bad_base=bad_base):
                with self.assertRaises(ValueError):
                    layer2.build_layer2_manifest(
                        archives,
                        output_dir=self.root / "bad-base-l2",
                        base_url=bad_base,
                        require_all_targets=True,
                    )

        # Reject tampered manifest carrying a redirecting GitHub URL during verify.
        tampered_dir = self.root / "tampered-url-l2"
        tampered_dir.mkdir(parents=True)
        for archive_path in archives:
            (tampered_dir / archive_path.name).write_bytes(archive_path.read_bytes())
        tampered_doc = json.loads(manifest_path.read_text(encoding="utf-8"))
        tampered_doc["artifacts"]["macos-arm64"]["url"] = (
            f"https://github.com/fn64/fn64/releases/download/toolchain-{self.rustc_ver}/"
            f"toolchain-{self.rustc_ver}-macos-arm64.tar.zst"
        )
        tampered_manifest = tampered_dir / manifest_path.name
        tampered_manifest.write_text(json.dumps(tampered_doc, indent=2) + "\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "disallowed"):
            layer2.verify_layer2_manifest(tampered_manifest, tampered_dir)

        # Tampered archive byte fails SHA-256 verification immediately.
        win_archive = out_dir / f"toolchain-{self.rustc_ver}-windows-gnullvm.tar.zst"
        raw = bytearray(win_archive.read_bytes())
        raw[-1] ^= 0xFF
        win_archive.write_bytes(raw)
        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
            layer2.verify_layer2_manifest(manifest_path, out_dir)

    def test_layer2_rejects_version_mismatch_missing_gnullvm_stubs_and_msvc_gpl_files(self) -> None:
        out_dir = self.root / "bad-l2"

        # 1. Wrong rustc version vs rust-toolchain.toml pin.
        stage_ok = create_staged_layer2(self.root / "ok-ver", "macos-arm64")
        with self.assertRaisesRegex(ValueError, "does not match rust-toolchain.toml"):
            layer2.pack_layer2(stage_ok, pack_id="macos-arm64", output_dir=out_dir, rustc_version="1.99.0")

        # 2. windows-gnullvm missing lld or mingw-w64 stubs.
        no_lld = create_staged_layer2(self.root / "no-lld", "windows-gnullvm")
        (no_lld / "lib/rustlib/x86_64-pc-windows-gnullvm/bin/rust-lld.exe").unlink()
        (no_lld / "lib/rustlib/x86_64-pc-windows-gnullvm/bin/gcc-ld/ld.lld.exe").unlink()
        with self.assertRaisesRegex(ValueError, "bundled lld"):
            layer2.pack_layer2(no_lld, pack_id="windows-gnullvm", output_dir=out_dir)

        # Official Rust 1.100.0 rustlib `bin/rust-lld.exe` alone (without gcc-ld wrapper) passes.
        rust_lld_only = create_staged_layer2(self.root / "rust-lld-only", "windows-gnullvm")
        (rust_lld_only / "lib/rustlib/x86_64-pc-windows-gnullvm/bin/gcc-ld/ld.lld.exe").unlink()
        meta_only = layer2.pack_layer2(rust_lld_only, pack_id="windows-gnullvm", output_dir=self.root / "out-rust-lld")
        self.assertTrue(meta_only["bundles_linker"])

        no_stubs = create_staged_layer2(self.root / "no-stubs", "windows-gnullvm")
        (no_stubs / "lib/rustlib/x86_64-pc-windows-gnullvm/lib/self-contained/crt2.o").unlink()
        with self.assertRaisesRegex(ValueError, "mingw-w64"):
            layer2.pack_layer2(no_stubs, pack_id="windows-gnullvm", output_dir=out_dir)

        # Missing a single required Win32 import stub (e.g. libadvapi32.a) must fail pack AND verify.
        missing_advapi = create_staged_layer2(self.root / "missing-advapi", "windows-gnullvm")
        (missing_advapi / "lib/rustlib/x86_64-pc-windows-gnullvm/lib/self-contained/libadvapi32.a").unlink()
        with self.assertRaisesRegex(ValueError, "libadvapi32\\.a"):
            layer2.pack_layer2(missing_advapi, pack_id="windows-gnullvm", output_dir=out_dir)

        # Even if someone crafts a raw .tar.zst without libole32.a, `verify` catches it loudly.
        bare_archive = self.root / f"toolchain-{self.rustc_ver}-windows-gnullvm.tar.zst"
        common.write_deterministic_tar_zst(
            missing_advapi,
            f"toolchains/rustc-{self.rustc_ver}-x86_64-pc-windows-gnullvm",
            bare_archive,
        )
        with self.assertRaisesRegex(ValueError, "libadvapi32\\.a"):
            layer2.verify_layer2_archive(
                bare_archive,
                pack_id="windows-gnullvm",
                rustc_version=self.rustc_ver,
            )

        # Stubs placed only in unreachable `<sysroot>/mingw-w64/lib/` (not `self-contained/`)
        # must fail BOTH `pack_layer2` and `verify_layer2_archive`.
        unreachable = create_staged_layer2(self.root / "unreachable-mingw", "windows-gnullvm")
        sc_dir = unreachable / "lib/rustlib/x86_64-pc-windows-gnullvm/lib/self-contained"
        mingw_fallback = unreachable / "mingw-w64/lib"
        mingw_fallback.mkdir(parents=True)
        for stub in layer2.WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS:
            src = sc_dir / stub
            if src.is_file():
                src.replace(mingw_fallback / stub)
        with self.assertRaisesRegex(ValueError, "self-contained"):
            layer2.pack_layer2(unreachable, pack_id="windows-gnullvm", output_dir=out_dir)
        unreachable_archive = self.root / f"toolchain-{self.rustc_ver}-windows-gnullvm-unreachable.tar.zst"
        common.write_deterministic_tar_zst(
            unreachable,
            f"toolchains/rustc-{self.rustc_ver}-x86_64-pc-windows-gnullvm",
            unreachable_archive,
        )
        with self.assertRaisesRegex(ValueError, "self-contained"):
            layer2.verify_layer2_archive(
                unreachable_archive,
                pack_id="windows-gnullvm",
                rustc_version=self.rustc_ver,
            )

        # 3. Proprietary MSVC SDK and GPL files fail clean-IP gate.
        for bad_rel in ("lib/ucrt.lib", "bin/link.exe", "bin/gcc.exe", "lib/libgcc.a"):
            dirty = create_staged_layer2(self.root / f"dirty-{bad_rel.replace('/', '_')}", "windows-gnullvm")
            (dirty / bad_rel).parent.mkdir(parents=True, exist_ok=True)
            (dirty / bad_rel).write_bytes(b"forbidden")
            with self.assertRaisesRegex(ValueError, "clean-IP audit failed"):
                layer2.pack_layer2(dirty, pack_id="windows-gnullvm", output_dir=out_dir)


class ArchiveSecurityVerifierTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.rustc_ver = common.read_pinned_rustc_version()
        self.prefix = f"toolchains/rustc-{self.rustc_ver}-aarch64-apple-darwin"

    def _dir(self, name: str, *, mtime: int = 0, uid: int = 0) -> tuple[tarfile.TarInfo, None]:
        info = tarfile.TarInfo(name=name)
        info.type = tarfile.DIRTYPE
        info.mode = 0o755
        info.mtime = mtime
        info.uid = uid
        return (info, None)

    def _file(self, name: str, payload: bytes, *, mtime: int = 0) -> tuple[tarfile.TarInfo, bytes]:
        info = tarfile.TarInfo(name=name)
        info.type = tarfile.REGTYPE
        info.mode = 0o644
        info.mtime = mtime
        return (info, payload)

    def test_verify_rejects_symlinks_hardlinks_traversal_absolute_and_bad_layout(self) -> None:
        cases: list[tuple[str, list[tuple[tarfile.TarInfo, bytes | None]], str]] = []

        sym = tarfile.TarInfo(name=f"{self.prefix}/bin/evil")
        sym.type = tarfile.SYMTYPE
        sym.linkname = "/etc/passwd"
        cases.append(("symlink", [self._dir("toolchains"), self._dir(self.prefix), (sym, None)], "symlink"))

        lnk = tarfile.TarInfo(name=f"{self.prefix}/bin/hard")
        lnk.type = tarfile.LNKTYPE
        lnk.linkname = f"{self.prefix}/bin/rustc"
        cases.append(("hardlink", [self._dir("toolchains"), self._dir(self.prefix), (lnk, None)], "hardlink"))

        cases.append(
            (
                "traversal",
                [self._dir("toolchains"), self._dir(self.prefix), self._file(f"{self.prefix}/../../escape", b"x")],
                "disallowed path segment",
            )
        )
        cases.append(
            (
                "absolute",
                [self._file("/etc/passwd", b"x")],
                "must not be absolute",
            )
        )
        cases.append(
            (
                "drive",
                [self._file("C:/Windows/evil.dll", b"x")],
                "drive prefix",
            )
        )
        cases.append(
            (
                "colon",
                [self._dir("toolchains"), self._dir(self.prefix), self._file(f"{self.prefix}/sub/C:/x", b"x")],
                "colon segment",
            )
        )
        cases.append(
            (
                "wrong-top-level",
                [self._dir("toolchains"), self._dir(self.prefix), self._file("other/evil.txt", b"x")],
                "escapes expected top-level layout",
            )
        )
        cases.append(
            (
                "nonzero-mtime",
                [self._dir("toolchains"), self._dir(self.prefix, mtime=12345)],
                "non-deterministic metadata",
            )
        )
        cases.append(
            (
                "unsorted",
                [
                    self._dir("toolchains"),
                    self._dir(self.prefix),
                    self._file(f"{self.prefix}/z.txt", b"z"),
                    self._file(f"{self.prefix}/a.txt", b"a"),
                ],
                "strictly sorted",
            )
        )

        for label, members, expected_err in cases:
            with self.subTest(case=label):
                archive = self.root / f"toolchain-{self.rustc_ver}-macos-arm64-{label}.tar.zst"
                common.write_raw_tar_zst_for_test(members, archive)
                with self.assertRaisesRegex(ValueError, expected_err):
                    layer2.verify_layer2_archive(archive, pack_id="macos-arm64", rustc_version=self.rustc_ver)

    def test_verify_rejects_corrupt_zstd_payload(self) -> None:
        bad = self.root / f"toolchain-{self.rustc_ver}-macos-arm64.tar.zst"
        bad.write_bytes(b"not-a-valid-zstd-frame")
        with self.assertRaisesRegex(ValueError, "zstd|ReadError|EOF|empty|corrupt|decompression"):
            layer2.verify_layer2_archive(bad, pack_id="macos-arm64", rustc_version=self.rustc_ver)


class WorkflowAndSetupPlanParityTests(unittest.TestCase):
    def test_target_table_matches_setup_plan_rs(self) -> None:
        setup_plan_rs = (
            REPO_ROOT / "crates/fn64-shell/src/aot_manager/setup_plan.rs"
        ).read_text(encoding="utf-8")
        pinned = common.read_pinned_rustc_version()
        self.assertIn(f'PINNED_RUSTC_VERSION: &str = "{pinned}";', setup_plan_rs)
        for target in common.PACK_TARGETS.values():
            self.assertIn(f'"{target.abi_lane}"', setup_plan_rs)
            self.assertIn(f'"{target.target_triple}"', setup_plan_rs)
        # Keep required Windows gnullvm Win32 import stubs in 1:1 lockstep with setup_plan.rs.
        m = re.search(
            r"pub const WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS: &\[&str\] = &\[(.*?)\];",
            setup_plan_rs,
            re.DOTALL,
        )
        self.assertIsNotNone(m, "missing WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS in setup_plan.rs")
        rust_stubs = tuple(re.findall(r'"([^"]+)"', m.group(1)))
        self.assertEqual(rust_stubs, layer2.WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS)

    def test_installer_rs_base_url_and_workflows_match_zero_redirect_fn64_app_policy(self) -> None:
        installer_rs = (
            REPO_ROOT / "crates/fn64-shell/src/aot_manager/installer.rs"
        ).read_text(encoding="utf-8")
        self.assertIn(
            f'pub const DEFAULT_PACK_BASE_URL: &str = "{common.DEFAULT_PACK_BASE_URL}";',
            installer_rs,
        )
        self.assertIn('pub const MANIFEST_ALLOWED_HOSTS: &[&str] = &["fn64.app"];', installer_rs)
        self.assertIn('pub const PACK_DOWNLOAD_ALLOWED_HOSTS: &[&str] = &["fn64.app"];', installer_rs)
        self.assertIn('format!("{base}/toolchain-{PINNED_RUSTC_VERSION}-manifest.json")', installer_rs)
        self.assertIn('format!("{base}/aot-engine-{revision}-manifest.json")', installer_rs)

        for wf_file in (
            REPO_ROOT / ".github/workflows/release-preview.yml",
            REPO_ROOT / ".github/workflows/release-toolchain-packs.yml",
        ):
            text = wf_file.read_text(encoding="ascii")
            self.assertNotIn(
                "releases/download",
                text,
                f"{wf_file.name} must not emit redirecting GitHub releases/download URLs",
            )
            base_urls = re.findall(r'--base-url(?:=|\s+)["\']?([^\s"\'\\]+)["\']?', text)
            self.assertEqual(
                base_urls,
                [common.DEFAULT_PACK_BASE_URL],
                f"{wf_file.name} must pass --base-url \"{common.DEFAULT_PACK_BASE_URL}\"",
            )
            for url in base_urls:
                self.assertEqual(common.validate_pack_base_url(url), common.DEFAULT_PACK_BASE_URL)

        # Normalize trailing slash on DEFAULT_PACK_BASE_URL without altering path,
        # and reject mismatched artifact filenames.
        self.assertEqual(
            common.validate_pack_base_url(common.DEFAULT_PACK_BASE_URL + "/"),
            common.DEFAULT_PACK_BASE_URL,
        )
        with self.assertRaisesRegex(ValueError, "filename"):
            common.validate_pack_download_url(
                f"{common.DEFAULT_PACK_BASE_URL}/wrong.tar.zst",
                expected_filename=f"aot-engine-{TEST_REV}-macos-arm64.tar.zst",
            )

    def test_pack_url_validators_reject_percent_encoded_and_backslash_traversal(self) -> None:
        bad_base_urls = (
            "https://fn64.app/aot/%2e%2e",
            "https://fn64.app/aot/%2E%2E/other",
            "https://fn64.app/aot/%2e%2e/secret",
            "https://fn64.app/aot%2f..%2fsecret",
            "https://fn64.app/aot/sub%2fdir",
            "https://fn64.app/aot/%5c..%5csecret",
            "https://fn64.app/aot\\..\\secret",
            "https://fn64.app/aot/%252e%252e/secret",
            "https://fn64.app/aot/%252E%252E",
            "https://fn64.app/aot/sub%20dir",
            "https://fn64.app/aot/sub;param",
        )
        for bad in bad_base_urls:
            with self.subTest(kind="base_url", url=bad):
                with self.assertRaises(ValueError):
                    common.validate_pack_base_url(bad)

        fname = f"aot-engine-{TEST_REV}-macos-arm64.tar.zst"
        bad_download_urls = (
            f"https://fn64.app/aot/%2e%2e/{fname}",
            f"https://fn64.app/aot/%2E%2E/{fname}",
            f"https://fn64.app/aot/sub%2f{fname}",
            f"https://fn64.app/aot%2f{fname}",
            f"https://fn64.app/aot/%5c..%5c{fname}",
            f"https://fn64.app/aot/..%5c{fname}",
            f"https://fn64.app/aot\\{fname}",
            f"https://fn64.app/aot\\..\\{fname}",
            f"https://fn64.app/aot/%252e%252e/{fname}",
            f"https://fn64.app/aot/%252E%252E/{fname}",
            f"https://fn64.app/aot/{fname}%00",
            f"https://fn64.app/aot/sub;v=1/{fname}",
        )
        for bad in bad_download_urls:
            with self.subTest(kind="download_url", url=bad):
                with self.assertRaises(ValueError):
                    common.validate_pack_download_url(bad, expected_filename=fname)
                with self.assertRaises(ValueError):
                    common.validate_pack_download_url(bad)

    def test_release_toolchain_packs_workflow_contract(self) -> None:
        wf_path = REPO_ROOT / ".github/workflows/release-toolchain-packs.yml"
        self.assertTrue(wf_path.is_file())
        wf = wf_path.read_text(encoding="ascii")
        pinned = common.read_pinned_rustc_version()

        self.assertIn("permissions:\n  contents: read\n", wf)
        self.assertIn("  workflow_dispatch:\n    inputs:\n", wf)
        self.assertRegex(wf, rf"(?m)^      tag:\n(?:        .*\n)*?        default: toolchain-{re.escape(pinned)}$")
        # Blocker 2: workflow_dispatch must NOT expose draft/prerelease override inputs;
        # Layer 2 packs always publish strictly as draft prereleases.
        inputs_block = wf.split("  workflow_dispatch:\n    inputs:\n", 1)[1].split("\npermissions:\n", 1)[0]
        self.assertNotIn("draft:", inputs_block)
        self.assertNotIn("prerelease:", inputs_block)
        self.assertIn('RELEASE_DRAFT: "true"', wf)
        self.assertIn('RELEASE_PRERELEASE: "true"', wf)
        self.assertNotIn("${{ inputs.draft", wf)
        self.assertNotIn("${{ inputs.prerelease", wf)
        self.assertIn("--draft=true", wf)
        self.assertIn("--prerelease=true", wf)
        self.assertIn("--draft \\", wf)
        self.assertIn("--prerelease\n", wf)
        self.assertEqual(wf.count(f"uses: dtolnay/rust-toolchain@{pinned}"), 4)
        self.assertEqual(wf.count("--aot-layer2"), 5)
        self.assertGreaterEqual(wf.count("scripts/clean-ip-bundle-audit.py"), 5)
        self.assertIn("uses: actions/attest-build-provenance@v2", wf)
        self.assertIn("id: msys2", wf)
        self.assertIn("uses: msys2/setup-msys2@v2", wf)
        self.assertIn("mingw-w64-clang-x86_64-crt-git", wf)
        self.assertIn("MSYS2_ROOT: ${{ steps.msys2.outputs.msys2-location }}", wf)
        self.assertIn("--mingw-lib-dir", wf)
        self.assertNotIn(r"C:\msys64", wf)
        self.assertIn("package-aot-layer2.py manifest", wf)
        self.assertIn("package-aot-layer2.py verify", wf)

        # B1.1 + B3: neither release workflow may hardcode C:\msys64, and every `shell: pwsh`
        # block must fail on nonzero native exit codes.
        for wf_file in (
            REPO_ROOT / ".github/workflows/release-toolchain-packs.yml",
            REPO_ROOT / ".github/workflows/release-preview.yml",
        ):
            text = wf_file.read_text(encoding="ascii")
            self.assertNotIn(r"C:\msys64", text, f"hardcoded C:\\msys64 in {wf_file.name}")
            self.assertIn(
                "MSYS2_ROOT: ${{ steps.msys2.outputs.msys2-location }}",
                text,
                f"missing steps.msys2.outputs.msys2-location in {wf_file.name}",
            )
            pwsh_blocks = re.findall(
                r"(?m)^([ ]*)shell:\s*pwsh\n(?:(?:\1[ ]+.*|\1env:.*)\n)*?\1run:\s*\|\n((?:\1[ ]+.*\n|\n)+)",
                text,
            )
            self.assertGreaterEqual(len(pwsh_blocks), 2, f"expected >=2 pwsh blocks in {wf_file.name}")
            for _indent, body in pwsh_blocks:
                self.assertIn('$ErrorActionPreference = "Stop"', body, f"missing ErrorActionPreference in {wf_file.name}")
                self.assertIn(
                    "$PSNativeCommandUseErrorActionPreference = $true",
                    body,
                    f"missing PSNativeCommandUseErrorActionPreference in {wf_file.name}",
                )

        # Ensure zero ${{ inputs.* }} shell injection inside run: blocks.
        in_run = False
        run_indent = 0
        for line in wf.splitlines():
            stripped = line.lstrip(" ")
            indent = len(line) - len(stripped)
            if in_run:
                if stripped and indent <= run_indent:
                    in_run = False
                else:
                    self.assertNotIn("${{ inputs.", line, "inputs interpolated inside run block")
                    continue
            if re.match(r"^(?:-\s+)?run:\s*[|>]", stripped):
                in_run = True
                run_indent = indent
            elif re.match(r"^(?:-\s+)?run:\s+", stripped):
                self.assertNotIn("${{ inputs.", line, "inputs interpolated in inline run")

    def test_cli_verify_subcommands_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            l1_stage = create_staged_layer1(root / "l1", "macos-arm64")
            l1_out = root / "l1-out"
            subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "package-aot-layer1.py"),
                    "pack",
                    "--pack-id",
                    "macos-arm64",
                    "--revision",
                    TEST_REV,
                    "--stage-dir",
                    str(l1_stage),
                    "--output-dir",
                    str(l1_out),
                ],
                check=True,
                capture_output=True,
            )
            subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "package-aot-layer1.py"),
                    "verify",
                    "--archive",
                    str(l1_out / f"aot-engine-{TEST_REV}-macos-arm64.tar.zst"),
                ],
                check=True,
                capture_output=True,
            )

            l2_stage = create_staged_layer2(root / "l2", "windows-gnullvm")
            l2_out = root / "l2-out"
            pinned = common.read_pinned_rustc_version()
            subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "package-aot-layer2.py"),
                    "pack",
                    "--pack-id",
                    "windows-gnullvm",
                    "--stage-dir",
                    str(l2_stage),
                    "--output-dir",
                    str(l2_out),
                ],
                check=True,
                capture_output=True,
            )
            subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "package-aot-layer2.py"),
                    "verify",
                    "--archive",
                    str(l2_out / f"toolchain-{pinned}-windows-gnullvm.tar.zst"),
                ],
                check=True,
                capture_output=True,
            )


if __name__ == "__main__":
    unittest.main()
