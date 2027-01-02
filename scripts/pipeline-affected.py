#!/usr/bin/env python3
"""Which workspace crates does a change affect? Narrows the local gate's cargo steps.

    pipeline-affected.py plan [--base REF] [--head REF] [--full] [--out FILE]
    pipeline-affected.py describe --plan FILE [--crates]
    pipeline-affected.py rewrite --plan FILE [--family FAM] -- COMMAND...
    pipeline-affected.py filter-light --plan FILE
    pipeline-affected.py --self-test

`plan` compares the working tree with the merge base against origin/main, maps each
changed path to a workspace crate (`cargo metadata`), and closes the set over reverse
dependencies (normal, dev and build edges). The result is JSON: `mode` (`non-rust`,
`affected`, or `full`), the reason, and `crates`. It is `full` when asked (`--full`), when
there is no origin/main to compare with, or when a changed path is a workspace-wide trigger
or is unclassified (.github/ci/affected-rules.json: Cargo.lock, the toolchain pin, ...).
A strictly non-Rust diff (only `.github/workflows/**`, `scripts/**`, `docs/**`, top-level
`*.md`/`*.py`/`*.sh`/`*.yml`/`*.yaml`, or `inert_first` CI data with zero Rust/Cargo/C/
shader/vendor or crate-referenced changes) resolves to `non-rust`: all Python lints and
path-selected self-tests run while Cargo, `cargo-hack`, tool workspaces, feature lanes, and Windows
cross-checks are skipped. A change that touches only inert paths outside the non-Rust set
(such as `tools/`) is `affected` with no crates: the python lints and the tool-workspace
check still run, the workspace cargo steps do not.

`rewrite` maps one gate command onto the plan: in `full` mode it is unchanged. In `affected`
mode `--workspace` becomes `-p <each affected crate>` after exclusions. Named packages
follow the same closure. Path-owned commands use the changed files and standalone manifests
in the plan. Both inline and background streams apply these rules. Policy checks always run.

`test_skip` in an affected plan names crates whose tests only full-scope gates run: those a
feature lane with `affected_gate: skip` (.github/ci/feature-lanes.json) tests, unless the branch
changed the crate itself. `--workspace` test commands leave them out; clippy, check and build do not.
"""
from __future__ import annotations

import argparse
import json
import posixpath
import re
import runpy
import shlex
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RULES = ROOT / ".github" / "ci" / "affected-rules.json"
LANES = ROOT / ".github" / "ci" / "feature-lanes.json"

# Strictly non-Rust fast-gate classifier (fail-closed): any Rust, Cargo, C/C++/ObjC,
# shader, vendor, crate-referenced, lane-matrix, or unclassified file falls back to
# normal crate/full gating.
NON_RUST_FORBIDDEN_EXACT = frozenset({
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "deny.toml",
    "docs/compat.toml",
    "docs/MOD-PROFILES.md",  # read as a Rust test input in crates/fn64-shell/src/mod_profile/tests.rs
    ".github/ci/feature-lanes.json",
    ".github/ci/affected-rules.json",
    "scripts/hardware-suite.py",
    "scripts/ci-feature-lanes.py",
    "scripts/check-tool-workspaces.sh",
})
NON_RUST_FORBIDDEN_PREFIXES = (
    "crates/",
    "vendor/",
    "examples/",
    ".cargo/",
    ".config/",
    "infra/",
    "docs/rt64/",
    "tools/k10-probe/",
)
NON_RUST_FORBIDDEN_BASENAMES = frozenset({"Cargo.toml", "Cargo.lock", "build.rs"})
NON_RUST_FORBIDDEN_EXTS = frozenset({
    ".rs", ".toml", ".lock", ".c", ".h", ".cc", ".cpp", ".cxx", ".hpp", ".hh",
    ".m", ".mm", ".s", ".wgsl", ".glsl", ".hlsl", ".spv", ".inl", ".jsonl",
})
NON_RUST_WORKFLOW_EXTS = frozenset({".yml", ".yaml"})
NON_RUST_SCRIPT_EXTS = frozenset({".py", ".sh", ".zsh", ".md", ".json", ".txt"})
NON_RUST_DOC_EXTS = frozenset({".md", ".txt"})
NON_RUST_ROOT_EXTS = frozenset({".md", ".py", ".sh", ".yml", ".yaml"})


def is_non_rust_path(path: str, rules: dict, crate_dirs: dict[str, str]) -> bool:
    """True only for explicitly allowlisted non-Rust workflow/script/doc/CI-data paths."""
    if not path or ".." in Path(path).parts:
        return False
    if path in NON_RUST_FORBIDDEN_EXACT or Path(path).name in NON_RUST_FORBIDDEN_BASENAMES:
        return False
    if any(path.startswith(d + "/") for d in crate_dirs):
        return False
    if any(path.startswith(prefix) for prefix in NON_RUST_FORBIDDEN_PREFIXES):
        return False
    suffix = Path(path).suffix.lower()
    if suffix in NON_RUST_FORBIDDEN_EXTS:
        return False
    if path.startswith(".github/workflows/"):
        return suffix in NON_RUST_WORKFLOW_EXTS
    if path.startswith("scripts/"):
        return suffix in NON_RUST_SCRIPT_EXTS and "motion" not in path
    if path.startswith("docs/"):
        return suffix in NON_RUST_DOC_EXTS
    if "/" not in path:
        return suffix in NON_RUST_ROOT_EXTS or path == ".gitignore"
    return any(glob_match(path, pat) for pat in rules.get("inert_first", ()))


def is_non_rust_diff(files: list[str], rules: dict, crate_dirs: dict[str, str], refs) -> bool:
    """True iff `files` is non-empty, every file is strictly non-Rust, and no crate code references it."""
    if not files:
        return False
    for path in files:
        if not is_non_rust_path(path, rules, crate_dirs):
            return False
        if not path.endswith(".md") and refs(path, crate_dirs):
            return False
    return True


def glob_match(path: str, pattern: str) -> bool:
    regex = re.escape(pattern).replace(r"\*\*", "\0").replace(r"\*", "[^/]*").replace("\0", ".*")
    return re.fullmatch(regex, path) is not None


def classify(path: str, rules: dict, crate_dirs: dict[str, str]) -> tuple[str, str]:
    """('full', reason) | ('crate', name) | ('inert', '')."""
    for pattern in rules["inert_first"]:
        if glob_match(path, pattern):
            return "inert", ""
    for pattern in rules["full"]:
        if glob_match(path, pattern):
            return "full", f"{path} matches {pattern}"
    for directory, name in crate_dirs.items():
        if path.startswith(directory + "/"):
            return "crate", name
    for pattern in rules["inert"]:
        if glob_match(path, pattern):
            return "inert", ""
    return "full", f"{path} is not classified in affected-rules.json"


def reverse_closure(deps: dict[str, set[str]], seeds: set[str]) -> set[str]:
    """`deps[a]` = workspace crates a depends on. Returns seeds plus everything depending on them."""
    out = set(seeds)
    changed = True
    while changed:
        changed = False
        for name, needs in deps.items():
            if name not in out and needs & out:
                out.add(name)
                changed = True
    return out


def workspace_graph(meta: dict, *, include_dev: bool = True) -> tuple[dict[str, str], dict[str, set[str]]]:
    names = {p["name"] for p in meta["packages"]}
    crate_dirs: dict[str, str] = {}
    deps: dict[str, set[str]] = {}
    for package in meta["packages"]:
        directory = str(Path(package["manifest_path"]).parent.relative_to(ROOT))
        crate_dirs[directory] = package["name"]
        deps[package["name"]] = {d["name"] for d in package["dependencies"]
                                 if d["name"] in names and d.get("path") and (include_dev or d.get("kind") != "dev")}
    return crate_dirs, deps


