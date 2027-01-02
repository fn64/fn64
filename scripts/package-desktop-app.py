#!/usr/bin/env python3
"""Assemble a portable, content-free macOS fn64.app and .dmg for Apple silicon.

Sibling of scripts/package-macos-game.py (which packages per-game bundles).
Desktop app bundles use CFBundleIdentifier app.fn64.desktop and must never share
an output directory with per-game bundles (org.fn64.game.*).

Signing modes:
  --signing adhoc         Ad-hoc sign (codesign -s -) for local/unsigned
                          Apple silicon testing. Never uses or falls back to
                          any keychain identity.
  --signing developer-id  Hardened-runtime Developer ID sign, notarize, and
                          staple both fn64.app and the .dmg. Requires
                          --sign-identity ("Developer ID Application: Magic Factory, LLC (<TEAMID>)"),
                          --team-id, and --notary-profile; refuses loudly if
                          any are missing or if a personal Apple Development
                          identity is supplied.
"""

from __future__ import annotations

import argparse
from collections.abc import Iterable
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_ICON_SVG = REPO_ROOT / "crates/fn64-shell/assets/fn64-app-icon.svg"
DEFAULT_ICON_RGBA = REPO_ROOT / "crates/fn64-shell/assets/fn64-app-icon.rgba"
LICENSE_MIT = REPO_ROOT / "LICENSE-MIT"
LICENSE_APACHE = REPO_ROOT / "LICENSE-APACHE"
ARES_LICENSE = REPO_ROOT / "crates/fn64-shell/data/cartridge-accessories.LICENSE"
THIRD_PARTY_NOTICES = REPO_ROOT / "THIRD-PARTY-NOTICES.txt"
UI_FONT_LICENSES_DIR = REPO_ROOT / "crates/fn64-ui/assets/fonts/LICENSES"
DEFAULT_MIN_MACOS = "13.0"
MICROPHONE_USAGE_DESCRIPTION = (
    "fn64 uses your microphone for optional online room voice chat. "
    "Your mic is muted by default until you unmute or hold Push-to-Talk."
)
BUNDLE_ID = "app.fn64.desktop"
PUBLISHER_NAME = "Magic Factory, LLC"
COPYRIGHT_YEARS = "2026-2027"
HUMAN_READABLE_COPYRIGHT = f"Copyright © {COPYRIGHT_YEARS} {PUBLISHER_NAME}"
DEFAULT_MACOS_TARGET = "aarch64-apple-darwin"
PER_GAME_BUNDLE_PREFIX = "org.fn64.game."
TEAM_ID_RE = re.compile(r"^[A-Z0-9]{10}$")
REVISION_RE = re.compile(r"^[0-9a-f]{40}$")
PRINTABLE_ASCII_RUN_RE = re.compile(rb"[ -~]{4,}")
CARGO_TREE_PACKAGE_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_-]*)\s+v[0-9][^\s]*(?:\s+.*)?$")
CARGO_TREE_SECTION_RE = re.compile(r"^\[[a-z-]+dependencies\]$")
# Conservative crate-name denylist rules (evaluated against lowercased, `_`-to-`-`
# normalized crate names) so JIT compiler/emitter families (including the broad
# `llvm` / `llvm-*` prefix family) are rejected without false positives on unrelated
# crates such as `windows_x86_64_gnullvm`, `iced`, `jitter`, or
# `fn64-cpu-runtime-codegen`.
FORBIDDEN_JIT_CRATE_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("cranelift", re.compile(r"^cranelift(?:$|-.+)")),
    ("dynasm", re.compile(r"^dynasm(?:rt)?(?:$|-.+)")),
    ("wasmtime", re.compile(r"^wasmtime(?:$|-.+)")),
    ("wasmer", re.compile(r"^wasmer(?:$|-.+)")),
    ("inkwell", re.compile(r"^inkwell(?:$|-.+)")),
    ("llvm", re.compile(r"^llvm(?:$|-.+)")),
    ("iced-x86", re.compile(r"^iced-x86(?:$|-.+)")),
    ("keystone", re.compile(r"^keystone(?:$|-.+)")),
    ("asmjit", re.compile(r"^asmjit(?:$|-.+)")),
    ("sljit", re.compile(r"^sljit(?:$|-.+)")),
    ("gccjit", re.compile(r"^(?:lib)?gccjit(?:$|-.+)")),
    ("xbyak", re.compile(r"^xbyak(?:$|-.+)")),
    ("jit-crate", re.compile(r"(?:^|-)jit(?:$|-)")),
)
# epaint_default_fonts 0.36.1, Hack-Regular.ttf, glyf table.
HACK_FONT_SIZE = 309_408
HACK_FONT_SHA256 = "15f55cc0c85a2988d2b4b3a8cdb5d77fdfbaf319e1bb5309d725db9818fb7125"
HACK_GLYPH_OFFSET = 167_286


