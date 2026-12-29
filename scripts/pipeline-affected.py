#!/usr/bin/env python3
"""Which workspace crates does a change affect? Narrows the local gate's cargo steps.

    pipeline-affected.py plan [--base REF] [--head REF] [--full] [--out FILE]
    pipeline-affected.py describe --plan FILE [--crates]
    pipeline-affected.py rewrite --plan FILE [--family FAM] -- COMMAND...
    pipeline-affected.py --self-test

`plan` compares the working tree with the merge base against origin/main, maps each
changed path to a workspace crate (`cargo metadata`), and closes the set over reverse
dependencies (normal, dev and build edges). The result is JSON: `mode` (`affected` or
`full`), the reason for `full`, and `crates`. It is `full` when asked (`--full`), when
there is no origin/main to compare with, or when a changed path is one of the workspace-
wide files or is unclassified (.github/ci/affected-rules.json: Cargo.lock, the toolchain
pin, ci.yml, the gate scripts, ...). A change that touches only inert paths (selected docs,
tools, scripts) is `affected` with no crates: the python lints and the tool-workspace check
still run, the cargo steps do not.

`rewrite` maps one gate command onto the plan: in `full` mode it is unchanged. In `affected`
mode `--workspace` becomes `-p <each affected crate>` (dropping `--exclude NAME` and the crate
it names), a command naming `-p` crates runs only if one of them is affected, and anything not
cargo (python lints, `cargo deny`) is unchanged, except a full-only family step with no cargo in
it, which is skipped, and a step with `--package NAME`, which follows the same rule as cargo's
`-p` (scripts/hardware-suite.py runs only if the emulation crates it names are affected). It prints the command, or nothing to skip it.

`test_skip` in an affected plan names crates whose tests only full-scope gates run: those a
feature lane with `affected_gate: skip` (.github/ci/feature-lanes.json) tests, unless the branch
changed the crate itself. `--workspace` test commands leave them out; clippy, check and build do not.
"""
from __future__ import annotations

import argparse
import fnmatch
import json
import re
import shlex
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RULES = ROOT / ".github" / "ci" / "affected-rules.json"
LANES = ROOT / ".github" / "ci" / "feature-lanes.json"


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


def workspace_graph(meta: dict) -> tuple[dict[str, str], dict[str, set[str]]]:
    names = {p["name"] for p in meta["packages"]}
    crate_dirs: dict[str, str] = {}
    deps: dict[str, set[str]] = {}
    for package in meta["packages"]:
        directory = str(Path(package["manifest_path"]).parent.relative_to(ROOT))
        crate_dirs[directory] = package["name"]
        deps[package["name"]] = {d["name"] for d in package["dependencies"] if d["name"] in names and d.get("path")}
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
    """Crates whose files name `path`, or its directory below the top level, as a literal string:
    a test that runs scripts/x.zsh or reads tools/y/Cargo.toml is affected when that file changes."""
    parts = path.split("/")
    needles = ["/".join(parts[:n]) for n in range(2, len(parts) + 1)]
    found: set[str] = set()
    for needle in needles:
        out = subprocess.run(["git", "grep", "-l", "-F", "--", needle, "--", *[d + "/" for d in crate_dirs]],
                             cwd=ROOT, capture_output=True, text=True).stdout.split()
        for hit in out:
            for directory, name in crate_dirs.items():
                if hit.startswith(directory + "/"):
                    found.add(name)
    return found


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
              refs=referenced_by, full_only: frozenset[str] | set[str] = frozenset()) -> dict:
    seeds: set[str] = set()
    for path in files:
        kind, detail = classify(path, rules, crate_dirs)
        if kind == "full":
            return {"mode": "full", "reason": detail, "crates": [], "changed": len(files)}
        if kind == "crate":
            seeds.add(detail)
        elif kind == "inert" and not path.endswith(".md"):
            seeds.update(refs(path, crate_dirs))
    crates = sorted(reverse_closure(deps, seeds))
    return {"mode": "affected", "reason": "", "crates": crates, "changed": len(files), "seeds": sorted(seeds),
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
    result = make_plan(changed_files(base, head), json.loads(RULES.read_text()), crate_dirs, deps,
                       full_only=full_only_test_crates(json.loads(LANES.read_text())))
    result["base"] = base
    return result


def rewrite_tokens(tokens: list[str], pl: dict, family: str = "") -> list[str] | None:
    """The command to run, or None to skip it."""
    if pl["mode"] == "full":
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
    return None if out is None else shlex.join(out)


def self_test() -> int:
    rules = json.loads(RULES.read_text())
    dirs = {"crates/a": "a", "crates/b": "b", "crates/c": "c", "crates/d": "d"}
    deps = {"a": set(), "b": {"a"}, "c": {"b"}, "d": set()}
    def plan_for(*files):
        return make_plan(list(files), rules, dirs, deps, lambda path, _dirs: {"b"} if path.startswith("scripts/runs-b") else set())
    assert plan_for("crates/a/src/lib.rs")["crates"] == ["a", "b", "c"]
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
    assert (inert["mode"], inert["crates"]) == ("affected", []), "data no cargo step reads must stay inert"
    poll = ".github/ci/mbp-poll.json"
    only = plan_for(poll)
    assert (only["mode"], only["crates"]) == ("affected", []), "only the MBP poller reads mbp-poll.json, from main"
    assert plan_for(poll, "crates/a/src/lib.rs")["crates"] == ["a", "b", "c"], "a Rust change beside it still closes over dependents"
    assert plan_for(poll, ".github/workflows/ci.yml")["mode"] == "full", "a full trigger beside it still runs everything"
    assert plan_for(poll, ".github/ci/feature-lanes.json")["mode"] == "full"
    named = make_plan([poll], rules, dirs, deps, lambda path, _dirs: {"b"} if path == poll else set())
    assert named["crates"] == ["b", "c"], "a crate that names mbp-poll.json as a literal path is affected"
    assert plan_for(".github/ci/feature-lanes.json")["mode"] == "full", "feature-lanes.json decides which cargo commands run"
    assert plan_for(".github/ci/affected-rules.json")["mode"] == "full"
    assert plan_for(".github/ci/feature-lanes.json", ".github/workflows/ci.yml")["mode"] == "full"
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
    print("self-test ok")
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
    if ns.cmd == "describe":
        pl = json.loads(Path(ns.plan).read_text())
        if ns.crates:
            print(",".join(pl["crates"]))
        elif pl["mode"] == "full":
            print(f"full: {pl['reason'] or 'whole workspace'}")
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
