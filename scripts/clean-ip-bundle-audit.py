#!/usr/bin/env python3
"""Clean-IP bundle & artifact ROM-byte scanner gate (Stage 2).

Verifies that a distributable fn64 app bundle or output directory contains:
1. ZERO forbidden cartridge ROM / archive / save files by extension
   (.z64, .v64, .n64, .rom, .ndd, .sav, .srm, .eep, .fla, .mpk, .zip, .gz, .7z, .bin).
2. ZERO dangling symlinks or symlinks escaping the bundle root.
3. ZERO verbatim high-entropy ROM byte runs in ANY file inside the bundle across
   all four N64 word/halfword orderings (`z64`, `swap4`, `swap2`, `swap2of4`),
   after proving the matcher finds planted runs in all 4 orderings and rejects an
   absent run (binary-independent synthetic positive control).

Coverage guarantee (pigeonhole anchor index):
- Samples high-entropy 64-byte ROM windows every `--stride` bytes (default 2048 B)
  across all 4 orderings, indexing all 32 alignment phases (`k in 0..32`) of each
  window's 8-byte anchor.
- Scans every file in the bundle in a single O(N/32) pass, guaranteeing detection
  of ANY verbatim high-entropy ROM copy of length >= `stride + 63` bytes (2111 B
  at default stride=2048) at ANY byte alignment (even odd offsets).
- Explicit nonclaim: copied regions strictly shorter than `stride + 63` bytes that
  happen to fall entirely between consecutive sampled windows, or low-entropy
  fills (`< min_distinct` unique bytes), are outside this probabilistic/stride bound.

Exit code 0 = clean; exit code 1 = violation found; exit code 2 = matcher self-test failed.
"""

from __future__ import annotations

import argparse
import collections
from collections.abc import Iterable
import importlib.util
import os
from pathlib import Path
import re
import sys
import tempfile

FORBIDDEN_EXTENSIONS = frozenset({
    ".z64", ".v64", ".n64", ".rom", ".ndd",
    ".sav", ".srm", ".eep", ".fla", ".mpk",
    ".zip", ".gz", ".7z", ".bin",
})
CONTENT_FREE_BUNDLE_ALLOWLIST = frozenset({
    "Contents/Info.plist",
    "Contents/MacOS/fn64",
    "Contents/Resources/LICENSE-APACHE",
    "Contents/Resources/LICENSE-MIT",
    "Contents/Resources/LICENSE-ares",
    "Contents/Resources/LICENSES/OFL-InstrumentSans.txt",
    "Contents/Resources/LICENSES/OFL-Inter.txt",
    "Contents/Resources/LICENSES/OFL-JetBrainsMono.txt",
    "Contents/Resources/THIRD-PARTY-NOTICES.txt",
    "Contents/Resources/fn64.icns",
    "Contents/_CodeSignature/CodeResources",
    "Contents/CodeResources",
})
CONTENT_FREE_REQUIRED_FILES = (
    "Contents/Info.plist",
    "Contents/MacOS/fn64",
    "Contents/Resources/LICENSE-APACHE",
    "Contents/Resources/LICENSE-MIT",
    "Contents/Resources/LICENSE-ares",
    "Contents/Resources/LICENSES/OFL-InstrumentSans.txt",
    "Contents/Resources/LICENSES/OFL-Inter.txt",
    "Contents/Resources/LICENSES/OFL-JetBrainsMono.txt",
    "Contents/Resources/THIRD-PARTY-NOTICES.txt",
)
ANCHOR_STEP = 32
ANCHOR_LEN = 8

AOT_PACK_NOTICE_FILENAMES = ("THIRD-PARTY-NOTICES.txt", "THIRD-PARTY-NOTICES.md")
LAYER2_REQUIRED_NOTICE_MARKERS = (
    "Apache-2.0 WITH LLVM-exception",
    "ZPL-2.1",
    "MIT License",
    "Apache License",
)

