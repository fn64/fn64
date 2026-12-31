#!/usr/bin/env python3
"""Stage, audit and zip the unsigned, content-free Windows x64 desktop shell."""

from __future__ import annotations

import argparse
from collections import Counter
import importlib.util
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parent.parent
# The accessory table in the executable is ares data, fn64-ui embeds SIL OFL-1.1 fonts,
# and statically linked crates / embedded egui default fonts require THIRD-PARTY-NOTICES.txt.
NOTICES = {
    "LICENSE-MIT": "LICENSE-MIT",
    "LICENSE-APACHE": "LICENSE-APACHE",
    "LICENSE-ares": "crates/fn64-shell/data/cartridge-accessories.LICENSE",
    "OFL-InstrumentSans.txt": "crates/fn64-ui/assets/fonts/LICENSES/OFL-InstrumentSans.txt",
    "OFL-Inter.txt": "crates/fn64-ui/assets/fonts/LICENSES/OFL-Inter.txt",
    "OFL-JetBrainsMono.txt": "crates/fn64-ui/assets/fonts/LICENSES/OFL-JetBrainsMono.txt",
    "THIRD-PARTY-NOTICES.txt": "THIRD-PARTY-NOTICES.txt",
}
README_NAME = "README.txt"
FILES = ("fn64.exe", README_NAME, *NOTICES)


def readme_text() -> str:
    return (
        "fn64 Windows x64 Unsigned Preview\n"
        "=================================\n"
        "\n"
        "This archive contains an unsigned, content-free preview build of the fn64\n"
        "desktop shell for x86_64 Windows (Instant Play only; no game content included).\n"
        "The Native AOT recompiler currently requires building from source on macOS or\n"
        "Linux; Windows Native AOT and Path B JIT support are in progress.\n"
        "\n"
        "Quick start:\n"
        "  1. Verify SHA256SUMS.txt before running an unsigned preview:\n"
        "       Get-FileHash fn64-windows-x64.zip -Algorithm SHA256\n"
        "  2. Extract all files from the zip into a folder.\n"
        "  3. Launch fn64.exe. If Windows Defender SmartScreen shows a warning for this\n"
        "     unsigned preview, click 'More info' and then 'Run anyway'.\n"
        "\n"
        "Choose a local image or drop it onto the home window. To inspect build\n"
        "metadata without opening a window, run:\n"
        "  .\\fn64.exe --print-build-info\n"
        "\n"
        "Notes:\n"
        "  - Static CRT build (no separate Visual C++ Redistributable required).\n"
        "  - Save states do not carry across different fn64 versions; battery saves\n"
        "    (.srm/.eep/.fla/.mpk) are preserved.\n"
        "  - License notices for fn64 (MIT OR Apache-2.0), bundled ares accessory data,\n"
        "    embedded fonts, and statically linked dependencies are included in\n"
        "    THIRD-PARTY-NOTICES.txt and the accompanying license files.\n"
    )


def load_script(name: str):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {name}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


desktop = load_script("package-desktop-app")
audit = load_script("clean-ip-bundle-audit")


