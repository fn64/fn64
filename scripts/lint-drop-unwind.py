#!/usr/bin/env python3
"""Reject `Drop` impls that can panic while the thread is already unwinding.

A panic raised inside a destructor that runs during unwinding is a
non-unwinding panic: Rust aborts the process. Every recoverable panic that
unwinds through such a value then becomes an abort, and the abort message
names the destructor instead of the original fault. The corpus reel hit this
in `LiveDpcTransaction::drop`, where a refused DPC rollback during a backend
error's unwind turned the backend error into SIGABRT.

# Rule

In library sources (`crates/<crate>/src`), a `Drop` body that contains a
panic-capable construct (`panic!`, `assert*!`, `debug_assert*!`,
`unreachable!`, `todo!`, `unimplemented!`, `.expect(`, `.unwrap()`) must
consult `std::thread::panicking()`, so the trap stays loud on the normal path
and stands down only when a panic is already in flight.

Test-only code is out of scope: files under a `tests/` directory, `tests.rs`
and `*_tests.rs` files, and inline `#[cfg(test)]` modules. A test fixture's
destructor aborting only fails that test process.

Run with `--self-test` to exercise the checker against synthetic sources,
including a planted panicking destructor that must be rejected.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

DROP_HEAD = re.compile(r"\s*(?:::)?(?:(?:std|core)::ops::)?Drop\s+for\s+([^{]+?)\s*\{")
IMPL_KEYWORD = re.compile(r"\bimpl\b")
CFG_ATTRIBUTE = re.compile(r"#\[cfg\((.*?)\)\]\s*")
OTHER_ATTRIBUTE = re.compile(r"#\[[^\]]*\]\s*")
TEST_ITEM = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?(?:mod\s+\w+|impl\b[^{;]*)\s*\{")
PANIC_CAPABLE = re.compile(
    r"\b(?:panic|assert|assert_eq|assert_ne|debug_assert|debug_assert_eq|debug_assert_ne"
    r"|unreachable|todo|unimplemented)!|\.(?:expect|expect_err)\(|\.(?:unwrap|unwrap_err)\(\)"
)
UNWIND_AWARE = re.compile(r"\bthread::panicking\(\)")
IDENT_CHAR = re.compile(r"[A-Za-z0-9_]")
RAW_STRING_OPEN = re.compile(r'b?r(#*)"')


def matching_brace(source: str, open_index: int) -> int:
    depth = 0
    for index in range(open_index, len(source)):
        char = source[index]
        if char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
            if depth == 0:
                return index
    raise ValueError(f"unbalanced braces from offset {open_index}")


def strip_comments_and_strings(source: str) -> str:
    """Blank comments and string/char literal contents, preserving offsets and newlines.

    Handles nested block comments, raw strings (`r#"..."#`, `br"..."`), byte
    strings, and char/byte literals, while leaving lifetimes (`'a`) intact.
    """
    out = list(source)
    length = len(source)

    def blank(start: int, end: int) -> None:
        for position in range(start, min(end, length)):
            if out[position] != "\n":
                out[position] = " "

    def preceded_by_ident(index: int) -> bool:
        return index > 0 and IDENT_CHAR.match(source[index - 1]) is not None

    index = 0
    while index < length:
        char = source[index]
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
            char in "br"
            and not preceded_by_ident(index)
            and (raw := RAW_STRING_OPEN.match(source, index))
        ):
            open_end = raw.end()
            closer = '"' + raw.group(1)
            close = source.find(closer, open_end)
            close = length if close == -1 else close
            blank(open_end, close)
            index = close + len(closer)
        elif char == '"':
            end = index + 1
            while end < length and source[end] != '"':
                end += 2 if source[end] == "\\" else 1
            blank(index + 1, end)
            index = end + 1
        elif char == "'":
            if index + 1 < length and source[index + 1] == "\\":
                close = source.find("'", index + 3)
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


def cfg_is_test_only(predicate: str) -> bool:
    predicate = predicate.strip()
    if predicate == "test":
        return True
    return (
        predicate.startswith("all(")
        and re.search(r"\btest\b", predicate) is not None
        and "not(" not in predicate
    )


def test_only_spans(code: str) -> list[tuple[int, int]]:
    spans = []
    for match in CFG_ATTRIBUTE.finditer(code):
        if not cfg_is_test_only(match.group(1)):
            continue
        cursor = match.end()
        while attribute := OTHER_ATTRIBUTE.match(code, cursor):
            cursor = attribute.end()
        item = TEST_ITEM.match(code, cursor)
        if item:
            spans.append((match.start(), matching_brace(code, item.end() - 1)))
    return spans


def skip_generics(code: str, index: int) -> int:
    """Return the offset just past a balanced `<...>` starting at `index`."""
    depth = 0
    while index < len(code):
        if code[index] == "<":
            depth += 1
        elif code[index] == ">" and code[index - 1] != "-":
            depth -= 1
            if depth == 0:
                return index + 1
        index += 1
    return index


def drop_impls(code: str):
    for keyword in IMPL_KEYWORD.finditer(code):
        cursor = keyword.end()
        while cursor < len(code) and code[cursor].isspace():
            cursor += 1
        if code.startswith("<", cursor):
            cursor = skip_generics(code, cursor)
        head = DROP_HEAD.match(code, cursor)
        if head:
            yield keyword.start(), head.group(1).strip(), head.end() - 1


def violations_in(source: str) -> list[tuple[int, str]]:
    code = strip_comments_and_strings(source)
    test_spans = test_only_spans(code)
    found = []
    for start, type_name, open_index in drop_impls(code):
        if any(span_start <= start <= span_end for span_start, span_end in test_spans):
            continue
        body = code[open_index : matching_brace(code, open_index) + 1]
        if PANIC_CAPABLE.search(body) and not UNWIND_AWARE.search(body):
            found.append((code.count("\n", 0, start) + 1, type_name))
    return found


def test_only(path: Path) -> bool:
    parts = path.parts
    return "tests" in parts[:-1] or path.name == "tests.rs" or path.name.endswith("_tests.rs")


def scan(root: Path) -> list[str]:
    problems = []
    for path in sorted((root / "crates").glob("*/src/**/*.rs")):
        relative = path.relative_to(root)
        if test_only(Path(*relative.parts[3:])):
            continue
        source = path.read_text(encoding="utf-8")
        for line, type_name in violations_in(source):
            problems.append(
                f"{relative}:{line}: `impl Drop for {type_name}` can panic during unwinding "
                "(process abort); gate the trap on `std::thread::panicking()`"
            )
    return problems


def self_test() -> None:
    planted = """
