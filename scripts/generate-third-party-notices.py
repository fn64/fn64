#!/usr/bin/env python3
"""Generate and verify THIRD-PARTY-NOTICES.txt for desktop preview packages.

Modes:
  --write       Regenerate THIRD-PARTY-NOTICES.txt from Cargo.lock, cargo metadata,
                and bundled repository/registry license files.
  --check       Verify THIRD-PARTY-NOTICES.txt matches freshly generated output
                byte-for-byte (uses offline cargo metadata).
  --check-lock  Fast pure-Python check against Cargo.lock and required notice
                sections (no cargo invocation; suitable for pre-build CI tests).
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
import tomllib

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_OUTPUT = REPO_ROOT / "THIRD-PARTY-NOTICES.txt"
ARES_LICENSE = REPO_ROOT / "crates/fn64-shell/data/cartridge-accessories.LICENSE"
WGPU_HAL_DIR = REPO_ROOT / "vendor/wgpu-hal-30.0.0"
UI_FONT_LICENSES = (
    ("Instrument Sans", "crates/fn64-ui/assets/fonts/LICENSES/OFL-InstrumentSans.txt"),
    ("Inter", "crates/fn64-ui/assets/fonts/LICENSES/OFL-Inter.txt"),
    ("JetBrains Mono", "crates/fn64-ui/assets/fonts/LICENSES/OFL-JetBrainsMono.txt"),
)
EPAINT_FONT_FILES = (
    ("Hack-Regular.ttf", "fonts/Hack-Regular.txt", "MIT AND Bitstream Vera License (DejaVu public domain)"),
    ("Ubuntu-Light.ttf", "fonts/UFL.txt", "Ubuntu-font-1.0"),
    ("NotoEmoji-Regular.ttf", "fonts/OFL.txt", "OFL-1.1"),
    ("emoji-icon-font.ttf", "fonts/emoji-icon-font-mit-license.txt", "MIT"),
)
SPECIAL_CRATE_LICENSES = (
    ("adler2", ("LICENSE-0BSD",)),
    ("arrayref", ("LICENSE",)),
    ("aws-lc-rs", ("LICENSE",)),
    ("aws-lc-sys", ("LICENSE",)),
    ("cfg_aliases", ("NOTICES.md",)),
    ("dunce", ("LICENSE",)),
    ("foldhash", ("LICENSE",)),
    ("inotify", ("LICENSE",)),
    ("inotify-sys", ("LICENSE",)),
    ("libloading", ("LICENSE",)),
    ("ogg", ("LICENSE",)),
    ("option-ext", ("LICENSE.txt",)),
    ("ring", ("LICENSE", "LICENSE-BoringSSL", "LICENSE-other-bits")),
    ("rustc_apfloat", ("LICENSE.txt",)),
    ("rustls-webpki", ("LICENSE",)),
    ("slotmap", ("LICENSE",)),
    ("subtle", ("LICENSE",)),
    ("tiny-skia", ("LICENSE",)),
    ("unicode-ident", ("LICENSE-UNICODE",)),
    ("untrusted", ("LICENSE.txt",)),
    ("xxhash-rust", ("LICENSE",)),
)
ASCII_REPLACEMENTS = str.maketrans({
    "\u00a9": "(c)",
    "\u00a0": " ",
    "\u2018": "'",
    "\u2019": "'",
    "\u201c": '"',
    "\u201d": '"',
    "\u2013": "-",
    "\u2014": "--",
})
INVENTORY_HEADER = "## 4. Rust Workspace Third-Party Dependencies (Cargo.lock)"
INVENTORY_LINE_RE = re.compile(r"^- ([A-Za-z0-9_.-]+) ([0-9A-Za-z.+_-]+) \| ")

UNLICENSE_TEXT = """This is free and unencumbered software released into the public domain.

Anyone is free to copy, modify, publish, use, compile, sell, or
distribute this software, either in source code form or as a compiled
binary, for any purpose, commercial or non-commercial, and by any
means.

In jurisdictions that recognize copyright laws, the author or authors
of this software dedicate any and all copyright interest in the
software to the public domain. We make this dedication for the benefit
of the public at large and to the detriment of our heirs and
successors. We intend this dedication to be an overt act of
relinquishment in perpetuity of all present and future rights to this
software under copyright law.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
IN NO EVENT SHALL THE AUTHORS BE LIABLE FOR ANY CLAIM, DAMAGES OR
OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE,
ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR
OTHER DEALINGS IN THE SOFTWARE.

For more information, please refer to <https://unlicense.org/>"""

