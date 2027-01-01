#!/usr/bin/env python3
"""Save-format release & migration discipline gate (Spec R4 §7 item 5).

Enforces the invariants that cannot live inside a single Rust test alone:
1. Released formats (`RELEASED_FORMATS`) are append-only: once a format is
   released on `origin/main`, its `schema/<N>.txt` and frozen fixtures in
   `fixtures/fixtures_manifest.toml` must remain byte-identical to `origin/main`.
2. The current `MACHINE_FORMAT` has a committed `schema/<M>.txt`, at least one
   frozen synthetic fixture whose SHA-256 matches `fixtures_manifest.toml`, and
   for every step `K -> K+1` above 26 an `fn upgrade_<K>_to_<K+1>` function in
   `crates/fn64-save-format/src/migrate.rs`.
3. Every `fn upgrade_*` function in `migrate.rs` is explicit: neither
   `Default::default` nor `..` (struct update / pattern elision) may appear in
   its body.
4. Every clock name in `RELEASED_CLOCK_NAMES` and every RDP policy name in
   `RELEASED_RDP_POLICY_NAMES` has an entry in `KNOWN_CLOCK_RULES` /
   `KNOWN_RDP_POLICY_RULES` (and released names are append-only vs `origin/main`).

Usage:
  scripts/check-save-format.py              # check current workspace against origin/main
  scripts/check-save-format.py --self-test  # verify every failure mode is caught
"""
from __future__ import annotations

import hashlib
import re
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path
from typing import Callable

ROOT = Path(__file__).resolve().parent.parent
CRATE_REL = Path("crates/fn64-save-format")
FIRST_RELEASED_FORMAT = 26


