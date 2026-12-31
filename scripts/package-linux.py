#!/usr/bin/env python3
"""Stage, audit and deterministically archive the unsigned, content-free Linux x64 shell."""

from __future__ import annotations

import argparse
from collections import Counter
import gzip
import importlib.util
import io
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parent.parent
ARCHIVE_ROOT = "fn64-linux-x64"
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
BINARY_NAME = "fn64"
README_NAME = "README.txt"
FILES = tuple(sorted((BINARY_NAME, README_NAME, *NOTICES)))
MAX_GLIBC_VERSION = (2, 35)
SHT_GNU_VERNEED = 0x6FFFFFFE
GLIBC_SYMBOL_RE = re.compile(rb"^GLIBC_(\d+)\.(\d+)(?:\.(\d+))?$")
KNOWN_ELF_SECTIONS = frozenset({
    b".text",
    b".rodata",
    b".data",
    b".bss",
    b".dynstr",
    b".strtab",
    b".comment",
    b".eh_frame",
})


def load_script(name: str):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {name}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


desktop = load_script("package-desktop-app")
audit = load_script("clean-ip-bundle-audit")


def readme_text() -> str:
    return (
        "fn64 Linux x64 Unsigned Preview\n"
        "===============================\n"
        "\n"
        "This archive contains an unsigned, content-free preview build of the fn64\n"
        "desktop shell for x86_64 Linux (Instant Play only; no game content included).\n"
        "The Native AOT recompiler currently requires building from source via\n"
        "./scripts/install-desktop-app.sh.\n"
        "\n"
        "Quick start:\n"
        "  sha256sum -c SHA256SUMS.txt --ignore-missing\n"
        "  tar -xzf fn64-linux-x64.tar.gz\n"
        "  cd fn64-linux-x64\n"
        "  ./fn64\n"
        "\n"
        "Choose a local image or drop it onto the home window. To inspect build\n"
        "metadata without opening a window, run:\n"
        "  ./fn64 --print-build-info\n"
        "\n"
        "Runtime prerequisites:\n"
        "  - x86_64 Linux with glibc >= 2.35 (built on Ubuntu 22.04; compatible with\n"
        "    Steam Deck, Debian 12+, and Ubuntu 22.04+)\n"
        "  - Vulkan loader and GPU Vulkan driver (e.g. libvulkan1 plus Mesa or\n"
        "    vendor Vulkan drivers)\n"
        "  - Wayland or X11 display session\n"
        "  - ALSA runtime (libasound2) for audio output\n"
        "  - libudev for gamepad discovery\n"
        "\n"
        "Notes:\n"
        "  - Save states do not carry across different fn64 versions; battery saves\n"
        "    (.srm/.eep/.fla/.mpk) are preserved.\n"
        "  - License notices for fn64 (MIT OR Apache-2.0), bundled ares accessory data,\n"
        "    embedded fonts, and statically linked dependencies are included in\n"
        "    THIRD-PARTY-NOTICES.txt and the accompanying license files.\n"
    )


def elf_glibc_versions(blob: bytes) -> list[tuple[int, int, int]]:
    """Parse ELF64 SHT_GNU_verneed (.gnu.version_r) for required GLIBC versions."""
    e_shoff = struct.unpack_from("<Q", blob, 40)[0]
    e_shentsize, e_shnum = struct.unpack_from("<HH", blob, 58)
    if (
        e_shoff == 0
        or e_shnum == 0
        or e_shentsize < 64
        or e_shoff + e_shentsize * e_shnum > len(blob)
    ):
        return []

    versions: list[tuple[int, int, int]] = []
    for index in range(e_shnum):
        hdr = e_shoff + index * e_shentsize
        _sh_name, sh_type = struct.unpack_from("<II", blob, hdr)
        if sh_type != SHT_GNU_VERNEED:
            continue
        sh_offset, sh_size, sh_link, sh_info = struct.unpack_from("<QQII", blob, hdr + 24)
        if sh_offset + sh_size > len(blob) or sh_link >= e_shnum:
            raise ValueError("invalid ELF .gnu.version_r section")
        str_hdr = e_shoff + sh_link * e_shentsize
        str_off, str_size = struct.unpack_from("<QQ", blob, str_hdr + 24)
        if str_off + str_size > len(blob):
            raise ValueError("invalid ELF .dynstr section linked from .gnu.version_r")
        dynstr = blob[str_off : str_off + str_size]

        pos = sh_offset
        end = sh_offset + sh_size
        for _ in range(sh_info):
            if pos + 16 > end:
                raise ValueError("truncated ELF Elf64_Verneed entry")
            _vn_version, vn_cnt, _vn_file, vn_aux, vn_next = struct.unpack_from("<HHIII", blob, pos)
            aux_pos = pos + vn_aux
            for _ in range(vn_cnt):
                if aux_pos + 16 > end:
                    raise ValueError("truncated ELF Elf64_Vernaux entry")
                _vna_hash, _vna_flags, _vna_other, vna_name, vna_next = struct.unpack_from(
                    "<IHHII", blob, aux_pos
                )
                if vna_name >= len(dynstr):
                    raise ValueError("out-of-bounds version string in .gnu.version_r")
                raw_name = dynstr[vna_name:].partition(b"\0")[0]
                match = GLIBC_SYMBOL_RE.match(raw_name)
                if match:
                    major = int(match.group(1))
                    minor = int(match.group(2))
                    patch = int(match.group(3) or 0)
                    versions.append((major, minor, patch))
                if vna_next == 0:
                    break
                aux_pos += vna_next
            if vn_next == 0:
                break
            pos += vn_next
    return versions


