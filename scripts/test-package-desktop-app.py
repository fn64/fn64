#!/usr/bin/env python3
"""Unit tests for scripts/package-desktop-app.py."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SCRIPT_PATH = Path(__file__).with_name("package-desktop-app.py")
SPEC = importlib.util.spec_from_file_location("package_desktop_app", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
MOD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MOD)


class EmbeddedFontScanTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
        fonts = (cargo_home / "registry/src").glob("*/epaint_default_fonts-0.36.1/fonts/Hack-Regular.ttf")
        for path in fonts:
            font = path.read_bytes()
            if hashlib.sha256(font).hexdigest() == "15f55cc0c85a2988d2b4b3a8cdb5d77fdfbaf319e1bb5309d725db9818fb7125":
                cls.font = font
                cls.collision = font[167_286:167_290]
                return
        raise RuntimeError("Expected pinned Hack-Regular.ttf in Cargo registry. Fetch locked dependencies first.")

    def scan(self, payload: bytes, name: str = "examplecanarytitle") -> tuple[bool, int]:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bundle = root / "fn64.app"
            bundle.mkdir()
            (bundle / "fn64").write_bytes(b"prefix\0" + payload + b"\0suffix")
            denylist = root / "denylist.json"
            denylist.write_text(json.dumps({
                "schema": "fn64.title-denylist.v1",
                "names": [name],
                "cart_ids": [self.collision.decode("ascii")],
            }), encoding="utf-8")
            return MOD.scan_bundle_for_title_denylist(bundle, denylist_path=denylist)

    def test_exact_font(self) -> None:
        self.assertEqual(self.scan(self.font), (True, 0))

    def test_changed_font(self) -> None:
        for index in (0, -1):
            changed = bytearray(self.font)
            changed[index] ^= 1
            self.assertEqual(self.scan(changed), (True, 1))

    def test_matches_outside_glyph(self) -> None:
        self.assertEqual(self.scan(self.collision + b"\0" + self.font + b"\0" + self.collision), (True, 2))
        self.assertEqual(self.scan(self.font + b"\0Example Canary Title"), (True, 1))

    def test_other_match_in_same_printable_run(self) -> None:
        lint = MOD._load_clean_room_names_module()
        name = lint.normalize(self.font[167_290:167_302].decode("ascii"))
        self.assertEqual(self.scan(self.font, name), (True, 1))


class PackageDesktopAppTests(unittest.TestCase):
    def test_workspace_version_reads_cargo_toml(self) -> None:
        version = MOD.read_workspace_version()
        self.assertTrue(version and "." in version, f"unexpected version: {version!r}")

    def test_info_plist_matches_spec(self) -> None:
        plist = MOD.build_info_plist(short_version="0.1.0", bundle_version="0.1.0")
        self.assertEqual(MOD.PUBLISHER_NAME, "Magic Factory, LLC")
        self.assertEqual(plist["CFBundleIdentifier"], "app.fn64.desktop")
        self.assertEqual(plist["CFBundleExecutable"], "fn64")
        self.assertEqual(plist["CFBundleName"], "fn64")
        self.assertEqual(plist["CFBundleShortVersionString"], "0.1.0")
        self.assertEqual(plist["CFBundleVersion"], "0.1.0")
        self.assertEqual(plist["LSMinimumSystemVersion"], MOD.DEFAULT_MIN_MACOS)
        self.assertEqual(plist["LSApplicationCategoryType"], "public.app-category.games")
        self.assertEqual(plist["NSHumanReadableCopyright"], MOD.HUMAN_READABLE_COPYRIGHT)
        self.assertIn("Magic Factory, LLC", plist["NSHumanReadableCopyright"])
        self.assertEqual(
            plist["CFBundleGetInfoString"],
            f"fn64 0.1.0, {MOD.HUMAN_READABLE_COPYRIGHT}",
        )
        self.assertEqual(
            plist["NSMicrophoneUsageDescription"],
            MOD.MICROPHONE_USAGE_DESCRIPTION,
        )
        self.assertIn("voice chat", plist["NSMicrophoneUsageDescription"])
        self.assertIn("muted by default", plist["NSMicrophoneUsageDescription"])
        url_types = plist["CFBundleURLTypes"]
        self.assertEqual(len(url_types), 1)
        self.assertEqual(url_types[0]["CFBundleTypeRole"], "Viewer")
        self.assertEqual(url_types[0]["CFBundleURLName"], "app.fn64.desktop.url")
        self.assertEqual(url_types[0]["CFBundleURLSchemes"], ["fn64"])

    def test_info_plist_rejects_empty_publisher_or_copyright(self) -> None:
        with self.assertRaisesRegex(ValueError, "publisher"):
            MOD.build_info_plist(short_version="0.1.0", bundle_version="0.1.0", publisher="   ")
        with self.assertRaisesRegex(ValueError, "NSHumanReadableCopyright"):
            MOD.build_info_plist(
                short_version="0.1.0",
                bundle_version="0.1.0",
                copyright_notice="  ",
            )

    def test_entitlements_include_audio_input_and_no_jit(self) -> None:
        ent = MOD.build_entitlements()
        self.assertEqual(ent, {"com.apple.security.device.audio-input": True})
        self.assertIs(ent["com.apple.security.device.audio-input"], True)
        self.assertNotIn("com.apple.security.cs.allow-jit", ent)

    def test_zero_jit_dependency_firewall_live_cargo_tree_passes(self) -> None:
        graphs = MOD.verify_zero_jit_dependencies()
        self.assertIn("fn64-shell", graphs["default"])
        self.assertIn("fn64-shell", graphs["all-features"])
        self.assertGreater(len(graphs["default"]), 10)
        self.assertGreaterEqual(len(graphs["all-features"]), len(graphs["default"]))

        res = subprocess.run(
            [sys.executable, str(SCRIPT_PATH), "--check-zero-jit"],
            capture_output=True,
            text=True,
            check=True,
        )
        payload = json.loads(res.stdout)
        self.assertEqual(payload["package"], "fn64-shell")
        self.assertEqual(payload["target"], MOD.DEFAULT_MACOS_TARGET)
        self.assertEqual(payload["default_crate_count"], len(graphs["default"]))
        self.assertEqual(payload["all_features_crate_count"], len(graphs["all-features"]))
        self.assertEqual(
            payload["crate_count"],
            len(set(graphs["default"]) | set(graphs["all-features"])),
        )
        self.assertEqual(payload["jit_violations"], [])

    def test_zero_jit_firewall_matcher_clean_boundary_and_injected_failures(self) -> None:
        clean_crates = [
            "fn64-shell",
            "fn64-cpu-runtime",
            "fn64-cpu-runtime-codegen",
            "wgpu",
            "winit",
            "iced",
            "iced-core",
            "jitter",
            "jitterentropy",
            "dejitter",
            "windows_x86_64_gnullvm",
            "windows-aarch64-gnullvm",
            "wasm-bindgen",
            "wasmi",
            "keystones",
            "cranelifted",
        ]
        self.assertEqual(MOD.find_forbidden_jit_crates(clean_crates), [])

        injected_cases = [
            ("cranelift", "cranelift"),
            ("cranelift-codegen", "cranelift"),
            ("cranelift_jit", "cranelift"),
            ("dynasm", "dynasm"),
            ("dynasmrt", "dynasm"),
            ("dynasm-rs", "dynasm"),
            ("wasmtime", "wasmtime"),
            ("wasmtime-jit", "wasmtime"),
            ("wasmer", "wasmer"),
            ("wasmer-compiler-cranelift", "wasmer"),
            ("inkwell", "inkwell"),
            ("llvm-sys", "llvm"),
            ("llvm_sys", "llvm"),
            ("iced-x86", "iced-x86"),
            ("iced_x86", "iced-x86"),
            ("keystone", "keystone"),
            ("keystone-engine", "keystone"),
            ("asmjit", "asmjit"),
            ("asmjit-sys", "asmjit"),
            ("sljit", "sljit"),
            ("gccjit", "gccjit"),
            ("gccjit_sys", "gccjit"),
            ("libgccjit", "gccjit"),
            ("libgccjit-sys", "gccjit"),
            ("xbyak", "xbyak"),
            ("fn64-jit", "jit-crate"),
            ("jit", "jit-crate"),
        ]
        for crate_name, expected_rule in injected_cases:
            with self.subTest(crate=crate_name):
                hits = MOD.find_forbidden_jit_crates(["fn64-shell", crate_name])
                self.assertEqual(hits, [(crate_name, expected_rule)])

    def test_zero_jit_firewall_rejects_injected_crate_and_malformed_tree_output(self) -> None:
        clean_tree = (
            "fn64-shell v0.1.0 (/src/crates/fn64-shell)\n"
            "clap v4.6.6\n"
            "windows_x86_64_gnullvm v0.53.0\n"
            "[build-dependencies]\n"
            "cc v1.2.67 (*)\n"
        )
        fake_clean = subprocess.CompletedProcess(["cargo"], 0, stdout=clean_tree, stderr="")
        with patch.object(MOD.subprocess, "run", return_value=fake_clean):
            graphs = MOD.verify_zero_jit_dependencies()
        self.assertEqual(
            graphs["default"],
            ["cc", "clap", "fn64-shell", "windows_x86_64_gnullvm"],
        )
        self.assertEqual(
            graphs["all-features"],
            ["cc", "clap", "fn64-shell", "windows_x86_64_gnullvm"],
        )

        injected_tree = clean_tree + "cranelift-codegen v0.118.0\n"
        fake_dirty = subprocess.CompletedProcess(["cargo"], 0, stdout=injected_tree, stderr="")
        with patch.object(MOD.subprocess, "run", return_value=fake_dirty):
            with self.assertRaisesRegex(ValueError, r"default.*cranelift-codegen \[cranelift\]"):
                MOD.verify_zero_jit_dependencies()

        # Optional-feature regression: default-feature graph is clean, but
        # --all-features introduces a forbidden JIT dependency (`gccjit_sys`).
        def fake_optional_jit(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
            if "--all-features" in cmd:
                return subprocess.CompletedProcess(
                    cmd,
                    0,
                    stdout=clean_tree + "gccjit_sys v1.0.0\n",
                    stderr="",
                )
            return subprocess.CompletedProcess(cmd, 0, stdout=clean_tree, stderr="")

        with patch.object(MOD.subprocess, "run", side_effect=fake_optional_jit):
            with self.assertRaisesRegex(ValueError, r"all-features.*gccjit_sys \[gccjit\]"):
                MOD.verify_zero_jit_dependencies()

        missing_root = subprocess.CompletedProcess(["cargo"], 0, stdout="clap v4.6.6\n", stderr="")
        with patch.object(MOD.subprocess, "run", return_value=missing_root):
            with self.assertRaisesRegex(ValueError, "expected root package 'fn64-shell'"):
                MOD.verify_zero_jit_dependencies()

        malformed = subprocess.CompletedProcess(["cargo"], 0, stdout="not a crate line\n", stderr="")
        with patch.object(MOD.subprocess, "run", return_value=malformed):
            with self.assertRaisesRegex(ValueError, "unexpected cargo tree output line"):
                MOD.verify_zero_jit_dependencies()

        cargo_failed = subprocess.CompletedProcess(["cargo"], 101, stdout="", stderr="lockfile stale")
        with patch.object(MOD.subprocess, "run", return_value=cargo_failed):
            with self.assertRaisesRegex(RuntimeError, "cargo tree --locked.*failed.*lockfile stale"):
                MOD.verify_zero_jit_dependencies()

    def test_zero_jit_firewall_blocks_packaging_and_validates_cli_flags(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary = root / "fn64"
            binary.write_bytes(b"synthetic")
            out_dir = root / "out"
            args = MOD.parse_args(["--binary", str(binary), "--output-dir", str(out_dir)])
            with patch.object(
                MOD,
                "verify_zero_jit_dependencies",
                side_effect=ValueError("v1 zero-JIT dependency firewall failed: cranelift-jit [cranelift]"),
            ):
                with self.assertRaisesRegex(ValueError, "cranelift-jit"):
                    MOD.package_desktop_app(args)
            self.assertFalse(out_dir.exists())

            for bad_args in (
                ["--check-zero-jit", "--binary", str(binary)],
                ["--check-zero-jit", "--signing", "adhoc"],
                ["--check-zero-jit", "--min-macos-version", "13.0"],
                ["--check-zero-jit", "--icon-svg", str(root / "icon.svg")],
                ["--check-zero-jit", "--icon-rgba", str(root / "icon.rgba")],
            ):
                with self.subTest(bad_args=bad_args):
                    conflict = subprocess.run(
                        [sys.executable, str(SCRIPT_PATH), *bad_args],
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(conflict.returncode, 2)
                    self.assertIn("cannot be combined", conflict.stderr)

            target_without_check = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_PATH),
                    "--binary",
                    str(binary),
                    "--output-dir",
                    str(out_dir),
                    "--target",
                    MOD.DEFAULT_MACOS_TARGET,
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(target_without_check.returncode, 2)
            self.assertIn("--target requires --check-zero-jit", target_without_check.stderr)

    def test_host_path_scanner_catches_planted_paths_without_echoing_username(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_home = root / "Users" / "secretbuilder"
            fake_repo = root / "Code" / "fn64-work"
            fake_home.mkdir(parents=True)
            fake_repo.mkdir(parents=True)

            bundle = root / "fn64.app"
            (bundle / "Contents/MacOS").mkdir(parents=True)
            bin_file = bundle / "Contents/MacOS/fn64"
            bin_file.write_bytes(b"clean binary /cargo/registry/src/crate.rs /src/main.rs")
            self.assertEqual(
                MOD.scan_bundle_for_host_paths(
                    bundle,
                    home_dir=fake_home,
                    repo_root=fake_repo,
                    username="secretbuilder",
                ),
                [],
            )

            # Plant home path, username path, and repo root path into the binary.
            bin_file.write_bytes(
                b"\x00"
                + str(fake_home.resolve()).encode()
                + b"/.cargo/registry/src/x.rs\x00"
                + b"/Users/secretbuilder/other\x00"
                + str(fake_repo.resolve()).encode()
                + b"/crates/fn64-shell/src/main.rs\x00"
            )
            violations = MOD.scan_bundle_for_host_paths(
                bundle,
                home_dir=fake_home,
                repo_root=fake_repo,
                username="secretbuilder",
            )
            joined = "\n".join(violations)
            self.assertIn("builder home directory path", joined)
            self.assertIn("builder username in path", joined)
            self.assertIn("builder repo root path", joined)
            self.assertNotIn("secretbuilder", joined)
            self.assertNotIn(str(fake_repo.resolve()), joined)

    def test_title_denylist_scanner_reports_count_only_and_detects_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bundle = root / "fn64.app"
            (bundle / "Contents/MacOS").mkdir(parents=True)
            bin_file = bundle / "Contents/MacOS/fn64"
            bin_file.write_bytes(b"ordinary engine string")

            present, count = MOD.scan_bundle_for_title_denylist(
                bundle,
                denylist_path=root / "missing-denylist.json",
            )
            self.assertFalse(present)
            self.assertEqual(count, 0)

            denylist_file = root / "title-denylist.json"
            denylist_file.write_text(
                '{"schema":"fn64.title-denylist.v1","names":["examplecanarytitle"],"cart_ids":["ZXQY"]}',
                encoding="utf-8",
            )
            present, count = MOD.scan_bundle_for_title_denylist(
                bundle,
                denylist_path=denylist_file,
            )
            self.assertTrue(present)
            self.assertEqual(count, 0)

            bin_file.write_bytes(b"\x00Example Canary Title\x00ZXQY\x00")
            present, count = MOD.scan_bundle_for_title_denylist(
                bundle,
                denylist_path=denylist_file,
            )
            self.assertTrue(present)
            self.assertEqual(count, 2)

    def test_developer_id_refuses_missing_arguments(self) -> None:
        with self.assertRaisesRegex(ValueError, "--sign-identity.*--team-id.*--notary-profile"):
            MOD.validate_signing_args("developer-id", None, None, None)

        with self.assertRaisesRegex(ValueError, "--team-id"):
            MOD.validate_signing_args(
                "developer-id",
                "Developer ID Application: Example Co (ABCDE12345)",
                None,
                "fn64-notary",
            )

        with self.assertRaisesRegex(ValueError, "--notary-profile"):
            MOD.validate_signing_args(
                "developer-id",
                "Developer ID Application: Example Co (ABCDE12345)",
                "ABCDE12345",
                None,
            )

    def test_developer_id_refuses_apple_development_identity(self) -> None:
        with self.assertRaisesRegex(ValueError, "refusing personal/development signing identity"):
            MOD.validate_signing_args(
                "developer-id",
                "Apple Development: Personal Name (ABCDE12345)",
                "ABCDE12345",
                "fn64-notary",
            )

        with self.assertRaisesRegex(ValueError, "must start with 'Developer ID Application:'"):
            MOD.validate_signing_args(
                "developer-id",
                "Mac Developer: Someone (ABCDE12345)",
                "ABCDE12345",
                "fn64-notary",
            )

    def test_developer_id_accepts_valid_company_arguments(self) -> None:
        MOD.validate_signing_args(
            "developer-id",
            "Developer ID Application: Magic Factory, LLC (ABCDE12345)",
            "ABCDE12345",
            "fn64-notary",
        )
        MOD.validate_signing_args(
            "developer-id",
            "Developer ID Application: Example Co (ABCDE12345)",
            "ABCDE12345",
            "fn64-notary",
        )

    def test_adhoc_rejects_developer_id_flags(self) -> None:
        with self.assertRaisesRegex(ValueError, "require --signing developer-id"):
            MOD.validate_signing_args("adhoc", "Developer ID Application: Co", None, None)

    def test_build_info_validation_rejects_linked_title(self) -> None:
        MOD.validate_build_info_payload(
            '{"version":"0.0.0","engine_revision":null,"linked_title":null,"features":["runtime-rom"]}'
        )
        with self.assertRaisesRegex(ValueError, "game-linked binary"):
            MOD.validate_build_info_payload(
                '{"version":"0.0.0","engine_revision":null,"linked_title":"Some Game","features":["runtime-rom"]}'
            )
        with self.assertRaisesRegex(ValueError, "runtime-rom"):
            MOD.validate_build_info_payload(
                '{"version":"0.0.0","engine_revision":null,"linked_title":null,"features":[]}'
            )

    def test_bundle_holds_the_ares_notice(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary = root / "fn64"
            binary.write_bytes(b"synthetic")
            args = MOD.parse_args(["--binary", str(binary), "--output-dir", str(root / "out")])

            def write_dmg(_bundle: Path, dmg: Path, _work: Path) -> None:
                dmg.write_bytes(b"synthetic")

            with (
                patch.object(MOD, "verify_arm64_binary"),
                patch.object(MOD.subprocess, "check_output", return_value="{}"),
                patch.object(MOD, "validate_build_info_payload"),
                patch.object(MOD, "render_app_icon_png"),
                patch.object(MOD, "make_icns"),
                patch.object(MOD, "sign_bundle_adhoc"),
                patch.object(MOD, "create_dmg", side_effect=write_dmg),
            ):
                app, _ = MOD.package_desktop_app(args)
            notice = (app / "Contents/Resources/LICENSE-ares").read_text(encoding="utf-8")
            self.assertIn("Copyright (c) 2004-2025 ares team", notice)
            self.assertIn("MIT License", (app / "Contents/Resources/LICENSE-MIT").read_text(encoding="ascii"))
            self.assertIn(
                "Apache License",
                (app / "Contents/Resources/LICENSE-APACHE").read_text(encoding="ascii"),
            )
            third_party_path = app / "Contents/Resources/THIRD-PARTY-NOTICES.txt"
            third_party = third_party_path.read_text(encoding="ascii")
            self.assertIn("Hack-Regular.ttf", third_party)
            self.assertIn("UBUNTU FONT LICENCE Version 1.0", third_party)
            self.assertIn("Copyright (c) 2004-2025 ares team", third_party)
            subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_PATH.with_name("generate-third-party-notices.py")),
                    "--check-lock",
                    "--output",
                    str(third_party_path),
                ],
                check=True,
                capture_output=True,
            )
            for font_license in (
                "OFL-InstrumentSans.txt",
                "OFL-Inter.txt",
                "OFL-JetBrainsMono.txt",
            ):
                ofl_text = (app / "Contents/Resources/LICENSES" / font_license).read_text(
                    encoding="utf-8"
                )
                self.assertIn("SIL OPEN FONT LICENSE Version 1.1", ofl_text)
            bundled_plist = plistlib.loads((app / "Contents/Info.plist").read_bytes())
            self.assertEqual(
                bundled_plist["NSHumanReadableCopyright"],
                MOD.HUMAN_READABLE_COPYRIGHT,
            )
            self.assertIn("Magic Factory, LLC", bundled_plist["NSHumanReadableCopyright"])
            self.assertIn("Magic Factory, LLC", bundled_plist["CFBundleGetInfoString"])
            self.assertEqual(
                bundled_plist["NSMicrophoneUsageDescription"],
                MOD.MICROPHONE_USAGE_DESCRIPTION,
            )
            audit = [sys.executable, str(SCRIPT_PATH.with_name("clean-ip-bundle-audit.py"))]
            subprocess.run([*audit, "--content-free", "--bundle", str(app)], check=True, capture_output=True)

            with (app / "Contents/Info.plist").open("rb") as fh:
                written_plist = plistlib.load(fh)
            url_types = written_plist.get("CFBundleURLTypes")
            self.assertIsInstance(url_types, list)
            self.assertEqual(len(url_types), 1)
            self.assertEqual(url_types[0]["CFBundleTypeRole"], "Viewer")
            self.assertEqual(url_types[0]["CFBundleURLName"], "app.fn64.desktop.url")
            self.assertEqual(url_types[0]["CFBundleURLSchemes"], ["fn64"])

    def test_adhoc_signs_with_only_audio_input_and_verifies_strictly(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            work = Path(temp)
            bundle = work / "fn64.app"
            bundle.mkdir()
            with patch.object(MOD.subprocess, "run") as run:
                MOD.sign_bundle_adhoc(bundle, work=work)
            sign, verify = run.call_args_list
            plist = work / "entitlements.plist"
            self.assertEqual(
                plistlib.loads(plist.read_bytes()),
                {"com.apple.security.device.audio-input": True},
            )
            self.assertEqual(
                sign.args[0],
                ["codesign", "--force", "--sign", "-", "--entitlements", str(plist), str(bundle)],
            )
            self.assertEqual(verify.args[0], ["codesign", "--verify", "--deep", "--strict", str(bundle)])
            self.assertTrue(sign.kwargs["check"])
            self.assertTrue(verify.kwargs["check"])

    def test_developer_id_signing_writes_and_passes_audio_input_entitlements(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bundle = root / "fn64.app"
            bundle.mkdir()
            work = root / "work"
            work.mkdir()
            calls: list[list[str]] = []

            def fake_run(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[bytes]:
                calls.append([str(part) for part in cmd])
                return subprocess.CompletedProcess(cmd, 0)

            with patch.object(MOD.subprocess, "run", side_effect=fake_run):
                MOD.sign_and_notarize_bundle(
                    bundle,
                    sign_identity="Developer ID Application: Magic Factory, LLC (ABCDE12345)",
                    notary_profile="fn64-notary",
                    work=work,
                )

            entitlements_path = work / "entitlements.plist"
            self.assertTrue(entitlements_path.is_file())
            parsed = plistlib.loads(entitlements_path.read_bytes())
            self.assertEqual(parsed, {"com.apple.security.device.audio-input": True})
            codesign_sign = calls[0]
            self.assertEqual(codesign_sign[0], "codesign")
            self.assertIn("--options", codesign_sign)
            self.assertIn("runtime", codesign_sign)
            self.assertIn("--entitlements", codesign_sign)
            ent_idx = codesign_sign.index("--entitlements")
            self.assertEqual(codesign_sign[ent_idx + 1], str(entitlements_path))

    def test_refuses_output_dir_with_per_game_bundle(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            game_app = root / "SampleGame.app/Contents"
            game_app.mkdir(parents=True)
            with (game_app / "Info.plist").open("wb") as fh:
                plistlib.dump({"CFBundleIdentifier": "org.fn64.game." + "0" * 64}, fh)
            with self.assertRaisesRegex(ValueError, "per-game bundle"):
                MOD.check_output_dir_not_per_game(root)

    def test_cli_refuses_developer_id_without_args(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake_bin = Path(tmp) / "fn64"
            fake_bin.write_bytes(b"")
            res = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_PATH),
                    "--binary",
                    str(fake_bin),
                    "--output-dir",
                    tmp,
                    "--signing",
                    "developer-id",
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.returncode, 2)
            self.assertIn("--sign-identity", res.stderr)
            self.assertIn("refusing to fall back", res.stderr)

    def test_third_party_notices_checker_catches_drift_and_non_ascii(self) -> None:
        spec = importlib.util.spec_from_file_location(
            "generate_third_party_notices",
            SCRIPT_PATH.with_name("generate-third-party-notices.py"),
        )
        assert spec is not None and spec.loader is not None
        notices_mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(notices_mod)

        self.assertEqual(notices_mod.check_against_lock(), [])
        original = (MOD.REPO_ROOT / "THIRD-PARTY-NOTICES.txt").read_text(encoding="ascii")
        with tempfile.TemporaryDirectory() as tmp:
            drifted = Path(tmp) / "THIRD-PARTY-NOTICES.txt"
            # Drop one locked crate line to confirm drift detection fails loudly.
            lines = original.splitlines()
            dropped = [line for line in lines if not line.startswith("- epaint_default_fonts ")]
            self.assertLess(len(dropped), len(lines))
            drifted.write_text("\n".join(dropped) + "\n", encoding="ascii")
            problems = notices_mod.check_against_lock(drifted)
            self.assertTrue(
                any("missing from THIRD-PARTY-NOTICES.txt" in p for p in problems),
                f"expected missing-crate failure, got: {problems}",
            )

            non_ascii = Path(tmp) / "non-ascii.txt"
            non_ascii.write_text(original + "\u00a9\n", encoding="utf-8")
            problems = notices_mod.check_against_lock(non_ascii)
            self.assertTrue(
                any("pure ASCII" in p for p in problems),
                f"expected pure-ASCII failure, got: {problems}",
            )


if __name__ == "__main__":
    unittest.main()
