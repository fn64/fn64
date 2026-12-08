#!/usr/bin/env python3
"""Reject quadratic linear scans and hot-loop hazards across runtime & codegen crates.

Modeled after `scripts/lint-hot-path-env.py`: the denominator is every library
source file in the protected crates, never a hand-maintained function allowlist.
Adding a new O(N^2) linear scan, nested per-pixel `sort_unstable`, or
non-inlining nested `array::from_fn` anywhere in these crates fails CI/review
immediately.

# Rules enforced

1. `linear-scan-in-loop` (loop depth >= 1):
   Rejects `.iter().find(`, `.iter_mut().find(`, `.iter().find_map(`,
   `.iter().position(`, `.iter().rposition(` (including chained adapters such as
   `.enumerate().find_map(` or `.rev().find(`) inside any `for`/`while`/`loop`
   body. Use `BTreeMap`/`HashMap`, `partition_point` on a sorted slice, or a
   pre-indexed table. If the scanned collection is genuinely tiny and structurally
   bounded (e.g. `<= 8` TMEM tiles), place a `// bounded-n: <reason>` comment
   within 4 lines above the scan.

2. `sort-in-nested-loop` (loop depth >= 2):
   Rejects `.sort*(` inside nested loops (e.g. per-pixel median-of-3 sorting
   instead of branchless `min`/`max`), unless annotated with `// bounded-n:`.

3. `from-fn-in-nested-loop` (loop depth >= 2, `fn64-render-wgpu` and `fn64-audio`):
   Rejects `array::from_fn(` inside nested pixel/sample loops, where LLVM can
   fail to inline `core::array::try_from_fn`. Use an explicit `[f(0), f(1), ...]`
   array literal instead.

4. `vec-front-shift-in-loop` (loop depth >= 1):
   Rejects `.remove(0)` / `.insert(0, ...)` inside loops unless annotated with
   `// bounded-n:`. Use `VecDeque` or `swap_remove`.

# Scope

Library sources only (`crates/<crate>/src`, excluding `src/bin`, `tests.rs`,
`*_tests.rs`, `tests/`, and `#[cfg(test)]` items). Characterization/conformance
ports (`rt64_*`, `characterization`, `conformance`, `certification`) are out of
scope for this runtime-hot-path lint.

Run with `--self-test` to verify every rule against planted synthetic violations
and permitted annotations.
"""

from __future__ import annotations

import argparse
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]

CRATES = (
    "fn64-render-wgpu",
    "fn64-render-ir",
    "fn64-render",
    "fn64-render-reference",
    "fn64-abi",
    "fn64-cpu-runtime",
    "fn64-audio",
    "fn64-runtime",
    "fn64-cpu-runtime-codegen",
    "fn64-discover-core",
)

FROM_FN_SENSITIVE_CRATES = frozenset(("fn64-render-wgpu", "fn64-audio"))

LOOP_KEYWORD = re.compile(r"\b(?:for|while|loop)\b")
LINEAR_SCAN = re.compile(
    r"\.(?:iter|iter_mut|into_iter)\(\)\s*"
    r"(?:\.[A-Za-z_][A-Za-z0-9_]*\([^)]*\)\s*)*"
    r"\.(?:find|find_map|position|rposition)\("
)
SORT_CALL = re.compile(
    r"\.sort(?:_by|_by_key|_unstable|_unstable_by|_unstable_by_key)?\("
)
FROM_FN = re.compile(r"\barray::from_fn\(")
FRONT_SHIFT = re.compile(r"\.(?:remove|insert)\(\s*0\b")
CFG_TEST = re.compile(r"^\s*#\[cfg\(.*test.*\)\]")


def strip_cfg_test_blocks(lines: list[str]) -> list[tuple[int, str]]:
    """Return `(1-based line_no, line)` excluding `#[cfg(...test...)]` blocks."""
    kept: list[tuple[int, str]] = []
    in_test = False
    brace_depth = 0
    saw_brace = False
    for line_no, line in enumerate(lines, 1):
        if not in_test and CFG_TEST.match(line):
            in_test = True
            brace_depth = 0
            saw_brace = False
            continue
        if in_test:
            opens = line.count("{")
            closes = line.count("}")
            if opens > 0:
                saw_brace = True
            brace_depth += opens - closes
            if (saw_brace and brace_depth <= 0) or (not saw_brace and ";" in line):
                in_test = False
            continue
        kept.append((line_no, line))
    return kept


def source_files(crate: str) -> list[pathlib.Path]:
    src = ROOT / "crates" / crate / "src"
    if not src.is_dir():
        raise SystemExit(f"{crate}: crates/{crate}/src does not exist")
    files: list[pathlib.Path] = []
    for path in sorted(src.rglob("*.rs")):
        rel = path.relative_to(src)
        if rel.parts[0] == "bin" or "tests" in rel.parts:
            continue
        if path.name == "tests.rs" or path.name.endswith("_tests.rs"):
            continue
        rel_str = str(rel)
        if any(
            marker in rel_str
            for marker in ("characterization", "conformance", "certification", "rt64_")
        ):
            continue
        files.append(path)
    return files


