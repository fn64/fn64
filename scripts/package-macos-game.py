#!/usr/bin/env python3
"""Assemble a relocatable macOS app (private or distributable --romless) from one linked fn64 game."""

import argparse
import hashlib
import json
from pathlib import Path
import plistlib
import re
import shutil
import struct
import subprocess
import sys
import tempfile

RAW_RASTER_MODES = ("default", "inline", "parallel")
REPO_ROOT = Path(__file__).resolve().parent.parent
UI_FONT_LICENSES_DIR = REPO_ROOT / "crates/fn64-ui/assets/fonts/LICENSES"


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
        return isinstance(value, list) and len(value) == 32 and all(unsigned(reg, 64) for reg in value)

    def sha256(value):
        return isinstance(value, str) and re.fullmatch(r"[0-9a-f]{64}", value)

    payload = path.read_bytes()
    try:
        context = json.loads(payload.decode("utf-8"), object_pairs_hook=unique_object)
    except ValueError as error:
        raise ValueError(f"invalid boot-context JSON in {path}: {error}") from error

    if not (
        fields(context, "schema", "producer", "normalized_rom_sha256", "cic", "region",
               "entry_pc", "gprs", "hi", "lo", "cp0")
        and context["schema"] == "fn64.boot-context.v1"
        and isinstance(context["producer"], str) and context["producer"].strip()
        and sha256(context["normalized_rom_sha256"])
        and fields(context["cic"], "ipl3_sha256") and sha256(context["cic"]["ipl3_sha256"])
        and fields(context["region"], "destination_code", "tv_standard")
        and unsigned(context["region"]["destination_code"], 8)
        and context["region"]["tv_standard"] in ("ntsc", "pal", "mpal")
        and unsigned(context["entry_pc"], 32)
        and registers(context["gprs"]) and unsigned(context["hi"], 64) and unsigned(context["lo"], 64)
        and fields(context["cp0"], "registers") and registers(context["cp0"]["registers"])
    ):
        raise ValueError(f"invalid fn64.boot-context.v1 fields in {path}")
    return payload