def imported_dlls(blob: bytes, pe: int) -> list[bytes]:
    """Microsoft PE Format, PE32+ data directories, import and delay-load tables."""
    optional = pe + 24
    size = struct.unpack_from("<H", blob, pe + 20)[0]
    count = struct.unpack_from("<H", blob, pe + 6)[0]
    sections = optional + size
    if size < 112 or sections + count * 40 > len(blob):
        raise ValueError("invalid PE headers")
    directories = struct.unpack_from("<I", blob, optional + 108)[0]
    if not 2 <= directories <= (size - 112) // 8:
        raise ValueError("invalid PE directory count")

    def region(rva: int) -> memoryview:
        for section in range(sections, sections + count * 40, 40):
            start, length, raw = struct.unpack_from("<III", blob, section + 12)
            if start <= rva < start + length and raw + length <= len(blob):
                return memoryview(blob)[raw + rva - start:raw + length]
        raise ValueError("unmapped PE import address")

    names = []
    for index, width, name_offset in ((1, 20, 12), (13, 32, 4)):
        if index >= directories:
            continue
        rva, length = struct.unpack_from("<II", blob, optional + 112 + 8 * index)
        if not rva and not length:
            continue
        table = region(rva)
        if length > len(table):
            raise ValueError("truncated PE import table")
        for pos in range(0, length - width + 1, width):
            if not any(table[pos:pos + width]):
                break
            name_rva = struct.unpack_from("<I", table, pos + name_offset)[0]
            name, end, _ = bytes(region(name_rva)[:4096]).partition(b"\0")
            if not name or not end:
                raise ValueError("invalid PE import name")
            names.append(name)
        else:
            raise ValueError("unterminated PE import table")
    if not names:
        raise ValueError("missing PE imports")
    return names


RT_ICON = 3
RT_GROUP_ICON = 14
PE_RESOURCE_DIRECTORY_INDEX = 2
PE_RESOURCE_SUBDIR_BIT = 0x8000_0000


def _pe_section_region(blob: bytes, pe: int, rva: int) -> memoryview:
    optional = pe + 24
    size = struct.unpack_from("<H", blob, pe + 20)[0]
    count = struct.unpack_from("<H", blob, pe + 6)[0]
    sections = optional + size
    for section in range(sections, sections + count * 40, 40):
        start, length, raw = struct.unpack_from("<III", blob, section + 12)
        if start <= rva < start + length and raw + length <= len(blob):
            return memoryview(blob)[raw + rva - start:raw + length]
    raise ValueError("unmapped PE section address")


