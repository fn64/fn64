#!/usr/bin/env python3
"""Build and install the fn64 desktop app and its native AOT engine from HEAD.

Cross-platform / Windows-first counterpart to scripts/install-desktop-app.sh
with zero bash dependency.

Usage:
  python scripts/install-desktop-app.py [--app PATH] [--data-dir PATH]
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
ENGINE_MANIFEST_SCHEMA_V2 = "fn64.aot-engine.v2"
DEFAULT_RLIB_DIR = "target/release/deps"
RLIB_DIR_CANDIDATES = (
    DEFAULT_RLIB_DIR,
    "target/release/build",
    "target/release",
)
LINKED_PATH_PREFIXES = ("native=", "all=", "dependency=", "crate=", "framework=")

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
        for flag in extra:
            if flag not in flags:
                flags.append(flag)
        updated["CARGO_ENCODED_RUSTFLAGS"] = UNIT_SEP.join(flags)
    else:
        existing = updated.get("RUSTFLAGS", "").strip()
        parts = existing.split() if existing else []
        for flag in extra:
            if flag not in parts:
                parts.append(flag)
        updated["RUSTFLAGS"] = " ".join(parts)
    return updated


def shell_rlib_build_env(
    base_env: dict[str, str],
    *,
    engine_dir: Path,
) -> dict[str, str]:
    env = append_rustflags(
        base_env, ["-Ctarget-cpu=native", "-Cembed-bitcode=no"]
    )
    env["CARGO_TARGET_DIR"] = str(engine_dir / "target")
    return env


def _validate_relative_engine_field(field: str, value: str) -> str:
    if not value or not value.strip() or "\0" in value:
        raise ValueError(f"invalid engine manifest `{field}`: {value!r}")
    if (
        value.startswith(("/", "\\"))
        or (len(value) >= 2 and value[0].isalpha() and value[1] == ":")
    ):
        raise ValueError(
            f"engine manifest `{field}` must be relative to engine_dir: {value!r}"
        )
    parts = [part for part in value.replace("\\", "/").split("/") if part not in ("", ".")]
    if not parts or any(part == ".." for part in parts):
        raise ValueError(
            f"engine manifest `{field}` rejects path traversal: {value!r}"
        )
    return "/".join(parts)


def _relativize_under(raw_path: str, base_dir: Path) -> str | None:
    if not raw_path:
        return None
    norm_raw = raw_path.replace("\\", "/")
    candidates = [str(base_dir).replace("\\", "/").rstrip("/")]
    resolved_base = str(base_dir.resolve()).replace("\\", "/").rstrip("/")
    if resolved_base not in candidates:
        candidates.append(resolved_base)
    raw_lower = norm_raw.lower()
    for prefix in candidates:
        prefix_slash = prefix + "/"
        if norm_raw.startswith(prefix_slash):
            rel = norm_raw[len(prefix_slash) :]
            if rel and ".." not in rel.split("/"):
                return rel
        elif raw_lower.startswith(prefix_slash.lower()):
            rel = norm_raw[len(prefix_slash) :]
            if rel and ".." not in rel.split("/"):
                return rel
    return None


def relativize_shell_jsonl(
    jsonl_path: Path,
    engine_dir: Path,
    repo_root: Path,
) -> None:
    """Rewrite engine-local artifact and repo manifest paths in shell.jsonl to relative paths."""
    lines = jsonl_path.read_text(encoding="utf-8").splitlines()
    rewritten: list[str] = []
    for line in lines:
        stripped = line.strip()
        if not stripped:
            continue
        msg = json.loads(stripped)
        if isinstance(msg, dict):
            manifest_path = msg.get("manifest_path")
            if isinstance(manifest_path, str):
                rel_manifest = _relativize_under(manifest_path, repo_root)
                if rel_manifest is not None:
                    msg["manifest_path"] = rel_manifest
            filenames = msg.get("filenames")
            if isinstance(filenames, list):
                msg["filenames"] = [
                    (_relativize_under(item, engine_dir) or item)
                    if isinstance(item, str)
                    else item
                    for item in filenames
                ]
            linked_paths = msg.get("linked_paths")
            if isinstance(linked_paths, list):
                new_linked: list[object] = []
                for item in linked_paths:
                    if not isinstance(item, str):
                        new_linked.append(item)
                        continue
                    prefix = ""
                    raw = item
                    for tag in LINKED_PATH_PREFIXES:
                        if item.startswith(tag):
                            prefix = tag
                            raw = item[len(tag) :]
                            break
                    rel_linked = _relativize_under(raw, engine_dir)
                    new_linked.append(
                        f"{prefix}{rel_linked}" if rel_linked is not None else item
                    )
                msg["linked_paths"] = new_linked
        rewritten.append(json.dumps(msg))
    tmp_path = jsonl_path.with_name(jsonl_path.name + ".tmp")
    tmp_path.write_text("\n".join(rewritten) + ("\n" if rewritten else ""), encoding="utf-8")
    os.replace(tmp_path, jsonl_path)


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


def _verify_contained_dir(engine_dir: Path, rel_path: str, field: str) -> Path:
    base = engine_dir.resolve()
    candidate = engine_dir / rel_path
    if not candidate.is_dir():
        raise RuntimeError(
            f"native engine `{field}` directory missing at {candidate}"
        )
    resolved = candidate.resolve()
    if resolved != base and base not in resolved.parents:
        raise RuntimeError(
            f"native engine `{field}` escapes engine_dir via link: {candidate}"
        )
    return resolved


def _rlib_dir_bucket(rel_rlib_file: str) -> str | None:
    parts = rel_rlib_file.split("/")[:-1]
    if not parts:
        return None
    # Cargo 1.100+ writes crate rlibs under target/[<triple>/]<profile>/build/<crate>/<hash>/out/*.rlib;
    # collapse per-crate subdirectories back to the shared build or deps directory.
    for idx in range(len(parts) - 1):
        if parts[idx] in ("release", "debug") and parts[idx + 1] in ("deps", "build"):
            return "/".join(parts[: idx + 2])
    return "/".join(parts)


def _common_dir_prefix(rel_dirs: list[str]) -> str | None:
    split_dirs = [entry.split("/") for entry in rel_dirs]
    common: list[str] = []
    for segs in zip(*split_dirs):
        if len(set(segs)) != 1:
            break
        common.append(segs[0])
    return "/".join(common) if common else None


def detect_rlib_dir(
    engine_dir: Path,
    shell_jsonl: Path | None = None,
) -> str:
    """Detect the most specific existing engine-relative directory containing .rlib artifacts."""
    jsonl_path = shell_jsonl if shell_jsonl is not None else (engine_dir / "shell.jsonl")
    discovered: list[str] = []
    if jsonl_path.is_file():
        for line in jsonl_path.read_text(encoding="utf-8").splitlines():
            stripped = line.strip()
            if not stripped:
                continue
            try:
                msg = json.loads(stripped)
            except json.JSONDecodeError:
                continue
            if not isinstance(msg, dict) or msg.get("reason") != "compiler-artifact":
                continue
            filenames = msg.get("filenames")
            if not isinstance(filenames, list):
                continue
            for item in filenames:
                if not isinstance(item, str) or not item.lower().endswith(".rlib"):
                    continue
                rel = _relativize_under(item, engine_dir)
                candidate_rel = rel if rel is not None else item
                try:
                    norm_rel = _validate_relative_engine_field("rlib_dir", candidate_rel)
                except ValueError:
                    continue
                bucket = _rlib_dir_bucket(norm_rel)
                if bucket is None or bucket in discovered:
                    continue
                try:
                    _verify_contained_dir(engine_dir, bucket, "rlib_dir")
                except RuntimeError:
                    continue
                discovered.append(bucket)

    if discovered:
        for preferred in ("target/release/deps", "target/release/build"):
            if preferred in discovered:
                return preferred
        # Drop strict ancestors (e.g. target/<triple>/release when
        # target/<triple>/release/build is also present from the uplifted root rlib).
        specific = [
            entry
            for entry in discovered
            if not any(
                other != entry and other.startswith(entry + "/")
                for other in discovered
            )
        ]
        if len(specific) == 1:
            return specific[0]
        common = _common_dir_prefix(specific)
        if common is not None:
            try:
                _verify_contained_dir(engine_dir, common, "rlib_dir")
                return common
            except RuntimeError:
                pass
        return specific[0]

    for candidate in RLIB_DIR_CANDIDATES:
        try:
            _verify_contained_dir(engine_dir, candidate, "rlib_dir")
            return candidate
        except RuntimeError:
            continue

    raise RuntimeError(
        f"could not locate an existing native engine rlib_dir under {engine_dir} "
        f"(checked {jsonl_path.name} and {', '.join(RLIB_DIR_CANDIDATES)})"
    )


def write_engine_manifest(
    engine_dir: Path,
    revision: str,
    toolchain_bin: Path | None = None,
    *,
    toolchain_root: Path | None = None,
    discover_bin: str | None = None,
    shell_jsonl: str = "shell.jsonl",
    rlib_dir: str | None = None,
    platform: str | None = None,
) -> Path:
    rustc_name = f"rustc{exe_suffix(platform)}"
    effective_root = toolchain_root
    if toolchain_bin is not None:
        rustc_path = toolchain_bin / rustc_name
        if not rustc_path.is_file():
            raise RuntimeError(
                f"expected {rustc_name} in toolchain bin directory {toolchain_bin}"
            )
        if effective_root is None and toolchain_bin.name.lower() == "bin":
            effective_root = toolchain_bin.parent
    elif effective_root is not None:
        rustc_path = effective_root / "bin" / rustc_name
        if not rustc_path.is_file():
            raise RuntimeError(
                f"expected {rustc_name} in toolchain root {effective_root}"
            )

    rel_discover = _validate_relative_engine_field(
        "discover_bin",
        discover_bin if discover_bin is not None else f"fn64-discover{exe_suffix(platform)}",
    )
    rel_shell = _validate_relative_engine_field("shell_jsonl", shell_jsonl)
    resolved_rlib = (
        detect_rlib_dir(engine_dir, engine_dir / rel_shell)
        if rlib_dir is None
        else rlib_dir
    )
    rel_rlib = _validate_relative_engine_field("rlib_dir", resolved_rlib)
    _verify_contained_dir(engine_dir, rel_rlib, "rlib_dir")

    manifest_obj: dict[str, object] = {
        "schema": ENGINE_MANIFEST_SCHEMA_V2,
        "revision": revision,
        "discover_bin": rel_discover,
        "shell_jsonl": rel_shell,
        "rlib_dir": rel_rlib,
        "toolchain_root": str(effective_root) if effective_root is not None else None,
        "toolchain_bin": str(toolchain_bin) if toolchain_bin is not None else None,
    }
    payload = json.dumps(manifest_obj) + "\n"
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
        aside = dst.with_name(f"{dst.name}.old.{os.getpid()}")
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
        if not src.is_file():
            raise RuntimeError(f"missing required support file: {src}")
        shutil.copy2(src, scripts_dst / src.name)

    src_licenses = root / FONT_LICENSES_DIR
    if not src_licenses.is_dir():
        raise RuntimeError(f"missing required font licenses directory: {src_licenses}")
    license_files = [
        entry for entry in sorted(src_licenses.glob("OFL-*.txt")) if entry.is_file()
    ]
    if not license_files:
        raise RuntimeError(f"no OFL-*.txt license files found in {src_licenses}")
    for entry in license_files:
        shutil.copy2(entry, licenses_dst / entry.name)


def check_git_revision(root: Path) -> str:
    status = subprocess.run(
        ["git", "status", "--porcelain"],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
    )
    if status.stdout.strip():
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
    return rev


def query_toolchain_bin(root: Path, env: dict[str, str]) -> Path:
    sysroot = subprocess.run(
        ["rustc", "--print", "sysroot"],
        cwd=root,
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
) -> tuple[dict[str, str], Path]:
    target_root = Path(base_env.get("CARGO_TARGET_DIR") or (root / "target"))
    desktop_target = target_root / "desktop-app"
    env = append_rustflags(base_env, ["-Ctarget-cpu=native"])
    env["FN64_BUILD_SHA"] = revision
    env["FN64_AOT_CACHE_REVISION"] = revision
    env["CARGO_TARGET_DIR"] = str(desktop_target)
    return env, desktop_target


def install_desktop_app(
    root: Path,
    app: Path,
    data_dir: Path,
    *,
    base_env: dict[str, str] | None = None,
    platform: str | None = None,
) -> tuple[Path, Path]:
    plat = platform or sys.platform
    suffix = exe_suffix(plat)
    env = dict(base_env if base_env is not None else os.environ)
    env.setdefault("FN64_BUILD_SLOT", "off")

    revision = check_git_revision(root)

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

        shell_env = shell_rlib_build_env(env, engine_dir=engine)
        run_gate_to_file(root, ["--shell"], engine / "shell.jsonl", shell_env)
        relativize_shell_jsonl(engine / "shell.jsonl", engine, root)

        rlib_dir = detect_rlib_dir(engine, engine / "shell.jsonl")
        toolchain_bin = query_toolchain_bin(root, env)
        write_engine_manifest(
            engine,
            revision,
            toolchain_bin,
            toolchain_root=toolchain_bin.parent,
            rlib_dir=rlib_dir,
            platform=plat,
        )

    copy_support_files(root, engine)

    app_env, desktop_target = desktop_app_build_env(
        env, root=root, revision=revision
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