def read_workspace_version(cargo_toml: Path = REPO_ROOT / "Cargo.toml") -> str:
    """Read [workspace.package].version from the workspace Cargo.toml."""
    text = cargo_toml.read_text(encoding="utf-8")
    try:
        import tomllib  # type: ignore[import-not-found]
    except ImportError:
        tomllib = None
    if tomllib is not None:
        data = tomllib.loads(text)
        version = data.get("workspace", {}).get("package", {}).get("version")
        if isinstance(version, str) and version.strip():
            return version.strip()
        raise ValueError(f"missing [workspace.package].version in {cargo_toml}")

    in_section = False
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("["):
            in_section = line == "[workspace.package]"
            continue
        if in_section:
            match = re.match(r'^version\s*=\s*"([^"]+)"\s*$', line)
            if match:
                return match.group(1)
    raise ValueError(f"missing [workspace.package].version in {cargo_toml}")


def build_info_plist(
    *,
    short_version: str,
    bundle_version: str,
    min_macos_version: str = DEFAULT_MIN_MACOS,
    publisher: str = PUBLISHER_NAME,
    copyright_notice: str | None = None,
) -> dict[str, object]:
    """Return the Info.plist dictionary for the content-free fn64.app bundle."""
    short_version = short_version.strip()
    bundle_version = bundle_version.strip()
    min_macos_version = min_macos_version.strip()
    publisher = publisher.strip()
    if not short_version:
        raise ValueError("CFBundleShortVersionString must not be empty")
    if not bundle_version:
        raise ValueError("CFBundleVersion must not be empty")
    if not min_macos_version:
        raise ValueError("LSMinimumSystemVersion must not be empty")
    if not publisher:
        raise ValueError("publisher must not be empty")
    resolved_copyright = (
        f"Copyright © {COPYRIGHT_YEARS} {publisher}"
        if copyright_notice is None
        else copyright_notice.strip()
    )
    if not resolved_copyright:
        raise ValueError("NSHumanReadableCopyright must not be empty")
    return {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleDisplayName": "fn64",
        "CFBundleExecutable": "fn64",
        "CFBundleGetInfoString": f"fn64 {short_version}, {resolved_copyright}",
        "CFBundleIconFile": "fn64.icns",
        "CFBundleIdentifier": BUNDLE_ID,
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": "fn64",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": short_version,
        "CFBundleURLTypes": [
            {
                "CFBundleTypeRole": "Viewer",
                "CFBundleURLName": f"{BUNDLE_ID}.url",
                "CFBundleURLSchemes": ["fn64"],
            }
        ],
        "CFBundleVersion": bundle_version,
        "LSApplicationCategoryType": "public.app-category.games",
        "LSMinimumSystemVersion": min_macos_version,
        "NSHighResolutionCapable": True,
        "NSHumanReadableCopyright": resolved_copyright,
        "NSMicrophoneUsageDescription": MICROPHONE_USAGE_DESCRIPTION,
    }


def build_entitlements() -> dict[str, object]:
    """Return app entitlements required for optional room voice chat."""
    return {
        "com.apple.security.device.audio-input": True,
    }


def parse_cargo_tree_crates(
    raw_output: str,
    *,
    expected_root: str = "fn64-shell",
) -> list[str]:
    """Parse unique crate names from `cargo tree --prefix none --format "{p}"` output."""
    crates: set[str] = set()
    for raw_line in raw_output.splitlines():
        line = raw_line.strip()
        if not line or CARGO_TREE_SECTION_RE.fullmatch(line):
            continue
        match = CARGO_TREE_PACKAGE_RE.fullmatch(line)
        if match is None:
            raise ValueError(f"unexpected cargo tree output line: {line!r}")
        crates.add(match.group(1))
    if expected_root not in crates:
        raise ValueError(
            f"cargo tree output did not include expected root package {expected_root!r}"
        )
    return sorted(crates)