def check_elf(blob: bytes) -> None:
    """System V ABI ELF64 little-endian x86_64 executable or PIE header and glibc floor check."""
    if len(blob) < 64 or blob[:4] != b"\x7fELF":
        raise ValueError("missing ELF header")
    ei_class = blob[4]
    ei_data = blob[5]
    e_type, e_machine = struct.unpack_from("<HH", blob, 16)
    if ei_class != 2 or ei_data != 1 or e_type not in (2, 3) or e_machine != 62:
        raise ValueError("expected a Linux x86_64 ELF64 executable")
    glibc_versions = elf_glibc_versions(blob)
    if glibc_versions:
        highest = max(glibc_versions)
        if highest[:2] > MAX_GLIBC_VERSION:
            raise ValueError(
                f"Linux binary requires GLIBC_{highest[0]}.{highest[1]}, "
                f"exceeding maximum supported GLIBC_{MAX_GLIBC_VERSION[0]}.{MAX_GLIBC_VERSION[1]}"
            )


def elf_section_ranges(blob: bytes) -> list[tuple[int, int, str]]:
    """Best-effort ELF64 section file ranges for redacted path-leak diagnostics."""
    e_shoff = struct.unpack_from("<Q", blob, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", blob, 58)
    if (
        e_shoff == 0
        or e_shnum == 0
        or e_shentsize < 64
        or e_shoff + e_shentsize * e_shnum > len(blob)
    ):
        return []
    shstr = b""
    if e_shstrndx < e_shnum:
        str_hdr = e_shoff + e_shstrndx * e_shentsize
        str_off, str_size = struct.unpack_from("<QQ", blob, str_hdr + 24)
        if str_off + str_size <= len(blob):
            shstr = blob[str_off : str_off + str_size]

    ranges: list[tuple[int, int, str]] = []
    for index in range(e_shnum):
        hdr = e_shoff + index * e_shentsize
        sh_name, sh_type = struct.unpack_from("<II", blob, hdr)
        sh_offset, sh_size = struct.unpack_from("<QQ", blob, hdr + 24)
        # Skip SHT_NOBITS (8) and empty/out-of-bounds sections.
        if sh_type == 8 or sh_size == 0 or sh_offset + sh_size > len(blob):
            continue
        raw_name = b""
        if shstr and sh_name < len(shstr):
            raw_name = shstr[sh_name:].partition(b"\0")[0]
        # Never echo arbitrary bytes from the executable in public logs.
        label = raw_name.decode("ascii") if raw_name in KNOWN_ELF_SECTIONS else f"section-{index}"
        ranges.append((sh_offset, sh_offset + sh_size, label))
    return ranges


def check_build_info(executable: Path, *, expected_revision: str | None = None) -> None:
    result = subprocess.run(
        [str(executable), "--print-build-info"],
        check=True,
        capture_output=True,
        timeout=30,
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


def check_paths(stage: Path) -> None:
    checks = desktop.host_path_patterns(home_dir=Path.home(), repo_root=ROOT)
    roots = [
        ("builder repo root path", str(ROOT.resolve()).replace("\\", "/")),
        ("builder home directory path", str(Path.home().resolve()).replace("\\", "/")),
        ("user profile", "/users/"),
        ("user profile", "/home/"),
    ]
    counts: Counter[tuple[str, str, str]] = Counter()
    for name in FILES:
        data = (stage / name).read_bytes()
        hits = {(m.start(), kind) for kind, pattern in checks for m in pattern.finditer(data)}
        normalized = data.lower().replace(b"\\", b"/")
        for kind, root in roots:
            needle = re.escape(root.encode("utf-8").lower())
            hits.update((m.start(), kind) for m in re.finditer(needle, normalized))
        sections = elf_section_ranges(data) if name == BINARY_NAME else []
        for offset, kind in hits:
            section = next(
                (label for lo, hi, label in sections if lo <= offset < hi),
                "outside-sections" if sections else "file",
            )
            counts[name, section, kind] += 1
    if counts:
        report = "; ".join(f"{' '.join(key)}: {count}" for key, count in sorted(counts.items()))
        raise ValueError("host paths found: " + report)


def _write_deterministic_tar_gz(stage: Path, archive: Path) -> None:
    with archive.open("xb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as gz:
            with tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                root_info = tarfile.TarInfo(name=ARCHIVE_ROOT)
                root_info.type = tarfile.DIRTYPE
                root_info.mode = 0o755
                root_info.uid = 0
                root_info.gid = 0
                root_info.uname = ""
                root_info.gname = ""
                root_info.mtime = 0
                tar.addfile(root_info)

                for name in FILES:
                    payload = (stage / name).read_bytes()
                    info = tarfile.TarInfo(name=f"{ARCHIVE_ROOT}/{name}")
                    info.type = tarfile.REGTYPE
                    info.mode = 0o755 if name == BINARY_NAME else 0o644
                    info.size = len(payload)
                    info.uid = 0
                    info.gid = 0
                    info.uname = ""
                    info.gname = ""
                    info.mtime = 0
                    tar.addfile(info, io.BytesIO(payload))


def _verify_archive(stage: Path, archive: Path) -> None:
    expected_names = (ARCHIVE_ROOT, *(f"{ARCHIVE_ROOT}/{name}" for name in FILES))
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        if tuple(member.name for member in members) != expected_names:
            raise ValueError("tarball entries differ from audited stage")
        root_member = members[0]
        if (
            not root_member.isdir()
            or root_member.mode != 0o755
            or root_member.uid != 0
            or root_member.gid != 0
            or root_member.uname != ""
            or root_member.gname != ""
            or root_member.mtime != 0
        ):
            raise ValueError("tarball root directory metadata mismatch")
        for name, member in zip(FILES, members[1:]):
            expected_mode = 0o755 if name == BINARY_NAME else 0o644
            if (
                not member.isfile()
                or member.mode != expected_mode
                or member.uid != 0
                or member.gid != 0
                or member.uname != ""
                or member.gname != ""
                or member.mtime != 0
            ):
                raise ValueError(f"tarball member metadata mismatch: {name}")
            extracted = tar.extractfile(member)
            if extracted is None or extracted.read() != (stage / name).read_bytes():
                raise ValueError(f"tarball differs from audited stage: {name}")


def package(
    binary: Path,
    output: Path,
    *,
    ci_preview: bool = False,
    denylist_status_out: Path | None = None,
    expected_revision: str | None = None,
) -> bool:
    if not binary.is_file():
        raise FileNotFoundError(f"fn64 binary not found: {binary}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as work:
        stage = Path(work) / "stage"
        stage.mkdir()
        executable = stage / BINARY_NAME
        shutil.copyfile(binary, executable)
        executable.chmod(0o755)
        (stage / README_NAME).write_text(readme_text(), encoding="ascii", newline="\n")
        (stage / README_NAME).chmod(0o644)
        for name, source in NOTICES.items():
            dest = stage / name
            shutil.copyfile(ROOT / source, dest)
            dest.chmod(0o644)

        check_elf(executable.read_bytes())
        check_build_info(executable, expected_revision=expected_revision)
        clean, _ = audit.scan_content_free_bundle(stage, allowlist=frozenset(FILES), required=FILES)
        if not clean or set(stage.iterdir()) != {stage / name for name in FILES}:
            raise ValueError("unexpected or missing Linux package files")
        check_paths(stage)
        present, matches = desktop.scan_bundle_for_title_denylist(stage)
        if matches:
            raise ValueError("private title check failed")
        if not present:
            if not ci_preview or os.environ.get("GITHUB_ACTIONS") != "true":
                raise ValueError("missing private title denylist")
            print("::warning::Unsigned CI preview only. Private title denylist unavailable.")

        archive = Path(work) / "candidate.tar.gz"
        _write_deterministic_tar_gz(stage, archive)
        _verify_archive(stage, archive)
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
