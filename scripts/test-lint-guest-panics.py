#!/usr/bin/env python3
"""Unit tests for `scripts/lint-guest-panics.py`.

Proves that the guest-panic CI lint:
  1. Catches every disallowed panic/assert construct (`panic!`, `unwrap(`,
     `unwrap_err(`, `expect(`, `expect_err(`, `todo!`, `unimplemented!`,
     `unreachable!`, `assert!`, `assert_eq!`, `assert_ne!`).
  2. Ignores strings, raw strings, char literals, line comments, and nested
     block comments.
  3. Accurately ignores `#[cfg(test)]` modules/functions/impls/statements,
     `#[cfg(test)]` non-items (struct fields, enum variants, match arms, fn
     parameters) without swallowing following production code,
     `#[cfg(all(..., test, ...))]`, standalone `#[test]` functions, `tests/`
     directories, and `*tests*.rs` files, while still scanning
     `#[cfg(not(test))]` and `#[cfg(any(test, feature = "..."))]`.
  4. Honors real comment tokens `// host-invariant: <reason>` (same-line or
     within 3 preceding lines, one tag per site) and rejects empty tags,
     out-of-window tags, tags inside single- or multi-line string literals, and
     one tag trying to exempt multiple sites.
  5. Enforces the strict shrink-only per-`file::symbol` baseline ratchet: fails
     on any new panic/assert or count growth, fails on stale over-provisioned
     baseline entries (`actual < baseline`) until `--write-baseline` locks in
     the lower count, refuses `--write-baseline` increases without
     `--allow-raise`, and fails closed (exit 2) if any `TARGET_PATHS` entry is
     missing.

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

    def __init__(self, populate_targets: bool = True) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        if populate_targets:
            for rel in lint.TARGET_PATHS:
                target = self.root / rel
                if rel.endswith(".rs"):
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text("", encoding="utf-8")
                else:
                    target.mkdir(parents=True, exist_ok=True)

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

    def test_cfg_test_non_items_do_not_swallow_following_production_code(self) -> None:
        cases = [
            (
                "struct field",
                (
                    "struct S {\n"
                    "    #[cfg(test)]\n"
                    "    dbg: HashMap<u32, String>,\n"
                    "    live: u32,\n"
                    "}\n"
                    "impl S {\n"
                    "    fn get(&self, x: Option<u32>) -> u32 { x.unwrap() }\n"
                    "}\n"
                ),
                [("S::get", ".unwrap(")],
            ),
            (
                "enum variant",
                (
                    "enum Sink {\n"
                    "    File(u32),\n"
                    "    #[cfg(test)]\n"
                    "    Memory(std::rc::Rc<RefCell<String>>),\n"
                    "}\n"
                    "impl Sink {\n"
                    "    fn write(&self) {\n"
                    '        None::<u32>.expect("lock");\n'
                    '        panic!("io");\n'
                    "    }\n"
                    "}\n"
                ),
                [("Sink::write", ".expect("), ("Sink::write", "panic!")],
            ),
            (
                "match arm",
                (
                    "fn f(v: Option<u32>) -> u32 {\n"
                    "    match v {\n"
                    "        #[cfg(test)]\n"
                    '        Some(99) => panic!("test arm"),\n'
                    "        Some(x) => Some(x).unwrap(),\n"
                    "        None => 0,\n"
                    "    }\n"
                    "}\n"
                ),
                [("f", ".unwrap(")],
            ),
            (
                "fn parameter",
                (
                    "fn f(\n"
                    "    x: Option<u32>,\n"
                    "    #[cfg(test)]\n"
                    "    _hook: fn()\n"
                    ") -> u32 {\n"
                    "    x.unwrap()\n"
                    "}\n"
                ),
                [("f", ".unwrap(")],
            ),
        ]
        for label, src, expected in cases:
            with self.subTest(case=label):
                sites = lint.scan_source("crates/fn64-runtime/src/mmio.rs", src)
                self.assertEqual([(s.symbol, s.kind) for s in sites], expected, sites)

    def test_cfg_test_generic_fn_with_where_clause_remains_ignored(self) -> None:
        src = (
            "#[cfg(test)]\n"
            "fn helper<T, U>(x: T, y: U)\n"
            "where\n"
            "    T: Clone,\n"
            "    U: Copy,\n"
            "{\n"
            '    panic!("test helper");\n'
            "}\n"
        )
        self.assertEqual(lint.scan_source("crates/fn64-runtime/src/mmio.rs", src), [])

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
        self.assertGreaterEqual(file_count, 1)
        self.assertEqual(sites, [])

    def test_missing_target_path_fails_closed_with_exit_2(self) -> None:
        repo = TempRepo(populate_targets=False)
        self.addCleanup(repo.close)
        repo.write("crates/fn64-runtime/src/mmio.rs", "pub fn ok() {}\n")
        res = repo.run_cli()
        self.assertEqual(res.returncode, 2)
        self.assertIn("missing target path", res.stderr)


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
            "fn f(x: u32, opt: Option<u32>) {\n"
            "    // host-invariant:\n"
            "    assert!(x < 4);\n"
            "    // host-invariant: too far above\n"
            "    let _1 = 1;\n"
            "    let _2 = 2;\n"
            "    let _3 = 3;\n"
            "    assert!(x < 5);\n"
            '    panic!("// host-invariant: fake tag inside string literal");\n'
            '    let _ml = "line 1\n'
            "// host-invariant: fake tag inside multiline string\n"
            '";\n'
            "    let _ = opt.unwrap();\n"
            "}\n"
        )
        sites = lint.scan_source("crates/fn64-runtime/src/mmio.rs", src)
        self.assertEqual(len(sites), 4, sites)

    def test_single_tag_exempts_at_most_one_site(self) -> None:
        src = (
            "fn f(a: Option<u32>, b: Option<u32>, c: Option<u32>, d: Option<u32>) -> u32 {\n"
            "    // host-invariant: covers a only\n"
            "    let x = a.unwrap();\n"
            "    let y = b.unwrap();\n"
            "    let z = c.unwrap() + d.unwrap(); // host-invariant: covers c only\n"
            "    x + y + z\n"
            "}\n"
        )
        sites = lint.scan_source("crates/fn64-runtime/src/mmio.rs", src)
        self.assertEqual(len(sites), 2, sites)
        self.assertEqual([s.line for s in sites], [4, 5])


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

        # Fixing the panic makes the old baseline stale and fails CI until
        # --write-baseline locks in the lower count.
        self.repo.write(
            "crates/fn64-runtime/src/mmio.rs",
            "pub fn read_w(_off: u32) -> u32 { 0 }\n",
        )
        shrunk_check = self.repo.run_cli()
        self.assertEqual(shrunk_check.returncode, 1)
        self.assertIn("stale guest-panics baseline", shrunk_check.stderr)
        self.assertIn("--write-baseline", shrunk_check.stderr)

        shrunk_write = self.repo.run_cli("--write-baseline")
        self.assertEqual(shrunk_write.returncode, 0, shrunk_write.stderr)
        bl = json.loads(
            (self.repo.root / ".github/ci/guest-panics-baseline.json").read_text(encoding="utf-8")
        )
        self.assertEqual(bl["counts"], {})

        # After locking in the lower baseline, CI passes cleanly.
        after_shrink = self.repo.run_cli()
        self.assertEqual(after_shrink.returncode, 0, after_shrink.stderr)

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
        # Verify B1 fix: Sink::write in rdp_cost_shadow.rs must be in baseline.
        bl = lint.load_baseline(REPO_ROOT / ".github/ci/guest-panics-baseline.json")
        self.assertEqual(
            bl.get("crates/fn64-abi/src/task_dispatch/rdp_cost_shadow.rs::Sink::write"),
            2,
        )


if __name__ == "__main__":
    unittest.main()
