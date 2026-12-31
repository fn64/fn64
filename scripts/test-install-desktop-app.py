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

        flag_ns = installer.parse_args(
            ["--app", r"D:\Games\fn64.exe", "--data-dir", r"D:\Data"],
            win_env,
            platform="win32",
        )
        self.assertEqual(flag_ns.app, Path(r"D:\Games\fn64.exe"))
        self.assertEqual(flag_ns.data_dir, Path(r"D:\Data"))

        pos_ns = installer.parse_args([r"D:\Bin\fn64.exe"], win_env, platform="win32")
        self.assertEqual(pos_ns.app, Path(r"D:\Bin\fn64.exe"))

        with self.assertRaises(SystemExit):
            installer.parse_args(["--allow-dirty"], win_env, platform="win32")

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

    def test_write_engine_manifest_validates_rustc_and_writes_v2_json(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            engine_dir = root / "engine"
            (engine_dir / "target" / "release" / "deps").mkdir(parents=True)
            toolchain_root = root / "toolchain"
            toolchain_bin = toolchain_root / "bin"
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
                {
                    "schema": "fn64.aot-engine.v2",
                    "revision": "0123abcd",
                    "discover_bin": "fn64-discover.exe",
                    "shell_jsonl": "shell.jsonl",
                    "rlib_dir": "target/release/deps",
                    "toolchain_root": str(toolchain_root),
                    "toolchain_bin": str(toolchain_bin),
                },
            )

            # Layer 1 pack without baked-in Layer 2 toolchain paths.
            decoupled = installer.write_engine_manifest(
                engine_dir, "0123abcd", None, platform="darwin"
            )
            decoupled_data = json.loads(decoupled.read_text(encoding="utf-8"))
            self.assertEqual(decoupled_data["schema"], "fn64.aot-engine.v2")
            self.assertEqual(decoupled_data["discover_bin"], "fn64-discover")
            self.assertIsNone(decoupled_data["toolchain_root"])
            self.assertIsNone(decoupled_data["toolchain_bin"])

            # Path traversal and absolute escape in engine-local fields are rejected.
            for bad in ("../escape", "/abs/path", r"C:\abs\path"):
                with self.assertRaises(ValueError):
                    installer.write_engine_manifest(
                        engine_dir,
                        "0123abcd",
                        None,
                        discover_bin=bad,
                        platform="darwin",
                    )

    def test_detect_rlib_dir_and_manifest_cargo_1100_build_layout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            engine_dir = root / "engine"
            abi_out = engine_dir / "target" / "release" / "build" / "fn64_abi" / "aaa111" / "out"
            play_out = (
                engine_dir
                / "target"
                / "release"
                / "build"
                / "fn64_shell_play"
                / "bbb222"
                / "out"
            )
            abi_out.mkdir(parents=True)
            play_out.mkdir(parents=True)
            (abi_out / "libfn64_abi-aaa111.rlib").write_bytes(b"rlib")
            (play_out / "libfn64_shell_play-bbb222.rlib").write_bytes(b"rlib")
            (engine_dir / "target" / "release" / "libfn64_shell_play.rlib").write_bytes(
                b"rlib"
            )
            self.assertFalse((engine_dir / "target" / "release" / "deps").exists())

            # Filesystem fallback (no shell.jsonl yet) detects target/release/build.
            self.assertEqual(
                installer.detect_rlib_dir(engine_dir), "target/release/build"
            )

            # Relativized Cargo 1.100.0 shell.jsonl (dependency build/<crate>/<hash>/out
            # plus uplifted target/release/libfn64_shell_play.rlib) resolves to target/release/build.
            shell_jsonl = engine_dir / "shell.jsonl"
            records = [
                {
                    "reason": "compiler-artifact",
                    "target": {"name": "fn64_abi", "kind": ["lib"]},
                    "filenames": [
                        "target/release/build/fn64_abi/aaa111/out/libfn64_abi-aaa111.rlib"
                    ],
                },
                {
                    "reason": "compiler-artifact",
                    "target": {"name": "fn64_shell_play", "kind": ["lib"]},
                    "filenames": [
                        "target/release/libfn64_shell_play.rlib",
                        "target/release/build/fn64_shell_play/bbb222/out/libfn64_shell_play-bbb222.rmeta",
                    ],
                },
                {"reason": "build-finished", "success": True},
            ]
            shell_jsonl.write_text(
                "\n".join(json.dumps(r) for r in records) + "\n", encoding="utf-8"
            )
            self.assertEqual(
                installer.detect_rlib_dir(engine_dir, shell_jsonl),
                "target/release/build",
            )

            # Single-crate Cargo 1.100.0 shell.jsonl also collapses to target/release/build.
            single_jsonl = engine_dir / "single.jsonl"
            single_jsonl.write_text(
                json.dumps(
                    {
                        "reason": "compiler-artifact",
                        "target": {"name": "fn64_abi", "kind": ["lib"]},
                        "filenames": [
                            "target/release/build/fn64_abi/aaa111/out/libfn64_abi-aaa111.rlib"
                        ],
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            self.assertEqual(
                installer.detect_rlib_dir(engine_dir, single_jsonl),
                "target/release/build",
            )

            toolchain_bin = root / "toolchain" / "bin"
            toolchain_bin.mkdir(parents=True)
            (toolchain_bin / "rustc.exe").write_bytes(b"stub")
            manifest = installer.write_engine_manifest(
                engine_dir, "cafe1100", toolchain_bin, platform="win32"
            )
            data = json.loads(manifest.read_text(encoding="utf-8"))
            self.assertEqual(data["rlib_dir"], "target/release/build")

    def test_detect_rlib_dir_and_manifest_legacy_deps_and_release_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            legacy_engine = root / "legacy"
            deps_dir = legacy_engine / "target" / "release" / "deps"
            deps_dir.mkdir(parents=True)
            (deps_dir / "libfn64_shell_play-1.rlib").write_bytes(b"rlib")
            (legacy_engine / "target" / "release" / "libfn64_shell_play.rlib").write_bytes(
                b"rlib"
            )
            shell_jsonl = legacy_engine / "shell.jsonl"
            shell_jsonl.write_text(
                "\n".join(
                    [
                        json.dumps(
                            {
                                "reason": "compiler-artifact",
                                "target": {"name": "fn64_abi", "kind": ["lib"]},
                                "filenames": ["target/release/deps/libfn64_abi-1.rlib"],
                            }
                        ),
                        json.dumps(
                            {
                                "reason": "compiler-artifact",
                                "target": {"name": "fn64_shell_play", "kind": ["lib"]},
                                "filenames": ["target/release/libfn64_shell_play.rlib"],
                            }
                        ),
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            self.assertEqual(
                installer.detect_rlib_dir(legacy_engine, shell_jsonl),
                "target/release/deps",
            )
            manifest = installer.write_engine_manifest(
                legacy_engine, "deadbeef", None, platform="darwin"
            )
            self.assertEqual(
                json.loads(manifest.read_text(encoding="utf-8"))["rlib_dir"],
                "target/release/deps",
            )

            # Fallback to target/release when neither deps nor build exists.
            release_only = root / "release-only"
            (release_only / "target" / "release").mkdir(parents=True)
            self.assertEqual(
                installer.detect_rlib_dir(release_only),
                "target/release",
            )

    def test_write_engine_manifest_rejects_missing_rlib_dir_without_writing_json(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            engine_dir = root / "empty-engine"
            engine_dir.mkdir()
            toolchain_bin = root / "toolchain" / "bin"
            toolchain_bin.mkdir(parents=True)
            (toolchain_bin / "rustc").write_bytes(b"stub")

            with self.assertRaises(RuntimeError):
                installer.write_engine_manifest(
                    engine_dir, "0123abcd", toolchain_bin, platform="darwin"
                )
            self.assertFalse((engine_dir / "engine.json").exists())
            self.assertFalse((engine_dir / "engine.json.tmp").exists())

            # Explicit nonexistent rlib_dir also fails loudly without creating engine.json.
            with self.assertRaises(RuntimeError):
                installer.write_engine_manifest(
                    engine_dir,
                    "0123abcd",
                    toolchain_bin,
                    rlib_dir="target/release/deps",
                    platform="darwin",
                )
            self.assertFalse((engine_dir / "engine.json").exists())
            self.assertFalse((engine_dir / "engine.json.tmp").exists())

            # Symlink escaping engine_dir is rejected as well.
            outside = root / "outside-rlibs"
            outside.mkdir()
            (engine_dir / "target" / "release").mkdir(parents=True)
            escape_link = engine_dir / "target" / "release" / "deps"
            try:
                escape_link.symlink_to(outside, target_is_directory=True)
            except OSError:
                return
            with self.assertRaises(RuntimeError):
                installer.write_engine_manifest(
                    engine_dir,
                    "0123abcd",
                    toolchain_bin,
                    rlib_dir="target/release/deps",
                    platform="darwin",
                )
            self.assertFalse((engine_dir / "engine.json").exists())

    def test_shell_rlib_build_env_passes_embed_bitcode_no_preserving_rustflags(self) -> None:
        engine = Path("/data/aot-engine/rev")
        env_plain = installer.shell_rlib_build_env(
            {"RUSTFLAGS": "-Cdebuginfo=0"}, engine_dir=engine
        )
        self.assertEqual(
            env_plain["RUSTFLAGS"],
            "-Cdebuginfo=0 -Ctarget-cpu=native -Cembed-bitcode=no",
        )
        self.assertEqual(env_plain["CARGO_TARGET_DIR"], str(engine / "target"))

        env_encoded = installer.shell_rlib_build_env(
            {"CARGO_ENCODED_RUSTFLAGS": "-Copt-level=3"}, engine_dir=engine
        )
        self.assertEqual(
            env_encoded["CARGO_ENCODED_RUSTFLAGS"],
            "-Copt-level=3\x1f-Ctarget-cpu=native\x1f-Cembed-bitcode=no",
        )

    def test_relativize_shell_jsonl_rewrites_engine_and_repo_paths(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            engine = Path(tmp) / "engine"
            root.mkdir()
            engine.mkdir()
            jsonl = engine / "shell.jsonl"
            records = [
                {
                    "reason": "compiler-artifact",
                    "manifest_path": str(root / "crates" / "fn64-shell" / "play" / "Cargo.toml"),
                    "target": {"name": "fn64_shell_play", "kind": ["lib"]},
                    "filenames": [
                        str(engine / "target" / "release" / "deps" / "libfn64_shell_play-1.rlib"),
                    ],
                },
                {
                    "reason": "build-script-executed",
                    "linked_paths": [
                        f"native={engine / 'target' / 'release' / 'build' / 'pkg' / 'out'}",
                        r"native=C:\sdk\external\lib",
                    ],
                },
                {"reason": "build-finished", "success": True},
            ]
            jsonl.write_text(
                "\n".join(json.dumps(r) for r in records) + "\n", encoding="utf-8"
            )
            installer.relativize_shell_jsonl(jsonl, engine, root)
            parsed = [json.loads(line) for line in jsonl.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(parsed[0]["manifest_path"], "crates/fn64-shell/play/Cargo.toml")
            self.assertEqual(
                parsed[0]["filenames"],
                ["target/release/deps/libfn64_shell_play-1.rlib"],
            )
            self.assertEqual(
                parsed[1]["linked_paths"],
                [
                    "native=target/release/build/pkg/out",
                    r"native=C:\sdk\external\lib",
                ],
            )

    def test_query_toolchain_bin_passes_repo_root_as_cwd(self) -> None:
        root = Path("/repo/root")
        env = {"PATH": r"C:\Users\Dev\.cargo\bin"}
        completed = mock.Mock(stdout=r"C:\Users\Dev\.rustup\toolchains\1.100.0" + "\n")
        with mock.patch.object(
            installer.subprocess, "run", return_value=completed
        ) as run_mock:
            result = installer.query_toolchain_bin(root, env)
        self.assertEqual(
            result, Path(r"C:\Users\Dev\.rustup\toolchains\1.100.0") / "bin"
        )
        run_mock.assert_called_once_with(
            ["rustc", "--print", "sysroot"],
            cwd=root,
            env=env,
            capture_output=True,
            text=True,
            check=True,
        )

    def test_check_git_revision_refuses_dirty_tree(self) -> None:
        with mock.patch.object(
            installer.subprocess,
            "run",
            return_value=mock.Mock(stdout=" M crates/fn64-shell/src/aot_manager.rs\n"),
        ):
            with self.assertRaises(SystemExit):
                installer.check_git_revision(Path("/repo"))

    def test_copy_support_files_fails_loudly_when_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            engine = Path(tmp) / "engine"
            (root / "scripts").mkdir(parents=True)
            with self.assertRaises(RuntimeError):
                installer.copy_support_files(root, engine)

            for rel in installer.SUPPORT_SCRIPTS:
                (root / rel).write_text("# support\n", encoding="utf-8")
            (root / installer.FONT_LICENSES_DIR).mkdir(parents=True)
            with self.assertRaises(RuntimeError):
                installer.copy_support_files(root, engine)

    def test_install_binary_windows_permission_error_uses_pid_aside(self) -> None:
        import os

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "new.exe"
            dst = root / "fn64.exe"
            src.write_bytes(b"new-binary")
            dst.write_bytes(b"running-binary")
            real_replace = os.replace
            seen_targets: list[tuple[Path, Path]] = []

            def flaky_replace(a, b):
                pa, pb = Path(a), Path(b)
                seen_targets.append((pa, pb))
                if len(seen_targets) == 1:
                    raise PermissionError("running exe locked")
                return real_replace(a, b)

            with mock.patch.object(installer.os, "replace", side_effect=flaky_replace):
                installer.install_binary(src, dst, platform="win32")

            self.assertEqual(dst.read_bytes(), b"new-binary")
            expected_aside = dst.with_name(f"fn64.exe.old.{os.getpid()}")
            self.assertEqual(seen_targets[1], (dst, expected_aside))
            self.assertFalse(expected_aside.exists())

    def test_desktop_app_build_env_sets_native_flags_and_revision_stamps(self) -> None:
        root = Path("/repo")
        rev = "f" * 40
        env, desktop_target = installer.desktop_app_build_env(
            {"RUSTFLAGS": "-Cdebuginfo=0"},
            root=root,
            revision=rev,
        )
        self.assertEqual(desktop_target, root / "target" / "desktop-app")
        self.assertEqual(env["CARGO_TARGET_DIR"], str(desktop_target))
        self.assertEqual(env["FN64_BUILD_SHA"], rev)
        self.assertEqual(env["FN64_AOT_CACHE_REVISION"], rev)
        self.assertEqual(env["RUSTFLAGS"], "-Cdebuginfo=0 -Ctarget-cpu=native")

        encoded_env, _ = installer.desktop_app_build_env(
            {"CARGO_ENCODED_RUSTFLAGS": "-Copt-level=2"},
            root=root,
            revision=rev,
        )
        self.assertEqual(encoded_env["FN64_AOT_CACHE_REVISION"], rev)
        self.assertEqual(
            encoded_env["CARGO_ENCODED_RUSTFLAGS"],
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
                    rlib_out = (
                        Path(env["CARGO_TARGET_DIR"])
                        / "release"
                        / "build"
                        / "fn64_abi"
                        / "abc123"
                        / "out"
                    )
                    rlib_out.mkdir(parents=True, exist_ok=True)
                    rlib_file = rlib_out / "libfn64_abi-abc123.rlib"
                    rlib_file.write_bytes(b"rlib")
                    root_rlib = (
                        Path(env["CARGO_TARGET_DIR"])
                        / "release"
                        / "libfn64_shell_play.rlib"
                    )
                    root_rlib.write_bytes(b"rlib")
                    body = (
                        "\n".join(
                            [
                                json.dumps(
                                    {
                                        "reason": "compiler-artifact",
                                        "target": {"name": "fn64_abi", "kind": ["lib"]},
                                        "filenames": [str(rlib_file)],
                                    }
                                ),
                                json.dumps(
                                    {
                                        "reason": "compiler-artifact",
                                        "target": {
                                            "name": "fn64_shell_play",
                                            "kind": ["lib"],
                                        },
                                        "filenames": [str(root_rlib)],
                                    }
                                ),
                                json.dumps({"reason": "build-finished", "success": True}),
                            ]
                        )
                        + "\n"
                    )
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
                    installer, "check_git_revision", return_value=rev
                ),
                mock.patch.object(
                    installer, "run_gate_to_file", side_effect=fake_run_gate
                ),
                mock.patch.object(
                    installer, "query_toolchain_bin", return_value=toolchain_bin
                ) as query_mock,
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
            self.assertEqual(query_mock.call_args.args[0], root)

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
                {
                    "schema": "fn64.aot-engine.v2",
                    "revision": rev,
                    "discover_bin": "fn64-discover.exe",
                    "shell_jsonl": "shell.jsonl",
                    "rlib_dir": "target/release/build",
                    "toolchain_root": str(toolchain_bin.parent),
                    "toolchain_bin": str(toolchain_bin),
                },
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
            self.assertIn("-Cembed-bitcode=no", gate_calls[1][1]["RUSTFLAGS"])


if __name__ == "__main__":
    unittest.main()