def strip_rust_comments_and_strings(src: str) -> str:
    """Replace Rust comments and string/char literals with spaces while preserving
    braces, identifiers, and punctuation for structural scanning."""
    out: list[str] = []
    i = 0
    n = len(src)
    while i < n:
        ch = src[i]
        # Line comment
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue
        # Block comment (nested in Rust)
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            depth = 1
            out.extend([" ", " "])
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    out.extend([" ", " "])
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    out.extend([" ", " "])
                    i += 2
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue
        # Raw string literal: r"..." or r#"..."# (or br#"..."#)
        if ch in ("r", "b") and i + 1 < n:
            j = i
            if src[j] == "b":
                j += 1
            if j < n and src[j] == "r":
                j += 1
                hashes = 0
                while j < n and src[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and src[j] == '"':
                    j += 1
                    closing = '"' + ("#" * hashes)
                    end = src.find(closing, j)
                    if end == -1:
                        end = n
                    else:
                        end += len(closing)
                    for k in range(i, end):
                        out.append("\n" if src[k] == "\n" else " ")
                    i = end
                    continue
        # Byte/normal string literal
        if ch == '"' or (ch == "b" and i + 1 < n and src[i + 1] == '"'):
            if ch == "b":
                out.append(" ")
                i += 1
            out.append(" ")
            i += 1
            while i < n:
                if src[i] == "\\" and i + 1 < n:
                    out.extend([" ", " "])
                    i += 2
                elif src[i] == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue
        # Char literal (avoid lifetimes like `'a` or `'static`)
        if ch == "'" and i + 2 < n:
            if src[i + 1] == "\\" and i + 3 < n:
                j = i + 2
                while j < n and src[j] != "'":
                    j += 1
                if j < n:
                    out.extend([" "] * (j - i + 1))
                    i = j + 1
                    continue
            elif src[i + 2] == "'":
                out.extend([" ", " ", " "])
                i += 3
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def parse_released_formats(lib_src: str) -> list[int]:
    m = re.search(
        r"pub\s+const\s+RELEASED_FORMATS\s*:\s*&\[u32\]\s*=\s*&\[([^\]]*)\]",
        lib_src,
        re.S,
    )
    if not m:
        raise ValueError("RELEASED_FORMATS constant not found in src/lib.rs")
    body = strip_rust_comments_and_strings(m.group(1))
    nums = [int(x) for x in re.findall(r"\b\d+\b", body)]
    return nums


def parse_machine_format(crate_dir: Path, lib_src: str) -> int:
    m = re.search(r"pub\s+const\s+MACHINE_FORMAT\s*:\s*u32\s*=\s*([^;]+);", lib_src)
    if not m:
        raise ValueError("MACHINE_FORMAT constant not found in src/lib.rs")
    expr = m.group(1).strip()
    if re.fullmatch(r"\d+", expr):
        return int(expr)
    ref = re.fullmatch(r"(v\d+)::FORMAT_VERSION", expr)
    if ref:
        mod_path = crate_dir / "src" / f"{ref.group(1)}.rs"
        if not mod_path.is_file():
            raise ValueError(f"MACHINE_FORMAT references missing {mod_path.name}")
        mod_src = mod_path.read_text(encoding="utf-8")
        vm = re.search(r"pub\s+const\s+FORMAT_VERSION\s*:\s*u32\s*=\s*(\d+)\s*;", mod_src)
        if not vm:
            raise ValueError(f"FORMAT_VERSION constant not found in {mod_path.name}")
        return int(vm.group(1))
    raise ValueError(f"unrecognized MACHINE_FORMAT expression: {expr!r}")


def parse_str_slice_const(src: str, name: str) -> list[str]:
    m = re.search(
        rf"pub\s+const\s+{re.escape(name)}\s*:\s*&\[&str\]\s*=\s*&\[(.*?)\]\s*;",
        src,
        re.S,
    )
    if not m:
        raise ValueError(f"{name} constant not found in src/timing.rs")
    return re.findall(r'"([^"]+)"', m.group(1))


def parse_rule_names(src: str, const_name: str) -> set[str]:
    m = re.search(
        rf"pub\s+const\s+{re.escape(const_name)}\s*:\s*&\[[^\]]+\]\s*=\s*&\[(.*?)\]\s*;",
        src,
        re.S,
    )
    if not m:
        raise ValueError(f"{const_name} constant not found in src/timing.rs")
    return set(re.findall(r'name\s*:\s*"([^"]+)"', m.group(1)))


def extract_upgrade_functions(migrate_src: str) -> list[tuple[str, str]]:
    """Return `(fn_name, stripped_body)` for every `fn upgrade_*` in migrate.rs."""
    clean = strip_rust_comments_and_strings(migrate_src)
    results: list[tuple[str, str]] = []
    for m in re.finditer(r"\bfn\s+(upgrade_[A-Za-z0-9_]+)\s*\(", clean):
        fn_name = m.group(1)
        brace_open = clean.find("{", m.end())
        if brace_open == -1:
            continue
        depth = 0
        pos = brace_open
        while pos < len(clean):
            if clean[pos] == "{":
                depth += 1
            elif clean[pos] == "}":
                depth -= 1
                if depth == 0:
                    results.append((fn_name, clean[brace_open + 1 : pos]))
                    break
            pos += 1
    return results


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def git_read_at_ref(repo_root: Path, ref: str, rel_path: str) -> bytes | None:
    proc = subprocess.run(
        ["git", "show", f"{ref}:{rel_path}"],
        cwd=repo_root,
        capture_output=True,
    )
    if proc.returncode != 0:
        return None
    return proc.stdout


def check_crate(
    crate_dir: Path,
    read_base: Callable[[str], bytes | None],
) -> list[str]:
    """Run all save-format gate checks on `crate_dir`.
    `read_base(rel_from_crate)` returns bytes from `origin/main` (or `None` if absent)."""
    errors: list[str] = []

    lib_path = crate_dir / "src" / "lib.rs"
    migrate_path = crate_dir / "src" / "migrate.rs"
    timing_path = crate_dir / "src" / "timing.rs"
    manifest_path = crate_dir / "fixtures" / "fixtures_manifest.toml"

    for p in (lib_path, migrate_path, timing_path, manifest_path):
        if not p.is_file():
            errors.append(f"missing required file: {p.relative_to(crate_dir)}")
    if errors:
        return errors

    lib_src = lib_path.read_text(encoding="utf-8")
    migrate_src = migrate_path.read_text(encoding="utf-8")
    timing_src = timing_path.read_text(encoding="utf-8")

    try:
        machine_format = parse_machine_format(crate_dir, lib_src)
        released_formats = parse_released_formats(lib_src)
    except ValueError as exc:
        return [str(exc)]

    if machine_format < FIRST_RELEASED_FORMAT:
        errors.append(
            f"MACHINE_FORMAT ({machine_format}) must be >= {FIRST_RELEASED_FORMAT}"
        )

    # Check base RELEASED_FORMATS is a subset of current RELEASED_FORMATS (append-only).
    base_lib = read_base("src/lib.rs")
    base_released: set[int] = set()
    if base_lib is not None:
        try:
            base_released = set(parse_released_formats(base_lib.decode("utf-8")))
        except ValueError as exc:
            errors.append(f"base src/lib.rs invalid: {exc}")
        dropped = sorted(base_released - set(released_formats))
        if dropped:
            errors.append(
                f"RELEASED_FORMATS dropped previously released format(s): {dropped}"
            )

    # Parse fixtures_manifest.toml and verify hashes on disk.
    try:
        manifest_data = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as exc:
        return [f"fixtures/fixtures_manifest.toml parse error: {exc}"]

    fixtures = manifest_data.get("fixtures", [])
    legacy_fixtures = manifest_data.get("legacy_fixtures", [])
    fixtures_by_format: dict[int, list[dict]] = {}
    for entry in fixtures:
        fmt = int(entry.get("format", -1))
        rel = entry.get("path", "")
        expected_sha = entry.get("sha256", "")
        fixtures_by_format.setdefault(fmt, []).append(entry)
        fp = crate_dir / rel
        if not fp.is_file():
            errors.append(f"declared fixture missing on disk: {rel}")
            continue
        actual_sha = sha256_bytes(fp.read_bytes())
        if actual_sha != expected_sha:
            errors.append(
                f"fixture {rel} sha256 mismatch (disk {actual_sha}, manifest {expected_sha})"
            )

    for entry in legacy_fixtures:
        rel = entry.get("path", "")
        expected_sha = entry.get("sha256", "")
        fp = crate_dir / rel
        if not fp.is_file():
            errors.append(f"declared legacy fixture missing on disk: {rel}")
            continue
        actual_sha = sha256_bytes(fp.read_bytes())
        if actual_sha != expected_sha:
            errors.append(
                f"legacy fixture {rel} sha256 mismatch (disk {actual_sha}, manifest {expected_sha})"
            )

    # Current MACHINE_FORMAT must have a committed schema and at least one fixture.
    current_schema = crate_dir / "schema" / f"{machine_format}.txt"
    if not current_schema.is_file() or current_schema.stat().st_size == 0:
        errors.append(
            f"current MACHINE_FORMAT {machine_format} lacks non-empty schema/{machine_format}.txt"
        )
    if not fixtures_by_format.get(machine_format):
        errors.append(
            f"current MACHINE_FORMAT {machine_format} lacks a frozen synthetic fixture in fixtures/fixtures_manifest.toml"
        )

    # Every format in RELEASED_FORMATS must have schema + fixture and match origin/main
    # whenever it already existed on origin/main.
    base_manifest_raw = read_base("fixtures/fixtures_manifest.toml")
    base_manifest_by_format: dict[int, list[dict]] = {}
    if base_manifest_raw is not None:
        try:
            bm = tomllib.loads(base_manifest_raw.decode("utf-8"))
            for entry in bm.get("fixtures", []):
                base_manifest_by_format.setdefault(int(entry.get("format", -1)), []).append(entry)
        except tomllib.TOMLDecodeError:
            pass

    for fmt in sorted(set(released_formats)):
        schema_rel = f"schema/{fmt}.txt"
        schema_path = crate_dir / schema_rel
        if not schema_path.is_file():
            errors.append(f"released format {fmt} missing {schema_rel}")
        else:
            base_schema = read_base(schema_rel)
            if base_schema is not None and schema_path.read_bytes() != base_schema:
                errors.append(
                    f"released format {fmt} schema/{fmt}.txt differs from origin/main (released schemas are frozen)"
                )

        if not fixtures_by_format.get(fmt):
            errors.append(f"released format {fmt} has no fixture in fixtures_manifest.toml")

        for entry in base_manifest_by_format.get(fmt, []):
            rel = entry.get("path", "")
            base_fix = read_base(rel)
            cur_fix_path = crate_dir / rel
            if not cur_fix_path.is_file():
                errors.append(
                    f"released format {fmt} fixture {rel} was removed (released fixtures are frozen)"
                )
            elif base_fix is not None and cur_fix_path.read_bytes() != base_fix:
                errors.append(
                    f"released format {fmt} fixture {rel} differs from origin/main (released fixtures are frozen)"
                )

    # Migrator checks: every step K -> K+1 up to MACHINE_FORMAT must exist, and NO
    # `fn upgrade_*` body may use `Default::default` or `..`.
    upgrade_fns = extract_upgrade_functions(migrate_src)
    upgrade_names = {name for name, _ in upgrade_fns}
    for step_from in range(FIRST_RELEASED_FORMAT, machine_format):
        expected_fn = f"upgrade_{step_from}_to_{step_from + 1}"
        if expected_fn not in upgrade_names:
            errors.append(
                f"MACHINE_FORMAT is {machine_format} but src/migrate.rs lacks fn {expected_fn}"
            )

    for fn_name, body in upgrade_fns:
        if re.search(r"\bDefault\s*::\s*default\b", body) or re.search(
            r"::\s*default\s*\(", body
        ):
            errors.append(
                f"src/migrate.rs:{fn_name} uses Default::default() — new fields must carry explicit defaults"
            )
        if ".." in body:
            errors.append(
                f"src/migrate.rs:{fn_name} uses `..` — struct update and pattern elision are forbidden in upgrade functions"
            )

    # Timing compatibility rules check (Spec R4 §5.4).
    try:
        released_clocks = parse_str_slice_const(timing_src, "RELEASED_CLOCK_NAMES")
        known_clocks = parse_rule_names(timing_src, "KNOWN_CLOCK_RULES")
        released_rdp = parse_str_slice_const(timing_src, "RELEASED_RDP_POLICY_NAMES")
        known_rdp = parse_rule_names(timing_src, "KNOWN_RDP_POLICY_RULES")
    except ValueError as exc:
        errors.append(str(exc))
    else:
        for name in released_clocks:
            if name not in known_clocks:
                errors.append(
                    f"released CPU clock {name!r} is missing from KNOWN_CLOCK_RULES"
                )
        for name in released_rdp:
            if name not in known_rdp:
                errors.append(
                    f"released RDP policy {name!r} is missing from KNOWN_RDP_POLICY_RULES"
                )
        base_timing = read_base("src/timing.rs")
        if base_timing is not None:
            base_t_str = base_timing.decode("utf-8")
            try:
                base_clocks = set(parse_str_slice_const(base_t_str, "RELEASED_CLOCK_NAMES"))
                base_rdp = set(parse_str_slice_const(base_t_str, "RELEASED_RDP_POLICY_NAMES"))
            except ValueError:
                pass
            else:
                for dropped_clk in sorted(base_clocks - set(released_clocks)):
                    errors.append(
                        f"RELEASED_CLOCK_NAMES dropped previously released clock {dropped_clk!r}"
                    )
                for dropped_rdp in sorted(base_rdp - set(released_rdp)):
                    errors.append(
                        f"RELEASED_RDP_POLICY_NAMES dropped previously released RDP policy {dropped_rdp!r}"
                    )

    return errors


def _make_synthetic_crate(tmp: Path, *, machine_fmt: int = 26, released: list[int] | None = None) -> tuple[Path, dict[str, bytes]]:
    released = [] if released is None else released
    crate = tmp / "crate"
    (crate / "src").mkdir(parents=True)
    (crate / "schema").mkdir(parents=True)
    (crate / "fixtures").mkdir(parents=True)

    rel_list = ", ".join(str(x) for x in released)
    lib_rs = (
        f"pub const MACHINE_FORMAT: u32 = {machine_fmt};\n"
        f"pub const RELEASED_FORMATS: &[u32] = &[{rel_list}];\n"
    )
    migrate_rs = (
        "pub fn upgrade_26_to_27_test(old: u32) -> u32 {\n"
        "    let next = old + 1;\n"
        "    next\n"
        "}\n"
    )
    timing_rs = (
        'pub const KNOWN_CLOCK_RULES: &[Rule] = &[Rule { name: "block-v3" }];\n'
        'pub const KNOWN_RDP_POLICY_RULES: &[Rule] = &[Rule { name: "fn64.rdp-retirement.work.v3" }];\n'
        'pub const RELEASED_CLOCK_NAMES: &[&str] = &["block-v3"];\n'
        'pub const RELEASED_RDP_POLICY_NAMES: &[&str] = &["fn64.rdp-retirement.work.v3"];\n'
    )
    schema_bytes = b"fn64-machine-schema v26\nstruct Machine {}\n"
    fixture_bytes = b"SYNTHETIC_FIXTURE_V26"
    manifest_toml = (
        "[[fixtures]]\n"
        'path = "fixtures/v26.fn64save"\n'
        'kind = "state"\n'
        "format = 26\n"
        f'sha256 = "{sha256_bytes(fixture_bytes)}"\n'
    )

    (crate / "src/lib.rs").write_text(lib_rs, encoding="utf-8")
    (crate / "src/migrate.rs").write_text(migrate_rs, encoding="utf-8")
    (crate / "src/timing.rs").write_text(timing_rs, encoding="utf-8")
    (crate / "schema/26.txt").write_bytes(schema_bytes)
    (crate / "fixtures/v26.fn64save").write_bytes(fixture_bytes)
    (crate / "fixtures/fixtures_manifest.toml").write_text(manifest_toml, encoding="utf-8")

    base_map = {
        "src/lib.rs": lib_rs.encode("utf-8"),
        "src/timing.rs": timing_rs.encode("utf-8"),
        "schema/26.txt": schema_bytes,
        "fixtures/v26.fn64save": fixture_bytes,
        "fixtures/fixtures_manifest.toml": manifest_toml.encode("utf-8"),
    }
    return crate, base_map


def self_test() -> int:
    # 1. Clean baseline passes.
    with tempfile.TemporaryDirectory() as td:
        crate, base = _make_synthetic_crate(Path(td), released=[26])
        errs = check_crate(crate, base.get)
        assert errs == [], f"clean baseline unexpectedly failed: {errs}"

    # 2. Released schema differs from origin/main -> fails.
    with tempfile.TemporaryDirectory() as td:
        crate, base = _make_synthetic_crate(Path(td), released=[26])
        (crate / "schema/26.txt").write_bytes(b"fn64-machine-schema v26\nMUTATED\n")
        errs = check_crate(crate, base.get)
        assert any("schema/26.txt differs" in e for e in errs), f"expected schema drift error, got {errs}"

    # 3. Released fixture differs from origin/main -> fails.
    with tempfile.TemporaryDirectory() as td:
        crate, base = _make_synthetic_crate(Path(td), released=[26])
        mutated = b"MUTATED_FIXTURE_V26"
        (crate / "fixtures/v26.fn64save").write_bytes(mutated)
        (crate / "fixtures/fixtures_manifest.toml").write_text(
            "[[fixtures]]\n"
            'path = "fixtures/v26.fn64save"\n'
            'kind = "state"\n'
            "format = 26\n"
            f'sha256 = "{sha256_bytes(mutated)}"\n',
            encoding="utf-8",
        )
        errs = check_crate(crate, base.get)
        assert any("fixture fixtures/v26.fn64save differs" in e for e in errs), f"expected fixture drift error, got {errs}"

    # 4. Released format dropped from RELEASED_FORMATS -> fails.
    with tempfile.TemporaryDirectory() as td:
        crate, base = _make_synthetic_crate(Path(td), released=[26])
        (crate / "src/lib.rs").write_text(
            "pub const MACHINE_FORMAT: u32 = 26;\npub const RELEASED_FORMATS: &[u32] = &[];\n",
            encoding="utf-8",
        )
        errs = check_crate(crate, base.get)
        assert any("dropped previously released" in e for e in errs), f"expected dropped-release error, got {errs}"

    # 5. Current format lacks schema -> fails.
    with tempfile.TemporaryDirectory() as td:
        crate, base = _make_synthetic_crate(Path(td))
        (crate / "schema/26.txt").unlink()
        errs = check_crate(crate, lambda _: None)
        assert any("lacks non-empty schema/26.txt" in e for e in errs), f"expected missing schema error, got {errs}"

    # 6. Current format lacks fixture -> fails.
    with tempfile.TemporaryDirectory() as td:
        crate, base = _make_synthetic_crate(Path(td))
        (crate / "fixtures/fixtures_manifest.toml").write_text("", encoding="utf-8")
        errs = check_crate(crate, lambda _: None)
        assert any("lacks a frozen synthetic fixture" in e for e in errs), f"expected missing fixture error, got {errs}"

    # 7. Bumped MACHINE_FORMAT = 27 lacks upgrade_26_to_27 -> fails.
    with tempfile.TemporaryDirectory() as td:
        crate, _ = _make_synthetic_crate(Path(td), machine_fmt=27, released=[26])
        (crate / "schema/27.txt").write_bytes(b"fn64-machine-schema v27\n")
        fix27 = b"SYNTHETIC_FIXTURE_V27"
        (crate / "fixtures/v27.fn64save").write_bytes(fix27)
        (crate / "fixtures/fixtures_manifest.toml").write_text(
            (crate / "fixtures/fixtures_manifest.toml").read_text(encoding="utf-8")
            + "\n[[fixtures]]\n"
            + 'path = "fixtures/v27.fn64save"\n'
            + 'kind = "state"\n'
            + "format = 27\n"
            + f'sha256 = "{sha256_bytes(fix27)}"\n',
            encoding="utf-8",
        )
        errs = check_crate(crate, lambda _: None)
        assert any("lacks fn upgrade_26_to_27" in e for e in errs), f"expected missing upgrade step error, got {errs}"

    # 8. Upgrade function uses Default::default() -> fails.
    with tempfile.TemporaryDirectory() as td:
        crate, _ = _make_synthetic_crate(Path(td))
        (crate / "src/migrate.rs").write_text(
            "pub fn upgrade_26_to_27_test(old: u32) -> u32 {\n"
            "    let _x: u32 = Default::default();\n"
            "    old\n"
            "}\n",
            encoding="utf-8",
        )
        errs = check_crate(crate, lambda _: None)
        assert any("Default::default()" in e for e in errs), f"expected Default::default error, got {errs}"

    # 9. Upgrade function uses struct update `..old` -> fails.
    with tempfile.TemporaryDirectory() as td:
        crate, _ = _make_synthetic_crate(Path(td))
        (crate / "src/migrate.rs").write_text(
            "pub fn upgrade_26_to_27_test(old: Foo) -> Foo {\n"
            "    Foo { a: 1, ..old }\n"
            "}\n",
            encoding="utf-8",
        )
        errs = check_crate(crate, lambda _: None)
        assert any("uses `..`" in e for e in errs), f"expected `..` struct update error, got {errs}"

    # 10. Upgrade function uses pattern ignore `{ a, .. }` -> fails.
    with tempfile.TemporaryDirectory() as td:
        crate, _ = _make_synthetic_crate(Path(td))
        (crate / "src/migrate.rs").write_text(
            "pub fn upgrade_26_to_27_test(old: Foo) -> u32 {\n"
            "    let Foo { a, .. } = old;\n"
            "    a\n"
            "}\n",
            encoding="utf-8",
        )
        errs = check_crate(crate, lambda _: None)
        assert any("uses `..`" in e for e in errs), f"expected `..` pattern error, got {errs}"

    # 11. Released clock name missing from KNOWN_CLOCK_RULES -> fails.
    with tempfile.TemporaryDirectory() as td:
        crate, _ = _make_synthetic_crate(Path(td))
        (crate / "src/timing.rs").write_text(
            'pub const KNOWN_CLOCK_RULES: &[Rule] = &[Rule { name: "block-v4" }];\n'
            'pub const KNOWN_RDP_POLICY_RULES: &[Rule] = &[Rule { name: "fn64.rdp-retirement.work.v3" }];\n'
            'pub const RELEASED_CLOCK_NAMES: &[&str] = &["block-v3"];\n'
            'pub const RELEASED_RDP_POLICY_NAMES: &[&str] = &["fn64.rdp-retirement.work.v3"];\n',
            encoding="utf-8",
        )
        errs = check_crate(crate, lambda _: None)
        assert any("missing from KNOWN_CLOCK_RULES" in e for e in errs), f"expected missing clock rule error, got {errs}"

    # 12. Released RDP policy missing from KNOWN_RDP_POLICY_RULES -> fails.
    with tempfile.TemporaryDirectory() as td:
        crate, _ = _make_synthetic_crate(Path(td))
        (crate / "src/timing.rs").write_text(
            'pub const KNOWN_CLOCK_RULES: &[Rule] = &[Rule { name: "block-v3" }];\n'
            'pub const KNOWN_RDP_POLICY_RULES: &[Rule] = &[Rule { name: "fn64.rdp-retirement.released.v4" }];\n'
            'pub const RELEASED_CLOCK_NAMES: &[&str] = &["block-v3"];\n'
            'pub const RELEASED_RDP_POLICY_NAMES: &[&str] = &["fn64.rdp-retirement.work.v3"];\n',
            encoding="utf-8",
        )
        errs = check_crate(crate, lambda _: None)
        assert any("missing from KNOWN_RDP_POLICY_RULES" in e for e in errs), f"expected missing RDP rule error, got {errs}"

    print("check-save-format self-test ok (12 cases)")
    return 0


def main(argv: list[str]) -> int:
    if argv == ["--self-test"]:
        return self_test()
    if argv:
        print(f"usage: {sys.argv[0]} [--self-test]", file=sys.stderr)
        return 2

    crate_dir = ROOT / CRATE_REL

    def read_origin_main(rel_from_crate: str) -> bytes | None:
        return git_read_at_ref(ROOT, "origin/main", f"{CRATE_REL.as_posix()}/{rel_from_crate}")

    errors = check_crate(crate_dir, read_origin_main)
    if errors:
        for err in errors:
            print(f"check-save-format: {err}", file=sys.stderr)
        return 1
    print("check-save-format: clean")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
