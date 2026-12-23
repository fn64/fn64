"""Run the fetched main's screen on committed revisions, leaving the lane alone."""
import os
import sys

if __name__ == "__main__" and not sys.flags.isolated:
    if sys.argv[0] == "-":
        sys.exit("pipe the launcher into python3 -I -S -")
    os.execv(sys.executable, [sys.executable, "-I", "-S", "-B", *sys.argv])

import argparse
from pathlib import Path
import signal
import subprocess
import tempfile


def git(*args):
    return subprocess.check_output(["git", "-c", "core.hooksPath=/dev/null", *args],
                                   text=True, start_new_session=True).strip()


def main() -> int:
    for name in list(os.environ):
        if name.startswith(("GIT_", "PYTHON")):
            del os.environ[name]
    os.environ["GIT_NO_REPLACE_OBJECTS"] = "1"
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--base", help="comparison base for a historical benchmark")
    parser.add_argument("--head", default="HEAD")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--benchmark", action="store_true")
    mode.add_argument("--window-hours", choices=("12", "24"))
    args = parser.parse_args()
    git("fetch", "-q", "origin", "+refs/heads/main:refs/remotes/origin/main")
    base = git("rev-parse", "--verify", "refs/remotes/origin/main^{commit}")
    head = git("rev-parse", "--verify", "--end-of-options", args.head + "^{commit}")
    comparison = git("rev-parse", "--verify", "--end-of-options", args.base + "^{commit}") if args.base else base
    if not args.benchmark and comparison != base:
        parser.error("screen base must be fetched main")
    if git("status", "--porcelain"):
        print("screening committed files only, ignoring local edits", file=sys.stderr)
    home = Path.home() / ".local/state/pm/fn64-corpus-audit/runtime-screen"
    home.mkdir(parents=True, mode=0o700, exist_ok=True)
    if home.is_symlink() or home.stat().st_uid != os.geteuid() or home.stat().st_mode & 0o077:
        sys.exit("runtime-screen must be private")
    stopping = 0
    runner = None

    def stop_runner():
        if runner is not None and runner.returncode is None:
            try:
                os.killpg(runner.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass

    def stop(sig, frame):
        nonlocal stopping
        if not stopping:
            stopping = sig
            stop_runner()

    signal.signal(signal.SIGINT, stop)
    signal.signal(signal.SIGTERM, stop)
    if signal.getsignal(signal.SIGHUP) != signal.SIG_IGN:
        signal.signal(signal.SIGHUP, stop)
    root = tempfile.mkdtemp(dir=home, prefix="runner-")
    git("worktree", "add", "-q", "--detach", root, base)
    try:
        flags = ["--benchmark"] if args.benchmark else []
        if args.window_hours:
            flags = ["--window-hours", args.window_hours]
        boot = "import sys; sys.path.append('scripts'); import runtime_run; sys.exit(runtime_run.main())"
        if stopping:
            return 128 + stopping
        runner = subprocess.Popen([sys.executable, "-I", "-S", "-B", "-c", boot,
                                   "--base", comparison, "--head", head, *flags], cwd=root, start_new_session=True)
        # A stop can arrive while Popen is creating the private process group.
        if stopping:
            stop_runner()
        status = runner.wait()
        return 128 + stopping if stopping else status
    finally:
        git("worktree", "remove", "--force", root)


if __name__ == "__main__":
    sys.exit(main())