LLVM_EXCEPTION_TEXT = """---- LLVM Exceptions to the Apache 2.0 License ----

As an exception, if, as a result of your compiling your source code, portions
of this Software are embedded into an Object form of such source code, you
may redistribute such embedded portions in such Object form without complying
with the conditions of Sections 4(a), 4(b) and 4(d) of the License.

In addition, if you combine or link compiled forms of this Software with
software that is licensed under the GPLv2 ("Combined Software") and if a
court of competent jurisdiction determines that the patent provision (Section
3), the indemnity provision (Section 9) or other Section 4 conditions of the
License conflict with the conditions of the GPLv2, you may retroactively and
prospectively choose to deem waived or otherwise exclude such Section(s) of
the License, but only in their entirety and only with respect to the Combined
Software."""

ZPL_2_1_TEXT = """Zope Public License (ZPL) Version 2.1

A copyright notice accompanies this license document that identifies the
copyright holders.

This license has been certified as open source. It has also been designated as
GPL compatible by the Free Software Foundation (FSF).

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions in source code must retain the accompanying copyright
   notice, this list of conditions, and the following disclaimer.

2. Redistributions in binary form must reproduce the accompanying copyright
   notice, this list of conditions, and the following disclaimer in the
   documentation and/or other materials provided with the distribution.

3. Names of the copyright holders must not be used to endorse or promote
   products derived from this software without prior written permission from
   the copyright holders.

4. The right to distribute this software or to use it for any purpose does not
   give you the right to use Servicemarks (sm) or Trademarks (tm) of the
   copyright holders. Use of them is covered by separate agreement with the
   copyright holders.

5. If any files are modified, you must cause the modified files to carry
   prominent notices stating that you changed the files and the date of any
   change.

Disclaimer

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS ``AS IS'' AND ANY EXPRESSED
OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES
OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO
EVENT SHALL THE COPYRIGHT HOLDERS BE LIABLE FOR ANY DIRECT, INDIRECT,
INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE,
EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE."""


def normalize_ascii(text: str, *, label: str) -> str:
    cleaned = text.replace("\r\n", "\n").replace("\r", "\n").translate(ASCII_REPLACEMENTS)
    if not cleaned.isascii():
        bad = sorted({f"U+{ord(ch):04X}" for ch in cleaned if ord(ch) >= 128})
        raise ValueError(f"non-ASCII characters remain in {label}: {', '.join(bad[:10])}")
    lines = [line.rstrip() for line in cleaned.splitlines()]
    while lines and not lines[0]:
        lines.pop(0)
    while lines and not lines[-1]:
        lines.pop()
    return "\n".join(lines)


def read_normalized(path: Path) -> str:
    if not path.is_file():
        raise FileNotFoundError(f"required license/notice file missing: {path}")
    return normalize_ascii(path.read_text(encoding="utf-8"), label=path.name)


def load_cargo_metadata(*, offline: bool = True) -> dict:
    cmd = ["cargo", "metadata", "--locked", "--format-version", "1"]
    if offline:
        cmd.append("--offline")
    raw = subprocess.check_output(cmd, cwd=REPO_ROOT, text=True)
    return json.loads(raw)


def workspace_member_names(repo_root: Path = REPO_ROOT) -> set[str]:
    root_toml = tomllib.loads((repo_root / "Cargo.toml").read_text(encoding="utf-8"))
    members = root_toml.get("workspace", {}).get("members", [])
    names: set[str] = set()
    for member in members:
        manifest = tomllib.loads((repo_root / member / "Cargo.toml").read_text(encoding="utf-8"))
        pkg_name = manifest.get("package", {}).get("name")
        if isinstance(pkg_name, str) and pkg_name:
            names.add(pkg_name)
    return names


def lock_third_party_packages(repo_root: Path = REPO_ROOT) -> list[tuple[str, str]]:
    ws_names = workspace_member_names(repo_root)
    lock_doc = tomllib.loads((repo_root / "Cargo.lock").read_text(encoding="utf-8"))
    packages = [
        (pkg["name"], pkg["version"])
        for pkg in lock_doc.get("package", [])
        if pkg.get("name") not in ws_names
    ]
    return sorted(packages)


def format_package_source(pkg: dict, repo_root: Path = REPO_ROOT) -> str:
    source = pkg.get("source")
    if isinstance(source, str) and source.startswith("registry+"):
        url = pkg.get("repository") or pkg.get("homepage")
        if url:
            return normalize_ascii(str(url), label=f"{pkg['name']} url")
        return f"https://crates.io/crates/{pkg['name']}/{pkg['version']}"
    manifest = Path(pkg["manifest_path"]).resolve().parent
    rel = manifest.relative_to(repo_root.resolve()).as_posix()
    url = pkg.get("repository") or pkg.get("homepage")
    if url:
        return f"vendored: {rel} ({normalize_ascii(str(url), label=pkg['name'])})"
    return f"vendored: {rel}"