def workspace_graph_from_manifests(root: Path = ROOT, *, include_dev: bool = True) -> tuple[dict[str, str], dict[str, set[str]]]:
    """Build `(crate_dirs, deps)` directly from Cargo.toml manifests without invoking `cargo`
    (so `--self-test` stays safe inside no-build light-gate streams where `cargo` is stubbed).
    Includes root `[package]`, explicit `workspace.members`, and implicit in-workspace path
    dependencies while respecting `workspace.exclude` and nested standalone workspaces."""
    resolved_root = root.resolve()
    root_manifest = tomllib.loads((resolved_root / "Cargo.toml").read_text(encoding="utf-8"))
    ws = root_manifest.get("workspace", {})
    ws_deps = ws.get("dependencies", {})
    excludes = {p.resolve() for pat in ws.get("exclude", []) for p in resolved_root.glob(pat)}
    all_sections = ("dependencies", "build-dependencies", "dev-dependencies")
    dep_sections = ("dependencies", "build-dependencies", *(() if not include_dev else ("dev-dependencies",)))

    def path_deps_of(member_dir: Path, manifest: dict, sections: tuple[str, ...]) -> list[Path]:
        out: list[Path] = []
        for table in [manifest, *(manifest.get("target") or {}).values()]:
            if not isinstance(table, dict):
                continue
            for section in sections:
                for dep_key, spec in (table.get(section) or {}).items():
                    if not isinstance(spec, dict):
                        continue
                    base_dir = member_dir
                    if spec.get("workspace"):
                        spec = ws_deps.get(dep_key, {})
                        base_dir = resolved_root
                    if isinstance(spec, dict) and isinstance(spec.get("path"), str):
                        out.append((base_dir / spec["path"]).resolve())
        return out

    queue: list[Path] = []
    if isinstance(root_manifest.get("package"), dict) and root_manifest["package"].get("name"):
        queue.append(resolved_root)
    for member in ws.get("members", []):
        paths = sorted(resolved_root.glob(member)) if any(c in member for c in "*?[") else [resolved_root / member]
        queue.extend(p.resolve() for p in paths)

    visited: set[Path] = set()
    crate_dirs: dict[str, str] = {}
    manifests: list[tuple[str, Path, dict]] = []
    while queue:
        member_dir = queue.pop(0)
        if member_dir in visited or member_dir in excludes:
            continue
        manifest_path = member_dir / "Cargo.toml"
        if not manifest_path.is_file():
            continue
        manifest = root_manifest if member_dir == resolved_root else tomllib.loads(manifest_path.read_text(encoding="utf-8"))
        if member_dir != resolved_root and "workspace" in manifest:
            continue
        pkg_name = (manifest.get("package") or {}).get("name")
        if not pkg_name:
            continue
        visited.add(member_dir)
        rel_dir = member_dir.relative_to(resolved_root).as_posix()
        crate_dirs[rel_dir] = pkg_name
        manifests.append((pkg_name, member_dir, manifest))
        for dep_dir in path_deps_of(member_dir, manifest, all_sections):
            if dep_dir in visited or dep_dir in excludes:
                continue
            try:
                dep_dir.relative_to(resolved_root)
            except ValueError:
                continue
            queue.append(dep_dir)

    deps: dict[str, set[str]] = {}
    for pkg_name, member_dir, manifest in manifests:
        found: set[str] = set()
        for dep_dir in path_deps_of(member_dir, manifest, dep_sections):
            try:
                dep_rel = dep_dir.relative_to(resolved_root).as_posix()
            except ValueError:
                continue
            if dep_rel in crate_dirs:
                found.add(crate_dirs[dep_rel])
        deps[pkg_name] = found
    return crate_dirs, deps


def git(*args: str) -> str:
    return subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True, check=True).stdout


def changed_files(base: str, head: str | None = None) -> list[str]:
    if head is not None:
        return sorted(p for p in git("diff", "--name-only", "--no-renames", base, head).split("\n") if p)
    tracked = git("diff", "--name-only", "--no-renames", base).split("\n")
    untracked = git("ls-files", "--others", "--exclude-standard").split("\n")
    return sorted({p for p in tracked + untracked if p})


def referenced_by(path: str, crate_dirs: dict[str, str]) -> set[str]:
    """Crates whose non-markdown, non-comment source files name `path`, or its directory below
    the top level, as a literal string: a test that runs scripts/x.zsh or embeds scripts/fn64-pack.py
    is affected when that file changes, while doc comments or markdown references inside crates/ do not
    falsely couple Rust builds to tooling scripts."""
    parts = path.split("/")
    needles = ["/".join(parts[:n]) for n in range(2, len(parts) + 1)]
    found: set[str] = set()
    if not needles or not crate_dirs:
        return found
    for needle in needles:
        probe = subprocess.run(["git", "grep", "-n", "-F", "--", needle, "--", *[d + "/" for d in crate_dirs]],
                               cwd=ROOT, capture_output=True, text=True)
        if probe.returncode not in (0, 1):
            raise RuntimeError(f"git grep failed ({probe.returncode}): {probe.stderr.strip()}")
        for line in probe.stdout.splitlines():
            parts_hit = line.split(":", 2)
            if len(parts_hit) < 3:
                continue
            hit, _lineno, text = parts_hit
            if hit.endswith(".md"):
                continue
            if text.lstrip().startswith("//"):
                continue
            for directory, name in crate_dirs.items():
                if hit.startswith(directory + "/"):
                    found.add(name)
    return found


def _lex_rust_tokens(src: str) -> list[tuple[str, str]]:
    """Lex Rust source into `(kind, value)` tokens, skipping `//` and nested `/* */` comments.

    Kinds: `STR` (unescaped regular/raw/byte string value), `IDENT`, `PUNCT`.
    Handles char literals vs lifetimes cleanly so apostrophes never corrupt scanning.
    """
    tokens: list[tuple[str, str]] = []
    n = len(src)
    i = 0
    while i < n:
        ch = src[i]
        if ch.isspace():
            i += 1
            continue
        # Line comment
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            nl = src.find("\n", i + 2)
            i = n if nl == -1 else nl + 1
            continue
        # Nested block comment
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        # Raw / raw-byte string literal: r"...", r#"..."#, br"...", br#"..."#
        raw_prefix = 0
        if ch == "r":
            raw_prefix = 1
        elif ch == "b" and i + 1 < n and src[i + 1] == "r":
            raw_prefix = 2
        if raw_prefix:
            j = i + raw_prefix
            hashes = 0
            while j < n and src[j] == "#":
                hashes += 1
                j += 1
            if j < n and src[j] == '"':
                j += 1
                close = '"' + ("#" * hashes)
                end = src.find(close, j)
                if end == -1:
                    raise RuntimeError("unterminated raw string literal during Rust include scan")
                tokens.append(("STR", src[j:end]))
                i = end + len(close)
                continue
        # Byte string literal: b"..."
        if ch == "b" and i + 1 < n and src[i + 1] == '"':
            i += 1
            ch = '"'
        # Regular string literal: "..."
        if ch == '"':
            i += 1
            buf: list[str] = []
            while i < n and src[i] != '"':
                if src[i] == "\\" and i + 1 < n:
                    nxt = src[i + 1]
                    if nxt == "\n":
                        i += 2
                        while i < n and src[i] in " \t":
                            i += 1
                        continue
                    buf.append({"n": "\n", "r": "\r", "t": "\t", "\\": "\\", '"': '"', "'": "'"}.get(nxt, nxt))
                    i += 2
                else:
                    buf.append(src[i])
                    i += 1
            if i >= n:
                raise RuntimeError("unterminated string literal during Rust include scan")
            tokens.append(("STR", "".join(buf)))
            i += 1
            continue
        # Byte char literal b'...' or char literal '...' (avoid eating lifetimes like `'a`)
        if ch == "b" and i + 1 < n and src[i + 1] == "'":
            i += 2
            if i < n and src[i] == "\\":
                i += 2
            while i < n and src[i] != "'" and src[i] != "\n":
                i += 1
            if i < n and src[i] == "'":
                i += 1
            continue
        if ch == "'":
            if i + 2 < n and src[i + 1] == "\\":
                k = i + 2
                while k < n and src[k] != "'" and src[k] != "\n" and k - i <= 12:
                    k += 1
                if k < n and src[k] == "'":
                    i = k + 1
                    continue
            elif i + 2 < n and src[i + 2] == "'":
                i += 3
                continue
            tokens.append(("PUNCT", "'"))
            i += 1
            continue
        if ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and (src[j].isalnum() or src[j] == "_"):
                j += 1
            tokens.append(("IDENT", src[i:j]))
            i = j
            continue
        tokens.append(("PUNCT", ch))
        i += 1
    return tokens


