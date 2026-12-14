#!/usr/bin/env python3
"""Reject `fn64-abi` exports whose body is not behind the guest panic boundary.

Generated C calls every exported `extern "C"` function from a guest coroutine.
A Rust panic cannot unwind out of such a function: it aborts the process at
the export's frame, and the abort names no guest state. Each export's body is
therefore exactly one `crate::guest_crash::guest_boundary("<export>", || ...)`
call, which turns the panic into a recorded `GuestCrashReport` and parks the
crashed coroutine.

# Rule

In `crates/fn64-abi/src`, every function marked `#[no_mangle]` or
`#[export_name = ...]` (bare, `unsafe(...)`, or inside `cfg_attr(...)`) has a
body consisting of one `guest_boundary` call whose first argument is the
exported symbol name: the `export_name` value when given, else the fn name.

A hot export may keep a panic-free fast path outside the boundary only when it
is listed in `FAST_PATH_EXPORTS` with its helper. The helper must live in the
same file, be `#[cold]`, and have a body that is one `guest_boundary` call
naming the export. The export body must call the helper.

Run with `--self-test` to exercise the checker against synthetic sources.
"""

from __future__ import annotations

import importlib
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCAN_ROOT = Path("crates/fn64-abi/src")

lexer = importlib.import_module("lint-drop-unwind")

FAST_PATH_EXPORTS = {"fn64_c_backedge": "backedge_checkpoint"}

ATTRIBUTE_OPEN = re.compile(r"#\[")
EXPORT_KEYWORD = re.compile(r"\b(?:no_mangle|export_name)\b")
EXPORT_NAME = re.compile(r"\bexport_name\s*=\s*\"([^\"]*)\"")
ATTRIBUTE = re.compile(r"\s*#\[[^\]]*\]")
EXPORT_HEAD = re.compile(
    r"\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?extern\s+\"[^\"]*\"\s+fn\s+(\w+)\s*\("
)
BOUNDARY_CALL = re.compile(
    r"\s*crate::guest_crash::guest_boundary\(\s*\"([^\"]*)\"\s*,\s*(?:move\s+)?\|\|\s*\{"
)


def body_span(code: str, after_name: int) -> tuple[int, int]:
    """Offsets of a function body's braces, given the offset after its `(`."""
    depth = 1
    index = after_name
    while depth:
        if code[index] == "(":
            depth += 1
        elif code[index] == ")":
            depth -= 1
        index += 1
    open_index = code.index("{", index)
    return open_index, lexer.matching_brace(code, open_index)


def boundary_name(code: str, source: str, open_index: int, close_index: int) -> str | None:
    """The symbol a body's sole `guest_boundary` call names, or None."""
    call = BOUNDARY_CALL.match(code, open_index + 1)
    if call is None:
        return None
    closure_close = lexer.matching_brace(code, call.end() - 1)
    if re.sub(r"\s", "", code[closure_close + 1:close_index]) not in (")", ");", ",)", ",);"):
        return None
    return source[call.start(1):call.end(1)]


def fn_span(code: str, name: str) -> tuple[int, int, int] | None:
    """(item start, body open, body close) of the first `fn name(` in `code`."""
    match = re.search(rf"\bfn\s+{re.escape(name)}\s*\(", code)
    if match is None:
        return None
    open_index, close_index = body_span(code, match.end())
    return match.start(), open_index, close_index


def attribute_end(code: str, open_index: int) -> int:
    """Offset just past the `]` closing the attribute whose `#[` starts at open_index."""
    depth = 0
    for index in range(open_index + 1, len(code)):
        if code[index] == "[":
            depth += 1
        elif code[index] == "]":
            depth -= 1
            if depth == 0:
                return index + 1
    raise ValueError(f"unbalanced attribute at offset {open_index}")


def export_attributes(code: str, source: str):
    """(start, end, exported symbol or None) for every attribute that exports a symbol.

    Covers bare and `unsafe(...)` forms and any `cfg_attr(...)` carrying one.
    Strings are blanked in `code`, so a doc string naming the keyword is not one.
    """
    for opening in ATTRIBUTE_OPEN.finditer(code):
        end = attribute_end(code, opening.start())
        if EXPORT_KEYWORD.search(code, opening.start(), end) is None:
            continue
        symbol = EXPORT_NAME.search(source, opening.start(), end)
        yield opening.start(), end, symbol.group(1) if symbol else None


