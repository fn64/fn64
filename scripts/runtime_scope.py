"""Execution risk is separate from the Cargo reverse dependency closure."""
from __future__ import annotations

import argparse
from pathlib import PurePosixPath
import subprocess


def affects_execution(path: str) -> bool:
    p = PurePosixPath(path)
    if p.suffix == ".md" and (len(p.parts) == 1 or p.parts[0] in {"docs", "keel"}):
        return False
    if p.is_relative_to("crates/fn64-ui/src"):
        # Scene hooks and settings can select GuestSimulation. Keep new
        # modules in scope until their boundary has been checked.
        return str(p.relative_to("crates/fn64-ui/src")) not in {
            "input_visualizer.rs", "lib.rs", "library.rs", "model.rs", "overlay.rs",
            "rom_linker.rs", "winit_input.rs", "couch/cover.rs", "couch/drawer.rs",
            "couch/home.rs", "couch/layout.rs", "couch/logo.rs", "couch/mod.rs",
            "couch/model.rs", "couch/theme.rs", "couch/ui.rs", "couch/ui/tests.rs",
            "couch/widgets.rs",
        }
    return path not in {
        "crates/fn64-shell/src/hud_anchor.rs",
        "crates/fn64-shell/src/couch_dock.rs",
    }


def git(*args: str) -> bytes:
    return subprocess.check_output(["git", *args])


def commit(ref: str) -> str:
    return git("rev-parse", "--verify", "--end-of-options", f"{ref}^{{commit}}").decode().strip()


def runtime_commits(base: str, head: str) -> list[str]:
    # Inspect each commit including both ends of renames. A later revert must
    # not hide a runtime change in a batch. Compare merges to their first parent.
    commits = git("rev-list", f"{base}..{head}").decode().splitlines()
    result = []
    for sha in commits:
        paths = git("diff-tree", "-r", "--root", "--diff-merges=first-parent",
                    "--no-commit-id", "--no-renames", "--name-only", "-z", sha)
        if any(affects_execution(p.decode(errors="surrogateescape")) for p in paths.split(b"\0") if p):
            result.append(sha)
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", default="refs/remotes/origin/main")
    parser.add_argument("--head", default="HEAD")
    args = parser.parse_args()
    changes = runtime_commits(commit(args.base), commit(args.head))
    print(f"runtime: {len(changes)}" if changes else "skip")
