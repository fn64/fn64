"""Execution risk is separate from the Cargo reverse dependency closure."""
from __future__ import annotations

import argparse
from functools import cache
import hashlib
from pathlib import PurePosixPath
import subprocess


# fn64-ui is host-neutral. Limit exemptions to view code, never command
# models, module wiring, input adapters, settings or the shell itself.
PRESENTATION = {
    "input_visualizer.rs": "read-only controller painting",
    "couch/cover.rs": "placeholder art",
    "couch/layout.rs": "window partitioning in physical pixels",
    "couch/logo.rs": "logomark geometry",
    "couch/theme.rs": "palette and egui style",
    "couch/widgets.rs": "painted controls",
    "couch/ui/tests.rs": "view tests only",
}


def affects_execution(path: str) -> bool:
    p = PurePosixPath(path)
    # Repository prose and planning notes. Config and generated inputs stay in scope.
    if path in {"AGENTS.md", "CONTRIBUTING.md", "README.md"}:
        return False
    if p.suffix == ".md" and p.parts[0] in {"docs", "keel"}:
        return False
    # Tool documentation, static report and standalone test modules are never loaded.
    if path in {"tools/stage-d/README.md", "tools/corpus-ledger/README.md",
                "tools/corpus-ledger/dashboard.html", "scripts/test-probe-at-main.py",
                "scripts/test-pipeline-slot-jobs.py", "scripts/test-pipeline-build-root.py"}:
        return False
    if str(p.parent) in {"tools/stage-d", "tools/corpus-ledger"} and p.match("test_*.py"):
        return False
    if str(p.parent) == "scripts" and p.match("test_runtime_*.py"):
        return False
    if path.startswith("crates/fn64-ui/src/"):
        return path.removeprefix("crates/fn64-ui/src/") not in PRESENTATION
    return True


def git(*args: str) -> bytes:
    return subprocess.check_output(["git", *args])


def commit(ref: str) -> str:
    return git("rev-parse", "--verify", "--end-of-options", f"{ref}^{{commit}}").decode().strip()


def scoped(path: bytes) -> bool:
    return affects_execution(path.decode(errors="surrogateescape"))


def tree(sha: str) -> dict[bytes, bytes]:
    entries = {}
    for row in git("ls-tree", "-rz", "--full-tree", sha).split(b"\0"):
        if row:
            meta, path = row.split(b"\t", 1)
            if scoped(path):
                mode, _, oid = meta.split()
                entries[path] = mode + b" " + oid
    return entries


@cache
def content(sha: str) -> str:
    return hashlib.sha256(b"".join(meta + b"\t" + path + b"\0" for path, meta in tree(sha).items())).hexdigest()


def restored_main(base: str, head: str) -> str | None:
    """Walk first-parent raw changes backwards, checking any match against the actual tree."""
    wanted, current = tree(head), tree(base)
    different = {k for k in wanted.keys() | current.keys() if wanted.get(k) != current.get(k)}
    if not different:
        return None
    log = git("log", "--first-parent", "--diff-merges=first-parent", "--format=%H",
              "--raw", "--no-renames", "--no-abbrev", "-z", base)
    parts = iter(log.split(b"\0"))
    for entry in parts:
        if not entry:
            continue
        if not entry.lstrip(b"\n").startswith(b":"):
            if not different and tree(entry.decode()) == wanted:
                return entry.decode()
            continue
        path = next(parts)
        if scoped(path):
            mode, _, oid, _, _ = entry.strip()[1:].split()
            old = None if mode == b"000000" else mode + b" " + oid
            if wanted.get(path) == old:
                different.discard(path)
            else:
                different.add(path)
    return None


def runtime_commits(base: str, head: str) -> list[str]:
    # Compare from the fork, so a stale docs lane excludes new main work.
    # After an ours merge the fork is main itself, exposing the discarded work.
    commits = git("rev-list", f"{base}..{head}").decode().splitlines()
    result = []
    for sha in commits:
        paths = git("diff-tree", "-r", "--root", "--diff-merges=first-parent",
                    "--no-commit-id", "--no-renames", "--name-only", "-z", sha)
        if any(scoped(p) for p in paths.split(b"\0") if p):
            result.append(sha)
    if not result and commits:
        paths = git("diff", "--name-only", "-z", "--no-renames", f"{base}...{head}")
        if any(scoped(p) for p in paths.split(b"\0") if p):
            result.append(head)
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", default="refs/remotes/origin/main")
    parser.add_argument("--head", default="HEAD")
    args = parser.parse_args()
    changes = runtime_commits(commit(args.base), commit(args.head))
    print(f"runtime: {len(changes)}" if changes else "skip")
