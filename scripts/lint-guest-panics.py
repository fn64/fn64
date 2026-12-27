#!/usr/bin/env python3
"""Reject new guest-reachable panics and assertions in hardware/device/MMIO/DMA/SI/RSP paths.

Hardware paths that consume guest-controlled MMIO writes, DMA descriptors,
Joybus/PIF frames, save/accessory commands, or RSP register writes must model
hardware responses or typed errors rather than panicking the host process.

# Rule

In non-test library sources under the protected hardware/device paths:
  - `crates/fn64-runtime/src/device/`
  - `crates/fn64-runtime/src/mmio.rs`, `pfs.rs`, `save.rs`, `si.rs`, `transfer_pak.rs`
  - `crates/fn64-abi/src/pi/`, `crates/fn64-abi/src/si/`, `crates/fn64-abi/src/task_dispatch/`
  - `crates/fn64-audio/src/rsp/recomp/runtime/`

every non-test occurrence of:
  - `panic!`, `todo!`, `unimplemented!`, `unreachable!`
  - `assert!`, `assert_eq!`, `assert_ne!`
  - `.unwrap(`, `.unwrap_err(`, `.expect(`, `.expect_err(`

must either:
  1. Carry an adjacent `// host-invariant: <reason>` comment (within 3 preceding
     lines or on the same line) proving the trap is unreachable from any guest
     input, OR
  2. Fit within the shrink-only per-`file::symbol` baseline ratchet in
     `.github/ci/guest-panics-baseline.json`.

Any new `file::symbol` with an untagged panic/assert site, or any growth in an
existing `file::symbol`'s count, fails immediately. `--write-baseline` lowers
the baseline after panics are removed or explicitly justified and refuses to
raise any count unless `--allow-raise` is passed explicitly.

Test-only code is excluded: files under `tests/`, `tests.rs`, `*_tests.rs`,
`*tests*.rs`, `#[cfg(test)]` / `#[cfg(all(..., test, ...))]` items/statements,
and standalone `#[test]` functions. `#[cfg(any(test, ...))]` and
`#[cfg(not(test))]` compile in non-test builds and remain in scope.

Run with `--self-test` to exercise the checker against synthetic sources, or run
`python3 scripts/test-lint-guest-panics.py` for the full unittest suite.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BASELINE = ROOT / ".github" / "ci" / "guest-panics-baseline.json"
SCHEMA = "fn64.guest-panics-baseline.v1"

# Protected guest-reachable hardware, device, MMIO, DMA, Joybus, and RSP paths.
TARGET_PATHS: tuple[str, ...] = (
    "crates/fn64-runtime/src/device",
    "crates/fn64-runtime/src/mmio.rs",
    "crates/fn64-runtime/src/pfs.rs",
    "crates/fn64-runtime/src/save.rs",
    "crates/fn64-runtime/src/si.rs",
    "crates/fn64-runtime/src/transfer_pak.rs",
    "crates/fn64-abi/src/pi",
    "crates/fn64-abi/src/si",
    "crates/fn64-abi/src/task_dispatch",
    "crates/fn64-audio/src/rsp/recomp/runtime",
)

# Number of lines above a site where `// host-invariant: <reason>` is accepted.
INVARIANT_WINDOW = 3

PANIC_SITE = re.compile(
    r"\b(?P<macro>panic|todo|unimplemented|unreachable|assert|assert_eq|assert_ne)!"
    r"|\.(?P<method>unwrap|unwrap_err|expect|expect_err)\s*\("
)

HOST_INVARIANT_LINE = re.compile(
    r"^\s*(?://+|/\*+|\*)\s*host-invariant\s*:\s*\S", re.IGNORECASE
)
HOST_INVARIANT_INLINE = re.compile(
    r"(?://+|/\*+)\s*host-invariant\s*:\s*\S", re.IGNORECASE
)

IDENT_CHAR = re.compile(r"[A-Za-z0-9_]")
RAW_STRING_OPEN = re.compile(r'(?:b|c)?r(#*)"')
CFG_ATTR_OPEN = re.compile(r"#\[cfg\(")
TEST_ATTR = re.compile(r"#\[(?:(?:core|std)::prelude::v1::)?test\]")
FN_DECL = re.compile(
    r"\b(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+(?:\S+\s+)?)?fn\s+([A-Za-z_][A-Za-z0-9_]*)\b"
)
IMPL_DECL = re.compile(r"\bimpl\b")


@dataclass(frozen=True)
class PanicSite:
    relative: str
    line: int
    kind: str
    symbol: str
    snippet: str

    @property
    def key(self) -> str:
        return f"{self.relative}::{self.symbol}"


def is_test_file(relative: Path) -> bool:
    """True for files under a `tests/` directory or named `*tests*.rs`."""
    if "tests" in relative.parts[:-1]:
        return True
    stem = relative.stem
    return stem == "tests" or stem.endswith("_tests") or "tests" in stem


def strip_comments_and_strings(source: str) -> str:
    """Blank comments and string/char literal contents, preserving offsets and newlines.

    Handles nested block comments, raw/byte/C strings (`r#"..."#`, `br#"..."#`,
    `cr"..."`), normal/byte/C strings, and char/byte literals while leaving
    lifetimes (`'a`) intact.
    """
    out = list(source)
    length = len(source)

    def blank(start: int, end: int) -> None:
        for pos in range(start, min(end, length)):
            if out[pos] != "\n":
                out[pos] = " "

    def preceded_by_ident(index: int) -> bool:
        return index > 0 and IDENT_CHAR.match(source[index - 1]) is not None

    index = 0
    while index < length:
        ch = source[index]
        if source.startswith("//", index):
            end = source.find("\n", index)
            end = length if end == -1 else end
            blank(index, end)
            index = end
        elif source.startswith("/*", index):
            depth, end = 0, index
            while end < length:
                if source.startswith("/*", end):
                    depth, end = depth + 1, end + 2
                elif source.startswith("*/", end):
                    depth, end = depth - 1, end + 2
                    if depth == 0:
                        break
                else:
                    end += 1
            blank(index, end)
            index = end
        elif (
            ch in "bcr"
            and not preceded_by_ident(index)
            and (raw := RAW_STRING_OPEN.match(source, index))
        ):
            open_end = raw.end()
            closer = '"' + raw.group(1)
            close = source.find(closer, open_end)
            close = length if close == -1 else close
            blank(open_end, close)
            index = close + len(closer)
        elif ch == '"':
            end = index + 1
            while end < length and source[end] != '"':
                end += 2 if source[end] == "\\" else 1
            blank(index + 1, end)
            index = end + 1
        elif ch == "'":
            if index + 1 < length and source[index + 1] == "\\":
                end = index + 2
                if end < length and source[end] == "u" and end + 1 < length and source[end + 1] == "{":
                    close = source.find("'", end + 2)
                else:
                    close = source.find("'", end + 1)
                close = length if close == -1 else close
                blank(index + 1, close)
                index = close + 1
            elif index + 2 < length and source[index + 2] == "'":
                blank(index + 1, index + 2)
                index += 3
            else:
                index += 1
        else:
            index += 1
    return "".join(out)


def _skip_ws(code: str, index: int) -> int:
    length = len(code)
    while index < length and code[index].isspace():
        index += 1
    return index


def _skip_balanced(code: str, index: int, open_ch: str, close_ch: str) -> int:
    depth = 0
    length = len(code)
    while index < length:
        ch = code[index]
        if ch == open_ch:
            depth += 1
        elif ch == close_ch:
            depth -= 1
            if depth == 0:
                return index + 1
        index += 1
    return length


def _skip_generics(code: str, index: int) -> int:
    depth = 0
    length = len(code)
    while index < length:
        ch = code[index]
        if ch == "<":
            depth += 1
        elif ch == ">" and (index == 0 or code[index - 1] != "-"):
            depth -= 1
            if depth == 0:
                return index + 1
        index += 1
    return length


def cfg_is_test_only(predicate: str) -> bool:
    """True iff `predicate` holds only under `#[cfg(test)]` builds.

    `test` and `all(..., test, ...)` (where `test` is a direct conjunct) are
    test-only. `any(test, feature = "...")` and `not(test)` compile in non-test
    builds and return False.
    """
    predicate = predicate.strip()
    if predicate == "test":
        return True
    if predicate.startswith("all(") and predicate.endswith(")"):
        inner = predicate[4:-1]
        depth = 0
        top_level: list[str] = []
        for ch in inner:
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
            elif depth == 0:
                top_level.append(ch)
        return re.search(r"\btest\b", "".join(top_level)) is not None
    return False


def _advance_past_annotated_item(code: str, start: int) -> int:
    """Advance from the end of an outer attribute past stacked attributes and its item."""
    length = len(code)
    cur = _skip_ws(code, start)
    while cur < length and code.startswith("#[", cur):
        cur = _skip_balanced(code, cur + 1, "[", "]")
        cur = _skip_ws(code, cur)

    p_depth = 0
    b_depth = 0
    while cur < length:
        ch = code[cur]
        if ch == "(":
            p_depth += 1
        elif ch == ")":
            p_depth -= 1
        elif ch == "[":
            b_depth += 1
        elif ch == "]":
            b_depth -= 1
        elif p_depth == 0 and b_depth == 0:
            if ch == ";":
                return cur + 1
            if ch == "{":
                end_brace = _skip_balanced(code, cur, "{", "}")
                nxt = _skip_ws(code, end_brace)
                # Handle `#[cfg(test)] if cond { ... } else { ... }` chains.
                if code.startswith("else", nxt) and (
                    nxt + 4 >= length or not IDENT_CHAR.match(code[nxt + 4])
                ):
                    cur = nxt + 4
                    continue
                if nxt < length and code[nxt] == ";":
                    return nxt + 1
                return end_brace
        cur += 1
    return length


def test_only_spans(code: str) -> list[tuple[int, int]]:
    """Byte offset spans `[start, end)` of all test-only items and statements."""
    spans: list[tuple[int, int]] = []
    length = len(code)
    index = 0
    while index < length:
        cfg_match = CFG_ATTR_OPEN.search(code, index)
        test_match = TEST_ATTR.search(code, index)
        if cfg_match is None and test_match is None:
            break
        if test_match is None or (cfg_match is not None and cfg_match.start() < test_match.start()):
            attr_start = cfg_match.start()
            attr_end = _skip_balanced(code, attr_start + 1, "[", "]")
            predicate = code[attr_start + 6 : attr_end - 2]
            if not cfg_is_test_only(predicate):
                index = attr_end
                continue
            item_end = _advance_past_annotated_item(code, attr_end)
            spans.append((attr_start, item_end))
            index = item_end
        else:
            attr_start = test_match.start()
            attr_end = test_match.end()
            item_end = _advance_past_annotated_item(code, attr_end)
            spans.append((attr_start, item_end))
            index = item_end
    return spans


def _parse_impl_type(header: str) -> str | None:
    """Extract the target type name from an `impl ...` header before `{`."""
    # Drop `where ...` clauses.
    where_split = re.split(r"\bwhere\b", header, maxsplit=1)[0].strip()
    # For `impl Trait for Type`, keep the part after ` for `.
    for_split = re.split(r"\bfor\b", where_split)
    target = for_split[-1].strip()
    # Strip generic arguments and reference/pointer prefixes.
    target = re.sub(r"<.*>", "", target)
    tokens = re.findall(r"[A-Za-z_][A-Za-z0-9_]*", target)
    return tokens[-1] if tokens else None


def build_symbol_scopes(code: str) -> list[tuple[int, int, str]]:
    """Return `(start, end, symbol_name)` spans for all `fn` bodies in `code`.

    Methods inside `impl Type` are named `Type::method`; free functions are
    named `function`.
    """
    impl_spans: list[tuple[int, int, str]] = []
    for match in IMPL_DECL.finditer(code):
        cur = _skip_ws(code, match.end())
        if cur < len(code) and code[cur] == "<":
            cur = _skip_generics(code, cur)
        # Walk to the opening `{` of the impl block (skipping `;` if malformed).
        p_depth = 0
        brace = cur
        while brace < len(code):
            ch = code[brace]
            if ch == "(":
                p_depth += 1
            elif ch == ")":
                p_depth -= 1
            elif p_depth == 0:
                if ch == "{":
                    break
                if ch == ";":
                    brace = len(code)
                    break
            brace += 1
        if brace >= len(code):
            continue
        type_name = _parse_impl_type(code[cur:brace])
        end_brace = _skip_balanced(code, brace, "{", "}")
        if type_name:
            impl_spans.append((brace, end_brace, type_name))

    fn_spans: list[tuple[int, int, str]] = []
    for match in FN_DECL.finditer(code):
        fn_name = match.group(1)
        cur = match.end()
        # Walk past signature to `{` or `;` (trait method decl without body).
        p_depth = 0
        b_depth = 0
        while cur < len(code):
            ch = code[cur]
            if ch == "(":
                p_depth += 1
            elif ch == ")":
                p_depth -= 1
            elif ch == "[":
                b_depth += 1
            elif ch == "]":
                b_depth -= 1
            elif p_depth == 0 and b_depth == 0:
                if ch == ";":
                    cur = -1
                    break
                if ch == "{":
                    break
            cur += 1
        if cur < 0 or cur >= len(code):
            continue
        end_brace = _skip_balanced(code, cur, "{", "}")
        # Find innermost enclosing impl block, if any.
        owner: str | None = None
        best_len = len(code) + 1
        for i_start, i_end, type_name in impl_spans:
            if i_start < match.start() < i_end and (i_end - i_start) < best_len:
                owner = type_name
                best_len = i_end - i_start
        symbol = f"{owner}::{fn_name}" if owner else fn_name
        fn_spans.append((cur, end_brace, symbol))
    return fn_spans


def enclosing_symbol(pos: int, fn_spans: list[tuple[int, int, str]]) -> str:
    """Return the innermost enclosing function symbol at byte offset `pos`."""
    best_symbol = "<top-level>"
    best_len = 1 << 62
    for start, end, symbol in fn_spans:
        if start <= pos < end and (end - start) < best_len:
            best_symbol = symbol
            best_len = end - start
    return best_symbol


def has_host_invariant_tag(lines: list[str], line_index: int) -> bool:
    """True if up to INVARIANT_WINDOW preceding comment lines or a trailing comment on `line_index` carry `host-invariant: <reason>`."""
    start = max(0, line_index - INVARIANT_WINDOW)
    for probe in lines[start:line_index]:
        if HOST_INVARIANT_LINE.search(probe):
            return True
    if line_index < len(lines):
        # For the site's own line, only accept a real comment (not inside a string literal).
        line = lines[line_index]
        # Find the first `//` or `/*` outside quoted strings.
        in_str = False
        escaped = False
        for i, ch in enumerate(line):
            if in_str:
                if escaped:
                    escaped = False
                elif ch == "\\":
                    escaped = True
                elif ch == '"':
                    in_str = False
            elif ch == '"':
                in_str = True
            elif line.startswith("//", i) or line.startswith("/*", i):
                return bool(HOST_INVARIANT_INLINE.search(line[i:]))
    return False


def scan_source(relative: str, source: str, include_tagged: bool = False) -> list[PanicSite]:
    """Return all live non-test panic/assert sites in one source file."""
    code = strip_comments_and_strings(source)
    test_spans = test_only_spans(code)
    fn_spans = build_symbol_scopes(code)
    lines = source.splitlines()

    sites: list[PanicSite] = []
    for match in PANIC_SITE.finditer(code):
        pos = match.start()
        if any(start <= pos < end for start, end in test_spans):
            continue
        line_index = code.count("\n", 0, pos)
        if not include_tagged and has_host_invariant_tag(lines, line_index):
            continue
        kind = f"{match.group('macro')}!" if match.group("macro") else f".{match.group('method')}("
        symbol = enclosing_symbol(pos, fn_spans)
        snippet = lines[line_index].strip() if line_index < len(lines) else ""
        sites.append(
            PanicSite(
                relative=relative,
                line=line_index + 1,
                kind=kind,
                symbol=symbol,
                snippet=snippet,
            )
        )
    return sites


def collect_target_files(root: Path, targets: tuple[str, ...] = TARGET_PATHS) -> list[Path]:
    """Resolve all non-test `.rs` files under `targets` relative to `root`."""
    files: list[Path] = []
    seen: set[Path] = set()
    for target in targets:
        path = root / target
        if path.is_file():
            if path.suffix == ".rs" and path not in seen:
                rel = path.relative_to(root)
                if not is_test_file(rel):
                    files.append(path)
                    seen.add(path)
        elif path.is_dir():
            for rs in sorted(path.rglob("*.rs")):
                if rs in seen:
                    continue
                rel = rs.relative_to(root)
                if not is_test_file(rel):
                    files.append(rs)
                    seen.add(rs)
    return sorted(files)


def scan_tree(
    root: Path,
    targets: tuple[str, ...] = TARGET_PATHS,
    include_tagged: bool = False,
) -> tuple[list[PanicSite], int]:
    """Scan all target files under `root`, returning `(sites, file_count)`."""
    files = collect_target_files(root, targets)
    sites: list[PanicSite] = []
    for path in files:
        relative = path.relative_to(root).as_posix()
        source = path.read_text(encoding="utf-8")
        sites.extend(scan_source(relative, source, include_tagged=include_tagged))
    return sites, len(files)


def count_by_key(sites: list[PanicSite]) -> dict[str, int]:
    counts: dict[str, int] = {}
    for site in sites:
        counts[site.key] = counts.get(site.key, 0) + 1
    return dict(sorted(counts.items()))


def load_baseline(path: Path) -> dict[str, int]:
    if not path.is_file():
        return {}
    doc = json.loads(path.read_text(encoding="utf-8"))
    if doc.get("schema") != SCHEMA or not isinstance(doc.get("counts"), dict):
        raise ValueError(f"{path}: invalid baseline schema (expected {SCHEMA})")
    return {str(k): int(v) for k, v in doc["counts"].items()}


def check_against_baseline(
    sites: list[PanicSite],
    baseline: dict[str, int],
) -> tuple[list[str], int, int]:
    """Compare observed sites against the shrink-only baseline.

    Returns `(violations, shrinkable_keys, shrinkable_slots)`.
    """
    by_key: dict[str, list[PanicSite]] = {}
    for site in sites:
        by_key.setdefault(site.key, []).append(site)

    violations: list[str] = []
    for key, key_sites in sorted(by_key.items()):
        allowed = baseline.get(key, 0)
        if len(key_sites) > allowed:
            locations = ", ".join(f"L{s.line}({s.kind})" for s in key_sites[:8])
            if len(key_sites) > 8:
                locations += f", ... (+{len(key_sites) - 8} more)"
            violations.append(
                f"{key}: {len(key_sites)} untagged panic/assert site(s) exceeds baseline "
                f"{allowed} [{locations}] -- replace guest-reachable panics with hardware "
                "responses/errors or justify true host invariants with `// host-invariant: <reason>`"
            )

    shrinkable_keys = 0
    shrinkable_slots = 0
    for key, allowed in baseline.items():
        actual = len(by_key.get(key, ()))
        if actual < allowed:
            shrinkable_keys += 1
            shrinkable_slots += allowed - actual

    return violations, shrinkable_keys, shrinkable_slots


def write_baseline(
    path: Path,
    counts: dict[str, int],
    prior: dict[str, int],
    allow_raise: bool = False,
    quiet: bool = False,
) -> int:
    """Write a shrink-only baseline file, refusing increases unless `allow_raise` is set."""
    raised = [
        (key, prior.get(key, 0), count)
        for key, count in counts.items()
        if count > prior.get(key, 0)
    ]
    if prior and raised and not allow_raise:
        if not quiet:
            for key, old, new in raised[:10]:
                print(
                    f"FAIL: refusing to raise baseline for {key}: {old} -> {new}",
                    file=sys.stderr,
                )
            if len(raised) > 10:
                print(f"... and {len(raised) - 10} more raised key(s)", file=sys.stderr)
            print(
                "guest-panics baseline only shrinks; remove the new panic/assert or mark true "
                "internal invariants with `// host-invariant: <reason>`",
                file=sys.stderr,
            )
        return 1

    doc = {
        "_doc": (
            "Shrink-only ratchet for scripts/lint-guest-panics.py: "
            "`relative_path::symbol` -> allowed untagged panic/assert count. "
            "Counts may only decrease as guest-reachable panics are fixed or "
            "true internal invariants are tagged with `// host-invariant: <reason>`. "
            "Regenerate after reductions with `python3 scripts/lint-guest-panics.py --write-baseline`."
        ),
        "schema": SCHEMA,
        "counts": dict(sorted((k, v) for k, v in counts.items() if v > 0)),
    }
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(doc, indent=2) + "\n", encoding="utf-8")
    if not quiet:
        print(
            f"guest-panics baseline written: {len(doc['counts'])} symbols, "
            f"{sum(doc['counts'].values())} untagged sites -> {path}"
        )
    return 0


def self_test() -> int:
    """Exercise the checker against synthetic sources and shrink-only baseline rules."""
    cases: list[tuple[str, str, int]] = [
        ("clean arithmetic passes", "fn f(x: u32) -> u32 { x.wrapping_add(1) }\n", 0),
        ("panic! caught", 'fn f() { panic!("boom"); }\n', 1),
        ("unwrap() caught", "fn f(x: Option<u32>) -> u32 { x.unwrap() }\n", 1),
        ("unwrap_err() caught", "fn f(x: Result<(), u32>) -> u32 { x.unwrap_err() }\n", 1),
        ("expect() caught", 'fn f(x: Option<u32>) -> u32 { x.expect("x") }\n', 1),
        ("expect_err() caught", 'fn f(x: Result<(), u32>) -> u32 { x.expect_err("x") }\n', 1),
        ("todo! caught", "fn f() { todo!(); }\n", 1),
        ("unimplemented! caught", "fn f() { unimplemented!(); }\n", 1),
        ("unreachable! caught", "fn f() { unreachable!(); }\n", 1),
        ("assert! caught", "fn f(x: bool) { assert!(x); }\n", 1),
        ("assert_eq! caught", "fn f(a: u32, b: u32) { assert_eq!(a, b); }\n", 1),
        ("assert_ne! caught", "fn f(a: u32, b: u32) { assert_ne!(a, b); }\n", 1),
        (
            "comments and strings ignored",
            'fn f() {\n    // panic!("comment")\n    /* outer /* unwrap() */ assert!(false) */\n'
            '    let _ = "todo!() expect(x)";\n    let _ = r#"unreachable!()"#;\n}\n',
            0,
        ),
        (
            "cfg(test) mod ignored",
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { panic!(\"ok\"); }\n}\n",
            0,
        ),
        (
            "standalone #[test] fn ignored",
            "#[test]\nfn bare_test() { assert_eq!(1, 1); None::<u8>.unwrap(); }\n",
            0,
        ),
        (
            "cfg(all(test, feature)) ignored",
            '#[cfg(all(test, feature = "x"))]\nfn helper() { panic!("test helper"); }\n',
            0,
        ),
        (
            "cfg(any(test, feature)) NOT ignored",
            '#[cfg(any(test, feature = "recomp-rs"))]\nfn prod() { panic!("prod"); }\n',
            1,
        ),
        (
            "cfg(not(test)) NOT ignored",
            '#[cfg(not(test))]\nfn prod() { panic!("prod"); }\n',
            1,
        ),
        (
            "host-invariant comment with reason allows site",
            "fn f(x: u32) {\n    // host-invariant: caller validated range\n    assert!(x < 4);\n}\n",
            0,
        ),
        (
            "bare host-invariant without reason rejected",
            "fn f(x: u32) {\n    // host-invariant:\n    assert!(x < 4);\n}\n",
            1,
        ),
        (
            "host-invariant 4 lines above is out of window",
            "fn f(x: u32) {\n    // host-invariant: too far away\n    let a = 1;\n    let b = 2;\n"
            "    let c = 3;\n    assert!(x < 4);\n}\n",
            1,
        ),
    ]

    failed = 0
    for label, source, expected in cases:
        found = scan_source("src/synthetic.rs", source)
        if len(found) != expected:
            failed += 1
            print(
                f"SELF-TEST FAIL: {label}: expected {expected}, got {len(found)}: {found}",
                file=sys.stderr,
            )

    # Verify shrink-only baseline behavior in a temp directory.
    with tempfile.TemporaryDirectory() as tmp:
        bl_path = Path(tmp) / "baseline.json"
        initial = {"src/a.rs::foo": 2}
        assert write_baseline(bl_path, initial, {}, allow_raise=True, quiet=True) == 0
        loaded = load_baseline(bl_path)
        assert loaded == initial
        # Shrinking is allowed.
        assert write_baseline(bl_path, {"src/a.rs::foo": 1}, loaded, allow_raise=False, quiet=True) == 0
        loaded = load_baseline(bl_path)
        assert loaded == {"src/a.rs::foo": 1}
        # Growing is refused.
        assert write_baseline(bl_path, {"src/a.rs::foo": 2}, loaded, allow_raise=False, quiet=True) == 1
        # Adding a new key is refused.
        assert write_baseline(bl_path, {"src/a.rs::foo": 1, "src/b.rs::bar": 1}, loaded, allow_raise=False, quiet=True) == 1

    if failed:
        print(f"lint-guest-panics self-test: {failed} failure(s)", file=sys.stderr)
        return 1
    print(f"lint-guest-panics self-test: {len(cases)} source cases + baseline ratchet ok")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="run synthetic self-tests and exit")
    parser.add_argument("--root", type=Path, default=ROOT, help="repository root to scan")
    parser.add_argument(
        "--baseline",
        type=Path,
        default=None,
        help="path to shrink-only baseline JSON (default: <root>/.github/ci/guest-panics-baseline.json)",
    )
    parser.add_argument("--list", action="store_true", help="print every untagged site")
    parser.add_argument("--summary", action="store_true", help="print per-file counts")
    parser.add_argument(
        "--strict-zero",
        action="store_true",
        help="ignore baseline and fail on any untagged panic/assert site",
    )
    parser.add_argument(
        "--write-baseline",
        action="store_true",
        help="regenerate baseline JSON (refuses raises unless --allow-raise is set)",
    )
    parser.add_argument(
        "--allow-raise",
        action="store_true",
        help="allow --write-baseline to raise counts (initial bootstrap only)",
    )
    args = parser.parse_args(argv)

    if args.self_test:
        return self_test()

    root = args.root.resolve()
    baseline_path = args.baseline if args.baseline is not None else (
        root / ".github" / "ci" / "guest-panics-baseline.json"
    )
    sites, file_count = scan_tree(root)
    counts = count_by_key(sites)

    if args.list:
        for site in sites:
            print(f"{site.relative}:{site.line}: [{site.kind}] {site.symbol}: {site.snippet}")

    if args.summary:
        per_file: dict[str, int] = {}
        for site in sites:
            per_file[site.relative] = per_file.get(site.relative, 0) + 1
        for rel, count in sorted(per_file.items()):
            print(f"  {count:4d}  {rel}")

    if args.write_baseline:
        prior = load_baseline(baseline_path) if baseline_path.is_file() else {}
        return write_baseline(baseline_path, counts, prior, allow_raise=args.allow_raise)

    if args.strict_zero:
        if sites:
            print(
                f"FAIL: {len(sites)} untagged panic/assert site(s) across {file_count} files (--strict-zero)",
                file=sys.stderr,
            )
            return 1
        print(f"guest-panics lint: ok (0 untagged sites across {file_count} files)")
        return 0

    if not baseline_path.is_file():
        print(
            f"FAIL: baseline not found at {baseline_path}; run with --write-baseline --allow-raise to initialize",
            file=sys.stderr,
        )
        return 2

    baseline = load_baseline(baseline_path)
    violations, shrinkable_keys, shrinkable_slots = check_against_baseline(sites, baseline)
    if violations:
        for violation in violations:
            print(violation, file=sys.stderr)
        print(
            f"FAIL: {len(violations)} symbol(s) exceeded guest-panics baseline "
            f"({len(sites)} total untagged sites across {file_count} files)",
            file=sys.stderr,
        )
        return 1

    shrink_note = (
        f"; {shrinkable_slots} baseline slot(s) across {shrinkable_keys} symbol(s) can be shrunk"
        if shrinkable_slots
        else ""
    )
    print(
        f"guest-panics lint: ok ({len(sites)} baselined sites across {len(counts)} symbols "
        f"in {file_count} files{shrink_note})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