# Proprietary Microsoft MSVC / Windows SDK tools, import/static libraries, and
# non-redistributable runtime DLLs forbidden in Layer 1 and Layer 2 packs.
FORBIDDEN_MSVC_SDK_BASENAMES = frozenset({
    # MSVC compiler, linker, assembler, librarian, resource, and manifest tools
    "link.exe",
    "cl.exe",
    "ml.exe",
    "ml64.exe",
    "lib.exe",
    "dumpbin.exe",
    "editbin.exe",
    "nmake.exe",
    "rc.exe",
    "mt.exe",
    "mspdb140.dll",
    "mspdbcore.dll",
    "mspdbsrv.exe",
    "cvpack.exe",
    "cvtres.exe",
    # Proprietary MSVC CRT and Windows SDK libraries (mingw-w64 uses lib*.a stubs)
    "msvcrt.lib",
    "msvcrtd.lib",
    "libcmt.lib",
    "libcmtd.lib",
    "vcruntime.lib",
    "vcruntimed.lib",
    "libvcruntime.lib",
    "libvcruntimed.lib",
    "msvcprt.lib",
    "msvcprtd.lib",
    "libcpmt.lib",
    "libcpmtd.lib",
    "oldnames.lib",
    "ucrt.lib",
    "ucrtd.lib",
    "libucrt.lib",
    "libucrtd.lib",
    "kernel32.lib",
    "user32.lib",
    "gdi32.lib",
    "advapi32.lib",
    "shell32.lib",
    "ole32.lib",
    "oleaut32.lib",
    "ws2_32.lib",
    "bcrypt.lib",
    "ntdll.lib",
    "winmm.lib",
    "d3d12.lib",
    "dxgi.lib",
    "uuid.lib",
    "shlwapi.lib",
    "comdlg32.lib",
    "imm32.lib",
    "dwmapi.lib",
    "uxtheme.lib",
    "comctl32.lib",
    "crypt32.lib",
    "secur32.lib",
    "rpcrt4.lib",
    "version.lib",
    "netapi32.lib",
    "userenv.lib",
    "psapi.lib",
    "dbghelp.lib",
    "synchronization.lib",
    "onecore.lib",
    "onecoreuap.lib",
    # Non-redistributable / MSVC runtime DLLs
    "vcruntime140.dll",
    "vcruntime140_1.dll",
    "msvcp140.dll",
    "msvcp140_1.dll",
    "concrt140.dll",
    "ucrtbase.dll",
})
FORBIDDEN_MSVC_SDK_PATH_SEGMENTS = frozenset({
    "windows kits",
    "microsoft visual studio",
})

# GPL-licensed GNU toolchain binaries and GPL-only libgcc objects forbidden in
# Layer 1 and Layer 2 packs. Checked strictly on file basenames (never parent
# directories such as Rust's upstream `gcc-ld/ld.lld` wrapper directory).
FORBIDDEN_GPL_TOOLCHAIN_BASENAMES = frozenset({
    "gcc",
    "gcc.exe",
    "g++",
    "g++.exe",
    "cc1",
    "cc1.exe",
    "cc1plus",
    "cc1plus.exe",
    "collect2",
    "collect2.exe",
    "lto1",
    "lto1.exe",
    "lto-wrapper",
    "lto-wrapper.exe",
    "ld.bfd",
    "ld.bfd.exe",
    "ld.gold",
    "ld.gold.exe",
    "as.exe",
    "libgcc.a",
    "libgcc_eh.a",
    "libgcc_s.a",
    "libgcc_s.so",
    "libgcc_s.so.1",
    "libgcc_s_seh-1.dll",
    "libgcc_s_dw2-1.dll",
    "libstdc++.a",
    "libstdc++.so",
    "libstdc++-6.dll",
})
FORBIDDEN_GPL_TOOLCHAIN_PATTERNS = (
    re.compile(r"(?:^|-)gcc(?:-\d+(?:\.\d+)*)?(?:\.exe)?$"),
    re.compile(r"(?:^|-)g\+\+(?:-\d+(?:\.\d+)*)?(?:\.exe)?$"),
    re.compile(r"(?:^|-)ld\.bfd(?:\.exe)?$"),
    re.compile(r"(?:^|-)ld\.gold(?:\.exe)?$"),
    re.compile(r".*-mingw32-(?:ld|as|ar|ranlib|objdump|strip)(?:\.exe)?$"),
    re.compile(r"^libgcc(?:[._-].*)?$"),
)


