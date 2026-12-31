#!/usr/bin/env python3
"""Unit tests for scripts/install-desktop-app.py and scripts/build-aot-gate.py."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

SCRIPTS_DIR = Path(__file__).resolve().parent


def load_module(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS_DIR / filename)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


build_gate = load_module("build_aot_gate", "build-aot-gate.py")
installer = load_module("install_desktop_app", "install-desktop-app.py")


class BuildAotGateTests(unittest.TestCase):
    def test_parse_mode_variants(self) -> None:
        self.assertEqual(
            build_gate.parse_mode([]),
            ("Cargo.toml", ["-p", "fn64-discover", "--bin", "fn64-discover"]),
        )
        self.assertEqual(
            build_gate.parse_mode(["--shell"]),
            ("crates/fn64-shell/play/Cargo.toml", ["--lib"]),
        )
        self.assertEqual(
            build_gate.parse_mode(["--k10"]),
            ("tools/k10-probe/Cargo.toml", ["--lib", "--bin", "fn64-k10-probe"]),
        )
        self.assertEqual(
            build_gate.parse_mode(["--k10", "--turn-check"]),
            (
                "tools/k10-probe/Cargo.toml",
                ["--lib", "--bin", "fn64-k10-probe", "--features", "turn-check"],
            ),
        )
        with self.assertRaises(ValueError):
            build_gate.parse_mode(["--unknown"])

    def test_shell_gate_environment_sets_remap_bitcode_and_cache_revision(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            target = Path(tmp) / "engine" / "target"
            root.mkdir()
            rev = "a" * 40
            env = build_gate.build_gate_environment(
                root,
                "crates/fn64-shell/play/Cargo.toml",
                {"RUSTFLAGS": "-Ctarget-cpu=native"},
                revision=rev,
                dirty=False,
                target_dir=target,
            )
            self.assertEqual(env["FN64_BUILD_SHA"], rev)
            self.assertEqual(env["FN64_BUILD_DIRTY"], "false")
            self.assertEqual(env["FN64_AOT_CACHE_REVISION"], rev)
            self.assertNotIn("RUSTFLAGS", env)
            flags = env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
            self.assertIn("-Ctarget-cpu=native", flags)
            self.assertIn("-Cembed-bitcode=no", flags)
            self.assertIn(f"--remap-path-prefix={root.resolve()}=/fn64", flags)
            self.assertIn(
                f"--remap-path-prefix={target.resolve()}=/fn64/target", flags
            )

    def test_discover_gate_disables_release_lto_and_dirty_clears_cache_revision(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            target = Path(tmp) / "target"
            root.mkdir()
            env = build_gate.build_gate_environment(
                root,
                "Cargo.toml",
                {},
                revision="b" * 40,
                dirty=True,
                target_dir=target,
            )
            self.assertEqual(env["CARGO_PROFILE_RELEASE_LTO"], "off")
            self.assertEqual(env["FN64_AOT_CACHE_REVISION"], "")

    def test_pgo_flags_clear_cache_revision_and_placeholders_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            target = Path(tmp) / "target"
            root.mkdir()
            env = build_gate.build_gate_environment(
                root,
                "crates/fn64-shell/play/Cargo.toml",
                {"CARGO_ENCODED_RUSTFLAGS": "-Cprofile-generate=/tmp/pgo"},
                revision="c" * 40,
                dirty=False,
                target_dir=target,
            )
            self.assertEqual(env["FN64_AOT_CACHE_REVISION"], "")

            with self.assertRaises(ValueError):
                build_gate.build_gate_environment(
                    root,
                    "Cargo.toml",
                    {"CARGO_BUILD_BUILD_DIR": "{workspace-root}/build"},
                    revision="c" * 40,
                    dirty=False,
                    target_dir=target,
                )


class InstallDesktopAppTests(unittest.TestCase):
    def test_default_paths_on_windows_macos_and_linux(self) -> None:
        win_env = {
            "APPDATA": r"C:\Users\Alice\AppData\Roaming",
            "USERPROFILE": r"C:\Users\Alice",
        }
        self.assertEqual(
            installer.default_data_dir(win_env, platform="win32"),
            Path(r"C:\Users\Alice\AppData\Roaming") / "fn64",
        )
        self.assertEqual(
            installer.default_app_path(win_env, platform="win32"),
            Path(r"C:\Users\Alice") / "fn64" / "fn64.exe",
        )
        override_env = {**win_env, "FN64_DATA_DIR": r"D:\fn64-data"}
        self.assertEqual(
            installer.default_data_dir(override_env, platform="win32"),
            Path(r"D:\fn64-data"),
        )
        self.assertEqual(
            installer.default_data_dir({}, platform="darwin", home=Path("/home/a")),
            Path("/home/a/Library/Application Support/fn64"),
        )
        self.assertEqual(
            installer.default_app_path({}, platform="darwin", home=Path("/home/a")),
            Path("/home/a/.local/bin/fn64"),
        )
        self.assertEqual(
            installer.default_data_dir(
                {"XDG_DATA_HOME": "/var/data"},
                platform="linux",
                home=Path("/home/a"),
            ),
            Path("/var/data/fn64"),
        )

    def test_parse_args_accepts_flag_or_positional_and_rejects_both(self) -> None:
        win_env = {
            "APPDATA": r"C:\Users\Dev\AppData\Roaming",
            "USERPROFILE": r"C:\Users\Dev",
        }
        default_ns = installer.parse_args([], win_env, platform="win32")
        self.assertEqual(
            default_ns.app, Path(r"C:\Users\Dev") / "fn64" / "fn64.exe"
        )
        self.assertEqual(
            default_ns.data_dir,
            Path(r"C:\Users\Dev\AppData\Roaming") / "fn64",
        )
        self.assertFalse(default_ns.allow_dirty)

        flag_ns = installer.parse_args(
            ["--app", r"D:\Games\fn64.exe", "--data-dir", r"D:\Data", "--allow-dirty"],
            win_env,
            platform="win32",
        )
        self.assertEqual(flag_ns.app, Path(r"D:\Games\fn64.exe"))
        self.assertEqual(flag_ns.data_dir, Path(r"D:\Data"))
        self.assertTrue(flag_ns.allow_dirty)

        pos_ns = installer.parse_args([r"D:\Bin\fn64.exe"], win_env, platform="win32")
        self.assertEqual(pos_ns.app, Path(r"D:\Bin\fn64.exe"))

        with self.assertRaises(SystemExit):
            installer.parse_args(
                ["pos.exe", "--app", "flag.exe"], win_env, platform="win32"
            )

    def test_find_generator_executable_handles_windows_and_unix_records(self) -> None:
        records = "\n".join(
            [
                json.dumps(
                    {
                        "reason": "compiler-artifact",
                        "target": {"name": "fn64-discover-core"},
                        "executable": None,
                    }
                ),
                json.dumps(
                    {
                        "reason": "compiler-artifact",
                        "target": {"name": "fn64-discover"},
                        "executable": r"C:\fn64\target\release\fn64-discover.exe",
                    }
                ),
                json.dumps({"reason": "build-finished", "success": True}),
            ]
        )
        self.assertEqual(
            installer.find_generator_executable(records),
            Path(r"C:\fn64\target\release\fn64-discover.exe"),
        )
        with self.assertRaises(RuntimeError):
            installer.find_generator_executable(
                json.dumps({"reason": "build-finished", "success": True})
            )

    def test_write_engine_manifest_validates_rustc_and_writes_json(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            engine_dir = root / "engine"
            engine_dir.mkdir()
            toolchain_bin = root / "toolchain" / "bin"
            toolchain_bin.mkdir(parents=True)

            with self.assertRaises(RuntimeError):
                installer.write_engine_manifest(
                    engine_dir, "0123abcd", toolchain_bin, platform="win32"
                )

            (toolchain_bin / "rustc.exe").write_bytes(b"stub")
            manifest = installer.write_engine_manifest(
                engine_dir, "0123abcd", toolchain_bin, platform="win32"
            )
            self.assertEqual(manifest, engine_dir / "engine.json")
            self.assertFalse((engine_dir / "engine.json.tmp").exists())
            data = json.loads(manifest.read_text(encoding="utf-8"))
            self.assertEqual(
                data,
                {"revision": "0123abcd", "toolchain_bin": str(toolchain_bin)},
            )

    def test_desktop_app_build_env_sets_native_flags_and_revision_stamps(self) -> None:
        root = Path("/repo")
        rev = "f" * 40
        env, desktop_target = installer.desktop_app_build_env(
            {"RUSTFLAGS": "-Cdebuginfo=0"},
            root=root,
            revision=rev,
            dirty=False,
        )
        self.assertEqual(desktop_target, root / "target" / "desktop-app")
        self.assertEqual(env["CARGO_TARGET_DIR"], str(desktop_target))
        self.assertEqual(env["FN64_BUILD_SHA"], rev)
        self.assertEqual(env["FN64_AOT_CACHE_REVISION"], rev)
        self.assertEqual(env["RUSTFLAGS"], "-Cdebuginfo=0 -Ctarget-cpu=native")

        dirty_env, _ = installer.desktop_app_build_env(
            {"CARGO_ENCODED_RUSTFLAGS": "-Copt-level=2"},
            root=root,
            revision=rev,
            dirty=True,
        )
        self.assertEqual(dirty_env["FN64_AOT_CACHE_REVISION"], "")
        self.assertEqual(
            dirty_env["CARGO_ENCODED_RUSTFLAGS"],
            "-Copt-level=2\x1f-Ctarget-cpu=native",
        )

    def test_install_desktop_app_end_to_end_windows_layout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            data_dir = Path(tmp) / "appdata" / "fn64"
            app_dst = Path(tmp) / "user" / "fn64" / "fn64.exe"
            toolchain_bin = Path(tmp) / "rustup" / "bin"
            toolchain_bin.mkdir(parents=True)
            (toolchain_bin / "rustc.exe").write_bytes(b"rustc-stub")

            (root / "scripts").mkdir(parents=True)
            for rel in installer.SUPPORT_SCRIPTS:
                (root / rel).write_text("# support\n", encoding="utf-8")
            licenses = root / installer.FONT_LICENSES_DIR
            licenses.mkdir(parents=True)
            (licenses / "OFL-Inter.txt").write_text("OFL\n", encoding="utf-8")

            built_discover = Path(tmp) / "built-discover" / "fn64-discover.exe"
            built_discover.parent.mkdir(parents=True)
            built_discover.write_bytes(b"discover-exe")

            rev = "1" * 40
            gate_calls: list[tuple[list[str], dict[str, str]]] = []

            def fake_run_gate(repo_root, gate_args, out_file, env):
                gate_calls.append((list(gate_args), dict(env)))
                if gate_args == []:
                    body = (
                        json.dumps(
                            {
                                "reason": "compiler-artifact",
                                "target": {"name": "fn64-discover"},
                                "executable": str(built_discover),
                            }
                        )
                        + "\n"
                    )
                else:
                    body = json.dumps({"reason": "build-finished", "success": True}) + "\n"
                out_file.write_text(body, encoding="utf-8")
                return body

            def fake_subprocess_run(cmd, *, cwd=None, env=None, check=False, **kwargs):
                self.assertEqual(cmd[:5], ["cargo", "build", "--locked", "--release", "-p"])
                self.assertEqual(env["FN64_BUILD_SHA"], rev)
                self.assertEqual(env["FN64_AOT_CACHE_REVISION"], rev)
                out = Path(env["CARGO_TARGET_DIR"]) / "release" / "fn64.exe"
                out.parent.mkdir(parents=True, exist_ok=True)
                out.write_bytes(b"fn64-desktop-exe")
                return mock.Mock(returncode=0)

            with (
                mock.patch.object(
                    installer, "check_git_revision", return_value=(rev, False)
                ),
                mock.patch.object(
                    installer, "run_gate_to_file", side_effect=fake_run_gate
                ),
                mock.patch.object(
                    installer, "query_toolchain_bin", return_value=toolchain_bin
                ),
                mock.patch.object(
                    installer.subprocess, "run", side_effect=fake_subprocess_run
                ),
            ):
                installed_app, engine = installer.install_desktop_app(
                    root,
                    app_dst,
                    data_dir,
                    base_env={"CARGO_TARGET_DIR": str(Path(tmp) / "cargo-target")},
                    platform="win32",
                )

            self.assertEqual(installed_app, app_dst)
            self.assertEqual(app_dst.read_bytes(), b"fn64-desktop-exe")
            self.assertEqual(engine, (data_dir / "aot-engine").resolve() / rev)
            self.assertEqual(
                (engine / "fn64-discover.exe").read_bytes(), b"discover-exe"
            )
            self.assertTrue((engine / "generator.jsonl").is_file())
            self.assertTrue((engine / "shell.jsonl").is_file())
            manifest = json.loads((engine / "engine.json").read_text(encoding="utf-8"))
            self.assertEqual(
                manifest,
                {"revision": rev, "toolchain_bin": str(toolchain_bin)},
            )
            self.assertTrue((engine / "scripts" / "fn64-pack.py").is_file())
            self.assertTrue(
                (engine / installer.FONT_LICENSES_DIR / "OFL-Inter.txt").is_file()
            )
            self.assertEqual(gate_calls[0][0], [])
            self.assertEqual(gate_calls[1][0], ["--shell"])
            self.assertEqual(
                gate_calls[1][1]["CARGO_TARGET_DIR"], str(engine / "target")
            )
            self.assertIn("-Ctarget-cpu=native", gate_calls[1][1]["RUSTFLAGS"])


if __name__ == "__main__":
    unittest.main()
