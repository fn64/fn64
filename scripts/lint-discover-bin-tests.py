#!/usr/bin/env python3
"""Keep fn64-discover's subcommand modules and their unit tests explicit.

fn64-discover used to be 51 separate `[[bin]]` targets under `src/bin/`,
each linking its own copy of the workspace (Task 2.3, see
docs/plans/CLEANUP-2026-09.md). It is now one binary (`src/main.rs`) with
one `commands::<name>` module per former bin, dispatched by a clap
subcommand. This lint keeps that module list and `src/main.rs`'s
`Command` enum in exact 1:1 correspondence, and keeps each module's
`#[cfg(test)]`/`#[test]` presence matching a known, explicit set (so a
module silently gaining or losing its unit tests gets noticed).
"""

import re
import sys
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent
CRATE = ROOT / "crates/fn64-discover"
COMMANDS_DIR = CRATE / "src/commands"
MAIN_RS = CRATE / "src/main.rs"

TEST_MARKER = re.compile(r"(?m)^\s*#\s*\[\s*(?:cfg\s*\(\s*test\s*\)|test)\s*\]")
MOD_DECL = re.compile(r"(?m)^pub(?:\(crate\))? mod (\w+);")
REEXPORT = re.compile(r"(?m)^pub(?:\(crate\))? use (\w+)::(\w+)(?: as (\w+))?;")
VARIANT_DECL = re.compile(r"(?m)^\s{4}(\w+)\((?:PassthroughArgs|commands::(\w+)::Args)\),")

# Every subcommand module known to carry a unit-test module today. A module
# moving into or out of this set is a real change worth a reviewer's eye,
# so it must be reflected here explicitly rather than inferred silently.
EXPECTED_TEST_MODULES = {
    "attribute_known_functions",
    "boot_capture",
    "classify_callerless",
    "compare_computed_flows",
    "corpus_index",
    "fn64_discover_run",
    "gate_d1_oot_overlays",
    "gate_owners_overlays",
    "gate_recompiler_lint",
    "gate_rom_rebuild",
    "gate_rom_recompile",
    "ingest_tool_claims",
    "produce_snapshot_workspace",
    "rom_identity",
    "run_wm_writer_audit",
    "select_boot_capture",
    "validate_executable_image_group",
}


def check(directory: Path, main_source: str, expected_count: int, expected_tests: set[str]):
    errors: list[str] = []
    declarations = (directory / "mod.rs").read_text()
    modules: dict[str, Path] = {}

    def register(name: str, path: Path) -> None:
        if name in modules:
            errors.append(f"duplicate command name `{name}`")
        elif path in modules.values():
            errors.append(f"duplicate command source `{path.relative_to(directory)}`")
        elif not path.is_file():
            errors.append(f"missing command source `{path.relative_to(directory)}`")
        else:
            modules[name] = path

    for name in MOD_DECL.findall(declarations):
        register(name, directory / f"{name}.rs")
    for path in sorted(directory.glob("*.rs")):
        if path.name != "mod.rs" and path.stem not in modules:
            errors.append(f"{path.name} exists but is not declared in commands/mod.rs")

    for parent, child, alias in REEXPORT.findall(declarations):
        if parent not in modules or child not in MOD_DECL.findall(modules[parent].read_text()):
            errors.append(f"undeclared command re-export `{parent}::{child}`")
            continue
        register(alias or child, directory / parent / f"{child}.rs")

    declared_modules = set(modules)

    # Convert each PascalCase Command variant name to the snake_case module
    # name it must dispatch to (e.g. GateB1 -> gate_b1, Run -> run handled
    # separately since it maps to fn64_discover_run, not `run`).
    def variant_to_module(variant: str) -> str:
        if variant == "Run":
            return "fn64_discover_run"
        snake = re.sub(r"(?<!^)(?=[A-Z])", "_", variant).lower()
        return snake

    variants = VARIANT_DECL.findall(main_source)
    if len(variants) != expected_count:
        errors.append(f"expected {expected_count} Command variants, found {len(variants)}")

    expected_modules_from_variants = set()
    for variant, args_module in variants:
        module = variant_to_module(variant)
        if args_module and args_module != module:
            errors.append(f"Command variant {variant} takes Args from {args_module}, expected {module}")
        if module in expected_modules_from_variants:
            errors.append(f"duplicate Command variant for `{module}`")
        expected_modules_from_variants.add(module)
    for name in sorted(expected_modules_from_variants - declared_modules):
        errors.append(f"Command variant expects module `{name}` but it is not declared in commands/mod.rs")
    for name in sorted(declared_modules - expected_modules_from_variants):
        errors.append(f"commands/mod.rs declares `{name}` with no matching Command variant")

    test_bearing = {name for name, path in modules.items() if TEST_MARKER.search(path.read_text())}
    missing = sorted(expected_tests - test_bearing)
    added = sorted(test_bearing - expected_tests)
    if missing:
        errors.append(f"known test-bearing modules lost their unit tests: {', '.join(missing)}")
    if added:
        errors.append(f"modules gained tests outside EXPECTED_TEST_MODULES: {', '.join(added)}")
    return errors, len(modules), len(test_bearing)


def selftest() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        nested = directory / "parent"
        nested.mkdir()
        parent = directory / "parent.rs"
        parent.write_text("pub(crate) mod child;")
        child = nested / "child.rs"
        child.write_text("#[test]\nfn example() {}")
        source = "    Parent(PassthroughArgs),\n    Alias(commands::alias::Args),"
        declarations = "pub mod parent;\npub(crate) use parent::child as alias;\n"

        def errors(extra="", variants=source):
            (directory / "mod.rs").write_text(declarations + extra)
            return check(directory, variants, 2, {"alias"})[0]

        assert not errors()
        assert "duplicate command name" in errors("pub use parent::child as alias;")[0]
        assert "duplicate command source" in errors("pub use parent::child;")[0]
        assert "expects module" in errors(variants=source.replace("Alias", "Extra").replace("alias", "extra"))[0]
        child.write_text("")
        assert "lost their unit tests" in errors()[0]
        child.unlink()
        assert "missing command source" in errors()[0]
        parent.write_text("")
        assert "undeclared command re-export" in errors()[0]
    print("lint-discover-bin-tests selftest: 7/7")
    return 0


def main() -> int:
    if sys.argv[1:] in (["--selftest"], ["--self-test"]):
        return selftest()
    if sys.argv[1:]:
        print("usage: scripts/lint-discover-bin-tests.py [--selftest]", file=sys.stderr)
        return 2
    errors, count, tested = check(COMMANDS_DIR, MAIN_RS.read_text(), 55, EXPECTED_TEST_MODULES)
    if errors:
        print(f"lint-discover-bin-tests: {len(errors)} error(s)", file=sys.stderr)
        for error in errors:
            print(f"  {error}", file=sys.stderr)
        return 1
    print(
        "lint-discover-bin-tests: clean "
        f"({count} subcommand modules; {tested} test-bearing, "
        f"{count - tested} test-free)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
