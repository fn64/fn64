#!/usr/bin/env python3
"""Reject hand-written N64Recomp RDRAM lane mapping outside its owner.

RDRAM storage is native-endian by 32-bit word while guest byte and halfword
addresses use the generated ABI's ^3/^2 lane mapping. That rule belongs only
in fn64-runtime::rdram. Host/device adapters use RdramView, RdramViewMut, or
RdramPtr so a new boundary cannot silently choose a different layout.
For unrelated XOR arithmetic, explain it inline with // rdram-layout-ok: reason.
"""

from __future__ import annotations

import re
import runpy
import sys
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
SCAN_ROOTS = (
    "crates/fn64-abi/src",
    "crates/fn64-render/src",
    "crates/fn64-render-reference/src",
    "crates/fn64-render-rt64/src",
    "crates/fn64-runtime/src",
    "crates/fn64-shell/src",
    "examples/oot-boot/src",
    "examples/wm2000-boot/src",
)
CANONICAL = {Path("crates/fn64-runtime/src/rdram.rs")}
# Share the Rust lexer and balanced item walker with the guest panic lint.
rust = runpy.run_path(str(Path(__file__).with_name("lint-guest-panics.py")))
MODULE = re.compile(
    r'(?P<attrs>(?:#\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?'
    r'\bmod\s+(?P<name>\w+)\s*(?P<end>[;{])|[{}]'
)
INCLUDE = re.compile(r'\binclude!\s*\(\s*"([^"]+)"\s*\)')
PATH = re.compile(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]')
XOR = re.compile(r"\^\s*[23](?![0-9])")
XOR_OK = re.compile(r"\s*//\s*rdram-layout-ok:\s*\S")
CHECKS = (
    ("manual ^2/^3 address mapping", XOR),
    (
        "raw RDRAM indexed write",
        re.compile(r"\brdram\s*\[[^\]]+\]\s*(?:=(?!=)|\.copy_from_slice\s*\()"),
    ),
    (
        "raw RDRAM pointer write",
        re.compile(r"\*\s*rdram\.add\s*\([^)]*\)\s*=(?!=)"),
    ),
)


def production_source(source: str) -> str:
    code = rust["strip_comments_and_strings"](source)
    # An inner guard applies to its containing module, not later siblings.
    for guard in re.finditer(r"#!\[cfg\(test\)\]", code):
        start = guard.start()
        tail = "{" + code[start:] + "}"
        end = start + rust["_skip_balanced"](tail, 0, "{", "}") - 2
        code = code[:start] + re.sub(r"[^\n]", " ", code[start:end]) + code[end:]
    pieces = []
    last = 0
    for start, end in rust["test_only_spans"](code):
        pieces.append(code[last:start])
        # Keep an item boundary so an earlier #[path] cannot bind the next module.
        pieces.append(";" + re.sub(r"[^\n]", " ", code[start + 1:end]))
        last = end
    pieces.append(code[last:])
    return "".join(pieces)


def modules(path: Path, source: str, code: str, directory: Path):
    # A normal child of foo.rs lives under foo/, but a path attribute
    # outside an inline module is relative to the containing file.
    for include in INCLUDE.finditer(code):
        child = path.parent / source[include.start(1):include.end(1)]
        yield child, child.parent
    stack = [directory]
    for match in MODULE.finditer(code):
        name = match["name"]
        if name is None:
            if match[0] == "{":
                stack.append(stack[-1])
            else:
                stack.pop()
            continue
        attrs = source[match.start("attrs"):match.end("attrs")]
        override = PATH.search(attrs)
        if match["end"] == "{":
            stack.append(stack[-1] / (override[1] if override else name))
        elif override:
            base = path.parent if len(stack) == 1 else stack[-1]
            child = base / override[1]
            yield child, child.parent
        else:
            base = stack[-1] / name
            child = base.with_suffix(".rs")
            yield child if child.is_file() else base / "mod.rs", base


def find_failures(relative: Path, source: str, code: str | None = None) -> list[str]:
    if code is None:
        code = production_source(source)
    failures = []
    lines = source.splitlines()
    for number, line in enumerate(code.splitlines(), 1):
        for label, pattern in CHECKS:
            if pattern.search(line):
                original = lines[number - 1]
                # The lexer preserves offsets, so only inspect text after the last code token.
                if pattern is XOR and XOR_OK.match(original, len(line.rstrip())):
                    continue
                failures.append(f"{relative}:{number}: {label}: {original.strip()}")
    return failures