def check_source(crate: str, relative: str, source: str) -> list[str]:
    """Return formatted lint violations for one library source file."""
    failures: list[str] = []
    lines = strip_cfg_test_blocks(source.splitlines())
    loop_stack: list[int] = []
    brace_depth = 0
    pending_loop = False

    for idx, (line_no, line) in enumerate(lines):
        code = line.split("//", 1)[0]
        if LOOP_KEYWORD.search(code):
            if "{" in code:
                loop_stack.append(brace_depth + 1)
                pending_loop = False
            else:
                pending_loop = True
        elif pending_loop and "{" in code:
            loop_stack.append(brace_depth + 1)
            pending_loop = False

        brace_depth += code.count("{") - code.count("}")
        while loop_stack and brace_depth < loop_stack[-1]:
            loop_stack.pop()

        loop_depth = len(loop_stack)
        if loop_depth == 0:
            continue

        window = "\n".join(text for _, text in lines[max(0, idx - 4) : idx + 1])
        if "bounded-n:" in window:
            continue

        if LINEAR_SCAN.search(code):
            failures.append(
                f"{relative}:{line_no}: [linear-scan-in-loop] linear search inside "
                f"loop (depth {loop_depth}): `{line.strip()}`. Use an indexed map, "
                "`partition_point`, or document a concrete small bound with "
                "`// bounded-n: <bound>`."
            )
        if loop_depth >= 2 and SORT_CALL.search(code):
            failures.append(
                f"{relative}:{line_no}: [sort-in-nested-loop] sort call inside "
                f"nested loop (depth {loop_depth}): `{line.strip()}`. Hoist sort "
                "out of the inner loop, use branchless median/min-max, or annotate "
                "with `// bounded-n: <bound>`."
            )
        if (
            loop_depth >= 2
            and crate in FROM_FN_SENSITIVE_CRATES
            and FROM_FN.search(code)
        ):
            failures.append(
                f"{relative}:{line_no}: [from-fn-in-nested-loop] `array::from_fn` "
                f"inside nested hot loop (depth {loop_depth}): `{line.strip()}`. "
                "Use an explicit fixed-length array literal so LLVM inlines it."
            )
        if FRONT_SHIFT.search(code):
            failures.append(
                f"{relative}:{line_no}: [vec-front-shift-in-loop] O(N) front shift "
                f"inside loop (depth {loop_depth}): `{line.strip()}`. Use "
                "`VecDeque`, `swap_remove`, or annotate with `// bounded-n: <bound>`."
            )

    return failures


def self_test() -> int:
    cases: list[tuple[str, str, str, int]] = [
        (
            "plain indexed loop passes",
            "fn64-render-wgpu",
            "fn f(xs: &[u32]) {\n    for x in xs {\n        let _ = xs.partition_point(|&v| v < *x);\n    }\n}\n",
            0,
        ),
        (
            "linear find inside loop is rejected",
            "fn64-render-ir",
            "fn f(a: &[u32], b: &[u32]) {\n    for x in a {\n        let _ = b.iter().find(|&&y| y == *x);\n    }\n}\n",
            1,
        ),
        (
            "chained enumerate().find_map() inside loop is rejected",
            "fn64-render-ir",
            "fn f(a: &[u32], b: &[u32]) {\n    for x in a {\n        let _ = b.iter().enumerate().find_map(|(i, y)| (*y == *x).then_some(i));\n    }\n}\n",
            1,
        ),
        (
            "bounded-n annotation permits small linear scan",
            "fn64-render-wgpu",
            "fn f(a: &[u32], tiles: &[u32]) {\n    for x in a {\n        // bounded-n: <= 8 TMEM tiles\n        let _ = tiles.iter().find(|&&t| t == *x);\n    }\n}\n",
            0,
        ),
        (
            "sort_unstable inside nested loop is rejected",
            "fn64-render-wgpu",
            "fn f(w: usize, h: usize) {\n    for _y in 0..h {\n        for _x in 0..w {\n            let mut s = [3u8, 1, 2];\n            s.sort_unstable();\n        }\n    }\n}\n",
            1,
        ),
        (
            "array::from_fn inside nested raster loop is rejected",
            "fn64-render-wgpu",
            "fn f(w: usize, h: usize) {\n    for _y in 0..h {\n        for _x in 0..w {\n            let _: [u8; 4] = std::array::from_fn(|i| i as u8);\n        }\n    }\n}\n",
            1,
        ),
        (
            "remove(0) inside loop is rejected",
            "fn64-runtime",
            "fn f(v: &mut Vec<u32>) {\n    while !v.is_empty() {\n        let _ = v.remove(0);\n    }\n}\n",
            1,
        ),
        (
            "cfg(test) block is excluded",
            "fn64-render-wgpu",
            "#[cfg(test)]\nmod tests {\n    fn t(a: &[u32]) {\n        for x in a {\n            let _ = a.iter().find(|&&y| y == *x);\n        }\n    }\n}\n",
            0,
        ),
    ]

    failed = 0
    for label, crate, src, expected in cases:
        found = check_source(crate, "<self-test>", src)
        if len(found) != expected:
            failed += 1
            print(
                f"SELF-TEST FAIL: {label}: expected {expected}, got {len(found)}: {found}",
                file=sys.stderr,
            )
        else:
            print(f"SELF-TEST ok: {label}")

    if failed:
        print(f"{failed} self-test case(s) failed", file=sys.stderr)
        return 1
    print(f"hot-path patterns lint self-test: {len(cases)} cases passed")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="run synthetic self-test cases and exit",
    )
    args = parser.parse_args(argv)
    if args.self_test:
        return self_test()

    failures: list[str] = []
    checked_files = 0
    for crate in CRATES:
        for path in source_files(crate):
            relative = str(path.relative_to(ROOT))
            source = path.read_text(encoding="utf-8")
            checked_files += 1
            failures.extend(check_source(crate, relative, source))

    if failures:
        print("\n".join(failures), file=sys.stderr)
        print(
            f"\n{len(failures)} hot-path pattern violation(s) across {len(CRATES)} crates.",
            file=sys.stderr,
        )
        return 1

    print(
        f"hot-path patterns lint: {checked_files} library sources across "
        f"{len(CRATES)} crates are clean"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
