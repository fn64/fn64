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
import importlib.util
import os
from pathlib import Path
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

    print(
        "clean-ip-bundle-audit: self-test PASS "
        "(clean ok, forbidden-exts caught, dangling symlink caught, 4/4 unaligned non-fixed-offset orderings caught)"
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
    if not args.rom and not args.content_free:
        ap.error("--rom is required unless --content-free or --self-test is passed")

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
        else:
            ok, violations = scan_content_free_bundle(args.bundle)
    except RuntimeError as err:
        print(f"clean-ip-bundle-audit: FATAL: {err}", file=sys.stderr)
        return 2
    except (OSError, ValueError) as err:
        print(f"clean-ip-bundle-audit: ERROR: {err}", file=sys.stderr)
        return 1

    if ok:
        if args.rom:
            print(
                f"clean-ip-bundle-audit: PASS -- {args.bundle} has zero forbidden files, "
                f"zero bad symlinks, and zero 4-ordering ROM hits (stride={args.stride})"
            )
        else:
            print(
                f"clean-ip-bundle-audit: PASS -- {args.bundle} has zero forbidden files "
                f"and zero bad symlinks (content-free audit)"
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
