#!/usr/bin/env python3
"""Enforce semantic typography (>= 12 pt floor) and color tokens in `fn64-ui`.

# The rules

1. **No sub-12 pt literal font sizes** (`FontId::proportional`, `FontId::monospace`,
   `FontId::new`, `.size(<lit>)`, or `theme.rs` font helpers `ui_regular`,
   `ui_medium`, `ui_semibold`, `mono_medium`, `mono_semibold`, `display_font`
   passed a literal `< 12.0`).
2. **No raw `Color32::from_rgb(...)` / `from_rgba_unmultiplied(...)` /
   `from_rgba_premultiplied(...)`** outside `couch/theme.rs` and explicit
   procedural artwork files (`couch/cover.rs`, `controls/one_pad.rs`).

# Per-file baseline ratchet (default)

In default mode, this lint enforces `.github/ci/ui-token-baseline.json`:
  - Each file is tracked independently for `sub_12pt_fonts` and `raw_colors`.
  - Any unbaselined file with `> 0` findings fails immediately (exit 1).
  - Any baselined file whose live count exceeds its recorded baseline in either
    category fails immediately (exit 1).
  - First-adopter migrated files (`crates/fn64-ui/src/couch/drawer.rs`) are
    permanently locked at `0 / 0` in both live scans and the baseline JSON.
  - Dropping a file's count below its baseline passes (exit 0) and prints a
    ratchet notice encouraging `python3 scripts/lint-ui-tokens.py --write-baseline`.
  - `--write-baseline` writes sorted, deterministic JSON and refuses to raise
    any per-file category count unless `--allow-raise` is passed explicitly
    (and never permits raising a locked-zero file).

Pass `--fail` for strict zero tolerance (ignoring the baseline).
Run with `--self-test` to verify the scanner and ratchet against synthetic sources.
"""

from __future__ import annotations

import argparse
import contextlib
import io
import json
import pathlib
import re
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
DEFAULT_BASELINE = ROOT / ".github" / "ci" / "ui-token-baseline.json"
SCHEMA = "fn64.ui-token-baseline.v1"
MIN_FONT_SIZE = 12.0

# Files exempted because they define semantic tokens or paint procedural artwork.
EXEMPT_FILES = frozenset(
    {
        "crates/fn64-ui/src/couch/theme.rs",
        "crates/fn64-ui/src/couch/cover.rs",
        "crates/fn64-ui/src/controls/one_pad.rs",
    }
)

# Migrated first-adopter files permanently locked at 0 / 0 in the baseline JSON.
LOCKED_ZERO_FILES = ("crates/fn64-ui/src/couch/drawer.rs",)

GENERATED_MARKER = re.compile(
    r"^\s*(?:///?!?|/\*+|\*)\s*(?:"
    r"(?:.*?(?<!\w))?@generated\b"
    r"|(?:this file (?:is|was) )?(?:auto-?)?generated\s+by\b"
    r"|(?:this file (?:is|was) )?(?:auto-?generated|a generated file)\b"
    r")",
    re.IGNORECASE | re.MULTILINE,
)
GENERATED_HEAD_LINES = 15

# Font constructors / helpers whose first (or only) argument is a font size in pt.
FONT_CALL_RE = re.compile(
    r"(?:"
    r"\b(?:egui\s*::\s*)?FontId\s*::\s*(?P<font_id>proportional|monospace|new)"
    r"|\b(?P<helper>ui_regular|ui_medium|ui_semibold|mono_medium|mono_semibold|display_font)"
    r"|(?P<size_method>\.\s*size)"
    r")\s*\("
)

# Raw Color32 constructors disallowed outside theme.rs and artwork exemptions.
RAW_COLOR_RE = re.compile(
    r"\b(?:egui\s*::\s*)?Color32\s*::\s*(?P<ctor>from_rgb|from_rgba_unmultiplied|from_rgba_premultiplied)\s*\("
)

# Numeric literal (float or int, optionally suffixed with f32/f64).
NUM_LIT_RE = re.compile(r"(?<![\w.])(?P<num>\d+(?:\.\d+)?)(?:_?f(?:32|64))?(?!\w)")

# `#[cfg(test)]` or `#[cfg(all(test, ...))]` attributes gating test-only code.
CFG_TEST_ATTR_RE = re.compile(
    r"#\s*\[\s*cfg\s*\(\s*(?:test\b|all\s*\(\s*test\b[^)]*\))\s*\)\s*\]"
)


def is_generated(source: str) -> bool:
    """True if the file's head declares it machine-written."""
    head = "\n".join(source.split("\n")[:GENERATED_HEAD_LINES])
    return bool(GENERATED_MARKER.search(head))