impl Drop for Ticket {
    fn drop(&mut self) {
        cancel(self.token).expect("cancel");
    }
}
"""
    assert violations_in(planted) == [(2, "Ticket")], violations_in(planted)

    aware = """
impl Drop for Ticket {
    fn drop(&mut self) {
        if let Err(error) = cancel(self.token) {
            assert!(std::thread::panicking(), "cancel: {error}");
        }
    }
}
"""
    assert violations_in(aware) == [], violations_in(aware)

    generic = """
impl<'a> Drop for Rollback<'a> {
    fn drop(&mut self) { self.before.take().unwrap(); }
}
"""
    assert violations_in(generic) == [(2, "Rollback<'a>")], violations_in(generic)

    quiet = """
impl Drop for Counter {
    // a comment mentioning panic!("x") is not code
    fn drop(&mut self) { let _ = "assert!(false)"; self.count -= 1; }
}
"""
    assert violations_in(quiet) == [], violations_in(quiet)

    test_module = """
#[cfg(test)]
mod tests {
    impl Drop for Fixture {
        fn drop(&mut self) { std::fs::remove_dir_all(&self.0).unwrap(); }
    }
}
"""
    assert violations_in(test_module) == [], violations_in(test_module)
    gated_test_module = test_module.replace("#[cfg(test)]", '#[cfg(all(test, feature = "x"))]')
    assert violations_in(gated_test_module) == [], violations_in(gated_test_module)
    feature_module = test_module.replace("#[cfg(test)]", '#[cfg(feature = "x")]')
    assert violations_in(feature_module) == [(4, "Fixture")], violations_in(feature_module)

    lexer_traps = """
fn quotes() -> (char, char, char, &'static str) { ('"', '{', '}', r#"panic!("x") } {"#) }
impl<'a, T: Into<Vec<u8>>> core::ops::Drop for Guard<'a, T> {
    fn drop(&mut self) { self.slot.take().unwrap_err(); }
}
"""
    assert violations_in(lexer_traps) == [(3, "Guard<'a, T>")], violations_in(lexer_traps)

    escaped_quote = """
impl Drop for Quoted {
    fn drop(&mut self) { let _ = ('\\'','{', '\\\\'); self.slot.take().unwrap(); }
}
"""
    assert violations_in(escaped_quote) == [(2, "Quoted")], violations_in(escaped_quote)

    nested_comment = """
/* outer /* inner panic!("x") */ still comment { */
impl Drop for Quiet { fn drop(&mut self) { self.count -= 1; } }
"""
    assert violations_in(nested_comment) == [], violations_in(nested_comment)

    test_last = test_module.replace("#[cfg(test)]", '#[cfg(all(feature = "x", test))]')
    assert violations_in(test_last) == [], violations_in(test_last)
    not_test = test_module.replace("#[cfg(test)]", "#[cfg(not(test))]")
    assert violations_in(not_test) == [(4, "Fixture")], violations_in(not_test)
    test_impl = """
#[cfg(test)]
impl Drop for Fixture {
    fn drop(&mut self) { std::fs::remove_dir_all(&self.0).unwrap(); }
}
"""
    assert violations_in(test_impl) == [], violations_in(test_impl)

    assert test_only(Path("src/task_dispatch/tests/fixture.rs"))
    assert test_only(Path("src/interpolation/tests.rs"))
    assert not test_only(Path("src/task_dispatch/lifecycle.rs"))
    print("lint-drop-unwind self-test: ok")


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        self_test()
        return 0
    problems = scan(ROOT)
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        print(f"lint-drop-unwind: {len(problems)} destructor(s) can abort during unwinding",
              file=sys.stderr)
        return 1
    print("lint-drop-unwind: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
