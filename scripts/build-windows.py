#!/usr/bin/env python3
"""Build the unlinked Windows preview with remapped Rust and native source paths."""

import argparse
from collections.abc import Callable
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys

TARGET = "x86_64-pc-windows-msvc"
ROOT = Path(__file__).resolve().parent.parent
REVISION_RE = re.compile(r"^[0-9a-f]{40}$")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="scripts/build-windows.py",
        description="Build the unlinked Windows preview with remapped paths and HEAD revision stamp.",
    )
    parser.add_argument(
        "--allow-dirty",
        action="store_true",
        help="Allow stamping HEAD from a dirty working tree (disallowed for releases).",
    )
    return parser.parse_args(argv)


def git_head_revision(root: Path | None = None, *, allow_dirty: bool = False) -> str:
    """Return the exact 40-char lowercase hex git HEAD commit SHA.

    Refuses a dirty working tree unless `allow_dirty=True`, matching
    `install-desktop-app.py` and `release-desktop.sh` clean-revision discipline.
    """
    repo = root if root is not None else ROOT
    if not allow_dirty:
        status = subprocess.check_output(
            ["git", "status", "--porcelain"],
            cwd=repo,
            text=True,
        )
        if status.strip():
            raise RuntimeError(
                "build-windows: refusing dirty checkout; commit or clean working tree first "
                "(or pass --allow-dirty for local testing)"
            )
    rev = subprocess.check_output(
        ["git", "rev-parse", "--verify", "HEAD"],
        cwd=repo,
        text=True,
    ).strip()
    if not REVISION_RE.fullmatch(rev):
        raise ValueError(f"invalid git HEAD revision: {rev!r}")
    return rev


def short_path(path: str) -> str:
    """Use the same 8.3 spelling as aws-lc-sys's Windows manifest and output directories."""
    if os.name != "nt":
        return path
    return _windows_short_path(path, _get_short_path)


def _windows_short_path(path: str, resolve: Callable[[str], str]) -> str:
    # Cargo may not have created target or its cache directories yet.
    source = Path(path)
    for ancestor in (source, *source.parents):
        try:
            ancestor.stat()
            alias = resolve(path if ancestor == source else str(ancestor))
        except FileNotFoundError:
            continue
        return os.path.join(alias, *source.relative_to(ancestor).parts)
    return path


def _get_short_path(path: str) -> str:
    import ctypes
    from ctypes import wintypes

    get_short = ctypes.WinDLL("kernel32", use_last_error=True).GetShortPathNameW
    get_short.argtypes = (wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD)
    get_short.restype = wintypes.DWORD
    size = get_short(path, None, 0)
    if not size:
        raise ctypes.WinError(ctypes.get_last_error())
    buffer = ctypes.create_unicode_buffer(size)
    written = get_short(path, buffer, size)
    if not written:
        raise ctypes.WinError(ctypes.get_last_error())
    if written >= size:
        raise RuntimeError("GetShortPathNameW failed to fill the release path buffer")
    return buffer.value


def release_environment(
    revision: str | None = None,
    *,
    allow_dirty: bool = False,
) -> dict[str, str]:
    env = os.environ.copy()
    for key in (
        "RUSTFLAGS", "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS",
        "CFLAGS", "CXXFLAGS", "FN64_AOT_CACHE_REVISION", "FN64_BUILD_SHA",
        "RECOMPILED_DIR", "RECOMP_H_DIR", "ROM", "FN64_RECOMP",
        "FN64_APP_TITLE", "FN64_BOOT_CONTEXT",
    ):
        env.pop(key, None)

    rev = revision if revision is not None else git_head_revision(allow_dirty=allow_dirty)
    if not REVISION_RE.fullmatch(rev):
        raise ValueError(f"invalid release revision {rev!r}: expected 40-char lowercase hex SHA")
    env["FN64_BUILD_SHA"] = rev
    env["FN64_AOT_CACHE_REVISION"] = rev

    home = Path.home()
    roots = [
        (str(home), "/builder"),
        (env.get("CARGO_HOME") or str(home / ".cargo"), "/cargo"),
        (env.get("RUSTUP_HOME") or str(home / ".rustup"), "/rustup"),
        (str(ROOT), "/src"),
        (str(ROOT / "target"), "/target"),
    ]
    # The API can return the long form unchanged on volumes without short names.
    mappings = dict.fromkeys(
        (alias, dest) for root, dest in roots for alias in (root, short_path(root))
    )
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join([
        "-Ctarget-feature=+crt-static",
        "-Clink-arg=/PDBALTPATH:%_PDB%",
        *(f"--remap-path-prefix={root}={dest}" for root, dest in mappings),
    ])

    # aws-lc-sys passes absolute filenames to cc. rustc's remaps cannot reach
    # __FILE__, and clang-cl matches the source argument's literal separators.
    flags = shlex.join(
        f"/clang:-ffile-prefix-map={prefix}={dest}"
        for root, dest in mappings
        for prefix in (root.replace("/", "\\"), root.replace("\\", "/"))
    )
    env["CC_SHELL_ESCAPED_FLAGS"] = "1"
    env["CC_x86_64_pc_windows_msvc"] = env["CXX_x86_64_pc_windows_msvc"] = "clang-cl"
    env["CFLAGS_x86_64_pc_windows_msvc"] = env["CXXFLAGS_x86_64_pc_windows_msvc"] = flags
    return env


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        env = release_environment(allow_dirty=args.allow_dirty)
    except RuntimeError as err:
        print(str(err), file=sys.stderr)
        return 2
    subprocess.run(
        ["cargo", "build", "--locked", "--release", "--target", TARGET, "-p", "fn64-shell", "--bin", "fn64"],
        cwd=ROOT, env=env, check=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
