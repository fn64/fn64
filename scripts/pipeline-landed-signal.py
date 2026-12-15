#!/usr/bin/env python3
"""Post-land signal for land.sh: tell every lane that main moved, and to what.

    pipeline-landed-signal.py --key KEY --holder NAME      after a successful landing
    pipeline-landed-signal.py --self-test

Appends one JSON line to $FN64_LANDINGS_LOG (default ~/.local/state/pm/fn64-main-landings.jsonl):
{sha, main, time, holder, subject}: sha is the landed commit on main, subject its subject, main
origin/main when the signal was written (a later landing may already be on top). Rewrites $FN64_MAIN_HEAD (default ~/.local/state/pm/fn64-main-head)
with origin/main's sha, atomically, and only forward: an older sha never replaces a newer one.
Lanes read these (scripts/sync-main.sh, docs/PIPELINE.md "Stay on the latest landing") to
gate and measure on the latest landing. A failure here is reported and never fails the landing.
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

STATE = Path.home() / ".local" / "state" / "pm"
LOG = Path(os.environ.get("FN64_LANDINGS_LOG", STATE / "fn64-main-landings.jsonl"))
HEAD = Path(os.environ.get("FN64_MAIN_HEAD", STATE / "fn64-main-head"))


def git(*args: str, cwd: str | None = None) -> str:
    return subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True, check=True).stdout.strip()


def result_for(key: str, cwd: str | None = None) -> dict:
    common = git("rev-parse", "--path-format=absolute", "--git-common-dir", cwd=cwd)
    return json.loads((Path(common) / "fn64-land-train" / "results" / f"{key}.json").read_text())


def is_ancestor(old: str, new: str, cwd: str | None = None) -> bool:
    return subprocess.run(["git", "merge-base", "--is-ancestor", old, new], cwd=cwd).returncode == 0


def write_head(path: Path, sha: str, cwd: str | None = None) -> None:
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    try:
        current = path.read_text().strip()
    except OSError:
        current = ""
    if current and current != sha and is_ancestor(sha, current, cwd):
        return  # a later landing already wrote a newer head
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.")
    with os.fdopen(fd, "w") as handle:
        handle.write(sha + "\n")
    os.replace(tmp, path)


def append_landing(path: Path, record: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    line = (json.dumps(record, sort_keys=True) + "\n").encode()
    fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
    try:
        os.write(fd, line)  # one write on O_APPEND: lines from concurrent landings never interleave
    finally:
        os.close(fd)


def signal_landed(key: str, holder: str, cwd: str | None = None) -> dict:
    done = result_for(key, cwd)
    if done.get("status") != "landed":
        raise SystemExit(f"{key} has no landed result")
    git("fetch", "-q", "--no-write-fetch-head", "origin", "+refs/heads/main:refs/remotes/origin/main", cwd=cwd)
    main = git("rev-parse", "refs/remotes/origin/main", cwd=cwd)
    landed = done.get("commit") or done.get("main") or main
    subject = git("log", "-1", "--format=%s", landed, cwd=cwd)
    record = {"sha": landed, "main": main, "time": int(time.time()), "holder": holder, "subject": subject}
    append_landing(LOG, record)
    write_head(HEAD, main, cwd)
    return record


def self_test() -> int:
    global LOG, HEAD
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        env = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t", "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t"}
        def sh(*cmd, cwd=root):
            return subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, check=True).stdout.strip()
        sh("git", "init", "-q", "--bare", "-b", "main", str(root / "o.git"))
        sh("git", "clone", "-q", str(root / "o.git"), str(root / "w"))
        w = root / "w"
        sh("git", "checkout", "-q", "-b", "main", cwd=w)
        for n in ("a", "b"):
            (w / n).write_text(n)
            sh("git", "add", n, cwd=w); sh("git", "commit", "-q", "-m", f"commit {n}", cwd=w)
        sh("git", "push", "-q", "origin", "main", cwd=w)
        first, second = sh("git", "rev-parse", "HEAD~1", cwd=w), sh("git", "rev-parse", "HEAD", cwd=w)
        results = w / ".git" / "fn64-land-train" / "results"
        results.mkdir(parents=True)
        (results / "k1.json").write_text(json.dumps({"status": "landed", "holder": "lane", "commit": second, "main": second}))
        (results / "k2.json").write_text(json.dumps({"status": "ejected", "holder": "lane"}))
        LOG, HEAD = root / "state" / "landings.jsonl", root / "state" / "head"
        rec = signal_landed("k1", "lane", str(w))
        assert rec["sha"] == second and rec["main"] == second and rec["subject"] == "commit b" and rec["holder"] == "lane", rec
        lines = LOG.read_text().splitlines()
        assert len(lines) == 1 and json.loads(lines[0])["sha"] == second
        assert HEAD.read_text().strip() == second
        assert oct(LOG.stat().st_mode & 0o777) == "0o600", oct(LOG.stat().st_mode)
        write_head(HEAD, first, str(w))
        assert HEAD.read_text().strip() == second, "an older sha replaced a newer head"
        signal_landed("k1", "lane", str(w))
        assert len(LOG.read_text().splitlines()) == 2
        try:
            signal_landed("k2", "lane", str(w))
        except SystemExit:
            pass
        else:
            raise AssertionError("an ejected result was signalled as landed")
    print("pipeline-landed-signal self-test ok")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--key")
    parser.add_argument("--holder", default="")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.key:
        parser.error("--key is required")
    try:
        record = signal_landed(args.key, args.holder)
    except (OSError, ValueError, subprocess.CalledProcessError, SystemExit) as error:
        print(f"land: could not write the post-land signal: {error}", file=sys.stderr)
        return 1
    print(f"land: signalled main {record['sha'][:12]} to {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
