#!/usr/bin/env python3
"""Stage, audit and zip the unsigned, content-free Windows x64 desktop shell."""

from __future__ import annotations

import argparse
import importlib.util
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parent.parent
FILES = ("fn64.exe", "LICENSE-MIT", "LICENSE-APACHE")


def load_script(name: str):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {name}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


desktop = load_script("package-desktop-app")
audit = load_script("clean-ip-bundle-audit")


def check_pe(blob: bytes) -> None:
    # Microsoft PE Format, COFF Machine, PE32+ magic and Windows GUI Subsystem.
    if len(blob) < 64 or blob[:2] != b"MZ":
        raise ValueError("missing DOS header")
    pe = struct.unpack_from("<I", blob, 60)[0]
    optional = pe + 24
    if (blob[pe:pe + 6] != b"PE\0\0\x64\x86"
            or blob[optional:optional + 2] != b"\x0b\x02"
            or blob[optional + 68:optional + 70] != b"\x02\0"):
        raise ValueError("expected a Windows x64 GUI executable")


def check_build_info(executable: Path) -> None:
    result = subprocess.run(
        [str(executable), "--print-build-info"], check=True, capture_output=True, timeout=30,
    )
    try:
        info = desktop.validate_build_info_payload(result.stdout.decode("utf-8"))
    except ValueError:
        raise ValueError("invalid or game-linked desktop build") from None
    if any(key not in info or info[key] is not None for key in ("linked_title", "engine_revision")):
        raise ValueError("expected an unlinked build without a native engine revision")


def check_paths(stage: Path) -> None:
    if desktop.scan_bundle_for_host_paths(stage, home_dir=Path.home(), repo_root=ROOT):
        raise ValueError("builder host path in Windows staging directory")
    # Also catch wide strings, alternate separators, and other user profiles.
    roots = [str(p.resolve()).replace("\\", "/") for p in (ROOT, Path.home())]
    roots.extend(("/users/", "/home/"))
    for name in FILES:
        data = (stage / name).read_bytes().lower()
        for encoding in ("utf-8", "utf-16le"):
            normalized = data.replace("\\".encode(encoding), "/".encode(encoding))
            if any(root.encode(encoding).lower() in normalized for root in roots):
                raise ValueError(f"host path in {name}")


def package(binary: Path, output: Path, *, ci_preview: bool = False) -> None:
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as work:
        stage = Path(work) / "stage"
        stage.mkdir()
        executable = stage / FILES[0]
        shutil.copyfile(binary, executable)
        for name in FILES[1:]:
            shutil.copyfile(ROOT / name, stage / name)
        check_pe(executable.read_bytes())
        check_build_info(executable)
        clean, _ = audit.scan_content_free_bundle(stage, allowlist=frozenset(FILES), required=FILES)
        if not clean or set(stage.iterdir()) != {stage / name for name in FILES}:
            raise ValueError("unexpected or missing Windows package files")
        check_paths(stage)
        present, matches = desktop.scan_bundle_for_title_denylist(stage)
        if matches:
            raise ValueError("private title check failed")
        if not present:
            if not ci_preview or os.environ.get("GITHUB_ACTIONS") != "true":
                raise ValueError("missing private title denylist")
            print("::warning::Unsigned CI preview only. Private title denylist unavailable.")
        archive = Path(work) / "candidate.zip"
        with zipfile.ZipFile(archive, "x", compression=zipfile.ZIP_DEFLATED) as z:
            for name in FILES:
                z.write(stage / name, name)
        with zipfile.ZipFile(archive) as z:
            if tuple(z.namelist()) != FILES or any(z.read(n) != (stage / n).read_bytes() for n in FILES):
                raise ValueError("zip differs from audited stage")
        archive.replace(output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--ci-preview", action="store_true")
    args = parser.parse_args()
    package(args.binary.resolve(), args.output.resolve(), ci_preview=args.ci_preview)