def violations_in(source: str) -> tuple[int, list[tuple[int, str, str]]]:
    """Count exports and list (line, export, problem) for each unguarded one."""
    code = lexer.strip_comments_and_strings(source)
    exports = 0
    problems = []
    for start, index, symbol in export_attributes(code, source):
        while extra := ATTRIBUTE.match(code, index):
            index = extra.end()
        head = EXPORT_HEAD.match(code, index)
        line = source.count("\n", 0, start) + 1
        if head is None:
            problems.append((line, "?", "export attribute is not on an `extern` fn"))
            continue
        exports += 1
        name = symbol or head.group(1)
        open_index, close_index = body_span(code, head.end())
        named = boundary_name(code, source, open_index, close_index)
        if named == name:
            continue
        if named is not None:
            problems.append((line, name, f"boundary names `{named}`, not the export"))
            continue
        helper = FAST_PATH_EXPORTS.get(name)
        if helper is None:
            problems.append((line, name, "body is not one `guest_boundary` call"))
            continue
        if not re.search(rf"\b{re.escape(helper)}\s*\(\s*\)", code[open_index:close_index]):
            problems.append((line, name, f"fast-path export never calls `{helper}`"))
            continue
        span = fn_span(code, helper)
        if span is None:
            problems.append((line, name, f"fast-path helper `{helper}` is missing"))
            continue
        item_start, helper_open, helper_close = span
        attributes_start = max(0, code.rfind("\n\n", 0, item_start))
        if not re.search(r"#\[cold\]", code[attributes_start:item_start]):
            problems.append((line, name, f"fast-path helper `{helper}` is not #[cold]"))
            continue
        if boundary_name(code, source, helper_open, helper_close) != name:
            problems.append(
                (line, name, f"fast-path helper `{helper}` is not one `guest_boundary` call")
            )
    return exports, problems


def scan(root: Path) -> tuple[int, list[str]]:
    exports = 0
    problems = []
    for path in sorted((root / SCAN_ROOT).glob("**/*.rs")):
        relative = path.relative_to(root)
        count, found = violations_in(path.read_text(encoding="utf-8"))
        exports += count
        problems.extend(
            f"{relative}:{line}: export `{name}`: {problem}" for line, name, problem in found
        )
    return exports, problems


def self_test() -> None:
    wrapped = """
#[no_mangle]
pub extern "C" fn osThing_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osThing_recomp", || {
        let s = "}{ not a brace";
        work(rdram, ctx);
    })
}
"""
    assert violations_in(wrapped) == (1, []), violations_in(wrapped)

    planted = """
/// docs
#[no_mangle]
#[allow(non_snake_case)]
pub unsafe extern "C" fn osThing_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    work(rdram, ctx);
}
"""
    assert violations_in(planted) == (
        1, [(3, "osThing_recomp", "body is not one `guest_boundary` call")]
    ), violations_in(planted)

    export_name = """
#[unsafe(export_name = "renamed")]
extern "C" fn inner() -> u32 { 7 }
"""
    assert violations_in(export_name)[1] == [
        (2, "renamed", "body is not one `guest_boundary` call")
    ], violations_in(export_name)
    renamed = """
#[unsafe(export_name = "renamed")]
extern "C" fn inner() -> u32 {
    crate::guest_crash::guest_boundary("renamed", || 7,)
}
"""
    assert violations_in(renamed)[1] == [
        (2, "renamed", "body is not one `guest_boundary` call")
    ], "a non-block closure body is not the accepted form"
    renamed_ok = """
#[unsafe(export_name = "renamed")]
extern "C" fn inner() -> u32 {
    crate::guest_crash::guest_boundary(
        "renamed",
        || { 7 },
    )
}
"""
    assert violations_in(renamed_ok) == (1, []), violations_in(renamed_ok)
    inner_named = renamed_ok.replace('"renamed",\n', '"inner",\n')
    assert violations_in(inner_named)[1][0][2] == "boundary names `inner`, not the export"

    cfg_attr = """
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn gated(vram: u32) { trap(vram); }
#[doc = "never #[no_mangle] in a string"]
fn documented() {}
"""
    assert violations_in(cfg_attr) == (
        1, [(2, "gated", "body is not one `guest_boundary` call")]
    ), violations_in(cfg_attr)

    trailing = """
#[no_mangle]
pub extern "C" fn get_function(vram: i32) -> *const () {
    crate::guest_crash::guest_boundary("get_function", || { resolve(vram) });
    note();
}
"""
    assert violations_in(trailing)[1][0][2] == "body is not one `guest_boundary` call"

    misnamed = """
#[no_mangle]
pub extern "C" fn do_break(vram: u32) {
    crate::guest_crash::guest_boundary("switch_error", || { trap(vram) })
}
"""
    assert violations_in(misnamed)[1] == [
        (2, "do_break", "boundary names `switch_error`, not the export")
    ], violations_in(misnamed)

    commented = """
// #[no_mangle]
/* #[no_mangle] */
fn plain() {}
"""
    assert violations_in(commented) == (0, []), violations_in(commented)

    fast_path = """
#[no_mangle]
pub extern "C" fn fn64_c_backedge() {
    if over_budget() {
        backedge_checkpoint();
    }
}

#[cold]
#[inline(never)]
fn backedge_checkpoint() {
    crate::guest_crash::guest_boundary("fn64_c_backedge", || {
        suspend();
    });
}
"""
    assert violations_in(fast_path) == (1, []), violations_in(fast_path)
    warm = fast_path.replace("#[cold]\n", "")
    assert violations_in(warm)[1][0][2] == (
        "fast-path helper `backedge_checkpoint` is not #[cold]"
    ), violations_in(warm)
    print("lint-abi-boundary self-test: ok")


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        self_test()
        return 0
    exports, problems = scan(ROOT)
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        print(f"lint-abi-boundary: {len(problems)} export(s) can abort on a panic",
              file=sys.stderr)
        return 1
    if exports == 0:
        print(f"lint-abi-boundary: found no exports under {SCAN_ROOT}; the scanner is stale",
              file=sys.stderr)
        return 1
    print(f"lint-abi-boundary: ok ({exports} exports)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