def strip_strings_and_comments(source: str) -> str:
    """Blank out string/char literals and comments while preserving newlines."""
    out: list[str] = []
    i = 0
    n = len(source)
    while i < n:
        c = source[i]
        if c == '"':
            hashes = 0
            j = i - 1
            while j >= 0 and source[j] == "#":
                hashes += 1
                j -= 1
            is_raw = j >= 0 and source[j] == "r"
            out.append(" ")
            i += 1
            if is_raw:
                terminator = '"' + "#" * hashes
                end = source.find(terminator, i)
                end = n if end < 0 else end
                out.append(re.sub(r"[^\n]", " ", source[i:end]))
                i = end
            else:
                while i < n and source[i] != '"':
                    if source[i] == "\\":
                        out.append(" ")
                        i += 1
                        if i < n:
                            out.append("\n" if source[i] == "\n" else " ")
                            i += 1
                        continue
                    out.append("\n" if source[i] == "\n" else " ")
                    i += 1
            if i < n:
                out.append(" ")
                i += 1
            continue
        if c == "/" and i + 1 < n and source[i + 1] == "/":
            while i < n and source[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if c == "/" and i + 1 < n and source[i + 1] == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth:
                if source.startswith("/*", i):
                    depth += 1
                    out.append("  ")
                    i += 2
                elif source.startswith("*/", i):
                    depth -= 1
                    out.append("  ")
                    i += 2
                else:
                    out.append("\n" if source[i] == "\n" else " ")
                    i += 1
            continue
        if c == "'":
            m = re.match(r"'(?:\\.|[^\\'])'", source[i:])
            if m:
                out.append(" " * len(m.group(0)))
                i += len(m.group(0))
                continue
        out.append(c)
        i += 1
    return "".join(out)


def _blank_span(chars: list[str], start: int, end: int) -> None:
    for idx in range(start, end):
        if chars[idx] != "\n":
            chars[idx] = " "


def strip_cfg_test_blocks(scannable: str) -> str:
    """Blank out `#[cfg(test)]` items (modules, functions, uses) preserving newlines.

    Assumes strings and comments have already been blanked so `{`, `}`, `[`,
    `]`, and `;` reflect real Rust syntax.
    """
    chars = list(scannable)
    n = len(chars)
    pos = 0
    while pos < n:
        match = CFG_TEST_ATTR_RE.search(scannable, pos)
        if not match:
            break
        start = match.start()
        i = match.end()

        # Skip whitespace and chained attributes `#[...]` on the same item.
        while i < n:
            while i < n and chars[i].isspace():
                i += 1
            if i + 1 < n and chars[i] == "#" and chars[i + 1] == "[":
                bracket_depth = 0
                i += 1
                while i < n:
                    if chars[i] == "[":
                        bracket_depth += 1
                    elif chars[i] == "]":
                        bracket_depth -= 1
                        if bracket_depth == 0:
                            i += 1
                            break
                    i += 1
                continue
            break

        # Advance to the item's opening `{`, terminating `;`, or enclosing
        # field/variant separator `,` or closing `}` (e.g. `#[cfg(test)] field: T,`
        # inside a struct/enum definition, where blanking must NOT consume past
        # the field into subsequent live items).
        paren_depth = 0
        bracket_depth = 0
        end = n
        while i < n:
            ch = chars[i]
            if ch == "(":
                paren_depth += 1
            elif ch == ")":
                paren_depth = max(0, paren_depth - 1)
            elif ch == "[":
                bracket_depth += 1
            elif ch == "]":
                bracket_depth = max(0, bracket_depth - 1)
            elif paren_depth == 0 and bracket_depth == 0 and ch in (";", ","):
                end = i + 1
                break
            elif paren_depth == 0 and bracket_depth == 0 and ch == "}":
                # Closing brace of enclosing struct/enum/block: stop before it.
                end = i
                break
            elif paren_depth == 0 and bracket_depth == 0 and ch == "{":
                brace_depth = 1
                i += 1
                while i < n and brace_depth > 0:
                    if chars[i] == "{":
                        brace_depth += 1
                    elif chars[i] == "}":
                        brace_depth -= 1
                    i += 1
                end = i
                break
            i += 1

        _blank_span(chars, start, end)
        pos = end
    return "".join(chars)


def _extract_balanced_parens(text: str, open_paren_index: int) -> tuple[str, int] | None:
    """Return `(inner_text, close_index)` for the `(` at `open_paren_index`."""
    n = len(text)
    if open_paren_index >= n or text[open_paren_index] != "(":
        return None
    depth = 1
    i = open_paren_index + 1
    while i < n and depth > 0:
        ch = text[i]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return text[open_paren_index + 1 : i], i
        i += 1
    return None


def _split_top_level_args(args: str) -> list[str]:
    """Split comma-separated arguments at nesting depth 0."""
    parts: list[str] = []
    depth_paren = 0
    depth_brace = 0
    depth_bracket = 0
    start = 0
    for idx, ch in enumerate(args):
        if ch == "(":
            depth_paren += 1
        elif ch == ")":
            depth_paren = max(0, depth_paren - 1)
        elif ch == "{":
            depth_brace += 1
        elif ch == "}":
            depth_brace = max(0, depth_brace - 1)
        elif ch == "[":
            depth_bracket += 1
        elif ch == "]":
            depth_bracket = max(0, depth_bracket - 1)
        elif ch == "," and depth_paren == 0 and depth_brace == 0 and depth_bracket == 0:
            parts.append(args[start:idx])
            start = idx + 1
    parts.append(args[start:])
    return parts


def _first_top_level_arg(args: str) -> str:
    """Return the first comma-separated argument at nesting depth 0."""
    return _split_top_level_args(args)[0]


def _is_scale_factor_operand(expr: str, start: int, end: int) -> bool:
    """True if the literal at `expr[start:end]` is multiplied or divided (e.g. `size * 0.48`)."""
    before = expr[:start].rstrip()
    after = expr[end:].lstrip()
    if before and before[-1] in ("*", "/"):
        return True
    if after and after[0] in ("*", "/"):
        return True
    return False


def _is_negative_or_index_literal(expr: str, start: int) -> bool:
    """True if literal is preceded by `.` (tuple field) or unary `-`."""
    before = expr[:start].rstrip()
    return bool(before) and before[-1] in (".", "-")


def check_source(relative: str, source: str) -> tuple[list[str], list[str]]:
    """Return `(sub_12pt_font_findings, raw_color_findings)` for one file."""
    if relative in EXEMPT_FILES:
        return [], []
    if relative not in LOCKED_ZERO_FILES and is_generated(source):
        return [], []
    scannable = strip_cfg_test_blocks(strip_strings_and_comments(source))

    font_findings: list[str] = []
    for match in FONT_CALL_RE.finditer(scannable):
        open_idx = match.end() - 1
        extracted = _extract_balanced_parens(scannable, open_idx)
        if extracted is None:
            continue
        inner, _ = extracted
        top_args = [part for part in _split_top_level_args(inner) if part.strip()]
        if not top_args:
            # `.size()` with zero arguments (e.g. `galley.size()`) is a getter.
            continue

        if match.group("size_method") is not None:
            # `.size(...)` for RichText takes a single font size (optional trailing comma);
            # skip multi-argument `.size(w, h)` calls.
            if len(top_args) != 1:
                continue
            arg_expr = top_args[0]
            callee = ".size(...)"
        elif match.group("font_id") == "new":
            arg_expr = _first_top_level_arg(inner)
            callee = "FontId::new(...)"
        elif match.group("font_id") is not None:
            arg_expr = inner
            callee = f"FontId::{match.group('font_id')}(...)"
        else:
            arg_expr = inner
            callee = f"{match.group('helper')}(...)"

        arg_offset = open_idx + 1 + inner.find(arg_expr)
        for num_match in NUM_LIT_RE.finditer(arg_expr):
            if _is_scale_factor_operand(arg_expr, num_match.start(), num_match.end()):
                continue
            if _is_negative_or_index_literal(arg_expr, num_match.start()):
                continue
            # Skip integer literals inside non-size method/array indexing like `arr[0]`.
            prev_nonspace = arg_expr[: num_match.start()].rstrip()
            if prev_nonspace.endswith("["):
                continue
            val = float(num_match.group("num"))
            if val < MIN_FONT_SIZE:
                abs_pos = arg_offset + num_match.start()
                line_no = scannable.count("\n", 0, abs_pos) + 1
                font_findings.append(
                    f"{relative}:{line_no}: sub-12pt font size literal "
                    f"{num_match.group('num')} (< {MIN_FONT_SIZE:.1f}) in {callee}"
                )

    color_findings: list[str] = []
    for match in RAW_COLOR_RE.finditer(scannable):
        line_no = scannable.count("\n", 0, match.start()) + 1
        ctor = match.group("ctor")
        color_findings.append(
            f"{relative}:{line_no}: raw Color32::{ctor}(...) outside theme.rs/artwork exemptions"
        )

    return font_findings, color_findings


def source_files(root: pathlib.Path = ROOT) -> list[pathlib.Path]:
    ui_src = root / "crates" / "fn64-ui" / "src"
    if not ui_src.is_dir():
        raise FileNotFoundError(f"crates/fn64-ui/src does not exist under {root}")
    out: list[pathlib.Path] = []
    for path in sorted(ui_src.rglob("*.rs")):
        rel_parts = path.relative_to(ui_src).parts
        if path.name == "tests.rs" or "tests" in rel_parts[:-1]:
            continue
        out.append(path)
    return out


def scan_tree(
    root: pathlib.Path = ROOT,
) -> tuple[dict[str, tuple[list[str], list[str]]], int, int, set[str]]:
    """Scan `crates/fn64-ui/src/**/*.rs`.

    Returns `(findings_by_file, checked_count, exempt_or_generated_count, present_files)`.
    """
    findings_by_file: dict[str, tuple[list[str], list[str]]] = {}
    present_files: set[str] = set()
    checked = 0
    skipped = 0
    for path in source_files(root):
        relative = path.relative_to(root).as_posix()
        present_files.add(relative)
        if relative in EXEMPT_FILES:
            skipped += 1
            continue
        source = path.read_text(encoding="utf-8", errors="replace")
        if relative not in LOCKED_ZERO_FILES and is_generated(source):
            skipped += 1
            continue
        checked += 1
        fonts, colors = check_source(relative, source)
        if fonts or colors:
            findings_by_file[relative] = (fonts, colors)
    return dict(sorted(findings_by_file.items())), checked, skipped, present_files


def counts_by_file(
    findings_by_file: dict[str, tuple[list[str], list[str]]],
) -> dict[str, dict[str, int]]:
    out: dict[str, dict[str, int]] = {}
    for rel, (fonts, colors) in sorted(findings_by_file.items()):
        if fonts or colors:
            out[rel] = {
                "sub_12pt_fonts": len(fonts),
                "raw_colors": len(colors),
            }
    return out


def _no_duplicate_object_pairs(
    pairs: list[tuple[str, object]],
) -> dict[str, object]:
    out: dict[str, object] = {}
    for key, value in pairs:
        if key in out:
            raise ValueError(f"duplicate JSON key {key!r}")
        out[key] = value
    return out


def _is_canonical_baseline_path(key: str) -> bool:
    if not key or key.startswith("/") or "\\" in key:
        return False
    if any(ch in "\r\n\t\x00" for ch in key):
        return False
    parts = key.split("/")
    if len(parts) < 4 or parts[:3] != ["crates", "fn64-ui", "src"]:
        return False
    if not parts[-1].endswith(".rs") or parts[-1] == ".rs":
        return False
    return not any(part in ("", ".", "..") for part in parts)


def load_baseline(path: pathlib.Path) -> dict[str, dict[str, int]]:
    try:
        doc = json.loads(
            path.read_text(encoding="utf-8"),
            object_pairs_hook=_no_duplicate_object_pairs,
        )
    except ValueError as exc:
        raise ValueError(f"{path}: {exc}") from exc
    if (
        not isinstance(doc, dict)
        or doc.get("schema") != SCHEMA
        or not isinstance(doc.get("counts"), dict)
    ):
        raise ValueError(f"{path}: invalid baseline schema (expected {SCHEMA})")

    out: dict[str, dict[str, int]] = {}
    for key, entry in doc["counts"].items():
        if not isinstance(key, str) or not _is_canonical_baseline_path(key):
            raise ValueError(
                f"{path}: non-canonical baseline path key {key!r} "
                "(expected normalized relative crates/fn64-ui/src/.../*.rs)"
            )
        if not isinstance(entry, dict) or set(entry.keys()) != {
            "sub_12pt_fonts",
            "raw_colors",
        }:
            raise ValueError(
                f"{path}: invalid entry for {key!r}: expected "
                '{"sub_12pt_fonts": int, "raw_colors": int}'
            )
        fonts = entry["sub_12pt_fonts"]
        colors = entry["raw_colors"]
        if (
            isinstance(fonts, bool)
            or not isinstance(fonts, int)
            or fonts < 0
            or isinstance(colors, bool)
            or not isinstance(colors, int)
            or colors < 0
        ):
            raise ValueError(f"{path}: invalid count values for {key!r}: {entry!r}")
        if key in LOCKED_ZERO_FILES and (fonts != 0 or colors != 0):
            raise ValueError(
                f"{path}: locked-zero file {key!r} must stay 0 / 0 in baseline "
                f"(found sub_12pt_fonts={fonts}, raw_colors={colors})"
            )
        if key in LOCKED_ZERO_FILES or fonts > 0 or colors > 0:
            out[key] = {"sub_12pt_fonts": fonts, "raw_colors": colors}
    return dict(sorted(out.items()))


def check_against_baseline(
    findings_by_file: dict[str, tuple[list[str], list[str]]],
    baseline: dict[str, dict[str, int]],
    present_files: set[str],
) -> tuple[
    list[tuple[str, dict[str, int], dict[str, int], list[str], list[str]]],
    list[tuple[str, dict[str, int], dict[str, int]]],
]:
    violations: list[
        tuple[str, dict[str, int], dict[str, int], list[str], list[str]]
    ] = []
    for relative, (fonts, colors) in sorted(findings_by_file.items()):
        allowed = (
            {"sub_12pt_fonts": 0, "raw_colors": 0}
            if relative in LOCKED_ZERO_FILES
            else baseline.get(relative, {"sub_12pt_fonts": 0, "raw_colors": 0})
        )
        actual = {"sub_12pt_fonts": len(fonts), "raw_colors": len(colors)}
        if (
            actual["sub_12pt_fonts"] > allowed["sub_12pt_fonts"]
            or actual["raw_colors"] > allowed["raw_colors"]
        ):
            violations.append((relative, allowed, actual, fonts, colors))

    reductions: list[tuple[str, dict[str, int], dict[str, int]]] = []
    for relative, allowed in sorted(baseline.items()):
        if relative in LOCKED_ZERO_FILES:
            continue
        if relative not in present_files and (
            allowed["sub_12pt_fonts"] > 0 or allowed["raw_colors"] > 0
        ):
            reductions.append(
                (relative, allowed, {"sub_12pt_fonts": 0, "raw_colors": 0})
            )
            continue
        fonts, colors = findings_by_file.get(relative, ([], []))
        actual = {"sub_12pt_fonts": len(fonts), "raw_colors": len(colors)}
        if (
            actual["sub_12pt_fonts"] < allowed["sub_12pt_fonts"]
            or actual["raw_colors"] < allowed["raw_colors"]
        ):
            reductions.append((relative, allowed, actual))

    return violations, reductions


def write_baseline(
    path: pathlib.Path,
    counts: dict[str, dict[str, int]],
    present_files: set[str],
    prior: dict[str, dict[str, int]] | None = None,
    allow_raise: bool = False,
    quiet: bool = False,
) -> int:
    # Locked-zero files may never carry non-zero counts, even with --allow-raise.
    for locked in LOCKED_ZERO_FILES:
        entry = counts.get(locked, {"sub_12pt_fonts": 0, "raw_colors": 0})
        if entry["sub_12pt_fonts"] > 0 or entry["raw_colors"] > 0:
            if not quiet:
                print(
                    f"FAIL: refusing to baseline locked-zero file {locked}: "
                    f"sub_12pt_fonts={entry['sub_12pt_fonts']}, "
                    f"raw_colors={entry['raw_colors']} (must stay 0 / 0)",
                    file=sys.stderr,
                )
            return 1

    clean_counts: dict[str, dict[str, int]] = {}
    for key, entry in sorted(counts.items()):
        if entry["sub_12pt_fonts"] > 0 or entry["raw_colors"] > 0:
            clean_counts[key] = {
                "sub_12pt_fonts": entry["sub_12pt_fonts"],
                "raw_colors": entry["raw_colors"],
            }
    for locked in LOCKED_ZERO_FILES:
        if locked in present_files:
            clean_counts[locked] = {"sub_12pt_fonts": 0, "raw_colors": 0}
    clean_counts = dict(sorted(clean_counts.items()))

    effective_prior = prior if prior is not None else {}
    if not allow_raise:
        raised = []
        for key, entry in clean_counts.items():
            old = effective_prior.get(key, {"sub_12pt_fonts": 0, "raw_colors": 0})
            if (
                entry["sub_12pt_fonts"] > old["sub_12pt_fonts"]
                or entry["raw_colors"] > old["raw_colors"]
            ):
                raised.append((key, old, entry))
        if raised:
            if not quiet:
                if prior is None:
                    total_fonts = sum(v["sub_12pt_fonts"] for v in clean_counts.values())
                    total_colors = sum(v["raw_colors"] for v in clean_counts.values())
                    print(
                        f"FAIL: refusing to initialize non-zero baseline at {path} without "
                        f"--allow-raise ({total_fonts} sub-12pt font(s), {total_colors} raw color(s))",
                        file=sys.stderr,
                    )
                for key, old, new in raised[:10]:
                    print(
                        f"FAIL: refusing to raise baseline for {key}: "
                        f"fonts {old['sub_12pt_fonts']} -> {new['sub_12pt_fonts']}, "
                        f"colors {old['raw_colors']} -> {new['raw_colors']}",
                        file=sys.stderr,
                    )
                if len(raised) > 10:
                    print(
                        f"... and {len(raised) - 10} more raised file(s)",
                        file=sys.stderr,
                    )
                print(
                    "pass `--write-baseline --allow-raise` only when intentionally "
                    "bootstrapping a new baseline; migrate to theme.rs semantic tokens instead",
                    file=sys.stderr,
                )
            return 1

    doc = {
        "_doc": (
            "Per-file baseline ratchet for scripts/lint-ui-tokens.py: "
            "`relative_path` -> allowed `{sub_12pt_fonts, raw_colors}` counts. "
            "Unlisted files have an implicit baseline of 0 / 0; migrated first-adopter "
            "files (crates/fn64-ui/src/couch/drawer.rs) are explicitly pinned at 0 / 0. "
            "Counts may only decrease as modules adopt couch/theme.rs semantic tokens. "
            "Regenerate after reductions with "
            "`python3 scripts/lint-ui-tokens.py --write-baseline`."
        ),
        "schema": SCHEMA,
        "counts": clean_counts,
    }
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(doc, indent=2) + "\n", encoding="utf-8")
    if not quiet:
        total_fonts = sum(v["sub_12pt_fonts"] for v in clean_counts.values())
        total_colors = sum(v["raw_colors"] for v in clean_counts.values())
        print(
            f"ui-token baseline written: {len(clean_counts)} file(s), "
            f"{total_fonts} sub-12pt font(s), {total_colors} raw color(s) -> {path}"
        )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="verify scanner and baseline ratchet against synthetic sources and exit",
    )
    parser.add_argument(
        "--root",
        type=pathlib.Path,
        default=ROOT,
        help="repository root to scan",
    )
    parser.add_argument(
        "--baseline",
        type=pathlib.Path,
        default=None,
        help="path to per-file baseline JSON (default: <root>/.github/ci/ui-token-baseline.json)",
    )
    parser.add_argument(
        "--write-baseline",
        action="store_true",
        help="regenerate sorted deterministic baseline JSON (refuses raises unless --allow-raise is set)",
    )
    parser.add_argument(
        "--allow-raise",
        action="store_true",
        help="allow --write-baseline to raise per-file counts (still refuses locked-zero files)",
    )
    parser.add_argument(
        "--fail",
        action="store_true",
        help="strict zero tolerance: exit non-zero on any finding, ignoring baseline",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        help="print every finding",
    )
    args = parser.parse_args(argv)
    if args.self_test:
        return self_test()

    root = args.root.resolve()
    baseline_path = (
        args.baseline
        if args.baseline is not None
        else (root / ".github" / "ci" / "ui-token-baseline.json")
    )
    try:
        findings_by_file, checked, skipped, present_files = scan_tree(root)
    except FileNotFoundError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 2

    counts = counts_by_file(findings_by_file)
    total_fonts = sum(len(f) for f, _ in findings_by_file.values())
    total_colors = sum(len(c) for _, c in findings_by_file.values())

    if args.list:
        for fonts, colors in findings_by_file.values():
            for item in fonts + colors:
                print(item)

    if args.write_baseline:
        prior: dict[str, dict[str, int]] | None = None
        if baseline_path.is_file():
            try:
                prior = load_baseline(baseline_path)
            except (OSError, ValueError, json.JSONDecodeError) as exc:
                print(f"FAIL: {exc}", file=sys.stderr)
                return 2
        return write_baseline(
            baseline_path,
            counts,
            present_files=present_files,
            prior=prior,
            allow_raise=args.allow_raise,
        )

    print(
        f"ui-token lint: {total_fonts} sub-12pt font(s), {total_colors} raw color(s) "
        f"across {checked} source file(s) ({skipped} exempt/generated skipped)"
    )

    if args.fail:
        if total_fonts or total_colors:
            print(
                f"FAIL: {total_fonts} sub-12pt font(s) and {total_colors} raw color(s) (--fail)",
                file=sys.stderr,
            )
            return 1
        return 0

    if not baseline_path.is_file():
        print(
            f"FAIL: baseline not found at {baseline_path}; run "
            "`python3 scripts/lint-ui-tokens.py --write-baseline --allow-raise` to initialize",
            file=sys.stderr,
        )
        return 2

    try:
        baseline = load_baseline(baseline_path)
    except (OSError, ValueError, json.JSONDecodeError) as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 2

    for locked in LOCKED_ZERO_FILES:
        if locked in present_files and locked not in baseline:
            print(
                f"FAIL: baseline at {baseline_path} must explicitly pin locked-zero file "
                f"{locked} at 0 / 0",
                file=sys.stderr,
            )
            return 2

    violations, reductions = check_against_baseline(
        findings_by_file, baseline, present_files
    )
    if violations:
        for relative, allowed, actual, fonts, colors in violations:
            print(
                f"{relative}: fonts {actual['sub_12pt_fonts']}/{allowed['sub_12pt_fonts']}, "
                f"colors {actual['raw_colors']}/{allowed['raw_colors']} exceeds baseline",
                file=sys.stderr,
            )
            for item in fonts + colors:
                print(f"  {item}", file=sys.stderr)
        print(
            f"FAIL: {len(violations)} file(s) exceeded ui-token baseline",
            file=sys.stderr,
        )
        return 1

    if reductions:
        dropped_fonts = sum(
            max(0, old["sub_12pt_fonts"] - new["sub_12pt_fonts"])
            for _, old, new in reductions
        )
        dropped_colors = sum(
            max(0, old["raw_colors"] - new["raw_colors"])
            for _, old, new in reductions
        )
        print(
            f"ui-token ratchet notice: {dropped_fonts} fewer sub-12pt font(s) and "
            f"{dropped_colors} fewer raw color(s) across {len(reductions)} file(s); "
            "run `python3 scripts/lint-ui-tokens.py --write-baseline` to lock in the lower baseline"
        )

    print(
        f"ui-token lint: ok ({total_fonts} baselined sub-12pt font(s), "
        f"{total_colors} baselined raw color(s))"
    )
    return 0