def check_pe_icon_resource(blob: bytes, pe: int) -> None:
    """Verify PE32+ .rsrc contains a valid RT_GROUP_ICON (type 14) and matching RT_ICON entries."""
    optional = pe + 24
    size = struct.unpack_from("<H", blob, pe + 20)[0]
    count = struct.unpack_from("<H", blob, pe + 6)[0]
    sections = optional + size
    if size < 112 or sections + count * 40 > len(blob):
        raise ValueError("invalid PE headers")
    directories = struct.unpack_from("<I", blob, optional + 108)[0]
    if directories <= PE_RESOURCE_DIRECTORY_INDEX or directories > (size - 112) // 8:
        raise ValueError("missing PE resource table (.rsrc)")
    rsrc_rva, rsrc_size = struct.unpack_from(
        "<II", blob, optional + 112 + 8 * PE_RESOURCE_DIRECTORY_INDEX,
    )
    if not rsrc_rva or not rsrc_size:
        raise ValueError("missing PE resource table (.rsrc)")

    rsrc = None
    for section in range(sections, sections + count * 40, 40):
        name = blob[section:section + 8].rstrip(b"\0")
        start, length, raw = struct.unpack_from("<III", blob, section + 12)
        if name == b".rsrc" and start <= rsrc_rva < start + length:
            offset = raw + rsrc_rva - start
            avail = length - (rsrc_rva - start)
            if raw + length > len(blob) or rsrc_size > avail:
                raise ValueError("truncated PE .rsrc section")
            rsrc = memoryview(blob)[offset:offset + rsrc_size]
            break
    if rsrc is None:
        raise ValueError("missing PE .rsrc section")

    def read_dir(offset: int) -> tuple[list[tuple[int, int]], list[tuple[int, int]]]:
        if offset + 16 > len(rsrc):
            raise ValueError("truncated PE resource directory")
        named_count, id_count = struct.unpack_from("<HH", rsrc, offset + 12)
        pos = offset + 16
        end = pos + (named_count + id_count) * 8
        if end > len(rsrc):
            raise ValueError("truncated PE resource directory entries")
        named = [
            struct.unpack_from("<II", rsrc, pos + 8 * i)
            for i in range(named_count)
        ]
        ids = [
            struct.unpack_from("<II", rsrc, pos + 8 * (named_count + i))
            for i in range(id_count)
        ]
        return named, ids

    def read_leaf_data(lang_dir_offset: int) -> memoryview:
        named_langs, id_langs = read_dir(lang_dir_offset)
        entries = named_langs + id_langs
        if not entries:
            raise ValueError("empty PE resource language directory")
        _, data_entry_off = entries[0]
        if data_entry_off & PE_RESOURCE_SUBDIR_BIT:
            raise ValueError("unexpected nested PE resource language directory")
        if data_entry_off + 16 > len(rsrc):
            raise ValueError("truncated PE resource data entry")
        data_rva, data_size = struct.unpack_from("<II", rsrc, data_entry_off)
        if data_size == 0:
            raise ValueError("empty PE icon resource payload")
        region = _pe_section_region(blob, pe, data_rva)
        if data_size > len(region):
            raise ValueError("truncated PE icon resource payload")
        return region[:data_size]

    _, root_ids = read_dir(0)
    root_map = {res_id: off for res_id, off in root_ids}
    group_off = root_map.get(RT_GROUP_ICON)
    if group_off is None or not (group_off & PE_RESOURCE_SUBDIR_BIT):
        raise ValueError("missing PE RT_GROUP_ICON resource in .rsrc")
    icon_off = root_map.get(RT_ICON)
    if icon_off is None or not (icon_off & PE_RESOURCE_SUBDIR_BIT):
        raise ValueError("missing PE RT_ICON resources in .rsrc")

    _, icon_id_entries = read_dir(icon_off & ~PE_RESOURCE_SUBDIR_BIT)
    rt_icon_sizes: dict[int, int] = {}
    for icon_id, lang_off in icon_id_entries:
        if not (lang_off & PE_RESOURCE_SUBDIR_BIT):
            raise ValueError("malformed PE RT_ICON directory")
        rt_icon_sizes[icon_id] = len(read_leaf_data(lang_off & ~PE_RESOURCE_SUBDIR_BIT))

    named_groups, id_groups = read_dir(group_off & ~PE_RESOURCE_SUBDIR_BIT)
    group_entries = named_groups + id_groups
    if not group_entries:
        raise ValueError("empty PE RT_GROUP_ICON directory")
    _, group_lang_off = group_entries[0]
    if not (group_lang_off & PE_RESOURCE_SUBDIR_BIT):
        raise ValueError("malformed PE RT_GROUP_ICON directory")
    group_data = read_leaf_data(group_lang_off & ~PE_RESOURCE_SUBDIR_BIT)
    if len(group_data) < 6:
        raise ValueError("truncated PE RT_GROUP_ICON payload")
    reserved, icon_type, frame_count = struct.unpack_from("<HHH", group_data, 0)
    if reserved != 0 or icon_type != 1 or frame_count == 0:
        raise ValueError("invalid PE RT_GROUP_ICON header")
    if len(group_data) < 6 + 14 * frame_count:
        raise ValueError("truncated PE RT_GROUP_ICON entries")
    for idx in range(frame_count):
        bytes_in_res, n_id = struct.unpack_from("<IH", group_data, 6 + 14 * idx + 8)
        if rt_icon_sizes.get(n_id) != bytes_in_res:
            raise ValueError("PE RT_GROUP_ICON references missing or mismatched RT_ICON entry")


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
    for dll in imported_dlls(blob, pe):
        if dll.lower().startswith((b"vcruntime", b"msvcp", b"api-ms-win-crt")):
            raise ValueError("external Visual C++ runtime import in desktop executable")
    check_pe_icon_resource(blob, pe)