def _find_matching(tokens: list[tuple[str, str]], open_idx: int, open_ch: str, close_ch: str) -> int:
    depth = 0
    for idx in range(open_idx, len(tokens)):
        if tokens[idx] == ("PUNCT", open_ch):
            depth += 1
        elif tokens[idx] == ("PUNCT", close_ch):
            depth -= 1
            if depth == 0:
                return idx
    raise RuntimeError(f"unmatched {open_ch!r} during Rust include scan")


def _extract_attr_paths(attr_tokens: list[tuple[str, str]], src_rel: str) -> list[str]:
    """Extract literal `path = "..."` values from inside `#[ ... ]`, failing closed on dynamic path attrs."""
    found: list[str] = []
    i = 0
    while i < len(attr_tokens):
        if attr_tokens[i] == ("IDENT", "path") and i + 1 < len(attr_tokens) and attr_tokens[i + 1] == ("PUNCT", "="):
            # Must be at attribute root or immediately after `,` / `(` (e.g. `cfg_attr(..., path = "...")`).
            if i == 0 or attr_tokens[i - 1] in (("PUNCT", ","), ("PUNCT", "(")):
                if i + 2 < len(attr_tokens) and attr_tokens[i + 2][0] == "STR":
                    found.append(attr_tokens[i + 2][1])
                    i += 3
                    continue
                raise RuntimeError(f"{src_rel}: unresolved non-literal #[path = ...] attribute")
        i += 1
    return found


def _crate_build_rs_emits_env(owner_dir: str, var_name: str, root: Path) -> bool:
    """True only when `<owner_dir>/build.rs` contains an active (non-comment)
    `println!("cargo:rustc-env=<var_name>=..." ...)` (or `cargo::rustc-env=`) call."""
    if not owner_dir or not var_name:
        return False
    build_rs = root / owner_dir / "build.rs"
    if not build_rs.is_file():
        return False
    text = build_rs.read_text(encoding="utf-8", errors="replace")
    if var_name not in text:
        return False
    tokens = _lex_rust_tokens(text)
    prefixes = (f"cargo:rustc-env={var_name}=", f"cargo::rustc-env={var_name}=")
    for i in range(len(tokens) - 3):
        if (
            tokens[i] == ("IDENT", "println")
            and tokens[i + 1] == ("PUNCT", "!")
            and tokens[i + 2][0] == "PUNCT"
            and tokens[i + 2][1] in ("(", "[", "{")
            and tokens[i + 3][0] == "STR"
            and tokens[i + 3][1].startswith(prefixes)
        ):
            return True
    return False


def _resolve_include_macro_args(
    args: list[tuple[str, str]],
    src_rel: str,
    file_dir: str,
    owner_dir: str,
    root: Path = ROOT,
) -> list[str]:
    """Resolve `include!`/`include_str!`/`include_bytes!` arguments; fail closed on unknown cross-crate exprs."""
    # Trim trailing comma if any
    trimmed = args[:-1] if args and args[-1] == ("PUNCT", ",") else args
    if len(trimmed) == 1 and trimmed[0][0] == "STR":
        return [posixpath.normpath(posixpath.join(file_dir, trimmed[0][1]))]
    # `env!("...")` — allowed ONLY if `OUT_DIR` or explicitly emitted by the owning crate's `build.rs`;
    # arbitrary external env vars (e.g. `env!("SHARED_INPUT")`) fail closed to `full` mode.
    if (
        len(trimmed) == 5
        and trimmed[0] == ("IDENT", "env")
        and trimmed[1] == ("PUNCT", "!")
        and trimmed[2] == ("PUNCT", "(")
        and trimmed[3][0] == "STR"
        and trimmed[4] == ("PUNCT", ")")
    ):
        var_name = trimmed[3][1]
        if var_name == "OUT_DIR" or _crate_build_rs_emits_env(owner_dir, var_name, root):
            return []
        raise RuntimeError(f"{src_rel}: unresolved external env!({var_name!r}) include")
    # `concat!(...)`
    if (
        len(trimmed) >= 4
        and trimmed[0] == ("IDENT", "concat")
        and trimmed[1] == ("PUNCT", "!")
        and trimmed[2] == ("PUNCT", "(")
        and trimmed[-1] == ("PUNCT", ")")
    ):
        inner = trimmed[3:-1]
        # Split top-level comma-separated concat! parts
        parts: list[list[tuple[str, str]]] = []
        cur: list[tuple[str, str]] = []
        depth = 0
        for tok in inner:
            if tok[0] == "PUNCT" and tok[1] in "([{":
                depth += 1
            elif tok[0] == "PUNCT" and tok[1] in ")]}":
                depth -= 1
            if depth == 0 and tok == ("PUNCT", ","):
                if cur:
                    parts.append(cur)
                    cur = []
            else:
                cur.append(tok)
        if cur:
            parts.append(cur)
        # Check for env!("OUT_DIR")
        for part in parts:
            if (
                len(part) == 5
                and part[0] == ("IDENT", "env")
                and part[1] == ("PUNCT", "!")
                and part[2] == ("PUNCT", "(")
                and part[3] == ("STR", "OUT_DIR")
                and part[4] == ("PUNCT", ")")
            ):
                return []
        # Check for env!("CARGO_MANIFEST_DIR") + literal segments
        if (
            parts
            and len(parts[0]) == 5
            and parts[0][0] == ("IDENT", "env")
            and parts[0][1] == ("PUNCT", "!")
            and parts[0][2] == ("PUNCT", "(")
            and parts[0][3] == ("STR", "CARGO_MANIFEST_DIR")
            and parts[0][4] == ("PUNCT", ")")
        ):
            if all(len(p) == 1 and p[0][0] == "STR" for p in parts[1:]):
                joined = "".join(p[0][1] for p in parts[1:]).lstrip("/")
                return [posixpath.normpath(posixpath.join(owner_dir, joined))]
            raise RuntimeError(f"{src_rel}: unresolved dynamic CARGO_MANIFEST_DIR include")
        # All literal parts
        if parts and all(len(p) == 1 and p[0][0] == "STR" for p in parts):
            joined = "".join(p[0][1] for p in parts)
            return [posixpath.normpath(posixpath.join(file_dir, joined))]
        # Literal prefix + macro metavariable (e.g. `concat!("../tests/blackbox/", $name, ".json")`):
        # Safe only when the literal prefix stays strictly inside the owning crate!
        if parts and len(parts[0]) == 1 and parts[0][0][0] == "STR":
            prefix = parts[0][0][1]
            norm_pfx = posixpath.normpath(posixpath.join(file_dir, prefix))
            if norm_pfx == owner_dir or norm_pfx.startswith(owner_dir + "/"):
                return []
        raise RuntimeError(f"{src_rel}: unresolved cross-crate dynamic concat! include")
    raise RuntimeError(f"{src_rel}: unresolved dynamic include*! macro expression")


