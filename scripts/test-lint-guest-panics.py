#!/usr/bin/env python3
"""Unit tests for `scripts/lint-guest-panics.py`.

Proves that the guest-panic CI lint:
  1. Catches every disallowed panic/assert construct (`panic!`, `unwrap(`,
     `unwrap_err(`, `expect(`, `expect_err(`, `todo!`, `unimplemented!`,
     `unreachable!`, `assert!`, `assert_eq!`, `assert_ne!`).
  2. Ignores strings, raw strings, char literals, line comments, and nested
     block comments.
  3. Accurately ignores `#[cfg(test)]` modules/functions/impls/statements,
     `#[cfg(all(..., test, ...))]`, standalone `#[test]` functions, `tests/`
     directories, and `*tests*.rs` files, while still scanning
     `#[cfg(not(test))]` and `#[cfg(any(test, feature = "..."))]`.
  4. Honors `// host-invariant: <reason>` within the 3-line window (and rejects
     empty tags, out-of-window tags, or tags inside string literals).
  5. Enforces the shrink-only per-`file::symbol` baseline ratchet: fails on any
     new panic/assert or count growth, passes on equal or shrunk counts, and
     refuses `--write-baseline` increases without `--allow-raise`.

Run: python3 scripts/test-lint-guest-panics.py    (stdlib only, <0.2 s)
"""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS_DIR.parent
LINT_PATH = SCRIPTS_DIR / "lint-guest-panics.py"

_SPEC = importlib.util.spec_from_file_location("lint_guest_panics", LINT_PATH)
assert _SPEC is not None and _SPEC.loader is not None
lint = importlib.util.module_from_spec(_SPEC)
sys.modules["lint_guest_panics"] = lint
_SPEC.loader.exec_module(lint)


class TempRepo:
    """Isolated synthetic repository matching the protected hardware paths."""

    def __init__(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)

    def write(self, rel: str, text: str) -> Path:
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        return path

    def run_cli(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(LINT_PATH), "--root", str(self.root), *args],
            capture_output=True,
            text=True,
            check=False,
        )

    def close(self) -> None:
        self._tmp.cleanup()


class ConstructDetectionTests(unittest.TestCase):
    def test_catches_every_panic_and_assert_construct(self) -> None:
        cases = [
            ("panic!", 'fn f() { panic!("guest bad register"); }\n'),
            (".unwrap(", "fn f(x: Option<u32>) -> u32 { x.unwrap() }\n"),
            (".unwrap_err(", "fn f(x: Result<(), u32>) -> u32 { x.unwrap_err() }\n"),
            (".expect(", 'fn f(x: Option<u32>) -> u32 { x.expect("boom") }\n'),
            (".expect_err(", 'fn f(x: Result<(), u32>) -> u32 { x.expect_err("boom") }\n'),
            ("todo!", "fn f() { todo!(); }\n"),
            ("unimplemented!", "fn f() { unimplemented!(); }\n"),
            ("unreachable!", "fn f() { unreachable!(); }\n"),
            ("assert!", "fn f(v: u32) { assert!(v < 8); }\n"),
            ("assert_eq!", "fn f(a: u32, b: u32) { assert_eq!(a, b); }\n"),
            ("assert_ne!", "fn f(a: u32, b: u32) { assert_ne!(a, b); }\n"),
        ]
        for expected_kind, src in cases:
            with self.subTest(kind=expected_kind):
                sites = lint.scan_source("crates/fn64-runtime/src/mmio.rs", src)
                self.assertEqual(len(sites), 1, sites)
                self.assertEqual(sites[0].kind, expected_kind)
                self.assertEqual(sites[0].symbol, "f")

    def test_tracks_impl_type_and_method_symbol(self) -> None:
        src = (
            "struct MmioBus;\n"
            "impl MmioBus {\n"
            "    pub fn read_w(&self, off: u32) -> u32 {\n"
            "        if off == 0 { return 0; }\n"
            '        panic!("bad offset");\n'
            "    }\n"
            "}\n"
        )
        sites = lint.scan_source("crates/fn64-runtime/src/mmio.rs", src)
        self.assertEqual(len(sites), 1)
        self.assertEqual(sites[0].symbol, "MmioBus::read_w")
        self.assertEqual(sites[0].key, "crates/fn64-runtime/src/mmio.rs::MmioBus::read_w")

    def test_ignores_strings_raw_strings_chars_and_nested_comments(self) -> None:
        src = (
            "fn quiet() -> &'static str {\n"
            '    // panic!("commented out") x.unwrap()\n'
            "    /* outer /* nested assert!(false) */ still comment todo!() */\n"
            '    let _c = (\'"\', \'{\', \'}\', \'\\\'\');\n'
            '    let _a = "expect(\\"x\\") unimplemented!()";\n'
            '    let _b = r#"unreachable!() assert_eq!(1, 2)"#;\n'
            '    let _d = br##"panic!("raw bytes")"##;\n'
            '    "ok"\n'
            "}\n"
        )
        self.assertEqual(lint.scan_source("crates/fn64-runtime/src/mmio.rs", src), [])


