#!/usr/bin/env python3
"""Zip the content-free desktop app for Windows x64 (docs/CI.md, "Windows package").

Takes the `fn64.exe` a release build made and writes
`<out>/fn64-<version>-windows-x64.zip`: the executable, the licenses, a short
README and `fn64-package.json`. The result is byte-identical for identical inputs.

A windowed program that cannot start shows a player nothing useful, so the
executable is checked first: x86-64, windowed, carrying its icon and version
details, and not importing the Visual C++ runtime, which a clean Windows lacks.

`scripts/fn64-pack.py` is the other packager: it wraps an executable with a game
linked into it.

Usage: package-windows-portable.py --exe fn64.exe --version V [--revision SHA] --out DIR
       package-windows-portable.py --self-test
"""
import argparse
import hashlib
import json
import re
import struct
import sys
import tempfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MACHINE_AMD64 = 0x8664
PE32_PLUS = 0x20B
SUBSYSTEM_WINDOWS = 2
RT_ICON_GROUP, RT_VERSION = 14, 16
IMPORT_DIRECTORY, RESOURCE_DIRECTORY = 1, 2
VERSION = re.compile(r"[0-9A-Za-z][0-9A-Za-z.+-]*")

README = """\
fn64 {version} for Windows x64

Unzip this folder anywhere and run fn64.exe. Choose a Nintendo 64 ROM in the
window, or drop one on it. No game is included: use a ROM you own.

Windows may warn that the publisher is unknown, because this build is not
signed. Choose "More info", then "Run anyway".

If it closes by itself, start it from a terminal (Command Prompt or PowerShell)
in this folder to see why:

    .\\fn64.exe

.\\fn64.exe --help lists the options. Send the [fn64-stack] lines it prints with
any problem report.
"""


class Pe:
    """The few PE header fields this script checks."""

    def __init__(self, data):
        self.data = data
        if data[:2] != b"MZ":
            raise ValueError("not a Windows executable")
        header = self.u32(0x3C)
        if data[header:header + 4] != b"PE\0\0":
            raise ValueError("not a PE executable")
        self.machine, sections = struct.unpack_from("<HH", data, header + 4)
        optional_size = struct.unpack_from("<H", data, header + 20)[0]
        optional = header + 24
        if struct.unpack_from("<H", data, optional)[0] != PE32_PLUS:
            raise ValueError("not a 64-bit executable")
        self.subsystem = struct.unpack_from("<H", data, optional + 68)[0]
        self.directories = optional + 112
        table = optional + optional_size
        # (virtual address, file size, file offset)
        self.sections = [
            struct.unpack_from("<III", data, table + 40 * index + 12) for index in range(sections)
        ]

    def u32(self, at):
        return struct.unpack_from("<I", self.data, at)[0]

    def offset(self, rva):
        for address, size, start in self.sections:
            if address <= rva < address + size:
                return start + rva - address
        raise ValueError(f"address {rva:#x} is in no section")

    def directory(self, index):
        rva = self.u32(self.directories + 8 * index)
        return self.offset(rva) if rva else None

    def imports(self):
        at, names = self.directory(IMPORT_DIRECTORY), []
        while at is not None and (name := self.u32(at + 12)):
            start = self.offset(name)
            names.append(self.data[start:self.data.index(b"\0", start)].decode("ascii"))
            at += 20
        return names

    def resource_types(self):
        at = self.directory(RESOURCE_DIRECTORY)
        if at is None:
            return set()
        named, numbered = struct.unpack_from("<HH", self.data, at + 12)
        return {self.u32(at + 16 + 8 * index) for index in range(named, named + numbered)}


def problems(pe):
    found = []
    if pe.machine != MACHINE_AMD64:
        found.append(f"machine {pe.machine:#x} is not x86-64")
    if pe.subsystem != SUBSYSTEM_WINDOWS:
        found.append(f"subsystem {pe.subsystem} is not windowed: is this a debug build?")
    if not {RT_ICON_GROUP, RT_VERSION} <= pe.resource_types():
        found.append("the icon or version resource is missing")
    runtime = [name for name in pe.imports() if re.match(r"(vcruntime|msvcp)\d", name, re.I)]
    if runtime:
        found.append(f"imports {', '.join(runtime)}: build with -C target-feature=+crt-static")
    return found


