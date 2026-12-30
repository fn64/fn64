#!/usr/bin/env python3
"""Cross-platform fn64 standalone packaging tool (fn64-pack v1).

Assembles relocatable standalone bundles for macOS, Linux, and Windows from one
linked fn64 executable and validated boot-context JSON, supporting both
ROM-bundled and zero-ROM-byte (`--romless`) modes plus integrated clean-IP
bundle auditing (`--audit-rom`). Recompiled and `--romless` bundles contain
recompiled game code and are for personal use only; do not redistribute them.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import random
import re
import shlex
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import tomllib

RAW_RASTER_MODES = ("default", "inline", "parallel")
RENDERERS = ("wgpu", "reference", "rt64")
TARGETS = ("macos", "linux", "windows")
MODES = ("standalone",)

WINDOWS_FORBIDDEN_NAME_CHARS = set('"<>|:*?\\/%!^&\r\n')
WINDOWS_RESERVED_STEMS = frozenset(
    {
        "CON",
        "PRN",
        "AUX",
        "NUL",
        *(f"COM{i}" for i in range(1, 10)),
        *(f"LPT{i}" for i in range(1, 10)),
    }
)


def _is_windows_reserved_name(name: str) -> bool:
    stem = name.split(".", 1)[0].rstrip(" ").upper()
    return stem in WINDOWS_RESERVED_STEMS


def read_boot_context(path: Path) -> bytes:
    def unique_object(pairs):
        value = dict(pairs)
        if len(value) != len(pairs):
            raise ValueError("duplicate object key")
        return value

    def fields(value, *names):
        return isinstance(value, dict) and value.keys() == set(names)

    def unsigned(value, bits):
        return type(value) is int and 0 <= value < 1 << bits

    def registers(value):
        return (
            isinstance(value, list)
            and len(value) == 32
            and all(unsigned(reg, 64) for reg in value)
        )

    def sha256(value):
        return isinstance(value, str) and re.fullmatch(r"[0-9a-f]{64}", value)

    payload = path.read_bytes()
    try:
        context = json.loads(payload.decode("utf-8"), object_pairs_hook=unique_object)
    except ValueError as error:
        raise ValueError(f"invalid boot-context JSON in {path}: {error}") from error

    if not (
        fields(
            context,
            "schema",
            "producer",
            "normalized_rom_sha256",
            "cic",
            "region",
            "entry_pc",
            "gprs",
            "hi",
            "lo",
            "cp0",
        )
        and context["schema"] == "fn64.boot-context.v1"
        and isinstance(context["producer"], str)
        and context["producer"].strip()
        and sha256(context["normalized_rom_sha256"])
        and fields(context["cic"], "ipl3_sha256")
        and sha256(context["cic"]["ipl3_sha256"])
        and fields(context["region"], "destination_code", "tv_standard")
        and unsigned(context["region"]["destination_code"], 8)
        and context["region"]["tv_standard"] in ("ntsc", "pal", "mpal")
        and unsigned(context["entry_pc"], 32)
        and registers(context["gprs"])
        and unsigned(context["hi"], 64)
        and unsigned(context["lo"], 64)
        and fields(context["cp0"], "registers")
        and registers(context["cp0"]["registers"])
    ):
        raise ValueError(f"invalid fn64.boot-context.v1 fields in {path}")
    return payload


def validate_png_icon(png: Path) -> None:
    with png.open("rb") as source:
        header = source.read(24)
    if (
        len(header) != 24
        or header[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"
        or struct.unpack(">II", header[16:]) != (1024, 1024)
    ):
        raise ValueError("the linked game must export a 1024 x 1024 PNG icon")


def validate_identity(export_dir: Path) -> tuple[str, str, str, Path]:
    identity_path = export_dir / "identity.json"
    icon_path = export_dir / "icon.png"
    if not identity_path.is_file():
        raise ValueError(f"missing exported identity.json in {export_dir}")
    if not icon_path.is_file():
        raise ValueError(f"missing exported icon.png in {export_dir}")
    validate_png_icon(icon_path)

    identity = json.loads(identity_path.read_text(encoding="utf-8"))
    name = identity.get("bundle_name")
    title = identity.get("display_title")
    game_id = identity.get("id")
    if (
        not isinstance(name, str)
        or not name
        or name.startswith(".")
        or name.endswith((".", " "))
        or any(ch in WINDOWS_FORBIDDEN_NAME_CHARS for ch in name)
        or any(ord(ch) < 0x20 for ch in name)
        or _is_windows_reserved_name(name)
    ):
        raise ValueError("linked game exported an invalid bundle filename")
    if (
        not isinstance(title, str)
        or not title
        or any(ord(ch) < 0x20 for ch in title)
        or not isinstance(game_id, str)
        or not re.fullmatch(r"[0-9a-f]{64}", game_id)
    ):
        raise ValueError("linked game exported an invalid display title or game ID")
    return name, title, game_id, icon_path


def validate_rom_filename(rom_name: str, target: str) -> None:
    if not rom_name or rom_name in (".", "..") or "/" in rom_name or "\\" in rom_name:
        raise ValueError(f"unsafe ROM filename: {rom_name!r}")
    if any(ord(ch) < 0x20 for ch in rom_name):
        raise ValueError(f"control character in ROM filename: {rom_name!r}")
    if target == "windows":
        if (
            rom_name.endswith((".", " "))
            or any(ch in WINDOWS_FORBIDDEN_NAME_CHARS for ch in rom_name)
            or _is_windows_reserved_name(rom_name)
        ):
            raise ValueError(f"Windows-unsafe ROM filename: {rom_name!r}")


def verify_shell_digest(runtime: Path, expected_sha256: str | None) -> None:
    if not expected_sha256:
        return
    with runtime.open("rb") as linked:
        digest = hashlib.file_digest(linked, "sha256").hexdigest()
    if digest != expected_sha256:
        raise ValueError("copied game binary differs from selected shell digest")


def run_clean_ip_audit(audit_rom: Path, bundle: Path) -> None:
    audit_script = Path(__file__).with_name("clean-ip-bundle-audit.py")
    subprocess.run(
        [sys.executable, str(audit_script), "--rom", str(audit_rom), "--bundle", str(bundle)],
        check=True,
    )


def export_or_load_identity(
    args: argparse.Namespace,
    runtime: Path,
    staged_rom: Path | None,
    work: Path,
) -> tuple[str, str, str, Path]:
    if args.identity_dir is not None:
        return validate_identity(args.identity_dir)
    export = work / "identity"
    export.mkdir()
    cmd = [str(runtime)]
    if staged_rom is not None:
        cmd.extend(["--rom", str(staged_rom)])
    cmd.extend(["--export-app-identity", str(export)])
    subprocess.run(cmd, check=True)
    return validate_identity(export)


def defaults(args: argparse.Namespace) -> bytes | None:
    if args.config is None and args.preset is None:
        return None
    text = args.config.read_text(encoding="utf-8") if args.config else ""
    values = tomllib.loads(text)
    if args.preset:
        if "preset" in values:
            raise ValueError("choose a preset in the config or on the command line")
        text = f'preset = "{args.preset}"\n' + text
    if "render" not in values:
        text = f'render = "{args.render}"\n' + text
    return text.encode("utf-8")


def build_macos(args: argparse.Namespace) -> Path:
    script = Path(__file__).with_name("package-macos-game.py")
    cmd = [
        sys.executable,
        str(script),
        "--shell",
        str(args.shell),
        "--render",
        args.render,
        "--raw-raster",
        args.raw_raster,
        "--output-dir",
        str(args.output_dir),
    ]
    if args.native:
        cmd.extend(["--native", "--identity-dir", str(args.identity_dir)])
    else:
        cmd.extend(["--boot-context", str(args.boot_context)])
    if args.expect_shell_sha256:
        cmd.extend(["--expect-shell-sha256", args.expect_shell_sha256])
    if args.romless:
        cmd.append("--romless")
    if args.rom is not None:
        cmd.extend(["--rom", str(args.rom)])
    if args.audit_rom is not None:
        cmd.extend(["--audit-rom", str(args.audit_rom)])
    # Capture stdout only so inner packager stderr reaches the caller verbatim.
    with tempfile.TemporaryDirectory() as temp:
        if args.settings is not None:
            config = Path(temp) / "fn64.toml"
            config.write_bytes(args.settings)
            cmd.extend(["--config", str(config)])
        completed = subprocess.run(cmd, check=True, text=True, stdout=subprocess.PIPE)
    return Path(completed.stdout.strip().splitlines()[-1])


def build_linux(args: argparse.Namespace) -> Path:
    boot_context = None if args.native else read_boot_context(args.boot_context)
    args.output_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.output_dir, prefix=".fn64-pack-linux-") as temp:
        work = Path(temp).resolve()
        bundle = work / "bundle"
        bin_dir = bundle / "bin"
        share_dir = bundle / "share"
        bin_dir.mkdir(parents=True)
        share_dir.mkdir(parents=True)

        runtime = bin_dir / "GameRuntime"
        shutil.copy2(args.shell, runtime)
        runtime.chmod(runtime.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        verify_shell_digest(runtime, args.expect_shell_sha256)
        if boot_context is not None:
            (share_dir / "boot-context.json").write_bytes(boot_context)
        if args.settings is not None:
            (share_dir / "fn64.toml").write_bytes(args.settings)

        staged_rom: Path | None = None
        rom_name: str | None = None
        if not args.romless:
            rom_name = args.rom.name
            validate_rom_filename(rom_name, "linux")
            rom_dir = share_dir / "rom"
            rom_dir.mkdir(parents=True)
            staged_rom = rom_dir / rom_name
            shutil.copyfile(args.rom, staged_rom)

        name, title, game_id, icon_path = export_or_load_identity(args, runtime, staged_rom, work)
        output = args.output_dir / f"{name}-linux"
        if output.exists() or output.is_symlink():
            raise FileExistsError(f"destination already exists: {output}")

        shutil.copyfile(icon_path, share_dir / "icon.png")

        launch_args = ['"$HERE/bin/GameRuntime"']
        if args.native:
            launch_args.append("--standalone")
        if args.settings is not None:
            launch_args.extend(["--config", '"$HERE/share/fn64.toml"'])
        else:
            launch_args.extend(["--render", shlex.quote(args.render)])
        if boot_context is not None:
            launch_args.extend(["--boot-context", '"$HERE/share/boot-context.json"'])
        if rom_name is not None:
            launch_args.extend(["--rom", f'"$HERE/share/rom/"{shlex.quote(rom_name)}'])

        script_lines = [
            "#!/bin/sh",
            "set -eu",
            'HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)',
        ]
        if args.raw_raster != "default":
            script_lines.append(f"export FN64_WGPU_RAW_RASTER={shlex.quote(args.raw_raster)}")
        script_lines.append(f'exec {" ".join(launch_args)} "$@"')

        launch_sh = bundle / "launch.sh"
        launch_sh.write_text("\n".join(script_lines) + "\n", encoding="utf-8")
        launch_sh.chmod(0o755)

        desktop = bundle / f"{name}.desktop"
        desktop.write_text(
            "[Desktop Entry]\n"
            "Version=1.5\n"
            "Type=Application\n"
            f"Name={title}\n"
            "Exec=launch.sh\n"
            "Icon=share/icon.png\n"
            "Categories=Game;\n"
            f"X-FN64-Game-ID={game_id}\n"
            f"X-FN64-Romless={'true' if args.romless else 'false'}\n",
            encoding="utf-8",
        )
        desktop.chmod(0o755)

        if args.audit_rom is not None:
            run_clean_ip_audit(args.audit_rom, bundle)

        bundle.rename(output)
        return output


def build_windows(args: argparse.Namespace) -> Path:
    boot_context = None if args.native else read_boot_context(args.boot_context)
    args.output_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.output_dir, prefix=".fn64-pack-win-") as temp:
        work = Path(temp).resolve()
        bundle = work / "bundle"
        bundle.mkdir(parents=True)

        runtime = bundle / "GameRuntime.exe"
        shutil.copy2(args.shell, runtime)
        verify_shell_digest(runtime, args.expect_shell_sha256)
        if boot_context is not None:
            (bundle / "boot-context.json").write_bytes(boot_context)
        if args.settings is not None:
            (bundle / "fn64.toml").write_bytes(args.settings)

        staged_rom: Path | None = None
        rom_name: str | None = None
        if not args.romless:
            rom_name = args.rom.name
            validate_rom_filename(rom_name, "windows")
            rom_dir = bundle / "rom"
            rom_dir.mkdir(parents=True)
            staged_rom = rom_dir / rom_name
            shutil.copyfile(args.rom, staged_rom)

        name, title, game_id, icon_path = export_or_load_identity(args, runtime, staged_rom, work)
        output = args.output_dir / f"{name}-windows"
        if output.exists() or output.is_symlink():
            raise FileExistsError(f"destination already exists: {output}")

        shutil.copyfile(icon_path, bundle / "icon.png")

        manifest = {
            "schema": "fn64.standalone-manifest.v1",
            "target": "windows",
            "display_title": title,
            "game_id": game_id,
            "renderer": args.render,
            "raw_raster": args.raw_raster,
            "romless": bool(args.romless),
        }
        (bundle / "fn64-package.json").write_text(
            json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
        )

        lines = [
            "@echo off",
            "setlocal",
            'set "HERE=%~dp0"',
        ]
        if args.raw_raster != "default":
            lines.append(f'set "FN64_WGPU_RAW_RASTER={args.raw_raster}"')
        cmd_parts = ['"%HERE%GameRuntime.exe"']
        if args.native:
            cmd_parts.append("--standalone")
        if args.settings is not None:
            cmd_parts.extend(["--config", '"%HERE%fn64.toml"'])
        else:
            cmd_parts.extend(["--render", args.render])
        if boot_context is not None:
            cmd_parts.extend(["--boot-context", '"%HERE%boot-context.json"'])
        if rom_name is not None:
            cmd_parts.extend(["--rom", f'"%HERE%rom\\{rom_name}"'])
        cmd_parts.append("%*")
        lines.append(" ".join(cmd_parts))
        (bundle / "Launch.cmd").write_text("\r\n".join(lines) + "\r\n", encoding="utf-8")

        if args.audit_rom is not None:
            run_clean_ip_audit(args.audit_rom, bundle)

        bundle.rename(output)
        return output


def build_package(args: argparse.Namespace) -> Path:
    args.settings = defaults(args)
    if args.native:
        if args.identity_dir is None or args.boot_context:
            raise ValueError("--native requires --identity-dir and no --boot-context")
        validate_identity(args.identity_dir)
    elif args.boot_context is None:
        raise ValueError("--boot-context is required for linked executables")
    if args.mode not in MODES:
        raise ValueError(f"unsupported packaging mode: {args.mode!r}")
    if args.raw_raster not in RAW_RASTER_MODES:
        raise ValueError(f"unsupported raw raster mode: {args.raw_raster!r}")
    if args.romless and args.rom is not None:
        raise ValueError("--romless cannot be combined with --rom")
    if not args.romless and args.rom is None:
        raise ValueError("--rom is required unless --romless is specified")

    if args.target == "macos":
        return build_macos(args)
    if args.target == "linux":
        return build_linux(args)
    if args.target == "windows":
        return build_windows(args)
    raise ValueError(f"unsupported target: {args.target!r}")


def _make_fake_png_1024(path: Path) -> None:
    ihdr = struct.pack(">IIBBBBB", 1024, 1024, 8, 6, 0, 0, 0)
    path.write_bytes(
        b"\x89PNG\r\n\x1a\n" + struct.pack(">I", len(ihdr)) + b"IHDR" + ihdr + b"\x00\x00\x00\x00"
    )


def run_self_test() -> None:
    with tempfile.TemporaryDirectory(prefix="fn64-pack-selftest-") as tmp:
        root = Path(tmp)
        ref_rom = root / "reference.z64"
        # Non-repeating deterministic PRNG 128 KiB synthetic reference ROM.
        rng = random.Random(0x5F6E3634)
        rom_bytes = b"\x80\x37\x12\x40" + rng.randbytes(131_072 - 4)
        ref_rom.write_bytes(rom_bytes)
        rom_sha = hashlib.sha256(rom_bytes).hexdigest()

        boot_ctx = root / "boot-context.json"
        boot_ctx.write_text(
            json.dumps(
                {
                    "schema": "fn64.boot-context.v1",
                    "producer": "fn64-pack-selftest",
                    "normalized_rom_sha256": rom_sha,
                    "cic": {"ipl3_sha256": "a" * 64},
                    "region": {"destination_code": 0x45, "tv_standard": "ntsc"},
                    "entry_pc": 0x80000400,
                    "gprs": [0] * 32,
                    "hi": 0,
                    "lo": 0,
                    "cp0": {"registers": [0] * 32},
                }
            ),
            encoding="utf-8",
        )

        identity_dir = root / "identity"
        identity_dir.mkdir()
        (identity_dir / "identity.json").write_text(
            json.dumps(
                {
                    "id": rom_sha,
                    "display_title": "Synthetic Pack Title",
                    "bundle_name": "SyntheticPackTitle",
                }
            ),
            encoding="utf-8",
        )
        _make_fake_png_1024(identity_dir / "icon.png")

        clean_shell = root / "fake-shell"
        clean_shell.write_bytes(
            b"#!/bin/sh\n"
            b'printf "RASTER=%s ARGS=%s\\n" "${FN64_WGPU_RAW_RASTER:-unset}" "$*"\n'
        )
        clean_shell.chmod(0o755)

        config = root / "defaults.toml"
        config.write_text("[audio]\nvolume = 0.35\n", encoding="utf-8")
        out_dir = root / "out"
        for target, raw_raster in (("linux", "inline"), ("windows", "inline")):
            ns = argparse.Namespace(
                target=target,
                mode="standalone",
                native=False,
                config=config,
                preset="crt-purist",
                shell=clean_shell,
                expect_shell_sha256=hashlib.sha256(clean_shell.read_bytes()).hexdigest(),
                boot_context=boot_ctx,
                rom=None,
                romless=True,
                audit_rom=ref_rom,
                render="wgpu",
                raw_raster=raw_raster,
                identity_dir=identity_dir,
                output_dir=out_dir,
            )
            bundle = build_package(ns)
            assert bundle.is_dir(), f"{target} bundle missing"
            if target == "linux":
                launch = bundle / "launch.sh"
                assert (bundle / "bin/GameRuntime").is_file()
                assert launch.is_file()
                assert (bundle / "SyntheticPackTitle.desktop").is_file()
                assert (bundle / "SyntheticPackTitle.desktop").stat().st_mode & stat.S_IXUSR
                assert not (bundle / "share/rom").exists()
                subprocess.run(["/bin/sh", "-n", str(launch)], check=True)
                ran = subprocess.run(
                    [str(launch), "--hud"], check=True, text=True, capture_output=True
                )
                assert "RASTER=inline" in ran.stdout, f"unexpected launch output: {ran.stdout!r}"
                assert "--config" in ran.stdout
                assert "--boot-context" in ran.stdout
                assert str(bundle / "share/fn64.toml") in ran.stdout
                assert "--hud" in ran.stdout
            else:
                assert (bundle / "GameRuntime.exe").is_file()
                cmd_text = (bundle / "Launch.cmd").read_text(encoding="utf-8")
                assert 'set "FN64_WGPU_RAW_RASTER=inline"' in cmd_text
                assert (bundle / "fn64-package.json").is_file()
                assert not (bundle / "rom").exists()
                assert '--config "%HERE%fn64.toml"' in cmd_text
            folder = bundle / "share" if target == "linux" else bundle
            settings = tomllib.loads((folder / "fn64.toml").read_text())
            assert settings["preset"] == "crt-purist" and settings["audio"]["volume"] == 0.35

        ns.native = True
        ns.boot_context = None
        ns.output_dir = root / "native"
        ns.target = "linux"
        native = build_package(ns)
        assert not (native / "share/boot-context.json").exists()
        assert "--boot-context" not in (native / "launch.sh").read_text()

        # Windows reserved-name validation check.
        for bad_name in ("CON", "nul.z64", "bad.", "bad "):
            try:
                validate_rom_filename(bad_name, "windows")
            except ValueError:
                pass
            else:
                raise AssertionError(f"failed to reject Windows-unsafe name {bad_name!r}")

        # Negative test: a runtime tainted with a 16 KiB ROM slice at an
        # unaligned offset must be rejected BEFORE publishing.
        dirty_shell = root / "dirty-shell"
        dirty_shell.write_bytes(b"CLEAN_PREFIX" + rom_bytes[0x2345 : 0x2345 + 16_384])
        dirty_out = root / "dirty-out"
        dirty_ns = argparse.Namespace(
            target="linux",
            mode="standalone",
            native=False,
            config=None,
            preset=None,
            shell=dirty_shell,
            expect_shell_sha256=None,
            boot_context=boot_ctx,
            rom=None,
            romless=True,
            audit_rom=ref_rom,
            render="wgpu",
            raw_raster="default",
            identity_dir=identity_dir,
            output_dir=dirty_out,
        )
        try:
            build_package(dirty_ns)
        except subprocess.CalledProcessError:
            pass
        else:
            raise AssertionError("dirty bundle unexpectedly passed clean-IP audit")
        assert not (
            dirty_out / "SyntheticPackTitle-linux"
        ).exists(), "failed bundle leaked to output_dir"

    print(
        "fn64-pack self-test OK (linux launch.sh + raw-raster inline exec, windows standalone, reserved-name guard, clean-IP positive/negative)"
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="run self-test suite and exit")
    parser.add_argument("--target", choices=TARGETS, help="target desktop OS")
    parser.add_argument("--mode", default="standalone", choices=MODES, help="packaging mode")
    parser.add_argument("--native", action="store_true", help="desktop native executable with exported identity")
    parser.add_argument("--config", type=Path, help="playback defaults to include as fn64.toml")
    parser.add_argument("--preset", choices=("crt-purist", "hd-widescreen", "120hz-modern", "online-lockstep"))
    parser.add_argument("--shell", type=Path, help="linked fn64 executable")
    parser.add_argument("--expect-shell-sha256", help="verify staged executable SHA-256")
    parser.add_argument("--boot-context", type=Path, help="fn64.boot-context.v1 JSON file")
    parser.add_argument("--rom", type=Path, default=None, help="ROM to embed (omit with --romless)")
    parser.add_argument(
        "--romless",
        action="store_true",
        help="produce a zero-ROM-byte bundle (contains recompiled game code; personal use only, do not redistribute)",
    )
    parser.add_argument(
        "--audit-rom",
        type=Path,
        default=None,
        help="run scripts/clean-ip-bundle-audit.py against this reference .z64 before publishing",
    )
    parser.add_argument("--render", default="wgpu", choices=RENDERERS)
    parser.add_argument("--raw-raster", default="default", choices=RAW_RASTER_MODES)
    parser.add_argument(
        "--identity-dir",
        type=Path,
        default=None,
        help="pre-exported identity.json + icon.png directory (for cross-OS packaging)",
    )
    parser.add_argument("--output-dir", type=Path, help="directory where the bundle is created")
    args = parser.parse_args()

    if args.self_test:
        run_self_test()
        return

    for required in ("target", "shell", "output_dir"):
        if getattr(args, required) is None:
            parser.error(f"--{required.replace('_', '-')} is required")

    try:
        print(build_package(args).resolve())
    except (OSError, KeyError, TypeError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"fn64-pack: {error}\n")


if __name__ == "__main__":
    main()