def generate_notices(*, offline: bool = True) -> str:
    meta = load_cargo_metadata(offline=offline)
    workspace_ids = set(meta["workspace_members"])
    third_party = sorted(
        (pkg for pkg in meta["packages"] if pkg["id"] not in workspace_ids),
        key=lambda pkg: (pkg["name"], pkg["version"]),
    )

    by_name: dict[str, list[dict]] = {}
    for pkg in third_party:
        by_name.setdefault(pkg["name"], []).append(pkg)

    epaint_pkgs = by_name.get("epaint_default_fonts", [])
    if not epaint_pkgs:
        raise ValueError("epaint_default_fonts not found in cargo metadata")
    epaint_pkg = epaint_pkgs[-1]
    epaint_dir = Path(epaint_pkg["manifest_path"]).parent

    out: list[str] = []
    out.append("fn64 Third-Party Software, Data, and Font Notices")
    out.append("=================================================")
    out.append("")
    out.append("fn64 itself is dual-licensed under MIT OR Apache-2.0 (see LICENSE-MIT and")
    out.append("LICENSE-APACHE shipped alongside this file). Desktop packages statically link")
    out.append("third-party Rust crates, embed UI fonts, and include clean-room hardware")
    out.append("reference data whose license notices are collected below.")
    out.append("")
    out.append("Generated deterministically by scripts/generate-third-party-notices.py from")
    out.append("Cargo.lock, cargo metadata, and bundled repository/registry license files.")
    out.append("")

    # Section 1: Bundled data & vendored crates
    out.append("## 1. Bundled Data and Vendored Source Notices")
    out.append("")
    out.append("### ares cartridge accessories data (ISC)")
    out.append("Source path: crates/fn64-shell/data/cartridge-accessories.LICENSE")
    out.append("")
    out.append(read_normalized(ARES_LICENSE))
    out.append("")
    out.append("### wgpu-hal 30.0.0 (vendored patch, MIT OR Apache-2.0)")
    out.append("Source path: vendor/wgpu-hal-30.0.0 (upstream: https://github.com/gfx-rs/wgpu)")
    out.append("Note: fn64 applies a local macOS Metal surface occlusion/drawable-timeout")
    out.append("patch documented in vendor/README.md. Upstream MIT notice:")
    out.append("")
    out.append(read_normalized(WGPU_HAL_DIR / "LICENSE.MIT"))
    out.append("")

    # Section 2: Bundled UI fonts (fn64-ui)
    out.append("## 2. Bundled UI Fonts (fn64-ui, SIL OFL-1.1)")
    out.append("")
    out.append("The fn64 desktop UI embeds the following SIL Open Font License 1.1 fonts.")
    out.append("Full verbatim OFL-1.1 license files are also shipped alongside this notice:")
    out.append("")
    for font_name, rel_path in UI_FONT_LICENSES:
        text = read_normalized(REPO_ROOT / rel_path)
        first_line = text.splitlines()[0]
        out.append(f"- {font_name} ({Path(rel_path).name}): {first_line}")
    out.append("")

    # Section 3: Embedded egui default fonts
    out.append(f"## 3. Embedded Default UI Fonts (epaint_default_fonts {epaint_pkg['version']})")
    out.append("")
    out.append("The fn64 desktop executable embeds the default fonts from the")
    out.append(f"epaint_default_fonts {epaint_pkg['version']} crate. Their verbatim license notices follow:")
    out.append("")
    for ttf_name, lic_rel, lic_summary in EPAINT_FONT_FILES:
        out.append(f"### {ttf_name} ({lic_summary})")
        out.append("")
        out.append(read_normalized(epaint_dir / lic_rel))
        out.append("")

    # Section 4: Rust dependency inventory
    out.append(INVENTORY_HEADER)
    out.append("")
    out.append(f"Total third-party packages locked in workspace Cargo.lock: {len(third_party)}")
    out.append("Format: - <crate> <version> | <SPDX license expression> | <source/repository>")
    out.append("")
    for pkg in third_party:
        lic = normalize_ascii(str(pkg.get("license") or "UNKNOWN"), label=f"{pkg['name']} license")
        src = format_package_source(pkg)
        out.append(f"- {pkg['name']} {pkg['version']} | {lic} | {src}")
    out.append("")

    # Section 5: Specific crate notices & non-MIT/Apache-only license texts
    out.append("## 5. Specific Third-Party Crate License and Notice Texts")
    out.append("")
    out.append("For crates carrying upstream NOTICE files or licenses beyond plain")
    out.append("MIT/Apache-2.0 (including ISC, BSD-2-Clause, BSD-3-Clause, 0BSD, Zlib,")
    out.append("BSL-1.0, MPL-2.0, Unicode-3.0, CC0-1.0, LLVM-exception, and crypto notices),")
    out.append("the upstream license/notice texts are reproduced below:")
    out.append("")
    for crate_name, filenames in SPECIAL_CRATE_LICENSES:
        versions = by_name.get(crate_name, [])
        if not versions:
            raise ValueError(f"expected crate {crate_name!r} in cargo metadata")
        ver_list = ", ".join(p["version"] for p in versions)
        pkg_dir = Path(versions[-1]["manifest_path"]).parent
        lic_expr = normalize_ascii(str(versions[-1].get("license") or ""), label=crate_name)
        src = format_package_source(versions[-1])
        out.append(f"### {crate_name} ({ver_list}) [{lic_expr}]")
        out.append(f"Source: {src}")
        for fname in filenames:
            out.append(f"--- {fname} ---")
            out.append(read_normalized(pkg_dir / fname))
        out.append("")

    # Section 6: Common license texts
    out.append("## 6. Common License Texts")
    out.append("")
    out.append("### MIT License")
    out.append("")
    out.append(read_normalized(REPO_ROOT / "LICENSE-MIT"))
    out.append("")
    out.append("### Apache License, Version 2.0")
    out.append("")
    out.append(read_normalized(REPO_ROOT / "LICENSE-APACHE"))
    out.append("")
    out.append("### The Unlicense")
    out.append("")
    out.append(UNLICENSE_TEXT)
    out.append("")

    # Section 7: Redistributable Native AOT Layer 2 compiler toolchain notices
    out.append("## 7. Redistributable Native AOT Layer 2 Compiler Toolchain Notices")
    out.append("")
    out.append("When fn64 distributes independently cached Native AOT Layer 2 compiler packs")
    out.append("(toolchain-<rustc-version>-<platform>.tar.zst), those packs redistribute only")
    out.append("permissively licensed toolchain components:")
    out.append("")
    out.append("- Rust compiler and standard library (rustc, rust-std): MIT OR Apache-2.0")
    out.append("  Upstream: https://github.com/rust-lang/rust (see MIT and Apache-2.0 texts above)")
    out.append("- LLVM toolchain components (llvm-tools, lld, rust-lld, clang, llvm-ar):")
    out.append("  Apache-2.0 WITH LLVM-exception")
    out.append("  Upstream: https://github.com/llvm/llvm-project")
    out.append("- mingw-w64 UCRT link stubs (windows-gnullvm self-contained CRT objects and")
    out.append("  Win32/UCRT import archives from mingw-w64-crt such as crt2.o, dllcrt2.o,")
    out.append("  libadvapi32.a, libbcrypt.a, libd3d12.a, libdxgi.a, libgdi32.a, libkernel32.a,")
    out.append("  libole32.a, liboleaut32.a, libshell32.a, libucrt.a, libucrtbase.a, libwinmm.a):")
    out.append("  ZPL-2.1 (Zope Public License 2.1) and public-domain / permissive runtime notices")
    out.append("  Upstream: https://www.mingw-w64.org/")
    out.append("")
    out.append("Clean-IP boundary: fn64 Layer 1 and Layer 2 packs never bundle proprietary")
    out.append("Microsoft MSVC or Windows SDK binaries/libraries (link.exe, cl.exe, msvcrt.lib,")
    out.append("ucrt.lib, kernel32.lib) and never bundle GPL-licensed GNU toolchain binaries")
    out.append("(gcc, g++, ld.bfd, or GPL-only libgcc objects without runtime exception).")
    out.append("")
    out.append("### Apache-2.0 WITH LLVM-exception")
    out.append("")
    out.append(LLVM_EXCEPTION_TEXT)
    out.append("")
    out.append("### Zope Public License (ZPL) Version 2.1 (mingw-w64)")
    out.append("")
    out.append(ZPL_2_1_TEXT)
    out.append("")

    rendered = "\n".join(out)
    if not rendered.isascii():
        raise ValueError("generated THIRD-PARTY-NOTICES.txt is not pure ASCII")
    return rendered