def _scan_rust_includes(
    src_text: str,
    src_rel: str,
    crate_dirs: dict[str, str],
    root: Path = ROOT,
) -> set[str]:
    """Syntax-aware scanner for `#[path = ...]`, `#[cfg_attr(..., path = ...)]`,
    `include!`, `include_str!`, and `include_bytes!` including raw strings, block
    comments, and inline `mod name { ... }` directory scoping."""
    has_include_candidate = "include" in src_text and "!" in src_text
    has_path_candidate = "path" in src_text and "=" in src_text and "#" in src_text and "[" in src_text
    if not has_include_candidate and not has_path_candidate:
        return set()
    owner_dir = next((d for d in crate_dirs if src_rel.startswith(d + "/")), "")
    file_dir = posixpath.dirname(src_rel)
    stem = Path(src_rel).stem
    is_mod_root = stem in ("lib", "main", "mod", "build") or "/src/" not in src_rel
    tokens = _lex_rust_tokens(src_text)
    targets: set[str] = set()

    # Stack of (brace_depth, mod_dir) for inline `mod foo { ... }` blocks.
    # At file top-level (depth 0), `#[path = ...]` resolves relative to `file_dir`;
    # entering inline `mod foo { ... }` from a non-root src file uses `file_dir/stem/foo`,
    # or `cur_dir/foo` from a root file (or the explicit `#[path = "..."]` dir if set).
    mod_stack: list[tuple[int, str]] = [(0, file_dir)]
    brace_depth = 0
    pending_paths: list[str] = []
    i = 0
    n = len(tokens)
    while i < n:
        tok = tokens[i]
        # Attribute `#[...]` (skip inner `#![...]`)
        if tok == ("PUNCT", "#") and i + 1 < n and tokens[i + 1] == ("PUNCT", "["):
            end = _find_matching(tokens, i + 1, "[", "]")
            pending_paths.extend(_extract_attr_paths(tokens[i + 2 : end], src_rel))
            i = end + 1
            continue
        # Handle `mod <name> ;` or `mod <name> { ... }`
        if tok == ("IDENT", "mod") and i + 1 < n and tokens[i + 1][0] == "IDENT":
            mod_name = tokens[i + 1][1]
            cur_dir = mod_stack[-1][1]
            after = i + 2
            if after < n and tokens[after] == ("PUNCT", ";"):
                for rel in pending_paths:
                    targets.add(posixpath.normpath(posixpath.join(cur_dir, rel)))
                pending_paths.clear()
                i = after + 1
                continue
            if after < n and tokens[after] == ("PUNCT", "{"):
                brace_depth += 1
                if pending_paths:
                    next_dir = posixpath.normpath(posixpath.join(cur_dir, pending_paths[-1]))
                    for rel in pending_paths:
                        targets.add(posixpath.normpath(posixpath.join(cur_dir, rel)))
                    pending_paths.clear()
                else:
                    if len(mod_stack) == 1 and not is_mod_root:
                        next_dir = posixpath.normpath(posixpath.join(file_dir, stem, mod_name))
                    else:
                        next_dir = posixpath.normpath(posixpath.join(cur_dir, mod_name))
                mod_stack.append((brace_depth, next_dir))
                i = after + 1
                continue
        # Clear pending_paths only when we pass a non-visibility/non-attribute token that isn't `mod`
        if pending_paths and tok not in (
            ("IDENT", "pub"), ("IDENT", "crate"), ("IDENT", "super"), ("IDENT", "self"),
            ("IDENT", "in"), ("IDENT", "unsafe"), ("PUNCT", "("), ("PUNCT", ")"),
        ):
            # Fallback: attribute on non-mod item or cfg-gated item; still record its path!
            cur_dir = mod_stack[-1][1]
            for rel in pending_paths:
                targets.add(posixpath.normpath(posixpath.join(cur_dir, rel)))
            pending_paths.clear()

        if tok == ("PUNCT", "{"):
            brace_depth += 1
            i += 1
            continue
        if tok == ("PUNCT", "}"):
            if len(mod_stack) > 1 and mod_stack[-1][0] == brace_depth:
                mod_stack.pop()
            brace_depth = max(0, brace_depth - 1)
            i += 1
            continue

        # `include!(...)`, `include_str!(...)`, `include_bytes!(...)`
        if (
            tok[0] == "IDENT"
            and tok[1] in ("include", "include_str", "include_bytes")
            and i + 2 < n
            and tokens[i + 1] == ("PUNCT", "!")
            and tokens[i + 2][0] == "PUNCT"
            and tokens[i + 2][1] in ("(", "[", "{")
        ):
            open_ch = tokens[i + 2][1]
            close_ch = {"(": ")", "[": "]", "{": "}"}[open_ch]
            end = _find_matching(tokens, i + 2, open_ch, close_ch)
            for resolved in _resolve_include_macro_args(
                tokens[i + 3 : end], src_rel, file_dir, owner_dir, root=root
            ):
                targets.add(resolved)
            i = end + 1
            continue
        i += 1

    if pending_paths:
        cur_dir = mod_stack[-1][1]
        for rel in pending_paths:
            targets.add(posixpath.normpath(posixpath.join(cur_dir, rel)))
    return {t for t in targets if not t.startswith("..") and t != "."}


def _owner_crate(path: str, crate_dirs: dict[str, str]) -> str | None:
    for directory, name in crate_dirs.items():
        if path.startswith(directory + "/"):
            return name
    return None


def cross_package_source_consumers(
    crate_dirs: dict[str, str],
    root: Path = ROOT,
) -> dict[str, set[str]]:
    """Map every workspace source file to the set of OTHER workspace crates that pull it in
    via `#[path = ...]`, `include!`, `include_str!`, or `include_bytes!` (transitively
    across file-to-file includes), handling raw strings, comments, and inline `mod` scopes.

    Raises RuntimeError if git or Rust include scanning fails so callers fail closed to `full` mode.
    """
    existing_dirs = [d + "/" for d in sorted(crate_dirs) if (root / d).is_dir()]
    if not existing_dirs:
        return {}
    probe = subprocess.run(
        [
            "git",
            "grep",
            "-l",
            "-w",
            "-E",
            "path|include|include_str|include_bytes",
            "--",
            *existing_dirs,
        ],
        cwd=root,
        capture_output=True,
        text=True,
    )
    if probe.returncode not in (0, 1):
        raise RuntimeError(f"git grep failed ({probe.returncode}): {probe.stderr.strip()}")
    candidates = {p for p in probe.stdout.splitlines() if p.endswith(".rs")}
    untracked = subprocess.run(
        ["git", "ls-files", "--others", "--exclude-standard", "--", *existing_dirs],
        cwd=root,
        capture_output=True,
        text=True,
    )
    if untracked.returncode != 0:
        raise RuntimeError(f"git ls-files failed ({untracked.returncode}): {untracked.stderr.strip()}")
    candidates.update(p for p in untracked.stdout.splitlines() if p.endswith(".rs"))

    included_by: dict[str, set[str]] = {}
    for src_rel in sorted(candidates):
        if _owner_crate(src_rel, crate_dirs) is None:
            continue
        src_path = root / src_rel
        if not src_path.is_file():
            continue
        src_text = src_path.read_text(encoding="utf-8", errors="replace")
        for target_rel in _scan_rust_includes(src_text, src_rel, crate_dirs, root=root):
            if _owner_crate(target_rel, crate_dirs) is None:
                continue
            included_by.setdefault(target_rel, set()).add(src_rel)

    consumers: dict[str, set[str]] = {}
    for target_rel in included_by:
        target_owner = _owner_crate(target_rel, crate_dirs)
        seen_files: set[str] = set()
        stack = list(included_by[target_rel])
        crates: set[str] = set()
        while stack:
            inc_file = stack.pop()
            if inc_file in seen_files:
                continue
            seen_files.add(inc_file)
            inc_owner = _owner_crate(inc_file, crate_dirs)
            if inc_owner and inc_owner != target_owner:
                crates.add(inc_owner)
            stack.extend(included_by.get(inc_file, ()))
        if crates:
            consumers[target_rel] = crates
    return consumers


