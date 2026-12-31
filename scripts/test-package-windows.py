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
from unittest.mock import Mock, patch
import zipfile

spec = importlib.util.spec_from_file_location("package_windows", Path(__file__).with_name("package-windows.py"))
pack = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pack)


def synthetic_rsrc(
    rsrc_rva: int,
    *,
    include_group: bool = True,
    include_icon: bool = True,
    include_named_and_extra: bool = False,
    group_icon_id: int = 1,
    group_icon_size: int = 40,
) -> bytes:
    """Build a minimal valid PE .rsrc section for check_pe_icon_resource tests."""
    rsrc = bytearray(512)
    named_entries: list[tuple[int, int]] = []
    id_entries: list[tuple[int, int]] = []

    cursor = 0
    # Reserve space for the root directory; fill after laying out children.
    root_named_count = 1 if include_named_and_extra else 0
    root_id_count = int(include_icon) + int(include_group) + int(include_named_and_extra)
    cursor = 16 + (root_named_count + root_id_count) * 8

    def add_leaf_tree(entry_id: int, payload: bytes) -> int:
        nonlocal cursor
        lvl2 = cursor
        lvl3 = lvl2 + 24
        data_entry = lvl3 + 24
        data_off = data_entry + 16
        cursor = (data_off + len(payload) + 3) & ~3
        assert cursor <= len(rsrc)
        # Level 2 (Name/ID directory: 1 ID entry)
        struct.pack_into("<HH", rsrc, lvl2 + 12, 0, 1)
        struct.pack_into("<II", rsrc, lvl2 + 16, entry_id, 0x8000_0000 | lvl3)
        # Level 3 (Language directory: 1 ID entry, en-US 0x0409)
        struct.pack_into("<HH", rsrc, lvl3 + 12, 0, 1)
        struct.pack_into("<II", rsrc, lvl3 + 16, 0x0409, data_entry)
        # IMAGE_RESOURCE_DATA_ENTRY (RVA, Size, CodePage, Reserved)
        struct.pack_into("<IIII", rsrc, data_entry, rsrc_rva + data_off, len(payload), 0, 0)
        rsrc[data_off:data_off + len(payload)] = payload
        return lvl2

    if include_named_and_extra:
        # Put a valid UTF-16LE name entry first to verify named entries are skipped cleanly.
        name_off = cursor
        label = "CUSTOM"
        struct.pack_into("<H", rsrc, name_off, len(label))
        encoded = label.encode("utf-16le")
        rsrc[name_off + 2:name_off + 2 + len(encoded)] = encoded
        cursor = (name_off + 2 + len(encoded) + 3) & ~3
        custom_lvl2 = add_leaf_tree(1, b"custom")
        named_entries.append((0x8000_0000 | name_off, 0x8000_0000 | custom_lvl2))

    if include_icon:
        # Minimal 40-byte BITMAPINFOHEADER payload for synthetic RT_ICON id=1.
        icon_payload = struct.pack("<IiiHHIIiiII", 40, 16, 32, 1, 32, 0, 0, 0, 0, 0, 0)
        icon_lvl2 = add_leaf_tree(1, icon_payload)
        id_entries.append((3, 0x8000_0000 | icon_lvl2))

    if include_group:
        group_payload = struct.pack(
            "<HHHBBBBHHIH",
            0, 1, 1,  # GRPICONDIR: reserved=0, type=1, count=1
            16, 16, 0, 0, 1, 32, group_icon_size, group_icon_id,
        )
        group_lvl2 = add_leaf_tree(1, group_payload)
        id_entries.append((14, 0x8000_0000 | group_lvl2))

    if include_named_and_extra:
        manifest_lvl2 = add_leaf_tree(1, b"<assembly/>")
        id_entries.append((24, 0x8000_0000 | manifest_lvl2))

    struct.pack_into("<HH", rsrc, 12, len(named_entries), len(id_entries))
    pos = 16
    for key, val in named_entries + id_entries:
        struct.pack_into("<II", rsrc, pos, key, val)
        pos += 8
    return bytes(rsrc)


