#!/usr/bin/env python3
"""Lint: per-ROM behavior is not allowed in product code.

Every fn64 improvement models hardware or OS behavior that applies to all ROMs.
This lint fails when non-test Rust code changes behavior based on which ROM is
loaded, by looking for the two ways that shows up:

  rom-digest-conditional  a 64-hex SHA-256 literal that is a match-arm pattern or a
                          comparison operand (`"<hex>" =>`, `== "<hex>"`, `matches!`)
  ipl3-digest-outside-table
                          one of the known IPL3 boot-chip digests anywhere outside the
                          allowlisted module(s): the table is hardware-class
                          identification (a handful of CIC variants), kept in one place
  rom-header-conditional  a ROM header field (game code, internal name, CRC1/CRC2,
                          cart id, title id) compared to a literal, matched on, or
                          matched by a string predicate

Not flagged: comparing a header or digest to a non-literal (`rom_sha256 !=
expected`) is verification and receipt plumbing, and digest tables that are plain
data. Test code (`tests/`, `tests.rs`, `#[cfg(test)]` items), examples, benches and
`evidence/` are out of scope. The allowlist is .github/ci/per-rom-allowlist.json.

    lint-per-rom.py [--self-test] [--list-allowed]
"""
from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ALLOWLIST = ROOT / ".github" / "ci" / "per-rom-allowlist.json"

MESSAGE = (
    "per-ROM behavior is not allowed; fix the hardware/OS model generically "
    "(see docs/CLEAN-ROOM.md)"
)

SKIP_DIRS = {"tests", "benches", "examples", "evidence", "vendor", "target", "fixtures"}
HEX64 = r"[0-9a-fA-F]{64}"
FIELD = (
    r"(?:game_?code|cart(?:ridge)?_?id|crc_?[12]|rom_crc\w*|internal_name|rom_name|"
    r"header\.name|title_id|media_(?:code|id))"
)
# A zero or all-ones literal is a validity sentinel ("no game code"), not an identity.
LITERAL = (
    r"(?:b?\"[^\"\n]*\""
    r"|0x(?!0+\b|f+\b|0+_|f+_)[0-9a-fA-F_]+(?:u32|u64|u16|u8)?"
    r"|\b(?!0\b)[1-9]\d*\b)"
)

RE_HEX_ARM = re.compile(rf'"({HEX64})"\s*(?:\||=>)')
RE_HEX_CMP = re.compile(rf'(?:[=!]=|\.eq\(|matches!\([^"\n]*,)\s*&?"({HEX64})"|"({HEX64})"\s*[=!]=')
RE_FIELD_CMP = re.compile(
    rf"\b{FIELD}\b[\w\.\(\)\[\]&*]*\s*[=!]=\s*&?{LITERAL}"
    rf"|{LITERAL}\s*[=!]=\s*&?[\w\.&*]*\b{FIELD}\b"
)
RE_FIELD_MATCH = re.compile(rf"\bmatch\s+[^{{;\n]*\b{FIELD}\b")
RE_FIELD_MATCHES = re.compile(rf"\bmatches!\(\s*[^,\n]*\b{FIELD}\b")
RE_FIELD_STR = re.compile(
    rf"\b{FIELD}\b[\w\.\(\)\[\]&*]*\.(?:starts_with|ends_with|contains|eq_ignore_ascii_case)\(\s*b?\""
)


def placeholder(hexstr: str) -> bool:
    h = hexstr.lower()
    return len(set(h)) <= 2 or h == ("0123456789abcdef" * 4) or h[1:] == ("0123456789abcdef" * 4)[1:]


def blank(text: str, a: int, b: int) -> str:
    return text[:a] + re.sub(r"[^\n]", " ", text[a:b]) + text[b:]