def full_only_test_crates(lanes: dict) -> set[str]:
    """Crates tested by a lane that an affected-scope gate skips."""
    out: set[str] = set()
    for lane in lanes["lanes"]:
        if lane.get("affected_gate") != "skip":
            continue
        for command in lane["commands"]:
            args = command["args"]
            if args[:2] == ["nextest", "run"]:
                out.update(args[i + 1] for i, a in enumerate(args[:-1]) if a in ("-p", "--package"))
    return out


def make_plan(files: list[str], rules: dict, crate_dirs: dict[str, str], deps: dict[str, set[str]],
              refs=referenced_by, full_only: frozenset[str] | set[str] = frozenset(),
              build_deps: dict[str, set[str]] | None = None,
              source_consumers: dict[str, set[str]] | None = None) -> dict:
    try:
        if is_non_rust_diff(files, rules, crate_dirs, refs):
            return {
                "mode": "non-rust",
                "reason": "strictly non-Rust diff (zero Rust/Cargo/C/shader/vendor changes)",
                "crates": [],
                "changed": len(files),
                "seeds": [],
                "test_skip": [],
                "files": sorted(files),
            }
    except RuntimeError as err:
        return {"mode": "full", "reason": f"reference scan failed (fail-closed): {err}", "crates": [], "changed": len(files)}
    if source_consumers is None:
        try:
            source_consumers = cross_package_source_consumers(crate_dirs)
        except RuntimeError as err:
            return {"mode": "full", "reason": f"cross-package source scan failed (fail-closed): {err}", "crates": [], "changed": len(files)}
    seeds: set[str] = set()
    for path in files:
        kind, detail = classify(path, rules, crate_dirs)
        if kind == "full":
            return {"mode": "full", "reason": detail, "crates": [], "changed": len(files)}
        if kind == "crate":
            seeds.add(detail)
            seeds.update(source_consumers.get(path, ()))
        elif kind == "inert" and not path.endswith(".md"):
            try:
                seeds.update(refs(path, crate_dirs))
            except RuntimeError as err:
                return {"mode": "full", "reason": f"reference scan failed (fail-closed): {err}", "crates": [], "changed": len(files)}
    crates = sorted(reverse_closure(deps, seeds))
    tools = runpy.run_path(str(ROOT / "scripts/gate-light.py"))
    manifests = tools["inspect_standalone_manifests"](crate_dirs)
    if any(f.startswith("tools/") or Path(f).name in ("Cargo.toml", "Cargo.lock") for f in files):
        needed = sorted(manifests)
    else:
        # A tool builds its dependencies without their dev-dependencies.
        inputs = reverse_closure(build_deps, seeds) if build_deps is not None else set(crates)
        needed = tools["affected_manifests"](manifests, files, inputs)
    return {"mode": "affected", "reason": "", "crates": crates, "changed": len(files), "seeds": sorted(seeds),
            "files": sorted(files), "manifests": sorted(manifests), "needed": needed,
            "test_skip": sorted((set(crates) & full_only) - seeds)}


def plan(base: str | None, force_full: bool, head: str | None = None) -> dict:
    if force_full:
        return {"mode": "full", "reason": "--full", "crates": [], "changed": 0}
    if base is None:
        probe = subprocess.run(["git", "merge-base", "HEAD", "origin/main"], cwd=ROOT, capture_output=True, text=True)
        if probe.returncode != 0:
            return {"mode": "full", "reason": "no origin/main to compare with", "crates": [], "changed": 0}
        base = probe.stdout.strip()
    meta = json.loads(subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=ROOT, capture_output=True, text=True, check=True).stdout)
    crate_dirs, deps = workspace_graph(meta)
    paths = changed_files(base, head)
    try:
        consumers = cross_package_source_consumers(crate_dirs)
    except RuntimeError as err:
        return {"mode": "full", "reason": f"cross-package source scan failed (fail-closed): {err}", "crates": [], "changed": len(paths)}
    result = make_plan(paths, json.loads(RULES.read_text()), crate_dirs, deps,
                       full_only=full_only_test_crates(json.loads(LANES.read_text())),
                       build_deps=workspace_graph(meta, include_dev=False)[1],
                       source_consumers=consumers)
    result["flagship"] = runpy.run_path(str(ROOT / "scripts/land-train.py"))["flagship_paths"](paths)
    result["base"] = base
    return result


GATE_TESTS = frozenset({
    "scripts/test-probe-at-main.py", "scripts/test-sync-main.py", "scripts/test-local-gate-scope.py",
    "scripts/test-land-train.py", "scripts/test-nightly-20-card.py",
})
GATE_SELF_TESTS = frozenset({
    "scripts/main-watch.py", "scripts/land-train.py", "scripts/pipeline-affected.py",
    "scripts/pipeline-landed-signal.py", "scripts/pipeline-util-log.py", "scripts/mbp-poll.py",
    "scripts/lane-watch.py", "scripts/ci-scheduled-report.py",
})