def package(exe, version, revision, out):
    if not VERSION.fullmatch(version):
        raise ValueError(f"version {version!r} is not usable in a file name")
    data = exe.read_bytes()
    found = problems(Pe(data))
    if found:
        raise ValueError(f"{exe}: " + "; ".join(found))
    name = f"fn64-{version}-windows-x64"
    metadata = {
        "schema": "fn64.windows-portable.v1",
        "version": version,
        "revision": revision,
        "target": "x86_64-pc-windows-msvc",
        "executable_sha256": hashlib.sha256(data).hexdigest(),
    }
    files = {
        "fn64.exe": data,
        "README.txt": README.format(version=version).replace("\n", "\r\n").encode(),
        "LICENSE-MIT.txt": (ROOT / "LICENSE-MIT").read_bytes(),
        "LICENSE-APACHE.txt": (ROOT / "LICENSE-APACHE").read_bytes(),
        "fn64-package.json": (json.dumps(metadata, indent=2) + "\n").encode(),
    }
    out.mkdir(parents=True, exist_ok=True)
    target = out / f"{name}.zip"
    with zipfile.ZipFile(target, "w") as archive:
        for file, content in files.items():
            entry = zipfile.ZipInfo(f"{name}/{file}", date_time=(1980, 1, 1, 0, 0, 0))
            entry.compress_type = zipfile.ZIP_DEFLATED
            archive.writestr(entry, content)
    return target


def fake_exe(machine=MACHINE_AMD64, subsystem=SUBSYSTEM_WINDOWS, dll=b"KERNEL32.dll",
             resources=(3, RT_ICON_GROUP, RT_VERSION)):
    """One section at address 0x1000 holding an import table and a resource root."""
    section = bytearray(0x200)
    struct.pack_into("<I", section, 12, 0x1000 + 0x80)
    section[0x80:0x80 + len(dll)] = dll
    struct.pack_into("<HH", section, 0x100 + 12, 0, len(resources))
    for index, kind in enumerate(resources):
        struct.pack_into("<I", section, 0x100 + 16 + 8 * index, kind)
    headers = bytearray(0x200)
    headers[:2] = b"MZ"
    struct.pack_into("<I", headers, 0x3C, 0x40)
    headers[0x40:0x44] = b"PE\0\0"
    struct.pack_into("<HH", headers, 0x44, machine, 1)
    struct.pack_into("<H", headers, 0x40 + 20, 240)
    optional = 0x40 + 24
    struct.pack_into("<H", headers, optional, PE32_PLUS)
    struct.pack_into("<H", headers, optional + 68, subsystem)
    struct.pack_into("<I", headers, optional + 112 + 8 * IMPORT_DIRECTORY, 0x1000)
    struct.pack_into("<I", headers, optional + 112 + 8 * RESOURCE_DIRECTORY, 0x1100)
    struct.pack_into("<III", headers, optional + 240 + 12, 0x1000, 0x200, 0x200)
    return bytes(headers + section)


def self_test():
    assert problems(Pe(fake_exe())) == []
    for bad, word in (
        (dict(machine=0xAA64), "x86-64"),
        (dict(subsystem=3), "windowed"),
        (dict(dll=b"VCRUNTIME140_1.dll"), "crt-static"),
        (dict(resources=(3, RT_VERSION)), "icon"),
    ):
        found = problems(Pe(fake_exe(**bad)))
        assert len(found) == 1 and word in found[0], (bad, found)
    with tempfile.TemporaryDirectory() as temp:
        temp = Path(temp)
        exe = temp / "in.exe"
        exe.write_bytes(fake_exe())
        first = package(exe, "0.1.0-test", "abc", temp / "a")
        again = package(exe, "0.1.0-test", "abc", temp / "b")
        assert first.read_bytes() == again.read_bytes()
        root = "fn64-0.1.0-test-windows-x64"
        assert first.name == f"{root}.zip"
        with zipfile.ZipFile(first) as archive:
            assert all(name.startswith(f"{root}/") for name in archive.namelist())
            assert archive.read(f"{root}/fn64.exe") == fake_exe()
        for args in ((exe, "../up"), (Path(__file__), "1")):
            try:
                package(*args, "abc", temp / "c")
            except ValueError:
                continue
            raise AssertionError(f"accepted {args}")
    print("package-windows-portable self-test ok")


def main():
    if sys.argv[1:] == ["--self-test"]:
        return self_test()
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--revision", default="unknown")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    try:
        print(package(args.exe, args.version, args.revision, args.out))
    except (OSError, ValueError, struct.error) as error:
        sys.exit(f"package-windows-portable: {error}")


if __name__ == "__main__":
    main()