def make_icns(png: Path, output: Path, work: Path) -> None:
    with png.open("rb") as source:
        header = source.read(24)
    if header[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" or struct.unpack(">II", header[16:]) != (1024, 1024):
        raise ValueError("the linked game must export a 1024 × 1024 PNG icon")
    iconset = work / "Game.iconset"
    iconset.mkdir()
    images = {1024: png}
    for points in (16, 32, 128, 256, 512):
        for scale in (1, 2):
            pixels = points * scale
            suffix = "" if scale == 1 else "@2x"
            image = iconset / f"icon_{points}x{points}{suffix}.png"
            if pixels in images:
                shutil.copyfile(images[pixels], image)
            else:
                subprocess.run(
                    ["sips", "-z", str(pixels), str(pixels), png, "--out", image],
                    stdout=subprocess.DEVNULL, check=True,
                )
                images[pixels] = image
    subprocess.run(["iconutil", "-c", "icns", iconset, "-o", output], check=True)


def build_app(args: argparse.Namespace) -> Path:
    if args.raw_raster not in RAW_RASTER_MODES:
        raise ValueError(f"unsupported raw raster mode: {args.raw_raster!r}")
    if not args.native and not args.boot_context:
        raise ValueError("--boot-context is required for linked executables")
    boot_context = None if args.native else read_boot_context(args.boot_context)
    args.output_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.output_dir, prefix=".fn64-package-") as temp:
        work = Path(temp).resolve()
        bundle = work / "Game.app"
        executables = bundle / "Contents/MacOS"
        resources = bundle / "Contents/Resources"
        executables.mkdir(parents=True)
        resources.mkdir(parents=True)
        if not args.romless:
            (resources / "rom").mkdir(parents=True)
        bundle.chmod(0o700)
        runtime = executables / "GameRuntime"
        shutil.copy2(args.shell, runtime)
        if args.expect_shell_sha256:
            with runtime.open("rb") as linked:
                digest = hashlib.file_digest(linked, "sha256").hexdigest()
            if digest != args.expect_shell_sha256:
                raise ValueError("copied game binary differs from selected shell digest")
        rom_name = None
        if boot_context is not None:
            (resources / "boot-context.json").write_bytes(boot_context)
        if args.config:
            shutil.copyfile(args.config, resources / "fn64.toml")
        export = work / "identity"
        export.mkdir()
        if args.romless:
            if args.rom is not None:
                raise ValueError("--romless cannot be combined with --rom")
            if not args.native:
                subprocess.run([runtime, "--export-app-identity", export], check=True)
        else:
            if args.rom is None:
                raise ValueError("--rom is required unless --romless is specified")
            rom = resources / "rom" / args.rom.name
            shutil.copyfile(args.rom, rom)
            rom_name = rom.name
            if not args.native:
                subprocess.run([runtime, "--rom", rom, "--export-app-identity", export], check=True)
        if args.native:
            if not args.identity_dir:
                raise ValueError("--native needs --identity-dir")
            export = args.identity_dir
        identity = json.loads((export / "identity.json").read_text(encoding="utf-8"))
        name = identity["bundle_name"]
        title = identity["display_title"]
        game_id = identity["id"]
        if not isinstance(name, str) or not name or name.startswith(".") or "/" in name or ":" in name:
            raise ValueError("linked game exported an invalid bundle filename")
        if not isinstance(title, str) or not title or not re.fullmatch(r"[0-9a-f]{64}", game_id):
            raise ValueError("linked game exported an invalid display title or game ID")
        output = args.output_dir / f"{name}.app"
        if output.exists() or output.is_symlink():
            raise FileExistsError(f"destination already exists: {output}")
        make_icns(export / "icon.png", resources / "Game.icns", work)
        # SIL OFL-1.1 requires distributing the verbatim font license notices with bundled fonts.
        font_licenses_dst = resources / "LICENSES"
        font_licenses_dst.mkdir(parents=True, exist_ok=True)
        for ofl_file in sorted(UI_FONT_LICENSES_DIR.glob("OFL-*.txt")):
            shutil.copyfile(ofl_file, font_licenses_dst / ofl_file.name)
        # Build the tiny entry point for the same architectures as the linked game.
        archs = subprocess.check_output(["lipo", "-archs", runtime], text=True).split()
        architectures = [arg for arch in archs for arg in ("-arch", arch)]
        subprocess.run([
            "cc", *architectures, "-mmacosx-version-min=11.0", "-Os", "-fobjc-arc",
            "-framework", "Foundation", Path(__file__).with_name("macos-game-launcher.m"),
            "-o", executables / "Launch",
        ], check=True)
        info_plist = {
            "CFBundleDisplayName": title,
            "CFBundleExecutable": "Launch",
            "CFBundleIconFile": "Game.icns",
            "CFBundleIdentifier": f"org.fn64.game.{game_id}",
            "CFBundleInfoDictionaryVersion": "6.0",
            "CFBundleName": title,
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": "1.0",
            "CFBundleVersion": "1",
            "FN64Renderer": args.render,
            "LSApplicationCategoryType": "public.app-category.games",
            "NSHighResolutionCapable": True,
        }
        if args.native:
            info_plist["FN64Native"] = True
        if args.romless:
            info_plist["FN64Romless"] = True
        else:
            info_plist["FN64ROMFile"] = rom_name
        if args.raw_raster != "default":
            info_plist["FN64RawRaster"] = args.raw_raster
        with (bundle / "Contents/Info.plist").open("wb") as plist:
            plistlib.dump(info_plist, plist)
        # A native helper lives alongside the entry point. Sign it before sealing the bundle.
        if subprocess.run(["codesign", "--verify", runtime], stderr=subprocess.DEVNULL).returncode:
            subprocess.run(["codesign", "--sign", "-", runtime], check=True)
        subprocess.run(["codesign", "--force", "--sign", "-", bundle], check=True)
        subprocess.run(["codesign", "--verify", "--deep", "--strict", bundle], check=True)
        if args.audit_rom is not None:
            audit_script = Path(__file__).with_name("clean-ip-bundle-audit.py")
            subprocess.run(
                [sys.executable, audit_script, "--rom", args.audit_rom, "--bundle", bundle],
                check=True,
            )
        bundle.rename(output)
        return output


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--shell", type=Path, required=True, help="linked macOS fn64 executable")
    parser.add_argument("--expect-shell-sha256", help="verify the staged executable before export")
    parser.add_argument("--rom", type=Path, default=None, help="ROM to embed (private bundle only; omit with --romless)")
    parser.add_argument(
        "--romless",
        action="store_true",
        help="assemble a distributable zero-ROM-byte bundle using build-time baked identity and pre-boot ROM linking",
    )
    parser.add_argument(
        "--audit-rom",
        type=Path,
        default=None,
        help="run scripts/clean-ip-bundle-audit.py against this reference .z64 before publishing the bundle",
    )
    parser.add_argument("--boot-context", type=Path)
    parser.add_argument("--config", type=Path)
    parser.add_argument("--native", action="store_true")
    parser.add_argument("--identity-dir", type=Path)
    parser.add_argument("--render", default="wgpu", choices=("wgpu", "reference", "rt64"))
    parser.add_argument(
        "--raw-raster",
        default="default",
        choices=RAW_RASTER_MODES,
        help="per-bundle raw CPU raster mode for ordinary launches (default preserves renderer default)",
    )
    parser.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.exit(1, "macOS with the Xcode command line tools is required to build the app\n")
    try:
        print(build_app(args).resolve())
    except (OSError, KeyError, TypeError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"package-macos-game: {error}\n")


if __name__ == "__main__":
    main()