def owned_step(tokens: list[str], pl: dict) -> bool | None:
    """True/False for a path-owned suite. None keeps ordinary crate and policy rules."""
    files = pl.get("files")
    if not files or not tokens:  # older replay plans lack path evidence
        return None
    scripts = any(f.startswith(("scripts/", ".github/")) for f in files)
    tools = any(f.startswith("tools/") for f in files)
    manifest = any(Path(f).name in ("Cargo.toml", "Cargo.lock") for f in files)
    motion = "fn64-shell" in pl["crates"] or any(
        f.startswith("tools/motion-metal/") or (f.startswith("scripts/") and "motion" in f) for f in files)
    if tokens[0] == "python3" and len(tokens) > 1:
        script = tokens[1]
        if script == "scripts/test-qualify-motion.py":
            return scripts or motion
        if script == "scripts/test-flagship-card.py":
            return scripts or manifest
        if (script in GATE_TESTS or script.startswith(("scripts/test-gate-", "scripts/test-pipeline-"))
                or (script in GATE_SELF_TESTS and "--self-test" in tokens)):
            return scripts or (script == "scripts/test-probe-at-main.py" and
                               (tools or bool({"docs/PIPELINE.md", "docs/FAST-LOOP.md"}.intersection(files))))
        if "test_runtime_*.py" in tokens:
            return scripts or tools or bool({"docs/PIPELINE.md", "docs/FAST-LOOP.md", "docs/CI.md"}.intersection(files))
        if script.startswith("tools/corpus-ledger/test_") or "tools/corpus-reel" in tokens:
            return scripts or tools or "docs/CORPUS-LEDGER.md" in files
        if "tools/stage-d" in tokens:
            return scripts or tools or "docs/STAGE-D.md" in files or "fn64-runtime" in pl.get("seeds", ())
    if pl["mode"] == "non-rust":
        return None
    if tokens[0] == "cargo":
        if tokens[1:2] == ["hack"] and "--each-feature" in tokens:
            return manifest or bool({".github/ci/feature-lanes.json", "scripts/ci-feature-lanes.py"}.intersection(files))
        if "fn64-shell/wasm-extensions" in tokens:
            return manifest or any(f.startswith(("crates/fn64-extension-host/", "crates/fn64-shell/")) for f in files)
        if "fn64-shell/motion-qualification" in tokens:
            return motion
        if "--manifest-path" in tokens:
            path = tokens[tokens.index("--manifest-path") + 1]
            return path not in pl.get("manifests", ()) or path in pl["needed"]
    if tokens[0] == "scripts/check-tool-workspaces.sh":
        return not pl.get("manifests") or bool(pl["needed"])
    return None


def rewrite_tokens(tokens: list[str], pl: dict, family: str = "") -> list[str] | None:
    """The command to run, or None to skip it."""
    if "scripts/flagship-card.py" in tokens:
        return tokens if pl.get("flagship", pl["mode"] != "non-rust") else None
    if pl["mode"] == "full":
        return tokens
    decision = owned_step(tokens, pl)
    if decision is not None:
        return tokens if decision else None
    if pl["mode"] == "non-rust":
        if not tokens:
            return tokens
        if tokens[0] == "cargo":
            return None
        if tokens[0] == "scripts/check-tool-workspaces.sh":
            return None
        if any("hardware-suite.py" in t for t in tokens) and "--self-test" not in tokens:
            return None
        return tokens
    crates = set(pl["crates"])
    if not tokens or tokens[0] != "cargo":
        named = {name for flag, name in zip(tokens, tokens[1:]) if flag == "--package"}
        named |= {token.split("=", 1)[1] for token in tokens if token.startswith("--package=")}
        return None if family == "full" or (named and not named & crates) else tokens
    if "--workspace" in tokens:
        excluded: set[str] = set(pl.get("test_skip", [])) if tokens[1:2] in (["nextest"], ["test"]) else set()
        rest: list[str] = []
        i = 0
        while i < len(tokens):
            if tokens[i] == "--exclude" and i + 1 < len(tokens):
                excluded.add(tokens[i + 1]); i += 2; continue
            if tokens[i].startswith("--exclude="):
                excluded.add(tokens[i].split("=", 1)[1]); i += 1; continue
            rest.append(tokens[i]); i += 1
        chosen = sorted(crates - excluded)
        if not chosen:
            return None
        at = rest.index("--workspace")
        return rest[:at] + [x for name in chosen for x in ("-p", name)] + rest[at + 1:]
    named: set[str] = set()
    for i, token in enumerate(tokens):
        if token in ("-p", "--package") and i + 1 < len(tokens):
            named.add(tokens[i + 1])
        elif token.startswith("--package="):
            named.add(token.split("=", 1)[1])
    if named:
        return tokens if named & crates else None
    return tokens


def rewrite(command: str, pl: dict, family: str = "") -> str | None:
    out = rewrite_tokens(shlex.split(command), pl, family)
    if out == ["scripts/check-tool-workspaces.sh"] and pl.get("manifests") and pl["needed"] != pl["manifests"]:
        return " && ".join(f"cargo check --locked --manifest-path {shlex.quote(m)}" for m in pl["needed"])
    return None if out is None else shlex.join(out)