def synthetic_pe(
    dll: bytes = b"KERNEL32.dll",
    *,
    delayed: bool = False,
    with_rsrc: bool = True,
    rsrc_bytes: bytes | None = None,
) -> bytes:
    image = bytearray(1536 if with_rsrc else 1024)
    image[:2] = b"MZ"
    struct.pack_into("<I", image, 60, 128)
    struct.pack_into("<4sH", image, 128, b"PE\0\0", 0x8664)
    struct.pack_into("<H", image, 152, 0x20B)
    struct.pack_into("<H", image, 220, 2)
    struct.pack_into("<H", image, 134, 2 if with_rsrc else 1)
    struct.pack_into("<H", image, 148, 240)
    struct.pack_into("<I", image, 152 + 108, 16)
    struct.pack_into("<II", image, 152 + 112 + 8, 4096, 40)
    struct.pack_into("<8sIIII", image, 392, b".rdata", 512, 4096, 512, 512)
    struct.pack_into("<I", image, 512 + 12, 4096 + 128)
    if delayed:
        struct.pack_into("<II", image, 152 + 112 + 13 * 8, 4096 + 48, 64)
        struct.pack_into("<II", image, 512 + 48, 1, 4096 + 192)
        image[704:704 + len(dll)] = dll
        dll = b"KERNEL32.dll"
    image[640:640 + len(dll)] = dll
    if with_rsrc:
        rsrc_rva = 8192
        section_data = rsrc_bytes if rsrc_bytes is not None else synthetic_rsrc(rsrc_rva)
        struct.pack_into("<II", image, 152 + 112 + 2 * 8, rsrc_rva, len(section_data))
        struct.pack_into("<8sIIII", image, 432, b".rsrc", len(section_data), rsrc_rva, len(section_data), 1024)
        image[1024:1024 + len(section_data)] = section_data
    return bytes(image)


