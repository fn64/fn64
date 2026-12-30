#!/usr/bin/env python3
"""Reject new guest-reachable panics and assertions in hardware/device/MMIO/DMA/SI/RSP paths.

Hardware paths that consume guest-controlled MMIO writes, DMA descriptors,
Joybus/PIF frames, save/accessory commands, or RSP register writes must model
hardware responses or typed errors rather than panicking the host process.

# Rule

In non-test library sources under the protected hardware/device/HLE paths:
  - `crates/fn64-runtime/src/device/`, `crates/fn64-runtime/src/executor/`
  - `crates/fn64-runtime/src/mmio.rs`, `pfs.rs`, `rdram.rs`, `rom.rs`, `save.rs`, `si.rs`, `transfer_pak.rs`
  - `crates/fn64-abi/src/pi/`, `crates/fn64-abi/src/si/`, `crates/fn64-abi/src/task_dispatch/`
  - `crates/fn64-abi/src/ai.rs`, `gbpak.rs`, `guest_crash.rs`, `mesgqueue.rs`, `pfs.rs`, `save.rs`, `sp_dp.rs`, `vi.rs`, `voice.rs`
  - `crates/fn64-audio/src/rsp/recomp/runtime/`

every non-test occurrence of:
  - `panic!`, `todo!`, `unimplemented!`, `unreachable!`
  - `assert!`, `assert_eq!`, `assert_ne!`
  - `.unwrap(`, `.unwrap_err(`, `.expect(`, `.expect_err(`

must either:
  1. Carry an adjacent real comment token `// host-invariant: <reason>` (on the
     same line, or a standalone comment within 3 preceding lines; each tag
     exempts at most one site) proving the trap is unreachable from any guest
     input, OR
  2. Match the exact per-`file::symbol` count in the shrink-only baseline
     ratchet `.github/ci/guest-panics-baseline.json`.

Any new `file::symbol` with an untagged panic/assert site, any growth in an
existing `file::symbol`'s count, OR any stale baseline entry whose live count
has dropped (`actual < baseline`) fails CI immediately (exit 1). Missing paths
in `TARGET_PATHS` fail closed (exit 2) so renames cannot silently shrink scope.
`--write-baseline` lowers the baseline after panics are removed or explicitly
justified and refuses to raise any count unless `--allow-raise` is passed
explicitly.

Test-only code is excluded: files under `tests/`, `tests.rs`, `*_tests.rs`,
`*tests*.rs`, `#[cfg(test)]` / `#[cfg(all(..., test, ...))]` items, non-items
(struct fields, enum variants, match arms, fn parameters), and statements, plus
standalone `#[test]` functions. `#[cfg(any(test, ...))]` and
`#[cfg(not(test))]` compile in non-test builds and remain in scope.

# Nonclaims (Intentional Exclusions)

This lexical checker intentionally does NOT flag:
  - `debug_assert!`, `debug_assert_eq!`, `debug_assert_ne!` (compiled out in
    release builds; not part of the release guest-panic surface).
  - UFCS calls such as `Option::unwrap(x)` or `Result::expect(x, ...)` (only
    method-call syntax `.unwrap(` / `.expect(` is matched).
  - `assert_matches!` (not used as a core panic macro in this codebase).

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
    "crates/fn64-runtime/src/executor",
    "crates/fn64-runtime/src/mmio.rs",
    "crates/fn64-runtime/src/pfs.rs",
    "crates/fn64-runtime/src/rdram.rs",
    "crates/fn64-runtime/src/rom.rs",
    "crates/fn64-runtime/src/save.rs",
    "crates/fn64-runtime/src/si.rs",
    "crates/fn64-runtime/src/transfer_pak.rs",
    "crates/fn64-abi/src/ai.rs",
    "crates/fn64-abi/src/gbpak.rs",
    "crates/fn64-abi/src/guest_crash.rs",
    "crates/fn64-abi/src/mesgqueue.rs",
    "crates/fn64-abi/src/pfs.rs",
    "crates/fn64-abi/src/pi",
    "crates/fn64-abi/src/save.rs",
    "crates/fn64-abi/src/si",
    "crates/fn64-abi/src/sp_dp.rs",
    "crates/fn64-abi/src/task_dispatch",
    "crates/fn64-abi/src/vi.rs",
    "crates/fn64-abi/src/voice.rs",
    "crates/fn64-audio/src/rsp/recomp/runtime",
)

# Number of lines above a site where a standalone `// host-invariant: <reason>`
# comment token is accepted (consumed by at most one following site).
INVARIANT_WINDOW = 3

PANIC_SITE = re.compile(
    r"\b(?P<macro>panic|todo|unimplemented|unreachable|assert|assert_eq|assert_ne)!"
    r"|\.(?P<method>unwrap|unwrap_err|expect|expect_err)\s*\("
)

HOST_INVARIANT_TAG = re.compile(r"\bhost-invariant\s*:\s*\S", re.IGNORECASE)

IDENT_CHAR = re.compile(r"[A-Za-z0-9_]")
IDENT_TOKEN = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
RAW_STRING_OPEN = re.compile(r'(?:b|c)?r(#*)"')
CFG_ATTR_OPEN = re.compile(r"#\[cfg\(")
TEST_ATTR = re.compile(r"#\[(?:(?:core|std)::prelude::v1::)?test\]")
FN_DECL = re.compile(
    r"\b(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+(?:\S+\s+)?)?fn\s+([A-Za-z_][A-Za-z0-9_]*)\b"
)
IMPL_DECL = re.compile(r"\bimpl\b")
ITEM_KEYWORDS = frozenset(
    {"fn", "struct", "enum", "trait", "impl", "mod", "type", "use", "union", "macro_rules"}
)


@dataclass(frozen=True)
class CommentToken:
    start_line: int
    end_line: int
    text: str
    is_trailing: bool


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


def lex_source(source: str) -> tuple[str, list[CommentToken]]:
    """Blank comments and string/char literal contents and extract comment tokens.

    Preserves byte offsets and newlines in the returned code string. Handles
    nested block comments, raw/byte/C strings (`r#"..."#`, `br#"..."#`,
    `cr"..."`), normal/byte/C strings (including multi-line strings), and
    char/byte literals while leaving lifetimes (`'a`) intact.
    """
    out = list(source)
    comments: list[CommentToken] = []
    length = len(source)

    def blank(start: int, end: int) -> None:
        for pos in range(start, min(end, length)):
            if out[pos] != "\n":
                out[pos] = " "

    def preceded_by_ident(index: int) -> bool:
        return index > 0 and IDENT_CHAR.match(source[index - 1]) is not None

    index = 0
    line = 0
    line_has_code = False
    while index < length:
        ch = source[index]
        if source.startswith("//", index):
            end = source.find("\n", index)
            end = length if end == -1 else end
            comments.append(
                CommentToken(
                    start_line=line,
                    end_line=line,
                    text=source[index + 2 : end],
                    is_trailing=line_has_code,
                )
            )
            blank(index, end)
            index = end
        elif source.startswith("/*", index):
            start_line = line
            trailing = line_has_code
            depth, end = 0, index
            while end < length:
                if source.startswith("/*", end):
                    depth, end = depth + 1, end + 2
                elif source.startswith("*/", end):
                    depth, end = depth - 1, end + 2
                    if depth == 0:
                        break
                else:
                    if source[end] == "\n":
                        line += 1
                        line_has_code = False
                    end += 1
            inner_end = end - 2 if end >= index + 4 and source[end - 2 : end] == "*/" else end
            comments.append(
                CommentToken(
                    start_line=start_line,
                    end_line=line,
                    text=source[index + 2 : inner_end],
                    is_trailing=trailing,
                )
            )
            blank(index, end)
            index = end
        elif (
            ch in "bcr"
            and not preceded_by_ident(index)
            and (raw := RAW_STRING_OPEN.match(source, index))
        ):
            line_has_code = True
            open_end = raw.end()
            closer = '"' + raw.group(1)
            close = source.find(closer, open_end)
            close = length if close == -1 else close
            newlines = source.count("\n", index, close)
            if newlines:
                line += newlines
                line_has_code = True
            blank(open_end, close)
            index = close + len(closer)
        elif ch == '"':
            line_has_code = True
            end = index + 1
            while end < length and source[end] != '"':
                if source[end] == "\\":
                    if end + 1 < length and source[end + 1] == "\n":
                        line += 1
                    end += 2
                else:
                    if source[end] == "\n":
                        line += 1
                    end += 1
            blank(index + 1, end)
            index = end + 1
        elif ch == "'":
            if index + 1 < length and source[index + 1] == "\\":
                line_has_code = True
                end = index + 2
                if end < length and source[end] == "u" and end + 1 < length and source[end + 1] == "{":
                    close = source.find("'", end + 2)
                else:
                    close = source.find("'", end + 1)
                close = length if close == -1 else close
                line += source.count("\n", index, close)
                blank(index + 1, close)
                index = close + 1
            elif index + 2 < length and source[index + 2] == "'":
                line_has_code = True
                if source[index + 1] == "\n":
                    line += 1
                blank(index + 1, index + 2)
                index += 3
            else:
                line_has_code = True
                index += 1
        else:
            if ch == "\n":
                line += 1
                line_has_code = False
            elif not ch.isspace():
                line_has_code = True
            index += 1
    return "".join(out), comments


def strip_comments_and_strings(source: str) -> str:
    """Blank comments and string/char literal contents, preserving offsets and newlines."""
    return lex_source(source)[0]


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


def _starts_item_declaration(code: str, start: int) -> tuple[bool, bool]:
    """Return `(is_item, semicolon_terminated)` for the construct starting at `start`.

    Distinguishes Rust item declarations (`fn`, `struct`, `enum`, `trait`,
    `impl`, `mod`, `type`, `static`, `const IDENT`, `use`, `union`,
    `macro_rules`) from non-item constructs (struct fields, enum variants,
    match arms, fn parameters, expressions, array/tuple elements).
    """
    length = len(code)
    cur = _skip_ws(code, start)

    # Optional visibility: `pub` or `pub(...)`.
    m = IDENT_TOKEN.match(code, cur)
    if m and m.group(0) == "pub":
        cur = _skip_ws(code, m.end())
        if cur < length and code[cur] == "(":
            cur = _skip_balanced(code, cur, "(", ")")
            cur = _skip_ws(code, cur)

    # Optional qualifiers before an item keyword.
    saw_const = False
    while cur < length:
        m = IDENT_TOKEN.match(code, cur)
        if not m:
            return (False, False)
        kw = m.group(0)
        if kw in ITEM_KEYWORDS:
            return (True, False)
        if kw == "static":
            return (True, True)
        if kw == "const":
            nxt = _skip_ws(code, m.end())
            if nxt < length and code[nxt] == "{":
                # `const { ... }` block expression, not a `const` item.
                return (False, False)
            saw_const = True
            cur = nxt
            continue
        if kw in ("default", "unsafe", "async"):
            cur = _skip_ws(code, m.end())
            continue
        if kw == "extern":
            cur = _skip_ws(code, m.end())
            if cur < length and code[cur] == '"':
                # Blanked ABI string literal `"C"`.
                end_q = code.find('"', cur + 1)
                cur = _skip_ws(code, end_q + 1 if end_q != -1 else length)
            continue
        # `const NAME: T = ...;` (not `const fn` / `const unsafe fn`).
        if saw_const:
            return (True, True)
        return (False, False)
    return (False, False)


def _try_skip_generic_args(code: str, index: int) -> int | None:
    """If `code[index] == '<'` opens a generic type argument list, return index after `>`."""
    length = len(code)
    a_depth = 0
    p_depth = 0
    b_depth = 0
    cur = index
    while cur < length:
        ch = code[cur]
        if ch == "<":
            a_depth += 1
        elif ch == ">":
            if cur > 0 and code[cur - 1] == "-":
                cur += 1
                continue
            if p_depth == 0 and b_depth == 0:
                a_depth -= 1
                if a_depth == 0:
                    return cur + 1
        elif ch == "(":
            p_depth += 1
        elif ch == ")":
            if p_depth == 0:
                return None
            p_depth -= 1
        elif ch == "[":
            b_depth += 1
        elif ch == "]":
            if b_depth == 0:
                return None
            b_depth -= 1
        elif ch in ";{}":
            return None
        elif code.startswith("=>", cur) or code.startswith("&&", cur) or code.startswith("||", cur) or code.startswith("==", cur) or code.startswith("!=", cur):
            return None
        cur += 1
    return None


def _advance_past_annotated_item(code: str, start: int) -> int:
    """Advance from the end of an outer attribute past stacked attributes and its item/non-item.

    Handles both Rust items (which may contain commas inside `<T, U>` generics
    or `where` clauses before `;` / `{...}`) and comma- or delimiter-terminated
    non-items (struct fields, enum variants, match arms, fn parameters, and
    elements inside `(...)`, `[...]`, or `{...}`).
    """
    length = len(code)
    cur = _skip_ws(code, start)
    while cur < length and code.startswith("#[", cur):
        cur = _skip_balanced(code, cur + 1, "[", "]")
        cur = _skip_ws(code, cur)

    is_item, semi_only = _starts_item_declaration(code, cur)

    p_depth = 0
    b_depth = 0
    while cur < length:
        ch = code[cur]
        if ch == "(":
            p_depth += 1
        elif ch == ")":
            if p_depth == 0:
                return cur
            p_depth -= 1
        elif ch == "[":
            b_depth += 1
        elif ch == "]":
            if b_depth == 0:
                return cur
            b_depth -= 1
        elif p_depth == 0 and b_depth == 0:
            if ch == "}":
                return cur
            if ch == ";":
                return cur + 1
            if not is_item:
                if ch == "<":
                    gen_end = _try_skip_generic_args(code, cur)
                    if gen_end is not None:
                        cur = gen_end
                        continue
                if ch == ",":
                    return cur + 1
            if ch == "{":
                end_brace = _skip_balanced(code, cur, "{", "}")
                if semi_only:
                    cur = end_brace
                    continue
                nxt = _skip_ws(code, end_brace)
                # Handle `#[cfg(test)] if cond { ... } else { ... }` chains.
                if code.startswith("else", nxt) and (
                    nxt + 4 >= length or not IDENT_CHAR.match(code[nxt + 4])
                ):
                    cur = nxt + 4
                    continue
                if nxt < length and code[nxt] == ";":
                    return nxt + 1
                if not is_item and nxt < length and code[nxt] == ",":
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


def _consume_host_invariant_tag(
    tags: list[CommentToken],
    consumed: set[int],
    line_index: int,
) -> bool:
    """Consume one matching `host-invariant: <reason>` comment token for `line_index`.

    Matches either an unused comment token on the same line or the closest
    unused standalone (non-trailing) comment token ending within
    `INVARIANT_WINDOW` lines above `line_index`. Each tag can exempt at most
    one panic/assert site.
    """
    # Prefer an unused tag on the same line (e.g. inline trailing or block comment).
    for idx, tag in enumerate(tags):
        if idx in consumed:
            continue
        if tag.start_line <= line_index <= tag.end_line:
            consumed.add(idx)
            return True

    # Otherwise consume the closest unused standalone preceding tag within window.
    best_idx: int | None = None
    best_line = -1
    for idx, tag in enumerate(tags):
        if idx in consumed or tag.is_trailing:
            continue
        gap = line_index - tag.end_line
        if 0 < gap <= INVARIANT_WINDOW and tag.end_line > best_line:
            best_idx = idx
            best_line = tag.end_line
    if best_idx is not None:
        consumed.add(best_idx)
        return True
    return False


def scan_source(relative: str, source: str, include_tagged: bool = False) -> list[PanicSite]:
    """Return all live non-test panic/assert sites in one source file."""
    code, comments = lex_source(source)
    test_spans = test_only_spans(code)
    fn_spans = build_symbol_scopes(code)
    lines = source.splitlines()
    invariant_tags = [c for c in comments if HOST_INVARIANT_TAG.search(c.text)]
    consumed_tags: set[int] = set()

    sites: list[PanicSite] = []
    for match in PANIC_SITE.finditer(code):
        pos = match.start()
        if any(start <= pos < end for start, end in test_spans):
            continue
        line_index = code.count("\n", 0, pos)
        if not include_tagged and _consume_host_invariant_tag(
            invariant_tags, consumed_tags, line_index
        ):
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
    """Resolve all non-test `.rs` files under `targets` relative to `root`.

    Fails closed (`FileNotFoundError`) if any configured target path is missing
    so renames or moves cannot silently shrink lint coverage.
    """
    missing = [target for target in targets if not (root / target).exists()]
    if missing:
        raise FileNotFoundError(
            "missing target path(s) in TARGET_PATHS: " + ", ".join(missing)
        )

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
) -> tuple[list[str], list[tuple[str, int, int]]]:
    """Compare observed sites against the strict shrink-only baseline.

    Returns `(violations, stale_entries)` where `stale_entries` lists
    `(key, allowed, actual)` for every key whose live count dropped below its
    baseline so removed panics cannot leave silent regression headroom.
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

    stale_entries: list[tuple[str, int, int]] = []
    for key, allowed in sorted(baseline.items()):
        actual = len(by_key.get(key, ()))
        if actual < allowed:
            stale_entries.append((key, allowed, actual))

    return violations, stale_entries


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
        (
            "host-invariant inside multiline string literal does not exempt code",
            'fn f(x: Option<u32>) -> u32 {\n    let _s = "line 1\n// host-invariant: fake\n";\n'
            "    x.unwrap()\n}\n",
            1,
        ),
        (
            "single host-invariant tag exempts only the single immediately following site",
            "fn f(x: Option<u32>, y: Option<u32>) -> u32 {\n"
            "    // host-invariant: covers x only\n"
            "    let a = x.unwrap();\n"
            "    let b = y.unwrap();\n"
            "    a + b\n}\n",
            1,
        ),
        (
            "cfg(test) struct field does not swallow following impl unwrap",
            "struct S {\n    #[cfg(test)]\n    dbg: HashMap<u32, String>,\n    live: u32,\n}\n"
            "impl S {\n    fn get(&self, x: Option<u32>) -> u32 { x.unwrap() }\n}\n",
            1,
        ),
        (
            "cfg(test) enum variant does not swallow following impl expect/panic",
            "enum Sink {\n    File(u32),\n    #[cfg(test)]\n    Memory(std::rc::Rc<RefCell<String>>),\n}\n"
            "impl Sink {\n    fn write(&self) {\n        None::<u32>.expect(\"lock\");\n"
            "        panic!(\"io\");\n    }\n}\n",
            2,
        ),
        (
            "cfg(test) match arm does not swallow following arm unwrap",
            "fn f(v: Option<u32>) -> u32 {\n    match v {\n        #[cfg(test)]\n"
            "        Some(99) => panic!(\"test only\"),\n"
            "        Some(x) => Some(x).unwrap(),\n        None => 0,\n    }\n}\n",
            1,
        ),
        (
            "cfg(test) fn parameter does not swallow fn body unwrap",
            "fn f(\n    x: Option<u32>,\n    #[cfg(test)]\n    _hook: fn()\n) -> u32 {\n"
            "    x.unwrap()\n}\n",
            1,
        ),
        (
            "cfg(test) generic fn with where clause is still fully ignored",
            "#[cfg(test)]\nfn helper<T, U>(x: T, y: U)\nwhere\n    T: Clone,\n    U: Copy,\n{\n"
            "    panic!(\"test helper\");\n}\n",
            0,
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

    # Verify strict shrink-only baseline behavior in a temp directory.
    with tempfile.TemporaryDirectory() as tmp:
        bl_path = Path(tmp) / "baseline.json"
        initial = {"src/a.rs::foo": 2}
        assert write_baseline(bl_path, initial, {}, allow_raise=True, quiet=True) == 0
        loaded = load_baseline(bl_path)
        assert loaded == initial
        # Shrinking live count below baseline is flagged as stale until --write-baseline runs.
        one_site = [PanicSite("src/a.rs", 1, "panic!", "foo", "panic!()")]
        violations, stale = check_against_baseline(one_site, loaded)
        assert violations == [] and stale == [("src/a.rs::foo", 2, 1)]
        # Shrinking via --write-baseline is allowed.
        assert write_baseline(bl_path, {"src/a.rs::foo": 1}, loaded, allow_raise=False, quiet=True) == 0
        loaded = load_baseline(bl_path)
        assert loaded == {"src/a.rs::foo": 1}
        violations, stale = check_against_baseline(one_site, loaded)
        assert violations == [] and stale == []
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
    try:
        sites, file_count = scan_tree(root)
    except FileNotFoundError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 2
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
    violations, stale_entries = check_against_baseline(sites, baseline)
    if violations:
        for violation in violations:
            print(violation, file=sys.stderr)
        print(
            f"FAIL: {len(violations)} symbol(s) exceeded guest-panics baseline "
            f"({len(sites)} total untagged sites across {file_count} files)",
            file=sys.stderr,
        )
        return 1

    if stale_entries:
        excess_slots = sum(allowed - actual for _, allowed, actual in stale_entries)
        for key, allowed, actual in stale_entries[:15]:
            print(
                f"{key}: baseline allows {allowed} site(s), but only {actual} live site(s) remain",
                file=sys.stderr,
            )
        if len(stale_entries) > 15:
            print(f"... and {len(stale_entries) - 15} more stale baseline key(s)", file=sys.stderr)
        print(
            f"FAIL: {len(stale_entries)} symbol(s) have stale guest-panics baseline entries "
            f"({excess_slots} excess slot(s)) -- run `python3 scripts/lint-guest-panics.py --write-baseline` "
            "to lock in the lower count",
            file=sys.stderr,
        )
        return 1

    print(
        f"guest-panics lint: ok ({len(sites)} baselined sites across {len(counts)} symbols "
        f"in {file_count} files)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