def self_test() -> int:
    rules = json.loads(RULES.read_text())
    dirs = {"crates/a": "a", "crates/b": "b", "crates/c": "c", "crates/d": "d"}
    deps = {"a": set(), "b": {"a"}, "c": {"b"}, "d": set()}
    def plan_for(*files):
        return make_plan(list(files), rules, dirs, deps, lambda path, _dirs: {"b"} if path.startswith("scripts/runs-b") else set())
    source = plan_for("crates/a/src/lib.rs")
    assert source["crates"] == ["a", "b", "c"]
    hack = "cargo hack check --each-feature --workspace"
    wasm = "cargo nextest run -p fn64-shell --features fn64-shell/wasm-extensions"
    sync = "python3 scripts/test-sync-main.py"
    for cmd in (hack, wasm, sync, "python3 scripts/land-train.py --self-test"):
        assert rewrite(cmd, source) is None, cmd
        assert rewrite(cmd, plan_for("Cargo.lock")) == cmd
    assert rewrite(sync, plan_for("scripts/x.py")) == sync
    assert rewrite(sync, plan_for(".github/workflows/ci.yml")) == sync
    assert rewrite("python3 scripts/land-train.py --check-map", source)
    assert rewrite("python3 scripts/ci-feature-lanes.py lint", source)
    for path in ("crates/a/Cargo.toml", "tools/demo/Cargo.lock", "scripts/ci-feature-lanes.py",
                 ".github/ci/feature-lanes.json"):
        assert rewrite(hack, plan_for(path)) == hack, path
    assert rewrite(wasm, plan_for("crates/b/Cargo.toml")) == wasm
    assert rewrite("scripts/check-tool-workspaces.sh", plan_for("tools/corpus-reel/x.py"))
    assert rewrite("python3 scripts/test-gate-canaries.py", plan_for("README.md")) is None
    assert plan_for("crates/c/src/x.rs")["crates"] == ["c"]
    assert plan_for("crates/d/Cargo.toml", "crates/c/x")["crates"] == ["c", "d"]
    assert plan_for("tools/corpus-reel/x.py", "docs/DESIGN.md", "README.md", "scripts/lint-docs.py")["crates"] == []
    for trigger in ("Cargo.lock", "Cargo.toml", "rust-toolchain.toml", ".github/workflows/ci.yml", ".cargo/config.toml",
                    "scripts/local-gate.sh", "scripts/land.sh", "scripts/pipeline-slot.sh", "docs/rt64/x.json",
                    "docs/compat.toml", "scripts/hardware-suite.py", "tools/k10-probe/src/lib.rs", "examples/oot-boot/a.rs", "mystery/file",
                    "mystery/tasks/x.md", "crates/unknown/src/a.rs"):
        assert plan_for("crates/d/a", trigger)["mode"] == "full", trigger
    assert plan_for("scripts/runs-b.zsh")["crates"] == ["b", "c"], "a script a crate names must affect it and its dependents"
    assert plan_for("scripts/runs-b.md")["crates"] == [], "markdown is never a test input"
    inert = plan_for(".github/ci/tracked/1.txt", ".github/ci/per-rom-allowlist.json")
    assert (inert["mode"], inert["crates"]) == ("non-rust", []), "non-Rust CI data routes to fast non-rust gate"
    poll = ".github/ci/mbp-poll.json"
    only = plan_for(poll)
    assert (only["mode"], only["crates"]) == ("non-rust", []), "only the MBP poller reads mbp-poll.json, from main"
    assert plan_for(poll, "crates/a/src/lib.rs")["crates"] == ["a", "b", "c"], "a Rust change beside it still closes over dependents"
    assert plan_for(poll, ".github/workflows/ci.yml")["mode"] == "non-rust", "workflow + inert CI data stays non-rust"
    assert plan_for("crates/a/src/lib.rs", ".github/workflows/ci.yml")["mode"] == "full", "a full trigger beside Rust still runs everything"
    assert plan_for(poll, ".github/ci/feature-lanes.json")["mode"] == "full"
    named = make_plan([poll], rules, dirs, deps, lambda path, _dirs: {"b"} if path == poll else set())
    assert named["crates"] == ["b", "c"], "a crate that names mbp-poll.json as a literal path is affected"
    assert plan_for(".github/ci/feature-lanes.json")["mode"] == "full", "feature-lanes.json decides which cargo commands run"
    assert plan_for(".github/ci/affected-rules.json")["mode"] == "full"
    assert plan_for(".github/ci/feature-lanes.json", ".github/workflows/ci.yml")["mode"] == "full"
    # Strictly non-Rust diffs route to `non-rust`; any Rust/Cargo/C/shader/vendor/empty diff never does.
    assert plan_for(".github/workflows/ci.yml")["mode"] == "non-rust"
    assert plan_for("scripts/local-gate.sh", "scripts/pipeline-affected.py", "docs/CI.md")["mode"] == "non-rust"
    assert plan_for("scripts/test_runtime_handoff.py", "README.md")["mode"] == "non-rust"
    for must_not_be_nonrust in (
        "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "deny.toml", "docs/compat.toml",
        "docs/MOD-PROFILES.md",
        "docs/rt64/x.json", "docs/samples/aot-shell-driver.rs", "docs/samples/aot-build-report.jsonl",
        "scripts/hardware-suite.py", "scripts/ci-feature-lanes.py", "scripts/check-tool-workspaces.sh",
        "scripts/qualify-motion.py", "scripts/macos-game-launcher.m", "vendor/a/b.c", "foo.wgsl", "bar.h",
    ):
        assert plan_for(must_not_be_nonrust)["mode"] != "non-rust", must_not_be_nonrust
    assert plan_for()["mode"] != "non-rust", "empty diff must not route to non-rust"
    nr = {"mode": "non-rust", "crates": []}
    assert rewrite("cargo clippy --workspace --all-targets -- -D warnings", nr, "clippy") is None
    assert rewrite("cargo nextest run --workspace", nr, "test") is None
    assert rewrite("cargo deny check", nr, "deny") is None
    assert rewrite("scripts/check-tool-workspaces.sh", nr, "clippy") is None
    assert rewrite("python3 scripts/hardware-suite.py --package fn64-session", nr, "test") is None
    assert rewrite("python3 scripts/hardware-suite.py --self-test", nr, "light") == "python3 scripts/hardware-suite.py --self-test"
    assert rewrite("python3 scripts/lint-docs.py", nr, "python") == "python3 scripts/lint-docs.py"
    assert rewrite("python3 scripts/land-train.py --self-test", nr, "lightfull") == "python3 scripts/land-train.py --self-test"
    pl = {"mode": "affected", "crates": ["a", "b"]}
    full = {"mode": "full", "crates": []}
    assert rewrite("cargo clippy --workspace --all-targets -- -D warnings", pl) == "cargo clippy -p a -p b --all-targets -- -D warnings"
    assert rewrite("cargo nextest run --workspace", pl) == "cargo nextest run -p a -p b"
    assert rewrite("cargo nextest run --workspace", full) == "cargo nextest run --workspace"
    assert rewrite("cargo hack check --keep-going --workspace --exclude a --exclude=zz --lib", pl) == "cargo hack check --keep-going -p b --lib"
    assert rewrite("cargo hack check --workspace --exclude a --exclude b", pl) is None
    assert rewrite("cargo clippy -p b --lib -- -D warnings", pl) == "cargo clippy -p b --lib -- -D warnings"
    assert rewrite("cargo clippy -p c --lib", pl) is None
    assert rewrite("cargo build -p c -p a", pl) == "cargo build -p c -p a"
    assert rewrite("cargo nextest run -p c -E 'test(x) | test(y)'", pl) is None
    assert rewrite("cargo nextest run -p a -E 'test(x) | test(y)'", pl) == "cargo nextest run -p a -E 'test(x) | test(y)'"
    assert rewrite("python3 scripts/lint-docs.py", pl, "python") == "python3 scripts/lint-docs.py"
    assert rewrite("python3 scripts/land-train.py --self-test", pl, "full") is None
    assert rewrite("python3 scripts/land-train.py --self-test", full, "full") == "python3 scripts/land-train.py --self-test"
    assert rewrite("python3 scripts/suite.py --package a", pl, "test") == "python3 scripts/suite.py --package a"
    assert rewrite("python3 scripts/suite.py --package c", pl, "test") is None
    assert rewrite("python3 scripts/suite.py --package=c", pl, "test") is None
    assert rewrite("python3 scripts/suite.py --package=a", pl, "test") == "python3 scripts/suite.py --package=a"
    assert rewrite("python3 scripts/suite.py --package c", full, "test") == "python3 scripts/suite.py --package c"
    assert rewrite("cargo deny check", pl) == "cargo deny check"
    assert rewrite("scripts/check-tool-workspaces.sh", pl, "clippy") == "scripts/check-tool-workspaces.sh"
    assert rewrite("cargo check --workspace --target x86_64-pc-windows-msvc -q", {"mode": "affected", "crates": []}) is None
    skipping = {"lanes": [{"affected_gate": "skip", "commands": [{"args": ["nextest", "run", "-p", "c"]}]},
                          {"affected_gate": "shadow", "commands": [{"args": ["nextest", "run", "-p", "b"]}]}]}
    assert full_only_test_crates(skipping) == {"c"}
    def skip_plan(*files):
        return make_plan(list(files), rules, dirs, deps, lambda path, _dirs: set(), {"c"})
    reached = skip_plan("crates/a/src/lib.rs")
    assert (reached["crates"], reached["test_skip"]) == (["a", "b", "c"], ["c"])
    assert skip_plan("crates/a/src/lib.rs", "crates/c/src/x.rs")["test_skip"] == [], "a changed crate runs its own tests"
    assert rewrite("cargo nextest run --workspace", reached) == "cargo nextest run -p a -p b"
    assert rewrite("cargo test --workspace --no-run", reached) == "cargo test -p a -p b --no-run"
    assert rewrite("cargo clippy --workspace --all-targets", reached) == "cargo clippy -p a -p b -p c --all-targets"
    assert rewrite("cargo nextest run --workspace", full) == "cargo nextest run --workspace"
    real_lanes = full_only_test_crates(json.loads(LANES.read_text()))
    assert "fn64-rt64-characterization" in real_lanes, real_lanes
    real_plan = {"mode": "affected", "reason": "", "crates": ["fn64-abi", "fn64-diag"], "changed": 1}
    steps = subprocess.run([sys.executable, str(ROOT / "scripts" / "pipeline-ci-steps.py"), "--with-family"],
                           capture_output=True, text=True, check=True).stdout.splitlines()
    lanes = json.loads((ROOT / ".github" / "ci" / "feature-lanes.json").read_text())
    commands = [(*line.split("\t", 1),) for line in steps]
    commands += [("clippy", shlex.join(["cargo", *c["args"]])) for lane in lanes["lanes"] for c in lane["commands"]]
    for family, command in commands:
        out = rewrite(command, real_plan, family)
        assert out is None or "--workspace" not in out, f"affected mode left --workspace in: {out}"
        assert rewrite(command, {"mode": "full", "crates": []}, family) == command
    assert any(rewrite(c, real_plan, f) is None for f, c in commands), "no real command was narrowed away"

    # Cross-package #[path] / include! / include_str! / include_bytes! regression sweep:
    # Scan every tracked .rs file across the real workspace without invoking `cargo`
    # (light-gate streams stub `cargo` to exit 97) and verify 0 omitted consumers!
    real_dirs, real_deps = workspace_graph_from_manifests(ROOT, include_dev=True)
    real_build_deps = workspace_graph_from_manifests(ROOT, include_dev=False)[1]
    real_consumers = cross_package_source_consumers(real_dirs)
    tracked_rs = [p for p in git("ls-files", "*.rs").splitlines() if p]
    cross_pkg_sites: list[tuple[str, str, str, str]] = []
    for src_rel in tracked_rs:
        src_owner = _owner_crate(src_rel, real_dirs)
        if not src_owner:
            continue
        src_text = (ROOT / src_rel).read_text(encoding="utf-8", errors="replace")
        for tgt_rel in sorted(_scan_rust_includes(src_text, src_rel, real_dirs)):
            tgt_owner = _owner_crate(tgt_rel, real_dirs)
            if tgt_owner and tgt_owner != src_owner:
                cross_pkg_sites.append((src_rel, src_owner, tgt_rel, tgt_owner))
    assert len(cross_pkg_sites) >= 29, f"expected >= 29 cross-package sites (23 path/include + 6 include_bytes), found {len(cross_pkg_sites)}"
    omitted = []
    for src_rel, src_owner, tgt_rel, tgt_owner in cross_pkg_sites:
        pl_site = make_plan(
            [tgt_rel], rules, real_dirs, real_deps,
            full_only=real_lanes, build_deps=real_build_deps, source_consumers=real_consumers,
        )
        if pl_site["mode"] != "full":
            if tgt_owner not in pl_site["crates"] or src_owner not in pl_site["crates"]:
                omitted.append((src_rel, src_owner, tgt_rel, tgt_owner, pl_site["crates"]))
    assert not omitted, f"omitted cross-package consumers: {omitted}"
    # Syntax-aware scanner fixtures: raw strings, block comments, inline mod scopes, unresolved fail-closed.
    fdirs = {"crates/a": "a", "crates/b": "b"}
    assert _scan_rust_includes('const B: &[u8] = include_bytes!(r"../../b/src/x.rs");', "crates/a/src/lib.rs", fdirs) == {"crates/b/src/x.rs"}
    assert _scan_rust_includes('const S: &str = include_str!(/* comment */ "../../b/src/x.rs");', "crates/a/src/lib.rs", fdirs) == {"crates/b/src/x.rs"}
    assert _scan_rust_includes('#[path = r#"../../b/src/x.rs"#]\nmod x;', "crates/a/src/lib.rs", fdirs) == {"crates/b/src/x.rs"}
    assert _scan_rust_includes('mod sub { #[path = "../../../b/src/x.rs"] mod x; }', "crates/a/src/lib.rs", fdirs) == {"crates/b/src/x.rs"}
    try:
        _scan_rust_includes('include!(dynamic_path!());', "crates/a/src/lib.rs", fdirs)
        raise AssertionError("unresolved dynamic include! must fail closed")
    except RuntimeError:
        pass
    # Verify workspace_graph_from_manifests handles root [package], explicit members,
    # implicit in-workspace path deps, workspace.exclude, and workspace.dependencies inheritance.
    import tempfile
    with tempfile.TemporaryDirectory() as td:
        ws_root = Path(td)
        (ws_root / "Cargo.toml").write_text(
            '[package]\nname = "root-pkg"\nversion = "0.1.0"\n'
            '[dependencies]\nexplicit-a = { path = "crates/a" }\n'
            '[workspace]\nmembers = ["crates/a"]\nexclude = ["crates/excluded"]\n'
            '[workspace.dependencies]\nimplicit-b = { path = "crates/b" }\n'
        )
        for rel, body in (
            ("crates/a/Cargo.toml", '[package]\nname = "explicit-a"\nversion = "0.1.0"\n'
             '[dependencies]\nimplicit-b = { workspace = true }\n'
             '[dev-dependencies]\nexcluded = { path = "../excluded" }\n'),
            ("crates/b/Cargo.toml", '[package]\nname = "implicit-b"\nversion = "0.1.0"\n'),
            ("crates/excluded/Cargo.toml", '[package]\nname = "excluded"\nversion = "0.1.0"\n'),
        ):
            p = ws_root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(body)
        m_dirs, m_deps = workspace_graph_from_manifests(ws_root, include_dev=True)
        assert m_dirs == {".": "root-pkg", "crates/a": "explicit-a", "crates/b": "implicit-b"}, m_dirs
        assert m_deps == {"root-pkg": {"explicit-a"}, "explicit-a": {"implicit-b"}, "implicit-b": set()}, m_deps

    # Verify synthetic cross-package consumer seeding works cleanly too.
    synth_cross = make_plan(
        ["crates/d/src/shared.rs"], rules, dirs, deps,
        lambda path, _dirs: set(), source_consumers={"crates/d/src/shared.rs": {"b"}},
    )
    assert synth_cross["seeds"] == ["b", "d"] and synth_cross["crates"] == ["b", "c", "d"], synth_cross
    print(f"self-test ok ({len(cross_pkg_sites)} cross-package source sites, 0 omitted)")
    return 0