def lex(src: str) -> tuple[str, list[bool]]:
    """Return (code, in_str): comments blanked to spaces, plus a per-char flag for
    characters inside string or char literals. Newlines are kept so line numbers hold."""
    n = len(src)
    out = list(src)
    in_str = [False] * n
    i = 0
    while i < n:
        c = src[i]
        two = src[i : i + 2]
        if two == "//":
            j = src.find("\n", i)
            j = n if j < 0 else j
            for k in range(i, j):
                out[k] = " "
            i = j
        elif two == "/*":
            depth, j = 1, i + 2
            while j < n and depth:
                if src[j : j + 2] == "/*":
                    depth, j = depth + 1, j + 2
                elif src[j : j + 2] == "*/":
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            for k in range(i, j):
                if src[k] != "\n":
                    out[k] = " "
            i = j
        elif c == "r" and re.match(r'r#*"', src[i : i + 40]) and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            m = re.match(r'r(#*)"', src[i:])
            close = '"' + m.group(1)
            j = src.find(close, i + m.end())
            j = n if j < 0 else j + len(close)
            for k in range(i + m.end(), max(i + m.end(), j - len(close))):
                in_str[k] = True
            i = j
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            for k in range(i + 1, min(j, n)):
                in_str[k] = True
            i = j + 1
        elif c == "'":
            m = re.match(r"'(?:\\.[^']*|[^\\'])'", src[i:])
            if m:
                for k in range(i + 1, i + m.end() - 1):
                    in_str[k] = True
                i += m.end()
            else:
                i += 1
        else:
            i += 1
    return "".join(out), in_str


