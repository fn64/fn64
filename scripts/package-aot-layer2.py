#!/usr/bin/env python3
"""Deterministic Layer 2 Rust compiler toolchain packager, manifest builder, and verifier.

Independently versioned per rust-toolchain.toml pin (e.g. 1.100.0) so users never
re-download the compiler toolchain on fn64 app updates.

Produces verifiable .tar.zst packs matching setup_plan.rs's
`toolchains/rustc-<ver>-<target_triple>/` layout:
  - toolchain-1.100.0-windows-gnullvm.tar.zst  (rustc + rust-std + lld + minimal mingw-w64 UCRT stubs)
  - toolchain-1.100.0-windows-msvc.tar.zst     (rustc + rust-std for MSVC SDK hosts)
  - toolchain-1.100.0-macos-arm64.tar.zst      (rustc + rust-std for Apple silicon)
  - toolchain-1.100.0-linux-x64.tar.zst        (rustc + rust-std for x86_64 Linux)

Plus machine-readable manifest & SHA-256 sidecar consumed by the in-app installer:
  - toolchain-1.100.0-manifest.json (schema: fn64.aot-toolchain-packs.v1)
  - toolchain-1.100.0-manifest.sha256

Subcommands:
  stage-sysroot  Stage a minimal, clean-IP Layer 2 directory from a verified rustc sysroot.
  pack           Audit and pack a staged Layer 2 tree into a deterministic .tar.zst + .sha256.
  manifest       Verify packed Layer 2 archives and emit toolchain-<ver>-manifest.json + .sha256.
  verify         Fast archive/manifest verifier (SHA-256, traversal/symlinks, layout, notices, pin).
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import aot_pack_common as common  # noqa: E402

ROOT = common.ROOT
LAYER2_PACK_MANIFEST_SCHEMA = "fn64.aot-toolchain-packs.v1"
LAYER2_ARCHIVE_RE = re.compile(
    r"^toolchain-(\d+\.\d+\.\d+)-(windows-gnullvm|windows-msvc|macos-arm64|linux-x64)\.tar\.zst$"
)
RUSTC_VERSION_RE = re.compile(r"^rustc\s+(\d+\.\d+\.\d+(?:-[^\s]+)?)\b")

# Minimal Windows bin entries copied from a rustc sysroot (never cargo/clippy/rustfmt/rustdoc).
WINDOWS_ALLOWED_BIN_EXES = frozenset({
    "rustc.exe",
    "rust-lld.exe",
    "lld.exe",
    "ld.lld.exe",
    "lld-link.exe",
    "clang.exe",
    "llvm-ar.exe",
    "llvm-objcopy.exe",
})
UNIX_ALLOWED_BIN_EXES = frozenset({
    "rustc",
    "rust-lld",
    "lld",
    "ld.lld",
    "clang",
    "llvm-ar",
    "llvm-objcopy",
})

# Required ZPL-2.1 mingw-w64 UCRT Win32 import stubs beyond Rust 1.100.0's
# minimal `rust-mingw` set (11 core archives). Audited from `fn64-shell-play`
# and its transitive Windows dependency graph (wgpu DX12/GL, winit, gilrs, cpal,
# aws-lc-sys, getrandom, find-msvc-tools, glutin_wgl_sys, windows-sys).
# Must stay in 1:1 lockstep with `setup_plan.rs::WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS`.
WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS = (
    "libadvapi32.a",
    "libbcrypt.a",
    "libcfgmgr32.a",
    "libcomdlg32.a",
    "libcrypt32.a",
    "libd3d12.a",
    "libd3dcompiler_47.a",
    "libdwmapi.a",
    "libdxgi.a",
    "libdxguid.a",
    "libgdi32.a",
    "libhid.a",
    "libimm32.a",
    "libole32.a",
    "liboleaut32.a",
    "libopengl32.a",
    "libpropsys.a",
    "libsecur32.a",
    "libsetupapi.a",
    "libshcore.a",
    "libshell32.a",
    "libucrt.a",
    "libucrtbase.a",
    "libuuid.a",
    "libuxtheme.a",
    "libversion.a",
    "libwinmm.a",
)

# Additional permissive ZPL-2.1 / LLVM-exception Win32 import stubs staged when
# present in `--mingw-lib-dir` (copied strictly by explicit allowlist; never
# copies `.dll`, `.exe`, Windows SDK `.lib`, or GPL `libgcc*`/`libstdc++*`).
WINDOWS_GNULLVM_OPTIONAL_WIN32_STUBS = (
    "libbcryptprimitives.a",
    "libclang_rt.builtins-x86_64.a",
    "libclang_rt.builtins.a",
    "libcombase.a",
    "libcomctl32.a",
    "libd2d1.a",
    "libd3d11.a",
    "libdwrite.a",
    "libiphlpapi.a",
    "libmmdevapi.a",
    "libmswsock.a",
    "libncrypt.a",
    "libnetapi32.a",
    "libpowrprof.a",
    "libpsapi.a",
    "librpcrt4.a",
    "libshlwapi.a",
    "libwinhttp.a",
    "libwintrust.a",
    "libwtsapi32.a",
    "libxinput.a",
    "libxinput1_4.a",
)

audit = common.load_sibling_script("clean-ip-bundle-audit")


def layer2_archive_name(rustc_version: str, pack_id: str) -> str:
    if not common.EXACT_SEMVER_RE.fullmatch(rustc_version):
        raise ValueError(f"invalid rustc_version {rustc_version!r}")
    common.get_target(pack_id)
    return f"toolchain-{rustc_version}-{pack_id}.tar.zst"


def layer2_extract_subdir(rustc_version: str, target: common.PackTarget) -> str:
    if not common.EXACT_SEMVER_RE.fullmatch(rustc_version):
        raise ValueError(f"invalid rustc_version {rustc_version!r}")
    return f"toolchains/rustc-{rustc_version}-{target.target_triple}"


def layer2_manifest_name(rustc_version: str) -> str:
    if not common.EXACT_SEMVER_RE.fullmatch(rustc_version):
        raise ValueError(f"invalid rustc_version {rustc_version!r}")
    return f"toolchain-{rustc_version}-manifest.json"


def layer2_manifest_sha256_name(rustc_version: str) -> str:
    if not common.EXACT_SEMVER_RE.fullmatch(rustc_version):
        raise ValueError(f"invalid rustc_version {rustc_version!r}")
    return f"toolchain-{rustc_version}-manifest.sha256"


def rustc_relpath_for(target: common.PackTarget) -> str:
    return f"bin/rustc{target.exe_suffix}"


def _windows_gnullvm_lld_candidates(target_triple: str) -> tuple[str, ...]:
    """Mirror setup_plan.rs::probe_windows_gnullvm_bundled_linker lld_candidates."""
    return (
        f"lib/rustlib/{target_triple}/bin/rust-lld.exe",
        "bin/rust-lld.exe",
        "bin/lld.exe",
        f"lib/rustlib/{target_triple}/bin/gcc-ld/ld.lld.exe",
    )


def _windows_gnullvm_stub_candidates(target_triple: str) -> tuple[str, ...]:
    """Canonical self-contained CRT startup object searched by `rustc -C link-self-contained=yes`."""
    return (f"lib/rustlib/{target_triple}/lib/self-contained/crt2.o",)


def _windows_gnullvm_stub_search_dirs(target_triple: str) -> tuple[str, ...]:
    """Canonical linker-reachable directory searched by `rustc -C link-self-contained=yes`."""
    return (f"lib/rustlib/{target_triple}/lib/self-contained",)


def missing_windows_gnullvm_win32_stubs(target_triple: str, rel_files: set[str]) -> list[str]:
    """Return any required ZPL-2.1 Win32 .a import stubs missing from self-contained dirs."""
    search_dirs = _windows_gnullvm_stub_search_dirs(target_triple)
    missing: list[str] = []
    for stub in WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS:
        if not any(f"{prefix}/{stub}" in rel_files for prefix in search_dirs):
            missing.append(stub)
    return missing


def validate_layer2_layout(target: common.PackTarget, rel_files: set[str]) -> None:
    """Verify staged/archived Layer 2 pack matches setup_plan.rs expectations."""
    rustc_rel = rustc_relpath_for(target)
    if rustc_rel not in rel_files:
        raise ValueError(f"Layer 2 pack for {target.pack_id} missing {rustc_rel!r}")

    std_lib_prefix = f"lib/rustlib/{target.target_triple}/lib/"
    rlibs = [p for p in rel_files if p.startswith(std_lib_prefix) and p.endswith(".rlib")]
    if not rlibs:
        raise ValueError(
            f"Layer 2 pack for {target.pack_id} missing rust-std .rlib files under {std_lib_prefix!r}"
        )

    if target.bundles_linker:
        lld_candidates = _windows_gnullvm_lld_candidates(target.target_triple)
        if not any(path in rel_files for path in lld_candidates):
            raise ValueError(
                f"windows-gnullvm Layer 2 pack missing bundled lld linker "
                f"(expected one of: {', '.join(lld_candidates)})"
            )
        stub_candidates = _windows_gnullvm_stub_candidates(target.target_triple)
        if not any(path in rel_files for path in stub_candidates):
            raise ValueError(
                f"windows-gnullvm Layer 2 pack missing minimal mingw-w64 UCRT link stubs "
                f"(expected one of: {', '.join(stub_candidates)})"
            )
        missing_win32 = missing_windows_gnullvm_win32_stubs(target.target_triple, rel_files)
        if missing_win32:
            raise ValueError(
                f"windows-gnullvm Layer 2 pack missing {len(missing_win32)} required Win32 "
                f"mingw-w64 import stub(s) under lib/rustlib/{target.target_triple}/lib/self-contained/: "
                + ", ".join(missing_win32[:10])
                + ("..." if len(missing_win32) > 10 else "")
            )


def _verify_live_rustc_version(rustc_bin: Path, expected_version: str) -> str:
    env = dict(os.environ)
    env["RUSTUP_AUTO_INSTALL"] = "0"
    res = subprocess.run(
        [str(rustc_bin), "--version"],
        env=env,
        capture_output=True,
        text=True,
        check=False,
        timeout=30,
    )
    if res.returncode != 0:
        raise RuntimeError(
            f"failed to execute {rustc_bin} --version (exit {res.returncode}): {res.stderr.strip()}"
        )
    line = next((l.strip() for l in res.stdout.splitlines() if l.strip()), "")
    match = RUSTC_VERSION_RE.match(line)
    if match is None:
        raise ValueError(f"unrecognized rustc --version output: {line!r}")
    detected = match.group(1)
    if detected != expected_version:
        raise ValueError(
            f"sysroot rustc version {detected!r} does not match pinned {expected_version!r}"
        )
    return line


def _copy_file_no_symlink(src: Path, dst: Path) -> None:
    if src.is_symlink():
        # Dereference only if the caller explicitly stages from a sysroot that uses
        # regular symlinks to real files, never creating symlinks in the staged output.
        resolved = src.resolve(strict=True)
        if not resolved.is_file():
            raise ValueError(f"symlink does not resolve to regular file: {src}")
        src = resolved
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(src, dst)


def _copy_tree_filtered(src_root: Path, dst_root: Path) -> None:
    if not src_root.is_dir():
        return
    for dirpath, dirnames, filenames in os.walk(src_root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        current = Path(dirpath)
        rel_dir = current.relative_to(src_root)
        for name in filenames:
            src_file = current / name
            if src_file.is_symlink():
                if not src_file.exists():
                    continue
                resolved = src_file.resolve()
                if not resolved.is_file():
                    continue
                src_file = resolved
            if not src_file.is_file():
                continue
            dst_file = dst_root / rel_dir / name
            _copy_file_no_symlink(src_file, dst_file)


def _stage_mingw_win32_import_stubs(
    mingw_lib_dir: Path,
    self_contained_dir: Path,
) -> list[str]:
    """Copy strictly allowlisted ZPL-2.1 mingw-w64 Win32 .a stubs into self-contained/.

    Skips files already bundled by rust-mingw and never copies .dll, .exe,
    proprietary Windows SDK .lib files, or GPL libgcc*/libstdc++* archives.
    """
    src_dir = mingw_lib_dir.resolve()
    if not src_dir.is_dir():
        raise FileNotFoundError(f"mingw_lib_dir does not exist: {mingw_lib_dir}")

    # Build case-insensitive lookup of regular `.a` files in mingw_lib_dir.
    available: dict[str, Path] = {}
    for entry in sorted(src_dir.iterdir(), key=lambda p: p.name.lower()):
        if entry.is_dir():
            continue
        lower = entry.name.lower()
        if not lower.endswith(".a"):
            continue
        if audit._check_aot_toolchain_file(f"lib/{entry.name}"):
            continue
        available[lower] = entry

    self_contained_dir.mkdir(parents=True, exist_ok=True)
    copied: list[str] = []
    allowlist = (*WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS, *WINDOWS_GNULLVM_OPTIONAL_WIN32_STUBS)
    for stub_name in allowlist:
        dst = self_contained_dir / stub_name
        if dst.is_file():
            continue
        src = available.get(stub_name.lower())
        if src is None:
            continue
        _copy_file_no_symlink(src, dst)
        copied.append(stub_name)
    return copied


def stage_sysroot_layer2(
    sysroot_dir: Path,
    stage_dir: Path,
    *,
    pack_id: str,
    rustc_version: str | None = None,
    mingw_lib_dir: Path | None = None,
    extra_stubs_dir: Path | None = None,
    repo_root: Path = ROOT,
    verify_rustc_binary: bool = True,
) -> Path:
    """Stage a minimal, clean-IP Layer 2 compiler directory from a rustc sysroot."""
    target = common.get_target(pack_id)
    pinned_version = rustc_version or common.read_pinned_rustc_version(repo_root)
    if not common.EXACT_SEMVER_RE.fullmatch(pinned_version):
        raise ValueError(f"invalid rustc_version {pinned_version!r}")

    sysroot = sysroot_dir.resolve()
    rustc_src = sysroot / rustc_relpath_for(target)
    if not rustc_src.is_file():
        raise FileNotFoundError(f"expected rustc binary in sysroot: {rustc_src}")

    if verify_rustc_binary:
        _verify_live_rustc_version(rustc_src, pinned_version)

    if stage_dir.exists():
        shutil.rmtree(stage_dir)
    stage_dir.mkdir(parents=True, exist_ok=True)
    stage = stage_dir.resolve()

    # 1. Stage minimal bin/ (rustc + compiler runtime DLLs on Windows + bundled lld tools).
    sysroot_bin = sysroot / "bin"
    if sysroot_bin.is_dir():
        allowed_bins = (
            WINDOWS_ALLOWED_BIN_EXES if target.os_name == "windows" else UNIX_ALLOWED_BIN_EXES
        )
        for entry in sorted(sysroot_bin.iterdir(), key=lambda p: p.name):
            name_lower = entry.name.lower()
            if entry.is_dir():
                continue
            if name_lower in allowed_bins:
                _copy_file_no_symlink(entry, stage / "bin" / entry.name)
            elif target.os_name == "windows" and name_lower.endswith(".dll"):
                # Compiler shared libraries (rustc_driver-*.dll, LLVM*.dll, std-*.dll).
                # Skip any forbidden MSVC runtime DLLs (clean-IP audit also enforces this).
                if name_lower not in audit.FORBIDDEN_MSVC_SDK_BASENAMES:
                    _copy_file_no_symlink(entry, stage / "bin" / entry.name)

    # 2. Stage compiler shared libraries in lib/ (macOS .dylib, Linux .so*).
    sysroot_lib = sysroot / "lib"
    if sysroot_lib.is_dir():
        for entry in sorted(sysroot_lib.iterdir(), key=lambda p: p.name):
            if entry.is_dir():
                continue
            name = entry.name
            if name.endswith(".dylib") or ".so" in name or name.endswith(".dll"):
                _copy_file_no_symlink(entry, stage / "lib" / name)

    # 3. Stage lib/rustlib/<target_triple>/ (rust-std, rust-lld, gcc-ld/ld.lld, self-contained stubs).
    rustlib_target_src = sysroot / "lib" / "rustlib" / target.target_triple
    if not rustlib_target_src.is_dir():
        raise FileNotFoundError(
            f"sysroot missing target rustlib directory: {rustlib_target_src}"
        )
    _copy_tree_filtered(
        rustlib_target_src,
        stage / "lib" / "rustlib" / target.target_triple,
    )

    # 4. Stage allowlisted ZPL-2.1 mingw-w64 Win32 .a import stubs into self-contained/.
    if mingw_lib_dir is not None:
        if not target.bundles_linker:
            raise ValueError(f"--mingw-lib-dir is only valid for windows-gnullvm (got {pack_id!r})")
        _stage_mingw_win32_import_stubs(
            mingw_lib_dir,
            stage / "lib" / "rustlib" / target.target_triple / "lib" / "self-contained",
        )

    # 4b. Optionally merge extra staged layout files for windows-gnullvm.
    if extra_stubs_dir is not None:
        if not extra_stubs_dir.is_dir():
            raise FileNotFoundError(f"extra_stubs_dir does not exist: {extra_stubs_dir}")
        _copy_tree_filtered(extra_stubs_dir, stage)

    # 5. Copy repo-standard THIRD-PARTY-NOTICES.txt + MIT/Apache licenses to pack root.
    for rel in ("THIRD-PARTY-NOTICES.txt", "LICENSE-MIT", "LICENSE-APACHE"):
        src = repo_root / rel
        if not src.is_file():
            raise FileNotFoundError(f"required notice/license file missing: {src}")
        shutil.copyfile(src, stage / rel)

    # 6. Validate layout & clean-IP policy immediately.
    rel_files = {
        p.relative_to(stage).as_posix()
        for p in stage.rglob("*")
        if p.is_file() and not p.is_symlink()
    }
    validate_layer2_layout(target, rel_files)
    ok, violations = audit.scan_aot_layer2_bundle(stage)
    if not ok:
        raise ValueError("staged Layer 2 failed clean-IP audit: " + "; ".join(violations[:20]))
    return stage


def pack_layer2(
    stage_dir: Path,
    *,
    pack_id: str,
    output_dir: Path,
    rustc_version: str | None = None,
    zstd_level: int = common.DEFAULT_ZSTD_LEVEL,
    check_rustc_pin: bool = True,
) -> dict[str, object]:
    """Audit, deterministically pack, and verify a Layer 2 toolchain archive + .sha256."""
    target = common.get_target(pack_id)
    pinned = common.read_pinned_rustc_version()
    version = rustc_version or pinned
    if not common.EXACT_SEMVER_RE.fullmatch(version):
        raise ValueError(f"invalid rustc_version {version!r}")
    if check_rustc_pin and version != pinned:
        raise ValueError(
            f"rustc_version {version!r} does not match rust-toolchain.toml ({pinned!r})"
        )

    ok, violations = audit.scan_aot_layer2_bundle(stage_dir)
    if not ok:
        raise ValueError("Layer 2 clean-IP audit failed: " + "; ".join(violations[:20]))

    root = stage_dir.resolve()
    rel_files = {
        p.relative_to(root).as_posix()
        for p in root.rglob("*")
        if p.is_file() and not p.is_symlink()
    }
    validate_layer2_layout(target, rel_files)

    archive_name = layer2_archive_name(version, pack_id)
    extract_subdir = layer2_extract_subdir(version, target)
    archive_path = output_dir / archive_name

    def _is_exec(rel_posix: str, src_path: Path) -> bool:
        if target.os_name == "windows":
            return rel_posix.lower().endswith((".exe", ".dll", ".bat", ".cmd"))
        if rel_posix.startswith("bin/") or "/bin/" in rel_posix:
            return True
        return common._is_file_executable(src_path)

    digest, _size_bytes, _uncompressed_bytes, _file_count = common.write_deterministic_tar_zst(
        stage_dir,
        extract_subdir,
        archive_path,
        zstd_level=zstd_level,
        executable_predicate=_is_exec,
    )

    verified = verify_layer2_archive(
        archive_path,
        pack_id=pack_id,
        rustc_version=version,
        expected_sha256=digest,
        check_rustc_pin=check_rustc_pin,
    )
    common.write_sha256_file(
        output_dir / f"{archive_name}.sha256",
        [(archive_name, str(verified["sha256"]))],
    )
    return verified


def verify_layer2_archive(
    archive_path: Path,
    *,
    pack_id: str,
    rustc_version: str | None = None,
    expected_sha256: str | None = None,
    check_rustc_pin: bool = True,
) -> dict[str, object]:
    """Verify SHA-256, tar safety, top-level layout, THIRD-PARTY-NOTICES, clean-IP, and pin."""
    target = common.get_target(pack_id)
    pinned = common.read_pinned_rustc_version()
    version = rustc_version or pinned
    if not common.EXACT_SEMVER_RE.fullmatch(version):
        raise ValueError(f"invalid rustc_version {version!r}")
    if check_rustc_pin and version != pinned:
        raise ValueError(
            f"Layer 2 archive rustc_version {version!r} does not match "
            f"rust-toolchain.toml ({pinned!r})"
        )

    extract_subdir = layer2_extract_subdir(version, target)
    verified = common.inspect_and_verify_tar_zst(
        archive_path,
        expected_prefix=extract_subdir,
        expected_sha256=expected_sha256,
        capture_files=audit.AOT_PACK_NOTICE_FILENAMES,
    )

    notices_bytes = next(
        (
            verified.captured[name]
            for name in audit.AOT_PACK_NOTICE_FILENAMES
            if name in verified.captured
        ),
        None,
    )
    notices_text: str | None = None
    if notices_bytes is not None:
        try:
            notices_text = notices_bytes.decode("utf-8")
        except UnicodeDecodeError as err:
            raise ValueError(f"THIRD-PARTY-NOTICES is not valid UTF-8: {err}") from None

    clean, violations = audit.audit_aot_relative_paths(
        verified.rel_files,
        layer="layer2",
        notices_text=notices_text,
    )
    if not clean:
        raise ValueError(
            f"Layer 2 archive {archive_path.name} failed clean-IP audit: "
            + "; ".join(violations[:20])
        )

    validate_layer2_layout(target, set(verified.rel_files))

    return {
        "pack_id": target.pack_id,
        "abi_lane": target.abi_lane,
        "target_triple": target.target_triple,
        "os": target.os_name,
        "arch": target.arch,
        "filename": archive_path.name,
        "sha256": verified.sha256,
        "size_bytes": verified.size_bytes,
        "uncompressed_bytes": verified.uncompressed_bytes,
        "file_count": verified.file_count,
        "extract_subdir": extract_subdir,
        "rustc_relpath": rustc_relpath_for(target),
        "bundles_linker": target.bundles_linker,
    }


def build_layer2_manifest(
    archive_paths: list[Path],
    *,
    output_dir: Path,
    rustc_version: str | None = None,
    base_url: str | None = None,
    require_all_targets: bool = False,
    check_rustc_pin: bool = True,
) -> tuple[Path, Path, dict[str, object]]:
    """Verify Layer 2 archives and emit toolchain-<ver>-manifest.{json,sha256}."""
    pinned = common.read_pinned_rustc_version()
    version = rustc_version or pinned
    if not common.EXACT_SEMVER_RE.fullmatch(version):
        raise ValueError(f"invalid rustc_version {version!r}")
    if check_rustc_pin and version != pinned:
        raise ValueError(
            f"rustc_version {version!r} does not match rust-toolchain.toml ({pinned!r})"
        )
    if not archive_paths:
        raise ValueError("at least one Layer 2 archive is required to build a manifest")

    artifacts: dict[str, dict[str, object]] = {}
    checksum_entries: list[tuple[str, str]] = []
    normalized_base = common.validate_pack_base_url(base_url) if base_url is not None else None

    for archive_path in sorted(archive_paths, key=lambda p: p.name):
        match = LAYER2_ARCHIVE_RE.fullmatch(archive_path.name)
        if match is None:
            raise ValueError(
                f"unexpected Layer 2 archive filename {archive_path.name!r}; "
                f"expected toolchain-<ver>-<pack_id>.tar.zst"
            )
        file_ver, pack_id = match.group(1), match.group(2)
        if file_ver != version:
            raise ValueError(
                f"archive {archive_path.name} version {file_ver!r} does not match {version!r}"
            )
        if pack_id in artifacts:
            raise ValueError(f"duplicate Layer 2 pack_id {pack_id!r}")

        entry = verify_layer2_archive(
            archive_path,
            pack_id=pack_id,
            rustc_version=version,
            check_rustc_pin=check_rustc_pin,
        )
        if normalized_base is not None:
            entry["url"] = f"{normalized_base}/{archive_path.name}"
        artifacts[pack_id] = entry
        checksum_entries.append((archive_path.name, str(entry["sha256"])))

    if require_all_targets:
        missing = sorted(set(common.PACK_TARGETS) - set(artifacts))
        if missing:
            raise ValueError(f"missing required Layer 2 targets: {', '.join(missing)}")

    manifest_doc: dict[str, object] = {
        "schema": LAYER2_PACK_MANIFEST_SCHEMA,
        "rustc_version": version,
        "artifacts": {k: artifacts[k] for k in sorted(artifacts)},
    }

    output_dir.mkdir(parents=True, exist_ok=True)
    manifest_path = output_dir / layer2_manifest_name(version)
    tmp_manifest = manifest_path.with_name(manifest_path.name + ".tmp")
    tmp_manifest.write_text(
        json.dumps(manifest_doc, indent=2, sort_keys=False) + "\n",
        encoding="utf-8",
        newline="\n",
    )
    os.replace(tmp_manifest, manifest_path)

    manifest_sha = common.sha256_file(manifest_path)
    checksum_entries.append((manifest_path.name, manifest_sha))
    sha_path = common.write_sha256_file(
        output_dir / layer2_manifest_sha256_name(version),
        checksum_entries,
    )
    return manifest_path, sha_path, manifest_doc


def verify_layer2_manifest(
    manifest_path: Path,
    archives_dir: Path,
    *,
    check_rustc_pin: bool = True,
) -> dict[str, object]:
    """Verify Layer 2 manifest JSON, optional .sha256 file, rust-toolchain.toml pin, and archives."""
    doc = json.loads(manifest_path.read_text(encoding="utf-8"))
    if not isinstance(doc, dict):
        raise ValueError("Layer 2 manifest must be a JSON object")
    if doc.get("schema") != LAYER2_PACK_MANIFEST_SCHEMA:
        raise ValueError(
            f"unsupported Layer 2 manifest schema: {doc.get('schema')!r} "
            f"(expected {LAYER2_PACK_MANIFEST_SCHEMA!r})"
        )
    version = doc.get("rustc_version")
    if not isinstance(version, str) or not common.EXACT_SEMVER_RE.fullmatch(version):
        raise ValueError(f"invalid rustc_version in manifest: {version!r}")
    if check_rustc_pin:
        pinned = common.read_pinned_rustc_version()
        if version != pinned:
            raise ValueError(
                f"Layer 2 manifest rustc_version {version!r} does not match "
                f"rust-toolchain.toml ({pinned!r})"
            )

    sha_file = manifest_path.with_suffix(".sha256")
    recorded_sha: dict[str, str] | None = None
    if sha_file.is_file():
        recorded_sha = common.parse_sha256_file(sha_file)
        actual_manifest_sha = common.sha256_file(manifest_path)
        if recorded_sha.get(manifest_path.name) != actual_manifest_sha:
            raise ValueError(
                f"SHA-256 mismatch for {manifest_path.name} in {sha_file.name}"
            )

    artifacts = doc.get("artifacts")
    if not isinstance(artifacts, dict) or not artifacts:
        raise ValueError("Layer 2 manifest must contain a non-empty `artifacts` object")

    for pack_id, entry in artifacts.items():
        target = common.get_target(pack_id)
        if not isinstance(entry, dict):
            raise ValueError(f"manifest artifact {pack_id!r} must be an object")
        expected_filename = layer2_archive_name(version, pack_id)
        if entry.get("filename") != expected_filename:
            raise ValueError(
                f"manifest artifact {pack_id!r} filename mismatch: {entry.get('filename')!r}"
            )
        if entry.get("abi_lane") != target.abi_lane or entry.get("target_triple") != target.target_triple:
            raise ValueError(f"manifest artifact {pack_id!r} target/abi_lane mismatch")
        if entry.get("extract_subdir") != layer2_extract_subdir(version, target):
            raise ValueError(f"manifest artifact {pack_id!r} extract_subdir mismatch")
        if entry.get("rustc_relpath") != rustc_relpath_for(target):
            raise ValueError(f"manifest artifact {pack_id!r} rustc_relpath mismatch")
        if entry.get("bundles_linker") is not target.bundles_linker:
            raise ValueError(f"manifest artifact {pack_id!r} bundles_linker mismatch")
        if "url" in entry and entry["url"] is not None:
            url_val = entry["url"]
            if not isinstance(url_val, str):
                raise ValueError(f"manifest artifact {pack_id!r} url must be a string")
            common.validate_pack_download_url(url_val, expected_filename=expected_filename)

        expected_sha = str(entry.get("sha256", ""))
        if recorded_sha is not None and recorded_sha.get(expected_filename) != expected_sha:
            raise ValueError(
                f"SHA-256 mismatch between manifest and {sha_file.name} for {expected_filename}"
            )

        archive_path = archives_dir / expected_filename
        verified = verify_layer2_archive(
            archive_path,
            pack_id=pack_id,
            rustc_version=version,
            expected_sha256=expected_sha,
            check_rustc_pin=check_rustc_pin,
        )
        if entry.get("size_bytes") != verified["size_bytes"]:
            raise ValueError(f"size_bytes mismatch for {expected_filename}")
        if entry.get("uncompressed_bytes") != verified["uncompressed_bytes"]:
            raise ValueError(f"uncompressed_bytes mismatch for {expected_filename}")
        if entry.get("file_count") != verified["file_count"]:
            raise ValueError(f"file_count mismatch for {expected_filename}")

    return doc


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_stage = sub.add_parser("stage-sysroot", help="Stage a minimal Layer 2 tree from a rustc sysroot")
    p_stage.add_argument("--pack-id", required=True, choices=sorted(common.PACK_TARGETS))
    p_stage.add_argument("--sysroot", type=Path, required=True)
    p_stage.add_argument("--stage-dir", type=Path, required=True)
    p_stage.add_argument("--rustc-version", default=None)
    p_stage.add_argument(
        "--mingw-lib-dir",
        type=Path,
        default=None,
        help="Directory with ZPL-2.1 mingw-w64 UCRT Win32 .a import stubs (e.g. C:\\msys64\\clang64\\lib)",
    )
    p_stage.add_argument("--extra-stubs-dir", type=Path, default=None)
    p_stage.add_argument("--skip-rustc-exec", action="store_true")

    p_pack = sub.add_parser("pack", help="Audit and pack a staged Layer 2 tree")
    p_pack.add_argument("--pack-id", required=True, choices=sorted(common.PACK_TARGETS))
    p_pack.add_argument("--stage-dir", type=Path, required=True)
    p_pack.add_argument("--output-dir", type=Path, required=True)
    p_pack.add_argument("--rustc-version", default=None)
    p_pack.add_argument("--zstd-level", type=int, default=common.DEFAULT_ZSTD_LEVEL)
    p_pack.add_argument("--skip-rustc-pin-check", action="store_true")

    p_manifest = sub.add_parser("manifest", help="Verify Layer 2 archives and emit manifest + .sha256")
    p_manifest.add_argument("--output-dir", type=Path, required=True)
    p_manifest.add_argument("--rustc-version", default=None)
    p_manifest.add_argument("--base-url", default=None)
    p_manifest.add_argument("--require-all-targets", action="store_true")
    p_manifest.add_argument("--skip-rustc-pin-check", action="store_true")
    p_manifest.add_argument("archives", nargs="+", type=Path)

    p_verify = sub.add_parser("verify", help="Verify a Layer 2 archive or manifest + archive directory")
    group = p_verify.add_mutually_exclusive_group(required=True)
    group.add_argument("--archive", type=Path)
    group.add_argument("--manifest", type=Path)
    p_verify.add_argument("--pack-id", choices=sorted(common.PACK_TARGETS), default=None)
    p_verify.add_argument("--rustc-version", default=None)
    p_verify.add_argument("--sha256", default=None)
    p_verify.add_argument("--dir", type=Path, default=None)
    p_verify.add_argument("--skip-rustc-pin-check", action="store_true")

    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        if args.command == "stage-sysroot":
            staged = stage_sysroot_layer2(
                args.sysroot,
                args.stage_dir,
                pack_id=args.pack_id,
                rustc_version=args.rustc_version,
                mingw_lib_dir=args.mingw_lib_dir,
                extra_stubs_dir=args.extra_stubs_dir,
                verify_rustc_binary=not args.skip_rustc_exec,
            )
            print(json.dumps({"staged": str(staged), "pack_id": args.pack_id}))
            return 0
        if args.command == "pack":
            result = pack_layer2(
                args.stage_dir,
                pack_id=args.pack_id,
                output_dir=args.output_dir,
                rustc_version=args.rustc_version,
                zstd_level=args.zstd_level,
                check_rustc_pin=not args.skip_rustc_pin_check,
            )
            print(json.dumps(result, indent=2))
            return 0
        if args.command == "manifest":
            manifest_path, sha_path, doc = build_layer2_manifest(
                args.archives,
                output_dir=args.output_dir,
                rustc_version=args.rustc_version,
                base_url=args.base_url,
                require_all_targets=args.require_all_targets,
                check_rustc_pin=not args.skip_rustc_pin_check,
            )
            print(
                json.dumps(
                    {
                        "manifest": str(manifest_path),
                        "sha256_file": str(sha_path),
                        "rustc_version": doc["rustc_version"],
                        "artifact_count": len(doc["artifacts"]),
                    },
                    indent=2,
                )
            )
            return 0
        if args.command == "verify":
            if args.archive is not None:
                pack_id = args.pack_id
                rustc_version = args.rustc_version
                if pack_id is None or rustc_version is None:
                    match = LAYER2_ARCHIVE_RE.fullmatch(args.archive.name)
                    if match is None:
                        raise ValueError(
                            "pass --pack-id and --rustc-version when archive name does not match "
                            "toolchain-<ver>-<pack_id>.tar.zst"
                        )
                    rustc_version = rustc_version or match.group(1)
                    pack_id = pack_id or match.group(2)
                result = verify_layer2_archive(
                    args.archive,
                    pack_id=pack_id,
                    rustc_version=rustc_version,
                    expected_sha256=args.sha256,
                    check_rustc_pin=not args.skip_rustc_pin_check,
                )
                print(json.dumps({"verified": True, "artifact": result}, indent=2))
                return 0
            archives_dir = args.dir if args.dir is not None else args.manifest.parent
            doc = verify_layer2_manifest(
                args.manifest,
                archives_dir,
                check_rustc_pin=not args.skip_rustc_pin_check,
            )
            print(
                json.dumps(
                    {
                        "verified": True,
                        "rustc_version": doc["rustc_version"],
                        "artifacts": sorted(doc["artifacts"].keys()),
                    },
                    indent=2,
                )
            )
            return 0
    except (OSError, ValueError, RuntimeError) as err:
        print(f"package-aot-layer2: FAIL: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