def check_build_info(executable: Path, *, expected_revision: str | None = None) -> None:
    result = subprocess.run(
        [str(executable), "--print-build-info"], check=True, capture_output=True, timeout=30,
    )
    expected = (
        expected_revision
        if expected_revision is not None
        else desktop.read_git_head_revision(ROOT)
    )
    try:
        info = desktop.validate_build_info_payload(
            result.stdout.decode("utf-8"),
            expected_engine_revision=expected,
        )
    except ValueError:
        raise ValueError(
            "invalid, game-linked, or engine_revision-mismatched desktop build"
        ) from None
    if info.get("linked_title") is not None or info.get("engine_revision") != expected:
        raise ValueError("expected an unlinked build stamped with the exact git HEAD engine revision")


def section_ranges(blob: bytes):
    """Raw file offsets in the PE section table already checked by check_pe."""
    pe = struct.unpack_from("<I", blob, 60)[0]
    table = pe + 24 + struct.unpack_from("<H", blob, pe + 20)[0]
    for index in range(struct.unpack_from("<H", blob, pe + 6)[0]):
        name, size, start = struct.unpack_from("<8s8xII", blob, table + 40 * index)
        name = name.rstrip(b"\0")
        # Never print arbitrary bytes from the executable in public logs.
        known = (b".text", b".rdata", b".data", b".pdata", b".rsrc", b".reloc", b".tls")
        label = name.decode("ascii") if name in known else f"section-{index + 1}"
        yield start, start + size, label


def check_paths(stage: Path) -> None:
    checks = desktop.host_path_patterns(home_dir=Path.home(), repo_root=ROOT)
    roots = [
        ("builder repo root path", str(ROOT.resolve()).replace("\\", "/")),
        ("builder home directory path", str(Path.home().resolve()).replace("\\", "/")),
        ("user profile", "/users/"),
        ("user profile", "/home/"),
    ]
    counts = Counter()
    for name in FILES:
        data = (stage / name).read_bytes()
        # Keep every shared check, including username-only hits. Deduplicate
        # matches found again after case and separator normalization.
        hits = {(m.start(), "utf-8", kind) for kind, pattern in checks for m in pattern.finditer(data)}
        lower = data.lower()
        for encoding in ("utf-8", "utf-16le"):
            normalized = lower.replace("\\".encode(encoding), "/".encode(encoding))
            for kind, root in roots:
                needle = re.escape(root.encode(encoding).lower())
                hits.update((m.start(), encoding, kind) for m in re.finditer(needle, normalized))
        sections = list(section_ranges(data)) if name == "fn64.exe" else []
        for offset, encoding, kind in hits:
            section = next((label for lo, hi, label in sections if lo <= offset < hi),
                           "outside-sections" if sections else "file")
            counts[name, section, encoding, kind] += 1
    if counts:
        report = "; ".join(f"{' '.join(key)}: {count}" for key, count in sorted(counts.items()))
        raise ValueError("host paths found: " + report)


def package(
    binary: Path,
    output: Path,
    *,
    ci_preview: bool = False,
    denylist_status_out: Path | None = None,
    expected_revision: str | None = None,
) -> bool:
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as work:
        stage = Path(work) / "stage"
        stage.mkdir()
        executable = stage / FILES[0]
        shutil.copyfile(binary, executable)
        (stage / README_NAME).write_text(readme_text(), encoding="ascii", newline="\n")
        for name, source in NOTICES.items():
            shutil.copyfile(ROOT / source, stage / name)
        check_pe(executable.read_bytes())
        check_build_info(executable, expected_revision=expected_revision)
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
        if denylist_status_out is not None:
            with denylist_status_out.open("a", encoding="ascii", newline="\n") as out_fh:
                out_fh.write(f"denylist_audited={'true' if present else 'false'}\n")
        return present


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--ci-preview", action="store_true")
    parser.add_argument("--denylist-status-out", type=Path, default=None)
    parser.add_argument("--expected-revision", default=None)
    args = parser.parse_args()
    package(
        args.binary.resolve(),
        args.output.resolve(),
        ci_preview=args.ci_preview,
        denylist_status_out=args.denylist_status_out,
        expected_revision=args.expected_revision,
    )