def scan(root: Path, roots: tuple[str, ...]) -> list[str]:
    pending = []
    for name in roots:
        directory = root / name
        for entry in ("lib.rs", "main.rs", "bin/*.rs", "bin/*/main.rs"):
            pending.extend((p, p.parent) for p in directory.glob(entry))
    seen = set()
    failures = []
    while pending:
        path, directory = pending.pop()
        path = path.resolve()
        relative = path.relative_to(root)
        if relative in seen or relative in CANONICAL:
            continue
        seen.add(relative)
        source = path.read_text()
        code = production_source(source)
        failures.extend(find_failures(relative, source, code))
        pending.extend(modules(path, source, code, directory))
    return sorted(failures)


def selftest() -> int:
    bad = "rdram[dst] = hi;"
    cases = [
        (bad, 1),
        ("#![cfg(test)] " + bad, 0),
        ("mod samples { #![cfg(test)] " + bad + " } " + bad, 1),
        ("unsafe { *rdram.add(off) = value; }", 1),
        ("rdram[off ^ 3]", 1),
        ("let storage_address = address ^ 3;", 1),
        ("storage[(i + k) ^ 2]", 1),
        ("let physical = (base + index * 2) ^ 2;", 1),
        ("buf[(base + o) ^ 3]", 1),
        ("mem.as_slice()[(phys as usize + index) ^ 3]", 1),
        ("let a = base ^ 2;", 1),
        ("let i = index ^ 3;", 1),
        ("rdram.get(i ^ 3)", 1),
        ("let other = flags ^ 3;", 1),
        ("let other = flags ^ 3; // rdram-layout-ok: toggle both flags", 0),
        ("let other = flags ^ 3; // rdram-layout-ok:", 1),
        ('let pair = (i ^ 3, "// rdram-layout-ok: text");', 1),
        ("rdram[i ^ 3] = hi; // rdram-layout-ok: unrelated", 1),
        ("let wide = flags ^ 32;", 0),
        ("rdram[dst] == hi", 0),
        ("view.write_u16(addr, 1);", 0),
        ('// ' + bad + '\nlet s = r#"' + bad + '"#;', 0),
        ('#[cfg(test)] mod fixtures { fn f() { let s = "}"; ' + bad + " } }\n" + bad, 1),
        ('#[cfg(all(feature = "a", test))] fn helper() { ' + bad + " }", 0),
        ('#[cfg(any(test, feature = "a"))] fn live() { ' + bad + " }", 1),
        ("#[test] fn fixture() { " + bad + " }\n" + bad, 1),
    ]
    for source, expected in cases:
        assert len(find_failures(Path("sample.rs"), source)) == expected, source

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        files = {
            "lib.rs": """
                #[cfg(test)] mod fixtures;
                #[cfg(test)] #[path = "fixtures/nested.rs"] mod samples;
                #[path = "fixtures/nested.rs"] #[cfg(test)] mod other;
                mod tests;
                include!("included.rs");
                #[cfg(feature = "a")] #[path = "alternate.rs"] mod selected;
                #[cfg(not(feature = "a"))] mod selected;
                mod inline { mod child; }
            """,
            "fixtures.rs": "mod nested; " + bad,
            "fixtures/nested.rs": bad,
            "tests.rs": bad,
            "included.rs": bad,
            "alternate.rs": bad,
            "selected/mod.rs": "mod child;",
            "selected/child.rs": bad,
            "inline/child.rs": bad,
        }
        for name, source in files.items():
            path = root / name
            path.parent.mkdir(exist_ok=True)
            path.write_text(source)
        hits = scan(root, (".",))
        assert [hit.split(":")[0] for hit in hits] == [
            "alternate.rs", "included.rs", "inline/child.rs", "selected/child.rs", "tests.rs"
        ], hits
    count = len(cases) + 1
    print(f"RDRAM layout boundary lint selftest: {count}/{count}")
    return 0


def main() -> int:
    if sys.argv[1:] in (["--selftest"], ["--self-test"]):
        return selftest()
    if sys.argv[1:]:
        print("usage: scripts/lint-rdram-layout.py [--selftest]", file=sys.stderr)
        return 2

    failures = scan(ROOT, SCAN_ROOTS)
    if failures:
        print("RDRAM layout boundary violations:", file=sys.stderr)
        print("\n".join(failures), file=sys.stderr)
        print(
            "Use fn64_runtime::{RdramView, RdramViewMut, RdramPtr}; "
            "the lane mapping is owned by fn64-runtime/src/rdram.rs.",
            file=sys.stderr,
        )
        return 1

    print("RDRAM layout boundary lint: clean")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
