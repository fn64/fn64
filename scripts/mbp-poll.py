#!/usr/bin/env python3
"""Find MacBook lane branches (origin/mbp/*) that carry work main does not, once per push.

MacBook lanes cannot message the Studio, so a finished branch used to wait for someone to read the lane's thread.
`scan` fetches origin and prints each origin/mbp/* branch whose head differs from the head last reported and whose
commits are not all on origin/main yet (matched by patch-id, or by author time + subject when a landing re-resolved
generated files). The baseline is "not on main and not excluded", never "pushed since the poller started": the first
scan reports every unlanded branch. Reported heads are kept in <git-common-dir>/fn64-mbp-poll/seen.json, so a branch is reported again only after its next push.

  mbp-poll.py scan [--no-fetch]            print `<ref> <sha> <subject>` per new head
  mbp-poll.py watch [--interval SECS]      scan in a loop, one line per new head (for a Monitor)
  mbp-poll.py land <ref>                   worktree + sync-main + land.sh --holder mbp-<lane>-<sha7>
  mbp-poll.py --self-test

A branch is never reported when its name ends in `-diag` or `-hold`, or when `.github/ci/mbp-poll.json` on origin/main
lists it under "exclude" ({"mbp/laneN/name": "why"}); `land` still takes any ref by name.
"""
import argparse
import fcntl
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

PREFIX = "refs/remotes/origin/mbp/"
HOLD_SUFFIXES = ("-diag", "-hold")
EXCLUDE_FILE = ".github/ci/mbp-poll.json"
SCRIPTS = Path(__file__).resolve().parent


def git(repo: Path, *args: str, check: bool = True) -> str:
    done = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True)
    if check and done.returncode != 0:
        raise SystemExit(f"mbp-poll: git {' '.join(args)} failed: {done.stderr.strip()}")
    return done.stdout.strip() if done.returncode == 0 else ""


def state_path(repo: Path) -> Path:
    common = Path(git(repo, "rev-parse", "--path-format=absolute", "--git-common-dir"))
    return common / "fn64-mbp-poll" / "seen.json"


def load_seen(path: Path) -> dict[str, str]:
    return json.loads(path.read_text()) if path.exists() else {}


def save_seen(path: Path, seen: dict[str, str]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(seen, indent=1, sort_keys=True) + "\n")
    os.replace(tmp, path)


def landed_keys(repo: Path) -> set[str]:
    return set(git(repo, "log", "-n", "5000", "--format=%at %s", "origin/main").splitlines())


def carries_unlanded_work(repo: Path, ref: str, landed: set[str]) -> bool:
    """A commit counts as landed when its patch is on main (`git cherry`) or main holds a commit with its author
    time and subject: a rebase keeps both, so a landing whose generated files were re-resolved still matches."""
    if subprocess.run(["git", "-C", str(repo), "merge-base", "--is-ancestor", ref, "origin/main"]).returncode == 0:
        return False
    for line in git(repo, "cherry", "origin/main", ref).splitlines():
        if line.startswith("+") and git(repo, "log", "-1", "--format=%at %s", line.split()[1]) not in landed:
            return True
    return False


def mbp_heads(repo: Path) -> dict[str, str]:
    out = git(repo, "for-each-ref", "--format=%(refname) %(objectname)", PREFIX)
    heads = {}
    for line in out.splitlines():
        name, sha = line.split()
        heads[name.removeprefix("refs/remotes/")] = sha
    return heads


def excluded_refs(repo: Path) -> set[str]:
    text = git(repo, "show", f"origin/main:{EXCLUDE_FILE}", check=False)
    return {f"origin/{name}" for name in json.loads(text).get("exclude", {})} if text else set()


def held(ref: str, excluded: set[str]) -> bool:
    return ref in excluded or ref.endswith(HOLD_SUFFIXES)


def scan(repo: Path, fetch: bool = True) -> list[tuple[str, str, str]]:
    if fetch:
        git(repo, "fetch", "--quiet", "--prune", "origin")
    path = state_path(repo)
    seen = load_seen(path)
    excluded = excluded_refs(repo)
    landed = landed_keys(repo)
    fresh = []
    for ref, sha in sorted(mbp_heads(repo).items()):
        if held(ref, excluded) or seen.get(ref) == sha or not carries_unlanded_work(repo, ref, landed):
            continue
        seen[ref] = sha
        fresh.append((ref, sha, git(repo, "log", "-1", "--format=%s", sha)))
    save_seen(path, seen)
    return fresh


def holder_for(ref: str, sha: str) -> str:
    lane = re.match(r"origin/mbp/(lane\d+)/", ref)
    return f"mbp-{lane.group(1) if lane else 'x'}-{sha[:7]}"


LANE = re.compile(r"origin/mbp/(lane\d+)/")
COMPILING = re.compile(r"^\s*Compiling ")


