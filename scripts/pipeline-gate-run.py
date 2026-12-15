#!/usr/bin/env python3
"""Run a gate command in its own process group, with a pidfile and a signal post-mortem.

    pipeline-gate-run.py --holder NAME -- COMMAND...
    pipeline-gate-run.py --self-test

Lanes share one host, and `pkill -f scripts/local-gate.sh` from one lane kills every
other lane's gate. This wrapper makes a gate killable by its owner alone and a kill
legible:

* The gate runs in a new process group. Its pgid is the first line of
  `<git-common-dir>/fn64-gate-runs/<holder>.pid`, so the owner stops exactly its own
  gate with `kill -TERM -- -"$(head -1 <that file>)"`. Never `pkill -f` a shared name.
* A SIGINT/SIGTERM/SIGHUP sent to this process is forwarded to the group (SIGKILL after
  a grace period), and the exit is reported as a signal stop, not a test failure.
* If the gate exits by a signal this process never received, or with a 128+N status,
  someone signalled the gate directly (a `pkill`, an OOM kill, a timeout); that is
  logged so it is not mistaken for a failing test.

The run also exports FN64_GATE_TIMINGS=<same dir>/<holder>.timings.jsonl, emptied at
start and kept after exit, for scripts/gate-timings.py's per-step records.

Nested use is a pass-through (FN64_GATE_RUN is set for the child), so land.sh ->
local-gate.sh yields one pidfile, owned by the outermost run. POSIX only: the local
gate is a macOS/Linux host tool.
"""
import hashlib
import json
import os
import re
import shlex
import signal
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

NESTED_ENV = "FN64_GATE_RUN"
TIMINGS_ENV = "FN64_GATE_TIMINGS"
GRACE_SECONDS = 15
FORWARDED = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)


def log(msg):
    print(f"[gate-run] {msg}", file=sys.stderr, flush=True)


def runs_dir(cwd):
    common = subprocess.run(
        ["git", "rev-parse", "--git-common-dir"], cwd=cwd, capture_output=True, text=True, check=True
    ).stdout.strip()
    return (Path(cwd) / common).resolve() / "fn64-gate-runs"


def pidfile_path(directory, holder):
    return Path(directory) / (re.sub(r"[^A-Za-z0-9._-]", "_", holder) + ".pid")


def timings_path(directory, holder):
    """Beside the pidfile; a holder the pidfile name had to rewrite gets a hash suffix, so
    `feat/a` and `feat_a` never share (and truncate) one timings file."""
    stem = pidfile_path(directory, holder).stem
    if stem != holder:
        stem += "-" + hashlib.sha1(holder.encode()).hexdigest()[:8]
    return Path(directory) / (stem + ".timings.jsonl")


def group_alive(pgid):
    try:
        os.killpg(pgid, 0)
        return True
    except (ProcessLookupError, PermissionError):
        # macOS reports EPERM, not ESRCH, for a group whose only members are zombies.
        return False


def sig_name(num):
    try:
        return signal.Signals(num).name
    except ValueError:
        return f"signal {num}"


def run(holder, command, directory):
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    pidfile = pidfile_path(directory, holder)
    if pidfile.exists():
        try:
            old = int(pidfile.read_text().splitlines()[0])
            if group_alive(old):
                log(f"holder {holder!r} already has a live gate (pgid {old}); this run replaces its pidfile")
        except (ValueError, IndexError, OSError):
            pass

    received = []
    child = None

    def forward(signum, _frame):
        received.append(signum)
        if child is not None:
            try:
                os.killpg(child.pid, signum)
            except (ProcessLookupError, PermissionError):
                pass

    previous = {s: signal.signal(s, forward) for s in FORWARDED}
    timings = timings_path(directory, holder)
    try:
        if timings.exists() and not timings.is_file():
            raise OSError("not a regular file")
        timings.write_text("")
    except OSError as e:
        log(f"step timings disabled: cannot reset {timings}: {e}")
    env = dict(os.environ, **{NESTED_ENV: holder, TIMINGS_ENV: str(timings)})
    child = subprocess.Popen(command, env=env, process_group=0)
    started = datetime.now(timezone.utc).isoformat(timespec="seconds")
    pidfile.write_text(f"{child.pid}\nsupervisor={os.getpid()}\nstarted={started}\ncommand={' '.join(command)}\n")

    deadline = None
    while True:
        try:
            rc = child.wait(timeout=1)
            break
        except subprocess.TimeoutExpired:
            if received and deadline is None:
                deadline = time.monotonic() + GRACE_SECONDS
            if deadline is not None and time.monotonic() > deadline:
                log(f"gate group ignored {sig_name(received[0])} for {GRACE_SECONDS}s; sending SIGKILL")
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
                deadline = float("inf")
    for s, h in previous.items():
        signal.signal(s, h)
    # The group leader is gone, but forward-killed grandchildren may linger; a normal
    # exit leaves none that matter, a signal stop must not leave a half-dead gate.
    if rc < 0 or received:
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
    try:
        if pidfile.read_text().splitlines()[0] == str(child.pid):
            pidfile.unlink()
    except (OSError, IndexError):
        pass

    if received:
        log(
            f"holder {holder!r}: stopped by {sig_name(received[0])} delivered to the gate supervisor "
            f"(pid {os.getpid()}): someone ran kill/pkill or pressed Ctrl-C. Not a test failure."
        )
        return 128 + received[0]
    if rc < 0:
        log(
            f"holder {holder!r}: the gate was killed by {sig_name(-rc)} sent directly to it (pgid {child.pid}), "
            f"not through this supervisor: an external kill/pkill/OOM, not a test failure."
        )
        return 128 - rc
    if rc > 128:
        log(
            f"holder {holder!r}: gate exited {rc} (= 128 + {sig_name(rc - 128)}): a process inside it was "
            f"likely killed by that signal (external kill, or a crashing step); check the log above."
        )
    return rc