def find_forbidden_jit_crates(crates: Iterable[str]) -> list[tuple[str, str]]:
    """Return sorted (crate_name, rule_label) hits for forbidden v1 JIT crates."""
    hits: list[tuple[str, str]] = []
    for crate in sorted(set(crates)):
        normalized = crate.lower().replace("_", "-")
        for label, pattern in FORBIDDEN_JIT_CRATE_PATTERNS:
            if pattern.search(normalized):
                hits.append((crate, label))
                break
    return hits


def _run_cargo_tree_crates(
    *,
    repo_root: Path,
    package: str,
    target: str,
    extra_args: tuple[str, ...] = (),
) -> list[str]:
    manifest_path = repo_root / "Cargo.toml"
    cmd = [
        "cargo",
        "tree",
        "--locked",
        "--manifest-path",
        str(manifest_path),
        "-p",
        package,
        "--target",
        target,
        "--edges",
        "no-dev",
        "--prefix",
        "none",
        "--format",
        "{p}",
        "--color",
        "never",
        *extra_args,
    ]
    proc = subprocess.run(cmd, cwd=repo_root, capture_output=True, text=True)
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        mode = " ".join(extra_args) if extra_args else "default-features"
        raise RuntimeError(
            f"cargo tree --locked ({mode}) failed (exit {proc.returncode}) "
            f"for {package} ({target}): {detail}"
        )
    return parse_cargo_tree_crates(proc.stdout, expected_root=package)


def verify_zero_jit_dependencies(
    *,
    repo_root: Path = REPO_ROOT,
    package: str = "fn64-shell",
    target: str = DEFAULT_MACOS_TARGET,
) -> dict[str, list[str]]:
    """Assert `cargo tree --locked` for `package` contains zero JIT crates.

    Checks both the default-feature shipping graph and `--all-features` so an
    optional feature on `fn64-shell` cannot smuggle a JIT crate into an
    externally compiled binary.
    """
    graphs: dict[str, list[str]] = {}
    for label, extra_args in (("default", ()), ("all-features", ("--all-features",))):
        crates = _run_cargo_tree_crates(
            repo_root=repo_root,
            package=package,
            target=target,
            extra_args=extra_args,
        )
        violations = find_forbidden_jit_crates(crates)
        if violations:
            formatted = ", ".join(f"{name} [{rule}]" for name, rule in violations)
            raise ValueError(
                f"v1 zero-JIT dependency firewall failed for {package} "
                f"({target}, {label}): {formatted}"
            )
        graphs[label] = crates
    return graphs


def host_path_patterns(
    *,
    home_dir: Path,
    repo_root: Path,
    username: str | None = None,
) -> list[tuple[str, re.Pattern[bytes]]]:
    home_bytes = os.fsencode(home_dir.resolve())
    repo_bytes = os.fsencode(repo_root.resolve())
    user_str = username if username is not None else home_dir.resolve().name
    user_bytes = os.fsencode(user_str) if user_str else b""

    checks: list[tuple[str, re.Pattern[bytes]]] = []
    if home_bytes:
        checks.append(("builder home directory path", re.compile(re.escape(home_bytes))))
    if repo_bytes and repo_bytes != home_bytes:
        checks.append(("builder repo root path", re.compile(re.escape(repo_bytes))))
    if user_bytes:
        checks.append(
            (
                "builder username in path",
                re.compile(
                    rb"[/\\]" + re.escape(user_bytes) + rb"[/\\]",
                    re.IGNORECASE,
                ),
            )
        )

    return checks


