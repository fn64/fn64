#!/usr/bin/env python3
"""Build and install the fn64 desktop app and its native AOT engine from HEAD.

Cross-platform / Windows-first counterpart to scripts/install-desktop-app.sh
with zero bash dependency.

Usage:
  python scripts/install-desktop-app.py [--app PATH] [--data-dir PATH] [--allow-dirty]
  python scripts/install-desktop-app.py [PATH]

Defaults:
  Windows:
    --app      %USERPROFILE%\\fn64\\fn64.exe
    --data-dir %APPDATA%\\fn64 (or FN64_DATA_DIR)
  macOS:
    --app      ~/.local/bin/fn64
    --data-dir ~/Library/Application Support/fn64 (or FN64_DATA_DIR)
  Linux / other Unix:
    --app      ~/.local/bin/fn64
    --data-dir ${XDG_DATA_HOME:-~/.local/share}/fn64 (or FN64_DATA_DIR)
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent
UNIT_SEP = "\x1f"

SUPPORT_SCRIPTS = (
    "scripts/fn64-pack.py",
    "scripts/package-macos-game.py",
    "scripts/macos-game-launcher.m",
    "scripts/clean-ip-bundle-audit.py",
    "scripts/rom-content-audit-search.py",
)
FONT_LICENSES_DIR = Path("crates/fn64-ui/assets/fonts/LICENSES")


def exe_suffix(platform: str | None = None) -> str:
    plat = platform or sys.platform
    return ".exe" if plat.startswith("win") else ""


def default_data_dir(
    env: dict[str, str],
    *,
    platform: str | None = None,
    home: Path | None = None,
) -> Path:
    override = env.get("FN64_DATA_DIR")
    if override:
        return Path(override)
    plat = platform or sys.platform
    user_home = home or Path.home()
    if plat.startswith("win"):
        appdata = env.get("APPDATA")
        if appdata:
            return Path(appdata) / "fn64"
        return user_home / "AppData" / "Roaming" / "fn64"
    if plat == "darwin":
        return user_home / "Library" / "Application Support" / "fn64"
    xdg = env.get("XDG_DATA_HOME")
    if xdg:
        return Path(xdg) / "fn64"
    return user_home / ".local" / "share" / "fn64"


def default_app_path(
    env: dict[str, str],
    *,
    platform: str | None = None,
    home: Path | None = None,
) -> Path:
    plat = platform or sys.platform
    user_home = home or Path.home()
    if plat.startswith("win"):
        profile = env.get("USERPROFILE")
        base = Path(profile) if profile else user_home
        return base / "fn64" / "fn64.exe"
    return user_home / ".local" / "bin" / "fn64"


def parse_args(
    argv: list[str],
    env: dict[str, str] | None = None,
    *,
    platform: str | None = None,
    home: Path | None = None,
) -> argparse.Namespace:
    effective_env = env if env is not None else dict(os.environ)
    parser = argparse.ArgumentParser(
        prog="scripts/install-desktop-app.py",
        description="Build and install fn64 and its revision-pinned native AOT engine.",
    )
    parser.add_argument(
        "positional_app",
        nargs="?",
        help="Destination path for the fn64 executable (alternative to --app).",
    )
    parser.add_argument(
        "--app",
        dest="flag_app",
        help="Destination path for the fn64 executable.",
    )
    parser.add_argument(
        "--data-dir",
        help="Override the fn64 data directory (defaults to FN64_DATA_DIR or OS data dir).",
    )
    parser.add_argument(
        "--allow-dirty",
        action="store_true",
        help="Allow building from a dirty working tree (disables clean cache revision stamping).",
    )
    ns = parser.parse_args(argv)
    if ns.positional_app and ns.flag_app:
        parser.error("specify either positional APP or --app, not both")
    chosen_app = ns.flag_app or ns.positional_app
    ns.app = (
        Path(chosen_app)
        if chosen_app
        else default_app_path(effective_env, platform=platform, home=home)
    )
    ns.data_dir = (
        Path(ns.data_dir)
        if ns.data_dir
        else default_data_dir(effective_env, platform=platform, home=home)
    )
    return ns


def append_rustflags(env: dict[str, str], extra: list[str]) -> dict[str, str]:
    updated = dict(env)
    if "CARGO_ENCODED_RUSTFLAGS" in updated:
        raw = updated["CARGO_ENCODED_RUSTFLAGS"]
        flags = raw.split(UNIT_SEP) if raw else []
        flags.extend(extra)
        updated["CARGO_ENCODED_RUSTFLAGS"] = UNIT_SEP.join(flags)
    else:
        existing = updated.get("RUSTFLAGS", "").strip()
        parts = existing.split() if existing else []
        parts.extend(extra)
        updated["RUSTFLAGS"] = " ".join(parts)
    return updated


def find_generator_executable(jsonl_text: str) -> Path:
    found: list[str] = []
    for line in jsonl_text.splitlines():
        line = line.strip()
        if not line:
            continue
        msg = json.loads(line)
        if (
            msg.get("reason") == "compiler-artifact"
            and msg.get("target", {}).get("name") == "fn64-discover"
            and msg.get("executable")
        ):
            found.append(msg["executable"])
    if not found:
        raise RuntimeError(
            "generator.jsonl did not record a built fn64-discover executable"
        )
    return Path(found[-1])


def write_engine_manifest(
    engine_dir: Path,
    revision: str,
    toolchain_bin: Path,
    *,
    platform: str | None = None,
) -> Path:
    rustc_name = f"rustc{exe_suffix(platform)}"
    rustc_path = toolchain_bin / rustc_name
    if not rustc_path.is_file():
        raise RuntimeError(
            f"expected {rustc_name} in toolchain bin directory {toolchain_bin}"
        )
    payload = json.dumps(
        {"revision": revision, "toolchain_bin": str(toolchain_bin)}
    ) + "\n"
    tmp_path = engine_dir / "engine.json.tmp"
    manifest_path = engine_dir / "engine.json"
    tmp_path.write_text(payload, encoding="utf-8")
    os.replace(tmp_path, manifest_path)
    return manifest_path


def install_binary(
    src: Path, dst: Path, *, platform: str | None = None
) -> None:
    plat = platform or sys.platform
    dst.parent.mkdir(parents=True, exist_ok=True)
    staged = dst.with_name(dst.name + ".new")
    shutil.copy2(src, staged)
    if not plat.startswith("win"):
        mode = staged.stat().st_mode
        staged.chmod(mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH | 0o755)
    try:
        os.replace(staged, dst)
    except PermissionError:
        if not plat.startswith("win") or not dst.exists():
            raise
        # Windows blocks overwriting a running .exe in place, but NTFS allows
        # renaming the running image aside before moving the new binary in.
        aside = dst.with_name(f"{dst.name}.old")
        if aside.exists():
            try:
                aside.unlink()
            except OSError:
                pass
        os.replace(dst, aside)
        try:
            os.replace(staged, dst)
        except OSError:
            os.replace(aside, dst)
            raise
        try:
            aside.unlink()
        except OSError:
            pass


def copy_support_files(root: Path, engine_dir: Path) -> None:
    scripts_dst = engine_dir / "scripts"
    licenses_dst = engine_dir / FONT_LICENSES_DIR
    scripts_dst.mkdir(parents=True, exist_ok=True)
    licenses_dst.mkdir(parents=True, exist_ok=True)

    for rel in SUPPORT_SCRIPTS:
        src = root / rel
        if src.is_file():
            shutil.copy2(src, scripts_dst / src.name)

    src_licenses = root / FONT_LICENSES_DIR
    if src_licenses.is_dir():
        for entry in sorted(src_licenses.glob("OFL-*.txt")):
            if entry.is_file():
                shutil.copy2(entry, licenses_dst / entry.name)


def check_git_revision(root: Path, *, allow_dirty: bool) -> tuple[str, bool]:
    status = subprocess.run(
        ["git", "status", "--porcelain"],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
    )
    dirty = bool(status.stdout.strip())
    if dirty and not allow_dirty:
        raise SystemExit(
            "install-desktop-app: commit first; native games are bound to a clean revision"
        )
    rev = subprocess.run(
        ["git", "rev-parse", "--verify", "HEAD"],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    return rev, dirty


def query_toolchain_bin(env: dict[str, str]) -> Path:
    sysroot = subprocess.run(
        ["rustc", "--print", "sysroot"],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    return Path(sysroot) / "bin"


def run_gate_to_file(
    root: Path,
    gate_args: list[str],
    out_file: Path,
    env: dict[str, str],
) -> str:
    gate_script = root / "scripts" / "build-aot-gate.py"
    with out_file.open("wb") as handle:
        result = subprocess.run(
            [sys.executable, str(gate_script), *gate_args],
            cwd=root,
            env=env,
            stdout=handle,
            check=False,
        )
    if result.returncode != 0:
        raise RuntimeError(
            f"build-aot-gate.py {' '.join(gate_args)} failed with exit code {result.returncode}"
        )
    return out_file.read_text(encoding="utf-8")


def desktop_app_build_env(
    base_env: dict[str, str],
    *,
    root: Path,
    revision: str,
    dirty: bool,
) -> tuple[dict[str, str], Path]:
    target_root = Path(base_env.get("CARGO_TARGET_DIR") or (root / "target"))
    desktop_target = target_root / "desktop-app"
    env = append_rustflags(base_env, ["-Ctarget-cpu=native"])
    env["FN64_BUILD_SHA"] = revision
    env["FN64_AOT_CACHE_REVISION"] = "" if dirty else revision
    env["CARGO_TARGET_DIR"] = str(desktop_target)
    return env, desktop_target


def install_desktop_app(
    root: Path,
    app: Path,
    data_dir: Path,
    *,
    allow_dirty: bool = False,
    base_env: dict[str, str] | None = None,
    platform: str | None = None,
) -> tuple[Path, Path]:
    plat = platform or sys.platform
    suffix = exe_suffix(plat)
    env = dict(base_env if base_env is not None else os.environ)
    env.setdefault("FN64_BUILD_SLOT", "off")

    revision, dirty = check_git_revision(root, allow_dirty=allow_dirty)

    engine_root = data_dir / "aot-engine"
    engine_root.mkdir(parents=True, exist_ok=True)
    app.parent.mkdir(parents=True, exist_ok=True)
    engine = engine_root.resolve() / revision

    if not (engine / "engine.json").is_file():
        engine.mkdir(parents=True, exist_ok=True)
        generator_jsonl = run_gate_to_file(
            root, [], engine / "generator.jsonl", env
        )
        generator_exe = find_generator_executable(generator_jsonl)
        install_binary(
            generator_exe,
            engine / f"fn64-discover{suffix}",
            platform=plat,
        )

        shell_env = append_rustflags(env, ["-Ctarget-cpu=native"])
        shell_env["CARGO_TARGET_DIR"] = str(engine / "target")
        run_gate_to_file(root, ["--shell"], engine / "shell.jsonl", shell_env)

        toolchain_bin = query_toolchain_bin(env)
        write_engine_manifest(engine, revision, toolchain_bin, platform=plat)

    copy_support_files(root, engine)

    app_env, desktop_target = desktop_app_build_env(
        env, root=root, revision=revision, dirty=dirty
    )
    subprocess.run(
        [
            "cargo",
            "build",
            "--locked",
            "--release",
            "-p",
            "fn64-shell",
            "--bin",
            "fn64",
        ],
        cwd=root,
        env=app_env,
        check=True,
    )
    built_app = desktop_target / "release" / f"fn64{suffix}"
    install_binary(built_app, app, platform=plat)
    return app, engine


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    try:
        installed_app, engine = install_desktop_app(
            ROOT,
            args.app,
            args.data_dir,
            allow_dirty=args.allow_dirty,
        )
    except SystemExit as err:
        if isinstance(err.code, str):
            print(err.code, file=sys.stderr)
            return 2
        raise
    except (RuntimeError, subprocess.CalledProcessError) as err:
        print(f"install-desktop-app: {err}", file=sys.stderr)
        return 1

    print(f"installed {installed_app}")
    print(f"engine    {engine}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