def check_against_lock(
    notices_path: Path = DEFAULT_OUTPUT,
    repo_root: Path = REPO_ROOT,
) -> list[str]:
    """Fast pure-Python verification of THIRD-PARTY-NOTICES.txt against Cargo.lock."""
    problems: list[str] = []
    if not notices_path.is_file():
        return [f"missing notices file: {notices_path}"]

    raw = notices_path.read_bytes()
    if not raw:
        return [f"empty notices file: {notices_path}"]
    if b"\r" in raw:
        problems.append("THIRD-PARTY-NOTICES.txt must use LF line endings only")
    if not raw.isascii():
        problems.append("THIRD-PARTY-NOTICES.txt must be pure ASCII")
        return problems

    text = raw.decode("ascii")
    required_markers = (
        "Copyright (c) 2004-2025 ares team",
        "wgpu-hal 30.0.0",
        "Instrument Sans",
        "Inter",
        "JetBrains Mono",
        "Hack-Regular.ttf",
        "BITSTREAM VERA LICENSE",
        "Ubuntu-Light.ttf",
        "UBUNTU FONT LICENCE Version 1.0",
        "NotoEmoji-Regular.ttf",
        "SIL OPEN FONT LICENSE Version 1.1",
        "emoji-icon-font.ttf",
        "Copyright (c) 2014 John Slegers",
        "aws-lc-rs",
        "aws-lc-sys",
        "ring",
        "MPL-2.0",
        "BSL-1.0",
        "Unicode-3.0",
        "BSD-2-Clause",
        "BSD-3-Clause",
        "ISC",
        "Zlib",
        "Apache License",
        "MIT License",
        "The Unlicense",
        "Apache-2.0 WITH LLVM-exception",
        "LLVM Exceptions to the Apache 2.0 License",
        "ZPL-2.1",
        "Zope Public License (ZPL) Version 2.1",
        "mingw-w64",
    )
    for marker in required_markers:
        if marker not in text:
            problems.append(f"missing required notice marker: {marker!r}")

    if INVENTORY_HEADER not in text:
        problems.append(f"missing dependency inventory header: {INVENTORY_HEADER!r}")
        return problems

    inventory_section = text.split(INVENTORY_HEADER, 1)[1].split("\n## ", 1)[0]
    listed: list[tuple[str, str]] = []
    for line in inventory_section.splitlines():
        match = INVENTORY_LINE_RE.match(line)
        if match:
            listed.append((match.group(1), match.group(2)))

    expected = lock_third_party_packages(repo_root)
    listed_set = set(listed)
    expected_set = set(expected)
    missing = sorted(expected_set - listed_set)
    extra = sorted(listed_set - expected_set)
    if missing:
        sample = ", ".join(f"{n} {v}" for n, v in missing[:8])
        problems.append(f"{len(missing)} Cargo.lock package(s) missing from THIRD-PARTY-NOTICES.txt: {sample}")
    if extra:
        sample = ", ".join(f"{n} {v}" for n, v in extra[:8])
        problems.append(f"{len(extra)} stale package(s) in THIRD-PARTY-NOTICES.txt not in Cargo.lock: {sample}")
    if listed != sorted(listed):
        problems.append("THIRD-PARTY-NOTICES.txt dependency inventory is not sorted deterministically")
    return problems


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--write", action="store_true", help="write THIRD-PARTY-NOTICES.txt")
    mode.add_argument("--check", action="store_true", help="check exact match against cargo metadata")
    mode.add_argument("--check-lock", action="store_true", help="fast pure-Python check against Cargo.lock")
    parser.add_argument("--output", type=Path, default=DEFAULT_OUTPUT)
    parser.add_argument("--online", action="store_true", help="allow cargo metadata without --offline")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.check_lock:
        problems = check_against_lock(args.output)
        if problems:
            for problem in problems:
                print(f"third-party-notices: FAIL: {problem}", file=sys.stderr)
            return 1
        print(f"third-party-notices: ok ({len(lock_third_party_packages())} locked packages verified)")
        return 0

    rendered = generate_notices(offline=not args.online)
    if args.write:
        args.output.write_text(rendered, encoding="ascii", newline="\n")
        print(f"third-party-notices: wrote {args.output} ({len(rendered)} bytes)")
        return 0

    if not args.output.is_file():
        print(f"third-party-notices: FAIL: missing {args.output}", file=sys.stderr)
        return 1
    current = args.output.read_text(encoding="utf-8")
    if current != rendered:
        print(
            "third-party-notices: FAIL: THIRD-PARTY-NOTICES.txt is out of date; "
            "run `python3 scripts/generate-third-party-notices.py --write`",
            file=sys.stderr,
        )
        return 1
    print(f"third-party-notices: exact check ok ({len(rendered)} bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