def lease_intake(repo: Path, ref: str) -> tuple[str, int]:
    """Exclusively lease the intake worktree for the ref's lane, else the spare. The flock dies with this process."""
    lane = LANE.match(ref)
    lease_dir = state_path(repo).parent
    lease_dir.mkdir(parents=True, exist_ok=True)
    for name in dict.fromkeys([lane.group(1) if lane else "spare", "spare"]):
        fd = os.open(lease_dir / f"lease-{name}.lock", os.O_CREAT | os.O_RDWR, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            os.close(fd)
            continue
        return name, fd
    raise SystemExit("mbp-poll: every intake worktree for this lane is leased; retry when a landing finishes")


def prepare_intake(repo: Path, name: str, ref: str) -> Path:
    """Point the lane's persistent intake worktree at the exact incoming sha on a fresh local branch.

    The worktree path, hence its cargo target dir (docs/PIPELINE.md build root), outlives the branch, so each intake
    after the first builds warm. A dirty worktree is refused, never cleaned."""
    full = f"origin/{ref.removeprefix('origin/')}"
    sha = git(repo, "rev-parse", full)
    branch = full.removeprefix("origin/")
    tree = repo.parent / f"mbp-intake-{name}"
    if not tree.exists():
        git(repo, "worktree", "add", "-q", "--detach", str(tree), sha)
    dirty = git(tree, "status", "--porcelain")
    if dirty:
        raise SystemExit(f"mbp-poll: {tree} is not clean; resolve it by hand, then retry:\n{dirty}")
    previous = git(tree, "symbolic-ref", "-q", "--short", "HEAD", check=False)
    git(tree, "switch", "-q", "-C", branch, sha)
    if previous and previous != branch and "+" not in git(repo, "cherry", "origin/main", previous, check=False).split():
        git(repo, "branch", "-D", previous, check=False)
    return tree


def land(repo: Path, ref: str) -> int:
    full = f"origin/{ref.removeprefix('origin/')}"
    sha = git(repo, "rev-parse", full)
    name, lease = lease_intake(repo, full)
    try:
        tree = prepare_intake(repo, name, full)
        started = time.monotonic()
        sync = subprocess.run([str(SCRIPTS / "sync-main.sh")], cwd=tree)
        if sync.returncode != 0:
            print(f"mbp-poll: sync-main failed in {tree}; resolve there, then run scripts/land.sh --holder {holder_for(full, sha)}")
            return sync.returncode
        gate = subprocess.Popen(["scripts/land.sh", "--holder", holder_for(full, sha)], cwd=tree,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
        compiled = 0
        for line in gate.stdout:
            compiled += bool(COMPILING.match(line))
            sys.stdout.write(line)
        code = gate.wait()
        print(f"mbp-poll: intake {tree.name}: {compiled} Compiling lines, {time.monotonic() - started:.0f}s, exit {code}")
        return code
    finally:
        os.close(lease)


def self_test() -> None:
    def run(cwd: Path, *args: str) -> str:
        env = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t", "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t"}
        done = subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True, env=env)
        assert done.returncode == 0, f"git {args}: {done.stderr}"
        return done.stdout.strip()

    def commit(cwd: Path, name: str) -> str:
        (cwd / name).write_text(name)
        run(cwd, "add", name)
        run(cwd, "commit", "-qm", f"add {name}")
        return run(cwd, "rev-parse", "HEAD")

    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        run(root, "init", "-q", "--bare", "-b", "main", "origin.git")
        work = root / "work"
        run(root, "clone", "-q", "origin.git", "work")
        commit(work, "base")
        run(work, "push", "-q", "origin", "HEAD:main")
        studio = root / "studio"
        run(root, "clone", "-q", "origin.git", "studio")

        def push_branch(name: str, files: list[str]) -> str:
            run(work, "fetch", "-q")
            run(work, "checkout", "-q", "-B", name, "origin/main")
            sha = ""
            for f in files:
                sha = commit(work, f)
            run(work, "push", "-q", "-f", "origin", f"{name}:{name}")
            return sha

        first = push_branch("mbp/lane1/a", ["a1"])
        push_branch("other/lane/b", ["b1"])
        assert [r[:2] for r in scan(studio)] == [("origin/mbp/lane1/a", first)], "new mbp head reported, non-mbp ignored"
        assert scan(studio) == [], "same head is not reported twice"
        second = push_branch("mbp/lane1/a", ["a1", "a2"])
        assert [r[:2] for r in scan(studio)] == [("origin/mbp/lane1/a", second)], "a new push is reported again"

        run(work, "checkout", "-q", "main")
        run(work, "cherry-pick", "origin/mbp/lane1/a~1", "origin/mbp/lane1/a")
        run(work, "push", "-q", "origin", "main")
        third = push_branch("mbp/lane1/a", ["a3"])
        assert [r[:2] for r in scan(studio)] == [("origin/mbp/lane1/a", third)], "partly landed branch still reported"
        run(work, "checkout", "-q", "main")
        run(work, "pull", "-q", "--ff-only", "origin", "main")
        run(work, "cherry-pick", "origin/mbp/lane1/a")
        run(work, "push", "-q", "origin", "main")
        assert scan(studio) == [], "a branch whose patches are all on main is not reported"

        early = push_branch("mbp/lane2/c", ["c1"])
        assert [r[:2] for r in scan(studio)] == [("origin/mbp/lane2/c", early)], "a head pushed before any scan is reported"
        later = push_branch("mbp/lane2/c", ["c1", "c2"])
        assert [r[:2] for r in scan(studio)] == [("origin/mbp/lane2/c", later)], "the next push is reported again"

        branch_head = push_branch("mbp/lane4/resolved", ["r1"])
        run(work, "checkout", "-q", "main")
        run(work, "pull", "-q", "--ff-only", "origin", "main")
        run(work, "cherry-pick", branch_head)
        (work / "generated").write_text("re-resolved")
        run(work, "add", "generated")
        run(work, "commit", "-q", "--amend", "--no-edit")
        run(work, "push", "-q", "origin", "main")
        assert scan(studio) == [], "a landing with a different patch-id but the same author time and subject is landed"
        push_branch("mbp/lane3/probe-diag", ["d1"])
        assert scan(studio) == [], "a -diag branch is never reported"
        push_branch("mbp/lane3/stack", ["s1"])
        run(work, "checkout", "-q", "main")
        run(work, "pull", "-q", "--ff-only", "origin", "main")
        (work / ".github/ci").mkdir(parents=True)
        (work / EXCLUDE_FILE).write_text(json.dumps({"exclude": {"mbp/lane3/stack": "lands as a stack"}}))
        run(work, "add", EXCLUDE_FILE)
        run(work, "commit", "-qm", "exclude")
        run(work, "push", "-q", "origin", "main")
        assert scan(studio) == [], "a branch listed in the exclude file is never reported"
        assert holder_for("origin/mbp/lane2/c", later) == f"mbp-lane2-{later[:7]}"
        sha_a = git(studio, "rev-parse", "origin/mbp/lane2/c")
        sha_b = git(studio, "rev-parse", "origin/mbp/lane1/a")
        name, lease = lease_intake(studio, "origin/mbp/lane2/c")
        assert name == "lane2", "a lane leases its own intake worktree"
        other, spare_lease = lease_intake(studio, "origin/mbp/lane2/c2")
        assert other == "spare", "a second intake for a leased lane takes the spare"
        try:
            lease_intake(studio, "origin/mbp/lane2/c3")
            raise AssertionError("no free intake worktree must be refused")
        except SystemExit:
            pass
        os.close(spare_lease)
        os.close(lease)
        tree = prepare_intake(studio, "lane2", "origin/mbp/lane2/c")
        assert git(tree, "rev-parse", "HEAD") == sha_a and git(tree, "branch", "--show-current") == "mbp/lane2/c"
        (studio / ".git" / "info" / "exclude").write_text("target-marker\n")
        (tree / "target-marker").write_text("warm")
        again = prepare_intake(studio, "lane2", "origin/mbp/lane1/a")
        assert again == tree, "the second intake reuses the same worktree path"
        assert git(tree, "rev-parse", "HEAD") == sha_b and git(tree, "branch", "--show-current") == "mbp/lane1/a"
        assert (tree / "target-marker").exists(), "untracked build state survives an intake"
        (tree / "target-marker").unlink()
        (tree / "a1").write_text("dirty")
        try:
            prepare_intake(studio, "lane2", "origin/mbp/lane2/c")
            raise AssertionError("a dirty intake worktree must be refused")
        except SystemExit as err:
            assert "not clean" in str(err)
    print("mbp-poll self-test: ok")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--self-test", action="store_true")
    sub = ap.add_subparsers(dest="cmd")
    s = sub.add_parser("scan")
    s.add_argument("--no-fetch", action="store_true")
    w = sub.add_parser("watch")
    w.add_argument("--interval", type=int, default=120)
    l = sub.add_parser("land")
    l.add_argument("ref")
    args = ap.parse_args()
    if args.self_test:
        self_test()
        return 0
    repo = Path(git(Path.cwd(), "rev-parse", "--show-toplevel"))
    if args.cmd == "scan":
        for ref, sha, subject in scan(repo, not args.no_fetch):
            print(f"{ref} {sha[:12]} {subject}")
    elif args.cmd == "watch":
        while True:
            for ref, sha, subject in scan(repo):
                print(f"{ref} {sha[:12]} {subject}", flush=True)
            time.sleep(args.interval)
    elif args.cmd == "land":
        return land(repo, args.ref)
    else:
        ap.print_help()
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