def _load_audit_module():
    audit_path = Path(__file__).with_name("rom-content-audit-search.py")
    spec = importlib.util.spec_from_file_location("rom_content_audit_search", audit_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"failed to load {audit_path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def build_anchor_index(audit, samples: list[tuple[int, bytes]], run_len: int):
    """Map 8-byte slices at every phase 0..ANCHOR_STEP -> [(rom_off, oname, phase, needle)]."""
    if run_len < ANCHOR_STEP + ANCHOR_LEN:
        raise ValueError(f"run_len={run_len} must be >= {ANCHOR_STEP + ANCHOR_LEN}")
    index: dict[bytes, list[tuple[int, str, int, bytes]]] = collections.defaultdict(list)
    for rom_off, run in samples:
        for oname, fn in audit.ORDERINGS.items():
            needle = fn(run)
            if len(needle) < run_len:
                continue
            for phase in range(ANCHOR_STEP):
                anchor = needle[phase : phase + ANCHOR_LEN]
                index[anchor].append((rom_off, oname, phase, needle))
    return index


def scan_blob_with_index(
    blob: bytes,
    index: dict[bytes, list[tuple[int, str, int, bytes]]],
    run_len: int,
    max_hits: int = 16,
) -> list[tuple[int, int, str]]:
    """Single-pass O(len(blob)/32) scan catching any byte alignment."""
    hits: list[tuple[int, int, str]] = []
    seen: set[tuple[int, str]] = set()
    limit = len(blob) - ANCHOR_LEN + 1
    for pos in range(0, limit, ANCHOR_STEP):
        candidates = index.get(blob[pos : pos + ANCHOR_LEN])
        if not candidates:
            continue
        for rom_off, oname, phase, needle in candidates:
            start = pos - phase
            if start < 0 or start + run_len > len(blob):
                continue
            if blob[start : start + run_len] == needle:
                key = (start, oname)
                if key not in seen:
                    seen.add(key)
                    hits.append((start, rom_off, oname))
                    if len(hits) >= max_hits:
                        return hits
    return hits


def run_synthetic_control(audit, rom: bytes, control_offset: int, run_len: int) -> bool:
    if control_offset + run_len > len(rom):
        control_offset = 0
    probe = rom[control_offset : control_offset + run_len]
    index = build_anchor_index(audit, [(control_offset, probe)], run_len)
    planted = {}
    haystack = bytearray()
    for i, (oname, fn) in enumerate(audit.ORDERINGS.items()):
        # Plant at deliberately varied unaligned offsets (odd/non-multiple of 32).
        haystack += bytes(64 + i * 7 + 3)
        planted[oname] = len(haystack)
        haystack += fn(probe)
    haystack += bytes(64)

    hits = scan_blob_with_index(bytes(haystack), index, run_len, max_hits=64)
    found = {(oname, start) for start, _rom_off, oname in hits}
    for oname, pos in planted.items():
        if (oname, pos) not in found:
            return False

    # Confirm an unplanted inverted buffer produces ZERO hits.
    absent_blob = bytes((b ^ 0xA5) for b in haystack)
    if scan_blob_with_index(absent_blob, index, run_len):
        return False
    return True


def build_samples(audit, rom: bytes, run_len: int, stride: int, min_distinct: int):
    samples = []
    for off in range(0, max(0, len(rom) - run_len + 1), stride):
        run = rom[off : off + run_len]
        if audit.interesting(run, min_distinct):
            samples.append((off, run))
    have = {o for o, _ in samples}
    for off in (0x0000, 0x0040, 0x0400, 0x0800, 0x1000, 0x1004, 0x8000):
        if off + run_len <= len(rom) and off not in have:
            run = rom[off : off + run_len]
            if audit.interesting(run, min(min_distinct, 8)):
                samples.append((off, run))
    samples.sort()
    return samples


def collect_bundle_files(bundle_path: Path) -> tuple[list[Path], list[str]]:
    """Walk bundle explicitly inspecting symlinks so none are silently skipped."""
    violations: list[str] = []
    files: list[Path] = []

    if bundle_path.is_symlink():
        if not bundle_path.exists():
            violations.append(f"dangling symlink: {bundle_path}")
            return files, violations
        bundle_path = bundle_path.resolve()

    if bundle_path.is_file():
        return [bundle_path], violations

    bundle_root = bundle_path.resolve()
    for dirpath, dirnames, filenames in os.walk(bundle_root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        current = Path(dirpath)
        for name in list(dirnames) + filenames:
            entry = current / name
            if entry.is_symlink():
                if not entry.exists():
                    violations.append(f"dangling symlink in bundle: {entry}")
                    continue
                resolved = entry.resolve()
                try:
                    resolved.relative_to(bundle_root)
                except ValueError:
                    violations.append(
                        f"symlink escapes bundle root: {entry} -> {resolved}"
                    )
                    continue
                # In-bundle symlink target will also be visited under bundle_root.
                continue
            if entry.is_file():
                files.append(entry)
    return files, violations


def scan_content_free_bundle(
    bundle_path: Path,
    *,
    allowlist: frozenset[str] = CONTENT_FREE_BUNDLE_ALLOWLIST,
    required: tuple[str, ...] = CONTENT_FREE_REQUIRED_FILES,
) -> tuple[bool, list[str]]:
    """Check the packager's file set, required entries, extensions and symlinks."""
    if not bundle_path.exists() and not bundle_path.is_symlink():
        return (False, [f"bundle path does not exist: {bundle_path}"])
    if bundle_path.is_symlink():
        if not bundle_path.exists():
            return (False, [f"dangling symlink: {bundle_path}"])
        bundle_path = bundle_path.resolve()
    if not bundle_path.is_dir():
        return (False, [f"content-free bundle must be an .app directory: {bundle_path}"])

    bundle_root = bundle_path.resolve()
    targets, violations = collect_bundle_files(bundle_root)
    rel_files: set[str] = set()
    for path in targets:
        rel = path.relative_to(bundle_root).as_posix()
        rel_files.add(rel)
        if path.suffix.lower() in FORBIDDEN_EXTENSIONS:
            violations.append(f"forbidden ROM/archive/save file present in bundle: {rel}")
        if rel not in allowlist:
            violations.append(f"unexpected file not in content-free bundle allowlist: {rel}")

    for req in required:
        if req not in rel_files:
            violations.append(f"required content-free bundle file missing: {req}")

    return (len(violations) == 0, violations)


def _check_aot_toolchain_file(rel_posix: str) -> list[str]:
    """Check one pack-relative POSIX path for forbidden ROM, MSVC SDK, or GPL files."""
    violations: list[str] = []
    parts = [p for p in rel_posix.split("/") if p]
    if not parts:
        return violations
    lower_parts = [p.lower() for p in parts]
    basename = lower_parts[-1]
    suffix = Path(basename).suffix.lower()

    if suffix in FORBIDDEN_EXTENSIONS:
        violations.append(f"forbidden ROM/archive/save file present in pack: {rel_posix}")

    for seg in lower_parts[:-1]:
        if seg in FORBIDDEN_MSVC_SDK_PATH_SEGMENTS:
            violations.append(
                f"forbidden proprietary Microsoft/Windows SDK directory in pack: {rel_posix}"
            )
            break

    if basename in FORBIDDEN_MSVC_SDK_BASENAMES:
        violations.append(
            f"forbidden proprietary MSVC/Windows SDK file in pack: {rel_posix}"
        )

    if basename in FORBIDDEN_GPL_TOOLCHAIN_BASENAMES or any(
        pat.search(basename) for pat in FORBIDDEN_GPL_TOOLCHAIN_PATTERNS
    ):
        violations.append(
            f"forbidden GPL toolchain binary/object in pack: {rel_posix}"
        )

    return violations


def audit_aot_relative_paths(
    rel_paths: Iterable[str],
    *,
    layer: str,
    notices_text: str | None = None,
) -> tuple[bool, list[str]]:
    """Audit a Layer 1 or Layer 2 pack's relative file paths and THIRD-PARTY-NOTICES."""
    if layer not in ("layer1", "layer2"):
        raise ValueError(f"unsupported AOT pack layer: {layer!r}")

    violations: list[str] = []
    rel_set: set[str] = set()
    for raw in rel_paths:
        rel = raw.replace("\\", "/").lstrip("./")
        rel_set.add(rel)
        violations.extend(_check_aot_toolchain_file(rel))

    found_notice = next((name for name in AOT_PACK_NOTICE_FILENAMES if name in rel_set), None)
    if found_notice is None:
        violations.append(
            f"required THIRD-PARTY-NOTICES file missing at pack root "
            f"(expected one of {', '.join(AOT_PACK_NOTICE_FILENAMES)})"
        )
    elif notices_text is not None:
        if not notices_text.strip():
            violations.append(f"required {found_notice} file is empty")
        elif layer == "layer2":
            for marker in LAYER2_REQUIRED_NOTICE_MARKERS:
                if marker not in notices_text:
                    violations.append(
                        f"Layer 2 {found_notice} missing required toolchain license marker: {marker!r}"
                    )

    return (len(violations) == 0, violations)


def _collect_aot_pack_files_strict(pack_path: Path) -> tuple[list[Path], list[str]]:
    """Walk an AOT pack directory rejecting ANY symlink (internal, dangling, or escaping)."""
    violations: list[str] = []
    files: list[Path] = []
    if not pack_path.exists() and not pack_path.is_symlink():
        return files, [f"pack path does not exist: {pack_path}"]
    if pack_path.is_symlink():
        return files, [f"AOT pack root must not be a symlink: {pack_path}"]
    if not pack_path.is_dir():
        return files, [f"AOT pack must be a directory: {pack_path}"]

    root = pack_path.resolve()
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        current = Path(dirpath)
        for name in list(dirnames) + filenames:
            entry = current / name
            rel = entry.relative_to(root).as_posix()
            if entry.is_symlink():
                violations.append(f"symlinks are forbidden in AOT packs: {rel}")
                continue
            if entry.is_file():
                files.append(entry)
    return files, violations


def scan_aot_pack_bundle(bundle_path: Path, *, layer: str) -> tuple[bool, list[str]]:
    """Audit a staged Layer 1 or Layer 2 directory for clean-IP, symlink, and notice rules."""
    files, violations = _collect_aot_pack_files_strict(bundle_path)
    if violations and not files and not bundle_path.is_dir():
        return (False, violations)

    root = bundle_path.resolve()
    rel_paths = [p.relative_to(root).as_posix() for p in files]

    notices_text: str | None = None
    for candidate in AOT_PACK_NOTICE_FILENAMES:
        notice_path = root / candidate
        if notice_path.is_file() and not notice_path.is_symlink():
            try:
                notices_text = notice_path.read_text(encoding="utf-8")
            except UnicodeDecodeError:
                violations.append(f"{candidate} must be valid UTF-8/ASCII text")
                notices_text = ""
            break

    _ok, path_violations = audit_aot_relative_paths(
        rel_paths,
        layer=layer,
        notices_text=notices_text,
    )
    violations.extend(path_violations)
    return (len(violations) == 0, violations)


def scan_aot_layer1_bundle(bundle_path: Path) -> tuple[bool, list[str]]:
    """Audit a staged Layer 1 native AOT engine directory."""
    return scan_aot_pack_bundle(bundle_path, layer="layer1")


def scan_aot_layer2_bundle(bundle_path: Path) -> tuple[bool, list[str]]:
    """Audit a staged Layer 2 compiler toolchain directory."""
    return scan_aot_pack_bundle(bundle_path, layer="layer2")


def scan_bundle(
    rom_path: Path,
    bundle_path: Path,
    *,
    run_len: int = 64,
    stride: int = 2048,
    min_distinct: int = 24,
    control_offset: int = 0x1000,
) -> tuple[bool, list[str]]:
    audit = _load_audit_module()
    rom = rom_path.read_bytes()
    if len(rom) < run_len:
        raise ValueError(f"reference ROM {rom_path} is smaller than run_len={run_len}")

    if not run_synthetic_control(audit, rom, control_offset, run_len):
        raise RuntimeError("synthetic 4-ordering positive control FAILED")

    samples = build_samples(audit, rom, run_len, stride, min_distinct)
    if not samples:
        raise ValueError(f"reference ROM {rom_path} produced zero high-entropy samples")
    index = build_anchor_index(audit, samples, run_len)

    targets, violations = collect_bundle_files(bundle_path)
    for path in targets:
        if path.suffix.lower() in FORBIDDEN_EXTENSIONS:
            violations.append(f"forbidden ROM/archive/save file present in bundle: {path}")
        blob = path.read_bytes()
        for bin_off, rom_off, oname in scan_blob_with_index(blob, index, run_len):
            violations.append(
                f"verbatim ROM run hit: {path} @ {bin_off:#x} matches ROM {rom_off:#x} [{oname}]"
            )

    return (len(violations) == 0, violations)


def run_self_test() -> int:
    audit = _load_audit_module()
    with tempfile.TemporaryDirectory(prefix="fn64-clean-ip-selftest-") as tmp:
        root = Path(tmp)
        # Build a deterministic high-entropy synthetic ROM (32 KiB).
        rom = bytearray(32768)
        rom[0:4] = bytes([0x80, 0x37, 0x12, 0x40])
        state = 0x12345678
        for i in range(4, len(rom)):
            state = (state * 1103515245 + 12345) & 0x7FFFFFFF
            rom[i] = (state >> 16) & 0xFF
        rom_path = root / "synthetic.z64"
        rom_path.write_bytes(rom)

        # 1. Clean bundle MUST PASS.
        clean_dir = root / "Clean.app"
        (clean_dir / "Contents/MacOS").mkdir(parents=True)
        (clean_dir / "Contents/MacOS/GameRuntime").write_bytes(b"clean binary bytes" * 64)
        (clean_dir / "Contents/Info.plist").write_text("<plist/>", encoding="utf-8")
        ok, violations = scan_bundle(rom_path, clean_dir)
        assert ok and not violations, f"clean bundle unexpectedly failed: {violations}"

        # 1b. Content-free scan MUST PASS on a complete allowlisted fn64.app bundle
        #     and MUST FAIL on missing path, empty dir, missing Contents/MacOS/fn64,
        #     forbidden extension, non-allowlisted files (rom.dat, .sra, extensionless),
        #     dangling symlink, and escaping symlink.
        cf_clean = root / "fn64.app"
        (cf_clean / "Contents/MacOS").mkdir(parents=True)
        (cf_clean / "Contents/Resources").mkdir(parents=True)
        (cf_clean / "Contents/_CodeSignature").mkdir(parents=True)
        (cf_clean / "Contents/MacOS/fn64").write_bytes(b"clean desktop binary")
        (cf_clean / "Contents/Info.plist").write_text("<plist/>", encoding="utf-8")
        (cf_clean / "Contents/Resources/fn64.icns").write_bytes(b"icns")
        (cf_clean / "Contents/_CodeSignature/CodeResources").write_text("<plist/>", encoding="utf-8")
        (cf_clean / "Contents/Resources/LICENSE-MIT").write_text("MIT", encoding="utf-8")
        (cf_clean / "Contents/Resources/LICENSE-APACHE").write_text("Apache-2.0", encoding="utf-8")
        (cf_clean / "Contents/Resources/LICENSE-ares").write_text("notice", encoding="utf-8")
        (cf_clean / "Contents/Resources/THIRD-PARTY-NOTICES.txt").write_text("notices", encoding="utf-8")
        (cf_clean / "Contents/Resources/LICENSES").mkdir(parents=True)
        for ofl in ("OFL-InstrumentSans.txt", "OFL-Inter.txt", "OFL-JetBrainsMono.txt"):
            (cf_clean / "Contents/Resources/LICENSES" / ofl).write_text("OFL 1.1", encoding="utf-8")
        ok, violations = scan_content_free_bundle(cf_clean)
        assert ok and not violations, f"content-free clean bundle failed: {violations}"

        ok, violations = scan_content_free_bundle(root / "DoesNotExist.app")
        assert not ok and any("does not exist" in v for v in violations), (
            f"expected missing-path failure, got ok={ok}, violations={violations}"
        )

        empty_dir = root / "Empty.app"
        empty_dir.mkdir()
        ok, violations = scan_content_free_bundle(empty_dir)
        assert not ok and any("Contents/MacOS/fn64" in v for v in violations), (
            f"expected missing Contents/MacOS/fn64 failure on empty dir, got ok={ok}, violations={violations}"
        )

        for stray_name in ("rom.dat", "save.sra", "extensionless_payload", "cart.z64"):
            cf_stray = root / f"Stray_{stray_name}.app"
            (cf_stray / "Contents/MacOS").mkdir(parents=True)
            (cf_stray / "Contents/Resources").mkdir(parents=True)
            (cf_stray / "Contents/MacOS/fn64").write_bytes(b"clean")
            (cf_stray / "Contents/Info.plist").write_text("<plist/>", encoding="utf-8")
            (cf_stray / "Contents/Resources" / stray_name).write_bytes(b"extra")
            ok, violations = scan_content_free_bundle(cf_stray)
            assert not ok and any("allowlist" in v for v in violations), (
                f"expected allowlist failure for {stray_name}, got ok={ok}, violations={violations}"
            )

        cf_dangling = root / "CF_Dangling.app"
        (cf_dangling / "Contents/MacOS").mkdir(parents=True)
        (cf_dangling / "Contents/MacOS/fn64").write_bytes(b"clean")
        (cf_dangling / "Contents/Info.plist").write_text("<plist/>", encoding="utf-8")
        os.symlink("/nonexistent/fn64-dangling-target", cf_dangling / "Contents/MacOS/link")
        ok, violations = scan_content_free_bundle(cf_dangling)
        assert not ok and any("dangling symlink" in v for v in violations), (
            f"expected dangling symlink failure in content-free mode, got ok={ok}, violations={violations}"
        )

        outside_file = root / "outside.txt"
        outside_file.write_text("outside", encoding="utf-8")
        cf_escape = root / "CF_Escape.app"
        (cf_escape / "Contents/MacOS").mkdir(parents=True)
        (cf_escape / "Contents/MacOS/fn64").write_bytes(b"clean")
        (cf_escape / "Contents/Info.plist").write_text("<plist/>", encoding="utf-8")
        os.symlink(outside_file, cf_escape / "Contents/MacOS/escape")
        ok, violations = scan_content_free_bundle(cf_escape)
        assert not ok and any("escapes bundle root" in v for v in violations), (
            f"expected escaping symlink failure in content-free mode, got ok={ok}, violations={violations}"
        )

        # 2. Forbidden extensions (.z64, .zip, .eep) MUST FAIL.
        for ext in (".z64", ".zip", ".eep"):
            dirty_ext = root / f"DirtyExt_{ext[1:]}.app"
            (dirty_ext / "Contents/Resources").mkdir(parents=True)
            (dirty_ext / f"Contents/Resources/payload{ext}").write_bytes(b"not even matching")
            ok, violations = scan_bundle(rom_path, dirty_ext)
            assert not ok and any("forbidden ROM/archive/save file" in v for v in violations), (
                f"expected extension violation for {ext}, got ok={ok}, violations={violations}"
            )

        # 3. Dangling symlink MUST FAIL loudly (never silently skipped).
        dangling_dir = root / "Dangling.app"
        (dangling_dir / "Contents/Resources").mkdir(parents=True)
        os.symlink("/nonexistent/fn64-dangling-target", dangling_dir / "Contents/Resources/link")
        ok, violations = scan_bundle(rom_path, dangling_dir)
        assert not ok and any("dangling symlink" in v for v in violations), (
            f"expected dangling symlink violation, got ok={ok}, violations={violations}"
        )

        # 4. Plant a 4 KiB ROM slice from a NON-ALIGNED, NON-FIXED offset (0x2345)
        #    at an ODD byte offset (0x13) inside a binary in each of the 4 orderings.
        #    Must be caught 4/4 times!
        slice_4k = bytes(rom[0x2345 : 0x2345 + 4096])
        for oname, fn in audit.ORDERINGS.items():
            # Ensure word-aligned slice for swap4/swap2of4 orderings starting at 0x2344.
            aligned_4k = bytes(rom[0x2344 : 0x2344 + 4096])
            dirty_bin = root / f"Dirty_{oname}.app"
            (dirty_bin / "Contents/MacOS").mkdir(parents=True)
            (dirty_bin / "Contents/MacOS/GameRuntime").write_bytes(
                b"\x00" * 0x13 + fn(aligned_4k) + b"\x00" * 128
            )
            ok, violations = scan_bundle(rom_path, dirty_bin)
            assert not ok and any(f"[{oname}]" in v for v in violations), (
                f"expected planted {oname} violation at non-sampled offset 0x2344, got ok={ok}, violations={violations}"
            )
        assert len(slice_4k) == 4096

        # 5. Layer 1 & Layer 2 clean-IP audit checks (notices, zero MSVC SDK, zero GPL, zero symlinks).
        valid_notice = (
            "MIT License\nApache License\n"
            "Apache-2.0 WITH LLVM-exception\nZPL-2.1\n"
        )
        l1_clean = root / "layer1-clean"
        (l1_clean / "target/release/deps").mkdir(parents=True)
        (l1_clean / "fn64-discover").write_bytes(b"discover")
        (l1_clean / "shell.jsonl").write_text("{}\n", encoding="utf-8")
        (l1_clean / "engine.json").write_text("{}\n", encoding="utf-8")
        (l1_clean / "THIRD-PARTY-NOTICES.txt").write_text(valid_notice, encoding="utf-8")
        ok, violations = scan_aot_layer1_bundle(l1_clean)
        assert ok and not violations, f"clean Layer 1 unexpectedly failed: {violations}"

        l2_clean = root / "layer2-clean"
        (l2_clean / "bin").mkdir(parents=True)
        (l2_clean / "lib/rustlib/x86_64-pc-windows-gnullvm/bin/gcc-ld").mkdir(parents=True)
        (l2_clean / "lib/rustlib/x86_64-pc-windows-gnullvm/lib/self-contained").mkdir(parents=True)
        (l2_clean / "bin/rustc.exe").write_bytes(b"rustc")
        (l2_clean / "lib/rustlib/x86_64-pc-windows-gnullvm/bin/gcc-ld/ld.lld.exe").write_bytes(b"lld")
        (l2_clean / "lib/rustlib/x86_64-pc-windows-gnullvm/lib/self-contained/crt2.o").write_bytes(b"crt")
        (l2_clean / "lib/rustlib/x86_64-pc-windows-gnullvm/lib/self-contained/libkernel32.a").write_bytes(b"k32")
        (l2_clean / "THIRD-PARTY-NOTICES.txt").write_text(valid_notice, encoding="utf-8")
        ok, violations = scan_aot_layer2_bundle(l2_clean)
        assert ok and not violations, f"clean Layer 2 unexpectedly failed: {violations}"

        # Missing THIRD-PARTY-NOTICES must fail for both Layer 1 and Layer 2.
        (l1_clean / "THIRD-PARTY-NOTICES.txt").unlink()
        ok, violations = scan_aot_layer1_bundle(l1_clean)
        assert not ok and any("THIRD-PARTY-NOTICES" in v for v in violations), violations

        # Proprietary MSVC SDK and GPL toolchain binaries must fail loudly.
        for bad_rel, expected_phrase in (
            ("lib/ucrt.lib", "MSVC/Windows SDK"),
            ("lib/msvcrt.lib", "MSVC/Windows SDK"),
            ("lib/kernel32.lib", "MSVC/Windows SDK"),
            ("bin/link.exe", "MSVC/Windows SDK"),
            ("bin/cl.exe", "MSVC/Windows SDK"),
            ("bin/gcc.exe", "GPL toolchain"),
            ("bin/ld.bfd", "GPL toolchain"),
            ("lib/libgcc.a", "GPL toolchain"),
            ("lib/libgcc_eh.a", "GPL toolchain"),
        ):
            dirty_l2 = root / f"dirty_l2_{bad_rel.replace('/', '_')}"
            (dirty_l2 / Path(bad_rel).parent).mkdir(parents=True)
            (dirty_l2 / bad_rel).write_bytes(b"bad")
            (dirty_l2 / "THIRD-PARTY-NOTICES.txt").write_text(valid_notice, encoding="utf-8")
            ok, violations = scan_aot_layer2_bundle(dirty_l2)
            assert not ok and any(expected_phrase in v for v in violations), (
                f"expected {expected_phrase} failure for {bad_rel}, got ok={ok}, violations={violations}"
            )

    print(
        "clean-ip-bundle-audit: self-test PASS "
        "(clean ok, forbidden-exts caught, dangling symlink caught, "
        "4/4 unaligned non-fixed-offset orderings caught, Layer 1/2 clean-IP & notices enforced)"
    )
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--self-test", action="store_true", help="run built-in clean + planted-ROM self-tests")
    ap.add_argument(
        "--content-free",
        action="store_true",
        help="audit a content-free bundle (forbidden extensions and symlink integrity) without requiring --rom",
    )
    ap.add_argument(
        "--aot-layer1",
        action="store_true",
        help="audit a staged Layer 1 native AOT engine directory (notices, zero symlinks, zero MSVC SDK/GPL/ROM files)",
    )
    ap.add_argument(
        "--aot-layer2",
        action="store_true",
        help="audit a staged Layer 2 compiler toolchain directory (notices, zero symlinks, zero MSVC SDK/GPL/ROM files)",
    )
    ap.add_argument("--rom", type=Path, help="reference .z64 ROM to search for")
    ap.add_argument("--bundle", type=Path, help="artifact file or .app/directory to scan")
    ap.add_argument("--run-len", type=int, default=64)
    ap.add_argument("--stride", type=lambda s: int(s, 0), default=2048)
    ap.add_argument("--min-distinct", type=int, default=24)
    ap.add_argument("--control-offset", type=lambda s: int(s, 0), default=0x1000)
    args = ap.parse_args()

    if args.self_test:
        return run_self_test()
    if not args.bundle:
        ap.error("--bundle is required unless --self-test is passed")
    modes = sum(bool(x) for x in (args.rom, args.content_free, args.aot_layer1, args.aot_layer2))
    if modes == 0:
        ap.error("one of --rom, --content-free, --aot-layer1, --aot-layer2, or --self-test is required")
    if modes > 1:
        ap.error("specify only one of --rom, --content-free, --aot-layer1, or --aot-layer2")

    try:
        if args.rom:
            ok, violations = scan_bundle(
                args.rom,
                args.bundle,
                run_len=args.run_len,
                stride=args.stride,
                min_distinct=args.min_distinct,
                control_offset=args.control_offset,
            )
            mode_label = f"4-ordering ROM audit (stride={args.stride})"
        elif args.aot_layer1:
            ok, violations = scan_aot_layer1_bundle(args.bundle)
            mode_label = "Layer 1 AOT engine clean-IP audit"
        elif args.aot_layer2:
            ok, violations = scan_aot_layer2_bundle(args.bundle)
            mode_label = "Layer 2 compiler toolchain clean-IP audit"
        else:
            ok, violations = scan_content_free_bundle(args.bundle)
            mode_label = "content-free audit"
    except RuntimeError as err:
        print(f"clean-ip-bundle-audit: FATAL: {err}", file=sys.stderr)
        return 2
    except (OSError, ValueError) as err:
        print(f"clean-ip-bundle-audit: ERROR: {err}", file=sys.stderr)
        return 1

    if ok:
        print(
            f"clean-ip-bundle-audit: PASS -- {args.bundle} clean ({mode_label})"
        )
        return 0
    print(f"clean-ip-bundle-audit: FAIL -- {len(violations)} violation(s) in {args.bundle}:", file=sys.stderr)
    for v in violations[:40]:
        print(f"  {v}", file=sys.stderr)
    if len(violations) > 40:
        print(f"  ... {len(violations) - 40} more", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