def main(argv: list[str]) -> int:
    if argv == ["--self-test"]:
        return self_test()
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("plan")
    p.add_argument("--base")
    p.add_argument("--head", help="plan the diff base..HEAD instead of the working tree (what would this commit have gated?)")
    p.add_argument("--full", action="store_true")
    p.add_argument("--out")
    d = sub.add_parser("describe")
    d.add_argument("--plan", required=True)
    d.add_argument("--crates", action="store_true")
    sub.add_parser("filter-light").add_argument("--plan", required=True)
    r = sub.add_parser("rewrite")
    r.add_argument("--plan", required=True)
    r.add_argument("--family", default="")
    r.add_argument("command", nargs="+")
    ns = parser.parse_args(argv)
    if ns.cmd == "plan":
        result = plan(ns.base, ns.full, ns.head)
        text = json.dumps(result)
        if ns.out:
            Path(ns.out).write_text(text + "\n")
        print(text)
        return 0
    if ns.cmd == "filter-light":
        pl = json.loads(Path(ns.plan).read_text())
        for command in sys.stdin.read().splitlines():
            if rewrite(command, pl, "light"):
                print(command)
            else:
                print(f"== skipped (paths untouched): {command}", file=sys.stderr)
        return 0
    if ns.cmd == "describe":
        pl = json.loads(Path(ns.plan).read_text())
        if ns.crates:
            print(",".join(pl["crates"]))
        elif pl["mode"] == "full":
            print(f"full: {pl['reason'] or 'whole workspace'}")
        elif pl["mode"] == "non-rust":
            print(f"non-rust: {pl['changed']} changed files ({pl['reason'] or 'zero Rust/Cargo/C/shader/vendor changes'})")
        else:
            owed = f"; tests left to the full gate: {', '.join(pl['test_skip'])}" if pl.get("test_skip") else ""
            print(f"affected: {len(pl['crates'])} crates from {pl['changed']} changed files ({', '.join(pl.get('seeds', []))}){owed}")
        return 0
    out = rewrite(shlex.join(ns.command) if len(ns.command) > 1 else ns.command[0], json.loads(Path(ns.plan).read_text()), ns.family)
    if out:
        print(out)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