def self_test():
    with tempfile.TemporaryDirectory() as tmp:
        d = Path(tmp)
        me = [sys.executable, os.path.abspath(__file__)]

        def start(holder, shell):
            env = {k: v for k, v in os.environ.items() if k != NESTED_ENV}
            return subprocess.Popen(
                me + ["--holder", holder, "--runs-dir", str(d), "--", "bash", "-c", shell],
                env=env, stderr=subprocess.PIPE, text=True,
            )

        def wait_pidfile(holder):
            p = pidfile_path(d, holder)
            for _ in range(100):
                if p.exists() and p.read_text().endswith("\n") and "command=" in p.read_text():
                    return int(p.read_text().splitlines()[0])
                time.sleep(0.05)
            raise AssertionError("pidfile never appeared")

        seen = shlex.quote(str(d / "seen"))
        p = start("ok/lane", f'echo "$FN64_GATE_TIMINGS" > {seen}; exit 7')
        assert p.wait(10) == 7 and not pidfile_path(d, "ok/lane").exists()
        assert (d / "seen").read_text().strip() == str(timings_path(d, "ok/lane"))
        assert timings_path(d, "ok/lane").exists()
        assert timings_path(d, "ok_lane").name == "ok_lane.timings.jsonl"
        assert timings_path(d, "ok/lane").name.startswith("ok_lane-")
        assert pidfile_path(d, "ok/lane").name == "ok_lane.pid"

        p = start("a", "sleep 30")
        pgid = wait_pidfile("a")
        assert pgid != os.getpgid(0) and pgid == os.getpgid(pgid)
        os.killpg(pgid, signal.SIGTERM)
        err = p.communicate(10)[1]
        assert p.returncode == 128 + signal.SIGTERM and "sent directly to it" in err, (p.returncode, err)
        assert not pidfile_path(d, "a").exists() and not group_alive(pgid)

        p = start("b", "sleep 30")
        pgid = wait_pidfile("b")
        p.send_signal(signal.SIGTERM)
        err = p.communicate(10)[1]
        assert p.returncode == 128 + signal.SIGTERM and "delivered to the gate supervisor" in err, (p.returncode, err)
        assert not group_alive(pgid) and not pidfile_path(d, "b").exists()

        other = start("c", "sleep 30")
        pgid_c = wait_pidfile("c")
        p = start("d", "sleep 0.3; kill -TERM $$")
        assert p.wait(10) == 128 + signal.SIGTERM
        assert group_alive(pgid_c), "killing gate d must not touch gate c"
        os.killpg(pgid_c, signal.SIGKILL)
        other.communicate(10)

        env = dict(os.environ, **{NESTED_ENV: "outer"})
        r = subprocess.run(me + ["--holder", "n", "--runs-dir", str(d), "--", "bash", "-c", "exit 3"], env=env)
        assert r.returncode == 3 and not pidfile_path(d, "n").exists()
    print("pipeline-gate-run self-test ok")
    return 0


def main(argv):
    if argv == ["--self-test"]:
        return self_test()
    holder = directory = None
    args = list(argv)
    while args and args[0] != "--":
        flag = args.pop(0)
        if flag == "--holder":
            holder = args.pop(0)
        elif flag == "--runs-dir":
            directory = args.pop(0)
        else:
            sys.exit(f"pipeline-gate-run: unknown argument {flag!r}")
    command = args[1:]
    if not holder or not command:
        sys.exit("usage: pipeline-gate-run.py --holder NAME -- COMMAND... | --self-test")
    if os.environ.get(NESTED_ENV):
        os.execvp(command[0], command)
    return run(holder, command, directory or runs_dir(os.getcwd()))


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