def _run_cli_captured(argv: list[str]) -> tuple[int, str, str]:
    stdout_buf = io.StringIO()
    stderr_buf = io.StringIO()
    with contextlib.redirect_stdout(stdout_buf), contextlib.redirect_stderr(stderr_buf):
        rc = main(argv)
    return rc, stdout_buf.getvalue(), stderr_buf.getvalue()


def self_test() -> int:
    failed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal failed
        if cond:
            print(f"SELF-TEST ok: {label}")
        else:
            failed += 1
            suffix = f": {detail}" if detail else ""
            print(f"SELF-TEST FAIL: {label}{suffix}", file=sys.stderr)

    # 1. Scanner unit checks.
    clean_src = """
    fn ok(ui: &mut egui::Ui, galley: &egui::Galley, size: f32) {
        let _w = galley.size().x;
        let _a = FontId::proportional(12.0);
        let _b = FontId::monospace(14.0);
        let _c = FontId::new(13.0, FontFamily::Proportional);
        let _d = RichText::new("FontId::proportional(8.0) Color32::from_rgb(1, 2, 3)").size(12.0);
        let _e = ui_semibold(size * 0.48);
        // FontId::proportional(9.0) Color32::from_rgb(1, 2, 3)
    }

    #[cfg(test)]
    mod tests {
        fn fixture() {
            let _ = FontId::proportional(9.0);
            let _ = Color32::from_rgb(1, 2, 3);
        }
    }
    """
    f_clean, c_clean = check_source("crates/fn64-ui/src/couch/drawer.rs", clean_src)
    check(
        "clean source ignores >=12pt, galley.size(), multipliers, comments, strings, and #[cfg(test)]",
        not f_clean and not c_clean,
        f"fonts={f_clean!r} colors={c_clean!r}",
    )

    bad_src = """
    fn bad(compact: bool) {
        let _a = FontId::proportional(10.0);
        let _b = RichText::new("x").size(11.5);
        let _c = ui_regular(11.0);
        let _d = mono_medium(if compact { 10.5 } else { 11.0 });
        let _e = Color32::from_rgb(0x18, 0x1D, 0x28);
        let _f = Color32::from_rgba_unmultiplied(11, 13, 18, 200);
    }
    """
    f_bad, c_bad = check_source("crates/fn64-ui/src/couch/sample.rs", bad_src)
    check(
        "synthetic sub-12pt fonts and raw Color32 constructors are detected",
        len(f_bad) == 5 and len(c_bad) == 2,
        f"fonts={f_bad!r} colors={c_bad!r}",
    )

    # Regression checks for R1 bypass probes against locked-zero drawer.rs:
    # trailing comma in .size(), whitespace/newline around ::, #[cfg(test)] struct
    # field followed by live code, and "Do not edit" prose comment in file head.
    bypass_probes = """
    // Do not edit this list by hand.
    struct S {
        #[cfg(test)]
        probe: bool,
        live: bool,
    }
    fn live() {
        let _a = RichText::new("x").size(11.0,);
        let _b = FontId :: proportional(10.0);
        let _c = Color32::
            from_rgba_unmultiplied(1, 2, 3, 4);
        let _d = ui_regular(11.0);
        let _e = Color32::from_rgb(0, 0, 0);
    }
    """
    f_bypass, c_bypass = check_source(
        "crates/fn64-ui/src/couch/drawer.rs", bypass_probes
    )
    check(
        "R1 bypass probes (trailing comma, path whitespace, #[cfg(test)] field, do-not-edit comment) are caught",
        len(f_bypass) == 3 and len(c_bypass) == 2,
        f"fonts={f_bypass!r} colors={c_bypass!r}",
    )

    # Exempt files produce zero findings even with raw colors / small fonts.
    for exempt in sorted(EXEMPT_FILES):
        fe, ce = check_source(exempt, bad_src)
        check(
            f"exempt file {exempt} is skipped",
            not fe and not ce,
            f"fonts={fe!r} colors={ce!r}",
        )

    # 2. End-to-end baseline ratchet tests in a temp repo.
    with tempfile.TemporaryDirectory(prefix="fn64-ui-token-ratchet-") as tmp:
        root = pathlib.Path(tmp)
        bl_path = root / ".github" / "ci" / "ui-token-baseline.json"
        drawer = root / "crates" / "fn64-ui" / "src" / "couch" / "drawer.rs"
        theme = root / "crates" / "fn64-ui" / "src" / "couch" / "theme.rs"
        cover = root / "crates" / "fn64-ui" / "src" / "couch" / "cover.rs"
        one_pad = root / "crates" / "fn64-ui" / "src" / "controls" / "one_pad.rs"
        legacy = root / "crates" / "fn64-ui" / "src" / "couch" / "legacy.rs"
        clean = root / "crates" / "fn64-ui" / "src" / "couch" / "clean.rs"
        for p in (drawer, theme, cover, one_pad, legacy, clean):
            p.parent.mkdir(parents=True, exist_ok=True)

        drawer.write_text("pub fn ok() { let _ = ui_regular(12.0); }\n", encoding="utf-8")
        theme.write_text(bad_src, encoding="utf-8")
        cover.write_text(bad_src, encoding="utf-8")
        one_pad.write_text(bad_src, encoding="utf-8")
        legacy.write_text(
            "pub fn f() {\n    let _ = FontId::proportional(10.0);\n    let _ = Color32::from_rgb(1, 2, 3);\n}\n",
            encoding="utf-8",
        )
        clean.write_text("pub fn c() { let _ = FontId::proportional(14.0); }\n", encoding="utf-8")

        # Missing baseline fails closed (exit 2).
        rc, _, err = _run_cli_captured(["--root", str(root)])
        check(
            "missing baseline fails closed (exit 2)",
            rc == 2 and "baseline not found" in err,
            f"rc={rc} err={err!r}",
        )

        # Missing baseline with positive sites refuses --write-baseline without --allow-raise.
        rc, _, err = _run_cli_captured(["--root", str(root), "--write-baseline"])
        check(
            "missing baseline refuses --write-baseline without --allow-raise",
            rc == 1 and "--allow-raise" in err and not bl_path.exists(),
            f"rc={rc} err={err!r}",
        )

        # --write-baseline --allow-raise writes sorted deterministic JSON pinning drawer.rs at 0/0.
        rc, _, err = _run_cli_captured(["--root", str(root), "--write-baseline", "--allow-raise"])
        raw1 = bl_path.read_text(encoding="utf-8") if bl_path.is_file() else ""
        doc = json.loads(raw1) if raw1 else {}
        rc_rep, _, _ = _run_cli_captured(["--root", str(root), "--write-baseline"])
        raw2 = bl_path.read_text(encoding="utf-8") if bl_path.is_file() else ""
        check(
            "--write-baseline writes deterministic JSON with drawer.rs pinned at 0/0",
            rc == 0
            and rc_rep == 0
            and raw1 == raw2
            and doc.get("schema") == SCHEMA
            and doc["counts"].get("crates/fn64-ui/src/couch/drawer.rs")
            == {"sub_12pt_fonts": 0, "raw_colors": 0}
            and doc["counts"].get("crates/fn64-ui/src/couch/legacy.rs")
            == {"sub_12pt_fonts": 1, "raw_colors": 1}
            and "crates/fn64-ui/src/couch/clean.rs" not in doc["counts"],
            f"rc={rc} doc={doc!r} err={err!r}",
        )

        # Matching baseline passes.
        rc, out, err = _run_cli_captured(["--root", str(root)])
        check(
            "matching baseline passes",
            rc == 0 and "ui-token lint: ok" in out,
            f"rc={rc} out={out!r} err={err!r}",
        )

        # Adding a synthetic <12.0 font in clean.rs fails.
        clean.write_text("pub fn c() { let _ = RichText::new(\"x\").size(11.5); }\n", encoding="utf-8")
        rc, _, err = _run_cli_captured(["--root", str(root)])
        check(
            "synthetic <12.0 font fails check",
            rc == 1 and "crates/fn64-ui/src/couch/clean.rs" in err and "11.5" in err,
            f"rc={rc} err={err!r}",
        )
        clean.write_text("pub fn c() { let _ = FontId::proportional(14.0); }\n", encoding="utf-8")

        # Adding a synthetic raw from_rgb in drawer.rs fails BOTH check AND --write-baseline --allow-raise.
        drawer.write_text("pub fn bad() { let _ = Color32::from_rgb(0x18, 0x1D, 0x28); }\n", encoding="utf-8")
        rc, _, err = _run_cli_captured(["--root", str(root)])
        rc_bl, _, err_bl = _run_cli_captured(["--root", str(root), "--write-baseline", "--allow-raise"])
        check(
            "synthetic raw from_rgb in drawer.rs fails check and refuses --allow-raise",
            rc == 1
            and "drawer.rs" in err
            and rc_bl == 1
            and "locked-zero" in err_bl,
            f"rc={rc} err={err!r} rc_bl={rc_bl} err_bl={err_bl!r}",
        )
        drawer.write_text("pub fn ok() { let _ = ui_regular(12.0); }\n", encoding="utf-8")

        # Swapping a font violation for an extra raw color in legacy.rs still fails (independent categories).
        legacy.write_text(
            "pub fn f() {\n    let _ = Color32::from_rgb(1, 2, 3);\n    let _ = Color32::from_rgb(4, 5, 6);\n}\n",
            encoding="utf-8",
        )
        rc, _, err = _run_cli_captured(["--root", str(root)])
        check(
            "raising raw_colors while lowering sub_12pt_fonts still fails",
            rc == 1 and "colors 2/1" in err,
            f"rc={rc} err={err!r}",
        )

        # Reducing legacy.rs passes with ratchet notice and locks lower with --write-baseline.
        legacy.write_text("pub fn f() { let _ = FontId::proportional(12.0); }\n", encoding="utf-8")
        rc, out, _ = _run_cli_captured(["--root", str(root)])
        rc_w, _, _ = _run_cli_captured(["--root", str(root), "--write-baseline"])
        new_doc = json.loads(bl_path.read_text(encoding="utf-8"))
        check(
            "reducing violations passes with ratchet notice and shrinks baseline",
            rc == 0
            and "ratchet notice" in out
            and rc_w == 0
            and "crates/fn64-ui/src/couch/legacy.rs" not in new_doc["counts"]
            and new_doc["counts"].get("crates/fn64-ui/src/couch/drawer.rs")
            == {"sub_12pt_fonts": 0, "raw_colors": 0},
            f"rc={rc} out={out!r} new_doc={new_doc!r}",
        )

        # Hand-editing drawer.rs baseline to non-zero exits 2.
        bad_bl = root / ".github" / "ci" / "bad-ui-token.json"
        bad_bl.write_text(
            json.dumps(
                {
                    "schema": SCHEMA,
                    "counts": {
                        "crates/fn64-ui/src/couch/drawer.rs": {
                            "sub_12pt_fonts": 1,
                            "raw_colors": 0,
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        rc_bad, _, err_bad = _run_cli_captured(["--root", str(root), "--baseline", str(bad_bl)])
        check(
            "non-zero drawer.rs in baseline JSON fails closed (exit 2)",
            rc_bad == 2 and "locked-zero" in err_bad,
            f"rc={rc_bad} err={err_bad!r}",
        )

    if failed:
        print(f"SELF-TEST FAILED: {failed} check(s) failed", file=sys.stderr)
        return 1
    print("ui-token lint self-test: all checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
