#!/usr/bin/env python3
"""Fail when a cargo build that just ran would rebuild anything if run again.

Usage: check-fresh-build.py -- cargo <subcommand> [args...]

Run it right after a build with the same command, profile and environment. Every
workspace artifact must then report `fresh`. One that does not has a build script whose
rerun inputs never settle (a `rerun-if-changed` path that does not exist is the usual
cause: Cargo treats it as changed on every build), so every gate pays for it again.
"""
import json
import subprocess
import sys


class Malformed(Exception):
    pass


def stale(lines, members):
    """Workspace artifacts that rebuilt. Raises Malformed unless every line is a cargo JSON
    message, every compiler-artifact says whether it was fresh, and at least one artifact
    belongs to the workspace: an empty or unreadable stream proves nothing."""
    out, seen = set(), 0
    for line in lines:
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            raise Malformed(f"not a cargo JSON message: {line[:120]!r}")
        if msg.get("reason") != "compiler-artifact":
            continue
        fresh = msg.get("fresh")
        if not isinstance(fresh, bool):
            raise Malformed(f"compiler-artifact without a boolean fresh: {line[:120]!r}")
        pkg = msg.get("package_id")
        if pkg not in members:
            continue
        seen += 1
        if not fresh:
            out.add(f"{pkg} ({msg.get('target', {}).get('name') or '?'})")
    if not seen:
        raise Malformed("no workspace compiler-artifact in the build output")
    return sorted(out)


def workspace_members():
    meta = json.loads(subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version=1"],
        check=True, capture_output=True, text=True).stdout)
    return set(meta["workspace_members"])


def rejects(lines, members):
    try:
        stale(lines, members)
    except Malformed:
        return True
    return False


def self_test():
    a = "path+file:///w/a+b/crates/a#0.1.0"
    members = {a}
    def art(pkg, fresh, name):
        return json.dumps({"reason": "compiler-artifact", "fresh": fresh, "package_id": pkg, "target": {"name": name}})
    fresh_a = art(a, True, "a")
    lines = [
        fresh_a,
        art(a, False, "build-script-build"),
        art("registry+https://x#dep@1.0.0", False, "dep"),
        json.dumps({"reason": "build-finished", "success": True}),
    ]
    assert stale(lines, members) == [f"{a} (build-script-build)"]
    assert stale([fresh_a] + lines[2:], members) == []
    assert rejects([], members)
    assert rejects(lines[2:], members)
    assert rejects([fresh_a, "not json"], members)
    assert rejects([json.dumps({"reason": "compiler-artifact", "package_id": a})], members)
    print("check-fresh-build self-test ok")
    return 0


def main(argv):
    if argv == ["--self-test"]:
        return self_test()
    if len(argv) < 2 or argv[0] != "--" or argv[1] != "cargo":
        raise SystemExit(__doc__)
    cmd = argv[1:] + ["--message-format=json"]
    run = subprocess.run(cmd, capture_output=True, text=True)
    code = run.returncode
    if code != 0:
        sys.stderr.write(run.stderr)
        # A signal death is -N here; report it as the shell would (128+N), not as N mod 256.
        if code < 0:
            code = 128 - code
        print(f"check-fresh-build: {' '.join(cmd)} failed ({code})", file=sys.stderr)
        return code
    try:
        bad = stale(run.stdout.splitlines(), workspace_members())
    except Malformed as err:
        print(f"check-fresh-build: {err}", file=sys.stderr)
        return 1
    if bad:
        print("check-fresh-build: these rebuilt on a second identical build; a build script's "
              "rerun inputs never settle (often a rerun-if-changed path that does not exist):",
              file=sys.stderr)
        for b in bad:
            print(f"  {b}", file=sys.stderr)
        return 1
    print("check-fresh-build: second build compiled nothing")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