class CfgTestExclusionTests(unittest.TestCase):
    def test_ignores_cfg_test_modules_functions_impls_and_statements(self) -> None:
        src = (
            "fn live(x: u32) -> u32 {\n"
            "    #[cfg(test)]\n"
            "    if x == 99 {\n"
            '        panic!("only in tests");\n'
            "    } else {\n"
            "        assert!(x != 0);\n"
            "    }\n"
            "    x\n"
            "}\n\n"
            "#[cfg(test)]\n"
            "#[allow(dead_code)]\n"
            "fn helper() { None::<u32>.unwrap(); }\n\n"
            "#[cfg(all(test, feature = \"recomp-rs\"))]\n"
            'fn gated_helper() { todo!("test only"); }\n\n'
            "#[cfg(test)]\n"
            "impl Foo {\n"
            '    fn t(&self) { self.0.expect("ok"); }\n'
            "}\n\n"
            "#[test]\n"
            "fn standalone_unit_test() {\n"
            "    assert_eq!(2 + 2, 4);\n"
            "}\n\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    #[test]\n"
            "    fn inside_mod() { panic!(\"ok\"); }\n"
            "}\n"
        )
        self.assertEqual(lint.scan_source("crates/fn64-runtime/src/mmio.rs", src), [])

    def test_does_not_ignore_non_test_cfg_predicates(self) -> None:
        src = (
            '#[cfg(any(test, feature = "recomp-rs"))]\n'
            'fn prod_or_test() { panic!("reachable under recomp-rs"); }\n\n'
            "#[cfg(not(test))]\n"
            'fn prod_only() { assert!(false); }\n\n'
            '#[cfg(feature = "field-costs")]\n'
            "fn feature_gated(x: Option<u8>) -> u8 { x.unwrap() }\n"
        )
        sites = lint.scan_source("crates/fn64-runtime/src/mmio.rs", src)
        self.assertEqual([s.symbol for s in sites], ["prod_or_test", "prod_only", "feature_gated"])

    def test_ignores_test_directories_and_test_filenames(self) -> None:
        repo = TempRepo()
        self.addCleanup(repo.close)
        repo.write(
            "crates/fn64-runtime/src/device/tests/device_a.rs",
            'fn helper() { panic!("test dir"); }\n',
        )
        repo.write(
            "crates/fn64-abi/src/si/accessory_swap_tests.rs",
            "fn helper() { None::<u8>.unwrap(); }\n",
        )
        repo.write(
            "crates/fn64-abi/src/pi/tests.rs",
            "fn helper() { assert!(false); }\n",
        )
        repo.write(
            "crates/fn64-runtime/src/mmio.rs",
            "pub fn ok(x: u32) -> u32 { x }\n",
        )
        sites, file_count = lint.scan_tree(repo.root)
        self.assertEqual(file_count, 1)
        self.assertEqual(sites, [])


class HostInvariantTagTests(unittest.TestCase):
    def test_valid_tag_within_window_or_inline_allows_site(self) -> None:
        src = (
            "fn f(x: Option<u32>, y: u32) -> u32 {\n"
            "    // host-invariant: preflight verified slot presence\n"
            "    let a = x.unwrap();\n"
            "    // host-invariant: bounded by constant table size\n"
            "    let _pad1 = 1;\n"
            "    let _pad2 = 2;\n"
            "    assert!(y < 8);\n"
            "    assert_ne!(a, 0); // host-invariant: NonZero invariant\n"
            "    a\n"
            "}\n"
        )
        self.assertEqual(lint.scan_source("crates/fn64-runtime/src/mmio.rs", src), [])

    def test_empty_tag_out_of_window_or_string_tag_is_rejected(self) -> None:
        src = (
            "fn f(x: u32) {\n"
            "    // host-invariant:\n"
            "    assert!(x < 4);\n"
            "    // host-invariant: too far above\n"
            "    let _1 = 1;\n"
            "    let _2 = 2;\n"
            "    let _3 = 3;\n"
            "    assert!(x < 5);\n"
            '    panic!("// host-invariant: fake tag inside string literal");\n'
            "}\n"
        )
        sites = lint.scan_source("crates/fn64-runtime/src/mmio.rs", src)
        self.assertEqual(len(sites), 3, sites)