class WindowsWorkflowTests(unittest.TestCase):
    def test_short_path_keeps_missing_suffix(self):
        build = pack.load_script("build-windows")
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve() / "fixture directory"
            root.mkdir()
            alias = root.with_name("FIXTUR~1")
            for suffix in ((), ("target",), ("a", "b")):
                with self.subTest(suffix=suffix):
                    path = str(root.joinpath(*suffix))
                    resolve = Mock(return_value=str(alias))
                    result = build._windows_short_path(path, resolve)
                    resolve.assert_called_once_with(str(root))
                    self.assertEqual(result, str(alias.joinpath(*suffix)))
                    if os.name == "nt":
                        actual = Path(build._get_short_path(str(root)))
                        self.assertEqual(build.short_path(path), str(actual.joinpath(*suffix)))

    def test_short_path_handles_missing_ancestor_but_reports_other_errors(self):
        build = pack.load_script("build-windows")
        path = str(pack.ROOT)
        missing = Mock(side_effect=FileNotFoundError)
        self.assertEqual(build._windows_short_path(path, missing), path)
        with self.assertRaises(PermissionError):
            build._windows_short_path(path, Mock(side_effect=PermissionError))

    def test_release_maps_missing_build_directories(self):
        build = pack.load_script("build-windows")
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve() / "fixture checkout"
            root.mkdir()
            alias = root.with_name("FIXTUR~1")

            def resolve(path: str) -> str:
                Path(path).stat()
                return str(alias) if path == str(root) else path

            build.ROOT = root
            build.short_path = lambda path: build._windows_short_path(path, resolve)
            with patch.dict(os.environ, {
                "CARGO_HOME": str(root / "cache" / "cargo"),
                "RUSTUP_HOME": str(root / "cache" / "rustup"),
            }):
                env = build.release_environment(revision="a" * 40)
            rust = env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
            native = shlex.split(env["CFLAGS_x86_64_pc_windows_msvc"])
            for suffix, dest in (
                ("target", "/target"), ("cache/cargo", "/cargo"), ("cache/rustup", "/rustup"),
            ):
                self.assertFalse((root / suffix).exists())
                for prefix in (root / suffix, alias / suffix):
                    self.assertTrue(f"--remap-path-prefix={prefix}={dest}" in rust, "missing Rust map")
                    self.assertTrue(f"/clang:-ffile-prefix-map={prefix}={dest}" in native, "missing native map")

    def test_release_maps_native_and_rust_sources_and_pdb(self):
        workflow = (pack.ROOT / ".github/workflows/release-windows.yml").read_text(encoding="utf-8")
        self.assertIn("run: python scripts/build-windows.py", workflow)
        build = pack.load_script("build-windows")
        cargo = r"C:\Build Root\registry"
        alias = r"C:\BUILDR~3\REGIST~2"
        with (
            patch.dict(
                os.environ,
                {
                    "CARGO_HOME": cargo,
                    "FN64_RECOMP": "test",
                    "FN64_AOT_CACHE_REVISION": "stale-caller-stamp",
                },
            ),
            patch.object(build, "short_path", side_effect=lambda p: alias if p == cargo else p),
        ):
            env = build.release_environment(allow_dirty=True)
        expected_head = build.git_head_revision(allow_dirty=True)
        self.assertEqual(env["FN64_AOT_CACHE_REVISION"], expected_head)
        self.assertEqual(env["FN64_BUILD_SHA"], expected_head)
        self.assertFalse("FN64_RECOMP" in env)
        self.assertTrue(env["CC_SHELL_ESCAPED_FLAGS"] == "1", "missing flag quoting")
        rust = env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
        # assertIn would print every runner path on failure.
        self.assertTrue("-Ctarget-feature=+crt-static" in rust, "missing static CRT flag")
        self.assertTrue("-Clink-arg=/PDBALTPATH:%_PDB%" in rust, "missing PDB basename flag")
        for root in (cargo, alias):
            self.assertTrue(f"--remap-path-prefix={root}=/cargo" in rust, "missing Rust map")
        for compiler, flags in (("CC", "CFLAGS"), ("CXX", "CXXFLAGS")):
            self.assertTrue(env[compiler + "_x86_64_pc_windows_msvc"] == "clang-cl", "wrong native compiler")
            native = shlex.split(env[flags + "_x86_64_pc_windows_msvc"])
            for root in (cargo, alias, cargo.replace("\\", "/"), alias.replace("\\", "/")):
                self.assertTrue(f"/clang:-ffile-prefix-map={root}=/cargo" in native, "missing native map")

    def test_native_file_macro_omits_registry_root(self):
        if not shutil.which("clang-cl"):
            if os.environ.get("GITHUB_ACTIONS") == "true":
                self.fail("Windows release requires clang-cl")
            self.skipTest("requires clang-cl")
        build = pack.load_script("build-windows")
        with tempfile.TemporaryDirectory() as temp:
            registry = Path(temp).resolve() / "fixture registry"
            registry.mkdir()
            if os.name != "nt":
                # Exercise a distinct spelling even on a host without Windows aliases.
                alias = registry.with_name("FIXTUR~3")
                alias.symlink_to(registry, target_is_directory=True)
                build.short_path = lambda p: str(alias) if p == str(registry) else p
            short = Path(build.short_path(str(registry)))
            (registry / "probe.c").write_text("const char *source_name(void) { return __FILE__; }\n")
            with patch.dict(os.environ, {"CARGO_HOME": str(registry)}):
                env = build.release_environment(revision="b" * 40)
            obj = registry / "probe.obj"
            compiler = env["CC_x86_64_pc_windows_msvc"]
            flags = shlex.split(env["CFLAGS_x86_64_pc_windows_msvc"])
            for spelling in (registry, short):
                for options, leaked in (([], True), (flags, False)):
                    cmd = [
                        compiler, f"--target={build.TARGET}", "/c", "/O2", f"/Fo{obj}",
                        *options, "--", str(spelling / "probe.c"),
                    ]
                    result = subprocess.run(cmd, capture_output=True)
                    self.assertEqual(result.returncode, 0, "native filename probe failed")
                    data = obj.read_bytes().replace(b"\\", b"/")
                    self.assertEqual(spelling.as_posix().encode() in data, leaked)
                    if not leaked:
                        self.assertTrue(b"/cargo/probe.c" in data)

    def test_build_windows_refuses_dirty_tree_unless_allow_dirty(self):
        build = pack.load_script("build-windows")
        self.assertFalse(build.parse_args([]).allow_dirty)
        self.assertTrue(build.parse_args(["--allow-dirty"]).allow_dirty)

        sha = "d" * 40

        def dirty_git(cmd, **_kwargs):
            if cmd[:2] == ["git", "status"]:
                return " M scripts/build-windows.py\n"
            if cmd[:2] == ["git", "rev-parse"]:
                return f"{sha}\n"
            raise AssertionError(f"unexpected git command: {cmd}")

        with patch.object(build.subprocess, "check_output", side_effect=dirty_git):
            with self.assertRaisesRegex(RuntimeError, "dirty"):
                build.git_head_revision()
            with self.assertRaisesRegex(RuntimeError, "dirty"):
                build.release_environment()
            self.assertEqual(build.git_head_revision(allow_dirty=True), sha)
            env = build.release_environment(allow_dirty=True)
            self.assertEqual(env["FN64_AOT_CACHE_REVISION"], sha)
            self.assertEqual(env["FN64_BUILD_SHA"], sha)

        def clean_git(cmd, **_kwargs):
            if cmd[:2] == ["git", "status"]:
                return ""
            if cmd[:2] == ["git", "rev-parse"]:
                return f"{sha}\n"
            raise AssertionError(f"unexpected git command: {cmd}")

        with patch.object(build.subprocess, "check_output", side_effect=clean_git):
            self.assertEqual(build.git_head_revision(), sha)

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
        self.expected_revision = pack.desktop.read_git_head_revision(pack.ROOT)
        self.info = dict(
            linked_title=None,
            engine_revision=self.expected_revision,
            features=["runtime-rom"],
        )
        self.run = self.enterContext(patch.object(subprocess, "run"))
        self.enterContext(
            patch.object(
                pack.desktop,
                "read_git_head_revision",
                return_value=self.expected_revision,
            )
        )
        self.denylist = self.enterContext(patch.object(pack.desktop, "scan_bundle_for_title_denylist"))
        self.denylist.return_value = (True, 0)

    def package(self, **kwargs):
        self.run.return_value.stdout = json.dumps(self.info).encode()
        pack.package(self.binary, self.output, **kwargs)

    def test_zip_contains_only_the_audited_files(self):
        (self.root / "capture.png").write_bytes(b"synthetic")
        status_file = self.root / "denylist-status.txt"
        self.run.return_value.stdout = json.dumps(self.info).encode()
        audited = pack.package(self.binary, self.output, denylist_status_out=status_file)
        self.assertTrue(audited)
        self.assertEqual(status_file.read_text(encoding="ascii").strip(), "denylist_audited=true")
        with zipfile.ZipFile(self.output) as archive:
            self.assertEqual(
                archive.namelist(),
                [
                    "fn64.exe",
                    "README.txt",
                    "LICENSE-MIT",
                    "LICENSE-APACHE",
                    "LICENSE-ares",
                    "OFL-InstrumentSans.txt",
                    "OFL-Inter.txt",
                    "OFL-JetBrainsMono.txt",
                    "THIRD-PARTY-NOTICES.txt",
                ],
            )
            readme = archive.read("README.txt").decode("ascii")
            self.assertIn("Instant Play only", readme)
            self.assertIn("SmartScreen", readme)
            self.assertIn("More info", readme)
            self.assertIn("Save states", readme)
            self.assertIn("THIRD-PARTY-NOTICES.txt", readme)
            self.assertIn(b"Copyright (c) 2004-2025 ares team", archive.read("LICENSE-ares"))
            third_party_bytes = archive.read("THIRD-PARTY-NOTICES.txt")
            self.assertIn(b"Hack-Regular.ttf", third_party_bytes)
            self.assertIn(b"UBUNTU FONT LICENCE Version 1.0", third_party_bytes)
            third_party_copy = self.root / "THIRD-PARTY-NOTICES.txt"
            third_party_copy.write_bytes(third_party_bytes)
            for ofl_name in ("OFL-InstrumentSans.txt", "OFL-Inter.txt", "OFL-JetBrainsMono.txt"):
                self.assertIn(b"SIL OPEN FONT LICENSE Version 1.1", archive.read(ofl_name))
            self.assertEqual(archive.read("fn64.exe"), synthetic_pe())
        self.run.assert_called_once()
        self.assertEqual(self.run.call_args.args[0][1], "--print-build-info")
        # Verify the packaged THIRD-PARTY-NOTICES.txt matches Cargo.lock.
        notices_mod = pack.load_script("generate-third-party-notices")
        self.assertEqual(notices_mod.check_against_lock(third_party_copy), [])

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

    def test_missing_or_invalid_pe_icon_resource_fails_before_execution(self):
        cases = [
            ("missing_rsrc", synthetic_pe(with_rsrc=False), "resource table"),
            (
                "missing_group_icon",
                synthetic_pe(rsrc_bytes=synthetic_rsrc(8192, include_group=False, include_icon=True)),
                "RT_GROUP_ICON",
            ),
            (
                "missing_rt_icon",
                synthetic_pe(rsrc_bytes=synthetic_rsrc(8192, include_group=True, include_icon=False)),
                "RT_ICON",
            ),
            (
                "dangling_icon_id",
                synthetic_pe(rsrc_bytes=synthetic_rsrc(8192, group_icon_id=99)),
                "RT_ICON",
            ),
            (
                "mismatched_icon_size",
                synthetic_pe(rsrc_bytes=synthetic_rsrc(8192, group_icon_size=123)),
                "RT_ICON",
            ),
        ]
        for label, blob, expected_msg in cases:
            with self.subTest(case=label):
                self.binary.write_bytes(blob)
                with self.assertRaisesRegex(ValueError, expected_msg):
                    self.package()
        self.run.assert_not_called()
        self.assertFalse(self.output.exists())

    def test_rsrc_with_named_entries_and_extra_types_passes(self):
        self.binary.write_bytes(
            synthetic_pe(rsrc_bytes=synthetic_rsrc(8192, include_named_and_extra=True)),
        )
        self.package()
        self.assertTrue(self.output.exists())

    def test_build_info_must_report_unlinked_and_matching_engine_revision(self):
        for field, value in [
            ("linked_title", "synthetic"),
            ("engine_revision", None),
            ("engine_revision", "test"),
            ("engine_revision", "0" * 40),
            ("features", []),
        ]:
            with patch.dict(self.info, {field: value}), self.assertRaises(ValueError):
                self.package()
        for missing in ("linked_title", "engine_revision"):
            copy = dict(self.info)
            del copy[missing]
            with patch.object(self, "info", copy), self.assertRaises(ValueError):
                self.package()
        self.assertFalse(self.output.exists())

        # package-desktop-app validator also enforces exact expected_engine_revision.
        valid_payload = json.dumps(self.info)
        validated = pack.desktop.validate_build_info_payload(
            valid_payload,
            expected_engine_revision=self.expected_revision,
        )
        self.assertEqual(validated["engine_revision"], self.expected_revision)
        with self.assertRaises(ValueError):
            pack.desktop.validate_build_info_payload(
                valid_payload,
                expected_engine_revision="f" * 40,
            )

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
                self.assertFalse(text in str(error.exception), "audit echoed the input path")
                self.assertIn("fn64.exe", str(error.exception))
                self.assertIn(category, str(error.exception))
        self.assertFalse(self.output.exists())

    def test_audit_reports_all_kinds_and_sections_without_values(self):
        image = bytearray(synthetic_pe())
        struct.pack_into("<H", image, 134, 3)
        struct.pack_into("<8sIIII", image, 472, b".text", 512, 12288, 512, 1536)
        image.extend(bytes(512))
        private = "privatefixture"
        narrow = f"C:/Users/{private}/".encode()
        wide = f"D:/Users/{private}/".encode("utf-16le")
        image[720:720 + len(narrow) * 2] = narrow * 2
        image[1560:1560 + len(wide)] = wide
        image.extend(str(pack.ROOT).encode())
        self.binary.write_bytes(image)
        with self.assertRaises(ValueError) as error:
            self.package()
        report = str(error.exception)
        self.assertFalse(private in report or str(pack.ROOT) in report, "audit leaked path data")
        self.assertIn("fn64.exe .rdata utf-8 user profile: 2", report)
        self.assertIn("fn64.exe .text utf-16le user profile: 1", report)
        self.assertIn("fn64.exe outside-sections utf-8 builder repo root path: 1", report)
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
        status_file = self.root / "preview-status.txt"
        with patch("builtins.print") as warning:
            self.package(ci_preview=True, denylist_status_out=status_file)
            self.assertIn("::warning::", warning.call_args.args[0])
        self.assertEqual(status_file.read_text(encoding="ascii").strip(), "denylist_audited=false")


if __name__ == "__main__":
    unittest.main()