def scan_bundle_for_host_paths(
    bundle: Path,
    *,
    home_dir: Path,
    repo_root: Path,
    username: str | None = None,
) -> list[str]:
    """Scan every regular file in bundle for leaked builder host paths.

    Returns redacted violation descriptions (file, category, count) and NEVER
    includes the username, home directory, or repo root value in the output.
    """
    bundle_root = bundle.resolve()
    checks = host_path_patterns(home_dir=home_dir, repo_root=repo_root, username=username)
    violations: list[str] = []
    for dirpath, dirnames, filenames in os.walk(bundle_root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        current = Path(dirpath)
        for name in filenames:
            entry = current / name
            if entry.is_symlink() or not entry.is_file():
                continue
            rel = entry.relative_to(bundle_root).as_posix()
            blob = entry.read_bytes()
            for label, pattern in checks:
                count = len(pattern.findall(blob))
                if count:
                    violations.append(f"{rel}: {count} {label} match(es)")
    return violations


def _load_clean_room_names_module():
    mod_path = Path(__file__).with_name("lint-clean-room-names.py")
    spec = importlib.util.spec_from_file_location("lint_clean_room_names", mod_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"failed to load {mod_path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _is_pinned_glyph(blob: bytes, offset: int) -> bool:
    start = offset - HACK_GLYPH_OFFSET
    end = start + HACK_FONT_SIZE
    if start < 0 or end > len(blob):
        return False
    return hashlib.sha256(memoryview(blob)[start:end]).hexdigest() == HACK_FONT_SHA256


def scan_bundle_for_title_denylist(
    bundle: Path,
    *,
    denylist_path: Path | None = None,
) -> tuple[bool, int]:
    """Count private title-denylist matches across all files in bundle.

    Reuses scripts/lint-clean-room-names.py's denylist loader. Returns
    (denylist_present, total_match_count) and NEVER returns or logs matched strings.
    """
    lint_mod = _load_clean_room_names_module()
    path = denylist_path if denylist_path is not None else lint_mod.DEFAULT_DENYLIST
    if not path.is_file():
        return (False, 0)
    denylist = lint_mod.load_denylist(path)
    bundle_root = bundle.resolve()
    total_matches = 0
    for dirpath, dirnames, filenames in os.walk(bundle_root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        current = Path(dirpath)
        for name in filenames:
            entry = current / name
            if entry.is_symlink() or not entry.is_file():
                continue
            blob = entry.read_bytes()
            for run in PRINTABLE_ASCII_RUN_RE.finditer(blob):
                text = run.group().decode("ascii")
                matches = denylist.count(text)
                # Only the initial four-byte ID collides. Keep every other
                # match, including titles in the same printable run.
                if matches and denylist.ids is not None:
                    first_id = denylist.ids.match(text)
                    if first_id and first_id.end() == 4 and _is_pinned_glyph(blob, run.start()):
                        matches -= 1
                total_matches += matches
    return (True, total_matches)


def validate_signing_args(
    signing: str,
    sign_identity: str | None,
    team_id: str | None,
    notary_profile: str | None,
) -> None:
    """Validate signing arguments and refuse personal or missing Developer ID config."""
    if signing == "adhoc":
        if sign_identity or team_id or notary_profile:
            raise ValueError(
                "--sign-identity, --team-id, and --notary-profile require --signing developer-id"
            )
        return
    if signing != "developer-id":
        raise ValueError(f"unsupported signing mode: {signing!r}")

    missing: list[str] = []
    if not sign_identity or not sign_identity.strip():
        missing.append("--sign-identity")
    if not team_id or not team_id.strip():
        missing.append("--team-id")
    if not notary_profile or not notary_profile.strip():
        missing.append("--notary-profile")
    if missing:
        raise ValueError(
            "Developer ID signing/notarization requires "
            + ", ".join(missing)
            + "; refusing to fall back to ad-hoc or Apple Development identities"
        )

    assert sign_identity is not None and team_id is not None
    identity = sign_identity.strip()
    if identity.startswith("Apple Development"):
        raise ValueError(
            f"refusing personal/development signing identity {identity!r}; "
            "pass a company 'Developer ID Application: ...' identity instead"
        )
    if not identity.startswith("Developer ID Application:"):
        raise ValueError(
            f"invalid --sign-identity {identity!r}: must start with "
            "'Developer ID Application:'"
        )
    if not TEAM_ID_RE.fullmatch(team_id.strip()):
        raise ValueError(
            f"invalid --team-id {team_id!r}: expected 10-character uppercase alphanumeric Apple Team ID"
        )


def read_git_head_revision(repo_root: Path = REPO_ROOT) -> str:
    """Return the exact 40-char lowercase hex git HEAD commit SHA."""
    rev = subprocess.run(
        ["git", "rev-parse", "--verify", "HEAD"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    if not REVISION_RE.fullmatch(rev):
        raise ValueError(f"invalid git HEAD revision: {rev!r}")
    return rev


def validate_build_info_payload(
    raw_json: str,
    *,
    expected_engine_revision: str | None = None,
) -> dict[str, object]:
    """Ensure the staged binary is content-free (linked_title is null, runtime-rom enabled).

    When `expected_engine_revision` is supplied, also require `engine_revision`
    to match that exact 40-char lowercase hex commit SHA.
    """
    try:
        info = json.loads(raw_json)
    except ValueError as err:
        raise ValueError(f"fn64 --print-build-info did not return valid JSON: {err}") from err
    if not isinstance(info, dict):
        raise ValueError("fn64 --print-build-info must return a JSON object")
    if "linked_title" not in info or info.get("linked_title") is not None:
        raise ValueError(
            f"refusing to package a game-linked binary as fn64.app "
            f"(linked_title={info.get('linked_title')!r})"
        )
    features = info.get("features")
    if not isinstance(features, list) or "runtime-rom" not in features:
        raise ValueError(
            f"fn64.app requires the runtime-rom feature; binary reported features={features!r}"
        )
    if expected_engine_revision is not None:
        if not REVISION_RE.fullmatch(expected_engine_revision):
            raise ValueError(
                f"invalid expected engine revision {expected_engine_revision!r}: expected 40-char hex SHA"
            )
        actual = info.get("engine_revision")
        if actual != expected_engine_revision:
            raise ValueError(
                f"fn64.app engine_revision mismatch: expected {expected_engine_revision!r}, got {actual!r}"
            )
    return info


def check_output_dir_not_per_game(output_dir: Path) -> None:
    """Refuse to share an output directory with per-game bundles (org.fn64.game.*)."""
    if not output_dir.exists():
        return
    for candidate in sorted(output_dir.glob("*.app")):
        plist_path = candidate / "Contents/Info.plist"
        if not plist_path.is_file():
            continue
        try:
            with plist_path.open("rb") as fh:
                plist = plistlib.load(fh)
        except Exception:
            continue
        bid = plist.get("CFBundleIdentifier")
        if isinstance(bid, str) and bid.startswith(PER_GAME_BUNDLE_PREFIX):
            raise ValueError(
                f"refusing to share output directory {output_dir} with per-game bundle "
                f"{candidate.name} ({bid})"
            )


def encode_rgba_png(rgba: bytes, width: int, height: int) -> bytes:
    """Encode raw 8-bit RGBA bytes into a PNG using Python stdlib only."""
    expected = width * height * 4
    if len(rgba) != expected:
        raise ValueError(f"expected {expected} RGBA bytes for {width}x{height}, got {len(rgba)}")

    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    stride = width * 4
    raw_rows = bytearray()
    for y in range(height):
        raw_rows.append(0)  # filter type 0 (None)
        raw_rows.extend(rgba[y * stride : (y + 1) * stride])
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw_rows), level=9))
        + chunk(b"IEND", b"")
    )


def render_app_icon_png(icon_svg: Path, icon_rgba: Path, output_png: Path, work: Path) -> None:
    """Produce a 1024x1024 PNG for fn64.icns from the repo's app icon assets."""
    rsvg = shutil.which("rsvg-convert")
    if rsvg and icon_svg.is_file():
        subprocess.run(
            [rsvg, "-w", "1024", "-h", "1024", str(icon_svg), "-o", str(output_png)],
            check=True,
        )
        return
    if icon_rgba.is_file():
        base_png = work / "icon-256.png"
        base_png.write_bytes(encode_rgba_png(icon_rgba.read_bytes(), 256, 256))
        subprocess.run(
            ["sips", "-z", "1024", "1024", str(base_png), "--out", str(output_png)],
            stdout=subprocess.DEVNULL,
            check=True,
        )
        return
    raise FileNotFoundError(
        f"no app icon source found (checked {icon_svg} and {icon_rgba})"
    )


def make_icns(png: Path, output: Path, work: Path) -> None:
    """Build a multi-resolution macOS .icns from a 1024x1024 PNG."""
    with png.open("rb") as source:
        header = source.read(24)
    if header[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" or struct.unpack(">II", header[16:]) != (1024, 1024):
        raise ValueError("app icon PNG must be 1024x1024")
    iconset = work / "fn64.iconset"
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
                    ["sips", "-z", str(pixels), str(pixels), str(png), "--out", str(image)],
                    stdout=subprocess.DEVNULL,
                    check=True,
                )
                images[pixels] = image
    subprocess.run(["iconutil", "-c", "icns", str(iconset), "-o", str(output)], check=True)


def verify_arm64_binary(binary: Path) -> None:
    """Verify the staged executable is strictly Apple silicon (arm64)."""
    archs = subprocess.check_output(["lipo", "-archs", str(binary)], text=True).split()
    if archs != ["arm64"]:
        raise ValueError(f"expected arm64-only macOS binary, got architectures: {archs}")


def sign_bundle(bundle: Path, *, sign_identity: str, work: Path) -> None:
    entitlements_path = work / "entitlements.plist"
    entitlements_path.write_bytes(plistlib.dumps(build_entitlements()))
    cmd = ["codesign", "--force"]
    if sign_identity != "-":
        cmd.extend(["--options", "runtime", "--timestamp"])
    cmd.extend(["--sign", sign_identity, "--entitlements", str(entitlements_path), str(bundle)])
    subprocess.run(cmd, check=True)
    subprocess.run(["codesign", "--verify", "--deep", "--strict", str(bundle)], check=True)


def sign_bundle_adhoc(bundle: Path, *, work: Path) -> None:
    sign_bundle(bundle, sign_identity="-", work=work)


def sign_and_notarize_bundle(
    bundle: Path,
    *,
    sign_identity: str,
    notary_profile: str,
    work: Path,
) -> None:
    sign_bundle(bundle, sign_identity=sign_identity, work=work)
    notary_zip = work / "fn64-notarize.zip"
    subprocess.run(
        ["ditto", "-c", "-k", "--keepParent", str(bundle), str(notary_zip)],
        check=True,
    )
    subprocess.run(
        [
            "xcrun",
            "notarytool",
            "submit",
            str(notary_zip),
            "--keychain-profile",
            notary_profile,
            "--wait",
        ],
        check=True,
    )
    subprocess.run(["xcrun", "stapler", "staple", str(bundle)], check=True)
    subprocess.run(["xcrun", "stapler", "validate", str(bundle)], check=True)
    subprocess.run(
        ["spctl", "--assess", "--type", "execute", "--verbose", str(bundle)],
        check=True,
    )


def create_dmg(bundle: Path, dmg_path: Path, work: Path) -> None:
    staging = work / "dmg-staging"
    staging.mkdir()
    staged_app = staging / bundle.name
    shutil.copytree(bundle, staged_app, symlinks=True)
    os.symlink("/Applications", staging / "Applications")
    subprocess.run(
        [
            "hdiutil",
            "create",
            "-volname",
            "fn64",
            "-srcfolder",
            str(staging),
            "-ov",
            "-format",
            "UDZO",
            str(dmg_path),
        ],
        stdout=subprocess.DEVNULL,
        check=True,
    )


def sign_and_notarize_dmg(
    dmg_path: Path,
    *,
    sign_identity: str,
    notary_profile: str,
) -> None:
    subprocess.run(
        ["codesign", "--force", "--timestamp", "--sign", sign_identity, str(dmg_path)],
        check=True,
    )
    subprocess.run(
        [
            "xcrun",
            "notarytool",
            "submit",
            str(dmg_path),
            "--keychain-profile",
            notary_profile,
            "--wait",
        ],
        check=True,
    )
    subprocess.run(["xcrun", "stapler", "staple", str(dmg_path)], check=True)
    subprocess.run(["xcrun", "stapler", "validate", str(dmg_path)], check=True)


def package_desktop_app(args: argparse.Namespace) -> tuple[Path, Path]:
    validate_signing_args(
        args.signing,
        args.sign_identity,
        args.team_id,
        args.notary_profile,
    )
    if not args.binary.is_file():
        raise FileNotFoundError(f"fn64 binary not found: {args.binary}")

    verify_zero_jit_dependencies()

    short_version = args.version or read_workspace_version()
    bundle_version = args.build_version or short_version
    output_dir = args.output_dir.resolve()
    check_output_dir_not_per_game(output_dir)

    final_app = output_dir / "fn64.app"
    final_dmg = output_dir / f"fn64-{short_version}-macos-arm64.dmg"
    for dest in (final_app, final_dmg):
        if dest.exists() or dest.is_symlink():
            if not args.force:
                raise FileExistsError(
                    f"destination already exists: {dest} (pass --force to replace)"
                )

    output_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_dir, prefix=".fn64-desktop-pkg-") as temp:
        work = Path(temp).resolve()
        bundle = work / "fn64.app"
        executables = bundle / "Contents/MacOS"
        resources = bundle / "Contents/Resources"
        executables.mkdir(parents=True)
        resources.mkdir(parents=True)

        staged_bin = executables / "fn64"
        shutil.copy2(args.binary, staged_bin)
        staged_bin.chmod(0o755)

        verify_arm64_binary(staged_bin)
        expected_revision = args.expected_revision or read_git_head_revision()
        build_info_raw = subprocess.check_output(
            [str(staged_bin), "--print-build-info"],
            text=True,
        )
        validate_build_info_payload(
            build_info_raw,
            expected_engine_revision=expected_revision,
        )

        icon_png = work / "fn64-icon-1024.png"
        render_app_icon_png(args.icon_svg, args.icon_rgba, icon_png, work)
        make_icns(icon_png, resources / "fn64.icns", work)
        # Ship fn64 licenses, third-party notices, ares accessory notice, and SIL OFL-1.1 font notices.
        shutil.copyfile(LICENSE_MIT, resources / "LICENSE-MIT")
        shutil.copyfile(LICENSE_APACHE, resources / "LICENSE-APACHE")
        shutil.copyfile(ARES_LICENSE, resources / "LICENSE-ares")
        shutil.copyfile(THIRD_PARTY_NOTICES, resources / "THIRD-PARTY-NOTICES.txt")
        font_licenses_dst = resources / "LICENSES"
        font_licenses_dst.mkdir(parents=True, exist_ok=True)
        for ofl_file in sorted(UI_FONT_LICENSES_DIR.glob("OFL-*.txt")):
            shutil.copyfile(ofl_file, font_licenses_dst / ofl_file.name)

        plist_data = build_info_plist(
            short_version=short_version,
            bundle_version=bundle_version,
            min_macos_version=args.min_macos_version,
        )
        with (bundle / "Contents/Info.plist").open("wb") as fh:
            plistlib.dump(plist_data, fh)

        if args.signing == "adhoc":
            sign_bundle_adhoc(bundle, work=work)
        else:
            sign_and_notarize_bundle(
                bundle,
                sign_identity=args.sign_identity.strip(),
                notary_profile=args.notary_profile.strip(),
                work=work,
            )

        staged_dmg = work / final_dmg.name
        create_dmg(bundle, staged_dmg, work)
        if args.signing == "developer-id":
            sign_and_notarize_dmg(
                staged_dmg,
                sign_identity=args.sign_identity.strip(),
                notary_profile=args.notary_profile.strip(),
            )

        if args.force:
            if final_app.exists() or final_app.is_symlink():
                if final_app.is_dir() and not final_app.is_symlink():
                    shutil.rmtree(final_app)
                else:
                    final_app.unlink()
            if final_dmg.exists() or final_dmg.is_symlink():
                final_dmg.unlink()

        bundle.rename(final_app)
        staged_dmg.rename(final_dmg)
        return final_app, final_dmg


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check-zero-jit",
        action="store_true",
        help="run the v1 zero-JIT cargo tree --locked firewall for fn64-shell and exit",
    )
    parser.add_argument(
        "--target",
        default=None,
        help=f"target triple for --check-zero-jit (default: {DEFAULT_MACOS_TARGET})",
    )
    parser.add_argument(
        "--binary",
        type=Path,
        default=None,
        help="portable arm64 fn64 executable to package",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=None,
        help="directory for fn64.app and the .dmg (must not contain per-game bundles)",
    )
    parser.add_argument(
        "--version",
        default=None,
        help="override CFBundleShortVersionString (defaults to Cargo.toml [workspace.package].version)",
    )
    parser.add_argument(
        "--build-version",
        default=None,
        help="override CFBundleVersion (defaults to --version / workspace version)",
    )
    parser.add_argument(
        "--min-macos-version",
        default=None,
        help=f"LSMinimumSystemVersion (default: {DEFAULT_MIN_MACOS})",
    )
    parser.add_argument(
        "--signing",
        choices=("adhoc", "developer-id"),
        default=None,
        help="adhoc (unsigned/local Apple silicon, default) or developer-id (sign, notarize, staple)",
    )
    parser.add_argument(
        "--sign-identity",
        default=None,
        help=(
            f"Developer ID Application signing identity, e.g. "
            f"'Developer ID Application: {PUBLISHER_NAME} (<TEAMID>)' "
            "(required with --signing developer-id)"
        ),
    )
    parser.add_argument(
        "--team-id",
        default=None,
        help="10-character Apple Developer Team ID (required with --signing developer-id)",
    )
    parser.add_argument(
        "--notary-profile",
        default=None,
        help="xcrun notarytool keychain profile name (required with --signing developer-id)",
    )
    parser.add_argument(
        "--icon-svg",
        type=Path,
        default=None,
        help="SVG source for fn64.icns (default: crates/fn64-shell/assets/fn64-app-icon.svg)",
    )
    parser.add_argument(
        "--icon-rgba",
        type=Path,
        default=None,
        help="256x256 raw RGBA fallback for fn64.icns",
    )
    parser.add_argument(
        "--expected-revision",
        default=None,
        help="expected 40-char git HEAD SHA stamped into FN64_AOT_CACHE_REVISION (defaults to git HEAD)",
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="replace existing fn64.app and .dmg in --output-dir",
    )
    args = parser.parse_args(argv)
    if args.check_zero_jit:
        conflicting = (
            args.binary is not None
            or args.output_dir is not None
            or args.version is not None
            or args.build_version is not None
            or args.min_macos_version is not None
            or args.signing is not None
            or args.sign_identity is not None
            or args.team_id is not None
            or args.notary_profile is not None
            or args.icon_svg is not None
            or args.icon_rgba is not None
            or args.expected_revision is not None
            or args.force
        )
        if conflicting:
            parser.error("--check-zero-jit cannot be combined with bundle packaging flags")
        if args.target is None:
            args.target = DEFAULT_MACOS_TARGET
        elif not args.target.strip():
            parser.error("--target must not be empty")
    else:
        if args.target is not None:
            parser.error("--target requires --check-zero-jit")
        if args.binary is None or args.output_dir is None:
            parser.error("--binary and --output-dir are required unless --check-zero-jit is passed")
        if args.min_macos_version is None:
            args.min_macos_version = DEFAULT_MIN_MACOS
        if args.signing is None:
            args.signing = "adhoc"
        if args.icon_svg is None:
            args.icon_svg = DEFAULT_ICON_SVG
        if args.icon_rgba is None:
            args.icon_rgba = DEFAULT_ICON_RGBA
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.check_zero_jit:
        try:
            graphs = verify_zero_jit_dependencies(target=args.target.strip())
        except ValueError as err:
            print(f"package-desktop-app: {err}", file=sys.stderr)
            return 2
        except (OSError, RuntimeError, subprocess.CalledProcessError) as err:
            print(f"package-desktop-app: {err}", file=sys.stderr)
            return 1
        all_crates = sorted(set(graphs["default"]) | set(graphs["all-features"]))
        print(
            json.dumps(
                {
                    "package": "fn64-shell",
                    "target": args.target.strip(),
                    "default_crate_count": len(graphs["default"]),
                    "all_features_crate_count": len(graphs["all-features"]),
                    "crate_count": len(all_crates),
                    "jit_violations": [],
                }
            )
        )
        return 0

    if sys.platform != "darwin":
        print("package-desktop-app: macOS is required to build fn64.app and .dmg", file=sys.stderr)
        return 1
    try:
        app_path, dmg_path = package_desktop_app(args)
    except ValueError as err:
        print(f"package-desktop-app: {err}", file=sys.stderr)
        return 2
    except (OSError, RuntimeError, subprocess.CalledProcessError) as err:
        print(f"package-desktop-app: {err}", file=sys.stderr)
        return 1

    print(
        json.dumps(
            {
                "app": str(app_path),
                "dmg": str(dmg_path),
                "publisher": PUBLISHER_NAME,
                "copyright": HUMAN_READABLE_COPYRIGHT,
            }
        )
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