class ShrinkOnlyBaselineTests(unittest.TestCase):
    def setUp(self) -> None:
        self.repo = TempRepo()
        self.addCleanup(self.repo.close)
        self.repo.write(
            "crates/fn64-runtime/src/mmio.rs",
            (
                "pub fn read_w(off: u32) -> u32 {\n"
                '    if off == 0 { return 0; }\n'
                '    panic!("unmodeled");\n'
                "}\n"
            ),
        )

    def test_baseline_ratchet_enforces_shrink_only_and_rejects_new_panics(self) -> None:
        # Bootstrap baseline with --allow-raise.
        boot = self.repo.run_cli("--write-baseline", "--allow-raise")
        self.assertEqual(boot.returncode, 0, boot.stderr)

        # Exact match passes.
        ok = self.repo.run_cli()
        self.assertEqual(ok.returncode, 0, ok.stderr)

        # Adding a second panic in the same symbol fails CI immediately.
        self.repo.write(
            "crates/fn64-runtime/src/mmio.rs",
            (
                "pub fn read_w(off: u32) -> u32 {\n"
                '    if off == 1 { todo!("nope"); }\n'
                '    panic!("unmodeled");\n'
                "}\n"
            ),
        )
        grew = self.repo.run_cli()
        self.assertEqual(grew.returncode, 1)
        self.assertIn("exceeds baseline 1", grew.stderr)

        # --write-baseline refuses to raise the count.
        refused = self.repo.run_cli("--write-baseline")
        self.assertEqual(refused.returncode, 1)
        self.assertIn("refusing to raise baseline", refused.stderr)

        # Adding a panic in a brand-new symbol fails CI immediately.
        self.repo.write(
            "crates/fn64-runtime/src/mmio.rs",
            (
                "pub fn read_w(off: u32) -> u32 {\n"
                '    panic!("unmodeled");\n'
                "}\n"
                "pub fn write_w(off: u32) {\n"
                "    assert!(off < 0x100);\n"
                "}\n"
            ),
        )
        new_sym = self.repo.run_cli()
        self.assertEqual(new_sym.returncode, 1)
        self.assertIn("write_w", new_sym.stderr)
        self.assertIn("exceeds baseline 0", new_sym.stderr)

        # Fixing the panic passes CI and allows --write-baseline to shrink to 0.
        self.repo.write(
            "crates/fn64-runtime/src/mmio.rs",
            "pub fn read_w(_off: u32) -> u32 { 0 }\n",
        )
        shrunk_check = self.repo.run_cli()
        self.assertEqual(shrunk_check.returncode, 0, shrunk_check.stderr)
        self.assertIn("can be shrunk", shrunk_check.stdout)

        shrunk_write = self.repo.run_cli("--write-baseline")
        self.assertEqual(shrunk_write.returncode, 0, shrunk_write.stderr)
        bl = json.loads(
            (self.repo.root / ".github/ci/guest-panics-baseline.json").read_text(encoding="utf-8")
        )
        self.assertEqual(bl["counts"], {})

        # Once shrunk to 0, reintroducing the old panic fails immediately.
        self.repo.write(
            "crates/fn64-runtime/src/mmio.rs",
            'pub fn read_w(_off: u32) -> u32 { panic!("regressed"); }\n',
        )
        regressed = self.repo.run_cli()
        self.assertEqual(regressed.returncode, 1)

    def test_live_repository_passes_against_checked_in_baseline(self) -> None:
        result = subprocess.run(
            [sys.executable, str(LINT_PATH), "--root", str(REPO_ROOT)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("guest-panics lint: ok", result.stdout)


if __name__ == "__main__":
    unittest.main()