def strip_cfg_test(code: str, in_str: list[bool]) -> str:
    for m in list(re.finditer(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]", code)):
        if in_str[m.start()]:
            continue
        i = m.end()
        n = len(code)
        depth = 0
        end = n
        while i < n:
            ch = code[i]
            if in_str[i]:
                i += 1
                continue
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    end = i + 1
                    break
            elif ch == ";" and depth == 0:
                end = i + 1
                break
            i += 1
        code = blank(code, m.start(), end)
    return code


def scannable(path: str) -> bool:
    p = Path(path)
    if p.suffix != ".rs" or SKIP_DIRS & set(p.parts):
        return False
    return p.name != "tests.rs" and not p.name.endswith("_tests.rs")


def load_allowlist(path: Path = ALLOWLIST) -> dict:
    data = json.loads(path.read_text())
    for e in data["ipl3_modules"]:
        if not e.get("reason"):
            raise SystemExit(f"per-rom-allowlist: {e['path']} has no reason")
    return data


def scan_text(path: str, src: str, ipl3_digests: set[str], ipl3_allowed: set[str]) -> list[tuple[int, str, str]]:
    code, in_str = lex(src)
    code = strip_cfg_test(code, in_str)
    found: list[tuple[int, str, str]] = []
    for lineno, line in enumerate(code.splitlines(), 1):
        if not line.strip():
            continue
        for m in [*RE_HEX_ARM.finditer(line), *RE_HEX_CMP.finditer(line)]:
            digest = (m.group(1) or m.group(2)).lower()
            if placeholder(digest) or (digest in ipl3_digests and path in ipl3_allowed):
                continue
            found.append((lineno, "rom-digest-conditional", line.strip()))
        for m in re.finditer(HEX64, line):
            if m.group(0).lower() in ipl3_digests and path not in ipl3_allowed:
                found.append((lineno, "ipl3-digest-outside-table", line.strip()))
        if (
            RE_FIELD_CMP.search(line)
            or RE_FIELD_MATCH.search(line)
            or RE_FIELD_MATCHES.search(line)
            or RE_FIELD_STR.search(line)
        ):
            found.append((lineno, "rom-header-conditional", line.strip()))
    return found


def tracked_files() -> list[str]:
    out = subprocess.run(
        ["git", "ls-files", "-z", "--", "*.rs"], cwd=ROOT, check=True, capture_output=True, text=True
    ).stdout
    return [f for f in out.split("\0") if f and scannable(f)]


def run() -> int:
    data = load_allowlist()
    digests = {d.lower() for d in data["ipl3_digests"]}
    allowed = {e["path"] for e in data["ipl3_modules"]}
    problems = []
    for f in tracked_files():
        if not (ROOT / f).is_file():
            continue
        text = (ROOT / f).read_text(errors="replace")
        for lineno, kind, snippet in scan_text(f, text, digests, allowed):
            problems.append(f"{f}:{lineno}: {kind}: {snippet[:140]}")
    stale = [p for p in allowed if not (ROOT / p).is_file()]
    for p in stale:
        problems.append(f"{ALLOWLIST.relative_to(ROOT)}: allowlisted module {p} does not exist; drop the entry")
    if problems:
        print("\n".join(problems), file=sys.stderr)
        print(f"lint-per-rom: {MESSAGE}", file=sys.stderr)
        return 1
    print(f"lint-per-rom: clean ({len(allowed)} allowlisted IPL3 module(s))")
    return 0


def self_test() -> int:
    d = "a1b2c3d4" * 8
    d2 = "0f" * 16 + "1e" * 16
    digs = {d2}
    def kinds(src: str, path: str = "crates/x/src/a.rs", allowed: set[str] | None = None) -> list[str]:
        return [k for _, k, _ in scan_text(path, src, digs, allowed or set())]

    assert kinds(f'fn f(s:&str)->u8{{ match s {{ "{d}" => 1, _ => 0 }} }}') == ["rom-digest-conditional"]
    assert kinds(f'if rom_sha256 == "{d}" {{ x(); }}') == ["rom-digest-conditional"]
    assert kinds(f'if "{d}" != sha {{ x(); }}') == ["rom-digest-conditional"]
    assert kinds('if rom_sha256 != expected { return Err(()); }') == []
    assert kinds(f'const PINS: &[&str] = &["{d}"];') == []
    assert kinds('const S: &str = "' + "a" * 64 + '"; if x == S {}') == []
    assert kinds(f'// match s {{ "{d}" => 1 }}\nfn f() {{}}') == []
    assert kinds(f'/* if sha == "{d}" */ fn f() {{}}') == []
    assert kinds(f'#[cfg(test)]\nmod tests {{ fn t() {{ if sha == "{d}" {{}} }} }}\nfn ok() {{}}') == []
    assert kinds(f'#[cfg(test)]\nmod tests {{ fn t() {{ let s = "}}"; }} }}\nfn bad() {{ if sha == "{d}" {{}} }}') == ["rom-digest-conditional"]
    assert kinds(f'const T: &str = "{d2}";') == ["ipl3-digest-outside-table"]
    assert kinds(f'const T: &str = "{d2}";', "crates/x/src/ipl3.rs", {"crates/x/src/ipl3.rs"}) == []
    assert kinds('if header.game_code == b"NSME" {}') == ["rom-header-conditional"]
    assert kinds('if rom.header.name == "BANJO" { x(); }') == ["rom-header-conditional"]
    assert kinds('if game_code == 0 || x == 0x0000_0000 {}') == []
    assert kinds('if header.crc1 == 0xffff_ffff {}') == []
    assert kinds(f'match s {{ "{d2}" => 1, _ => 0 }}', "crates/x/src/ipl3.rs", {"crates/x/src/ipl3.rs"}) == []
    assert kinds(f'match s {{ "{d}" => 1, _ => 0 }}', "crates/x/src/ipl3.rs", {"crates/x/src/ipl3.rs"}) == ["rom-digest-conditional"]
    assert kinds('if header.crc1 == 0x1234_5678 { x(); }') == ["rom-header-conditional"]
    assert kinds('match header.game_code { _ => {} }') == ["rom-header-conditional"]
    assert kinds('if rom.header.name.starts_with("SUPER") {}') == ["rom-header-conditional"]
    assert kinds('if matches!(header.crc2, 0xdead) {}') == ["rom-header-conditional"]
    assert kinds('if rom.header.name != expected.internal_name { fail(); }') == []
    assert kinds('println!("internal_name={}", rom.header.name);') == []
    assert kinds('let crc1 = read_u32(0x10);') == []
    assert scannable("crates/x/src/a.rs") and not scannable("crates/x/tests/a.rs")
    assert not scannable("crates/x/src/tests.rs") and not scannable("tools/a/examples/b.rs")
    print("self-test ok")
    return 0


def main() -> int:
    if "--self-test" in sys.argv:
        return self_test()
    if "--list-allowed" in sys.argv:
        for e in load_allowlist()["ipl3_modules"]:
            print(f"{e['path']}: {e['reason']}")
        return 0
    return run()


if __name__ == "__main__":
    sys.exit(main())
