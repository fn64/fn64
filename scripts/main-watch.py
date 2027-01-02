#!/usr/bin/env python3
"""Post-land full gate on main: find the landing that turned main red, revert it, tell its lane.

    main-watch.py loop [--interval S]   gate each new origin/main head, forever (one watcher)
    main-watch.py once                  one pass of the loop
    main-watch.py alive                 exit 0 while a loop runs and keeps completing passes
    main-watch.py reverts --holder H    print reverts of H's landings not yet shown to H
    main-watch.py status
    main-watch.py --self-test

Landings may pass an affected-scope gate, so the full gate runs after the push. The watcher
runs the full `scripts/local-gate.sh` on the newest origin/main head in its own worktree,
<git-common-dir>/fn64-main-watch/main-watch-wt. Heads that land during a run are not gated one
by one: the next run takes the newest head, and a failure bisects the whole range since
the last green head. A head whose tree already holds a full-gate receipt is green without
a run.

On a failure (fn64-main-red.json records it; status only, the train's own --fast gate
stops landings on a main that fails --fast), the watcher re-runs the failing step, by the
exact command its timing record holds:
- passes on the red head: a flake, nothing reverted;
- otherwise the first-parent commits in last_green..head are bisected; the result must
  fail again while its first parent passes, or nothing is reverted;
- a merge, a range off the first-parent chain, or a current main that already passes the
  step is reported, not reverted;
- else the culprit is reverted on origin/main (never a force-push) and the revert lands
  through `land.sh --holder main-watch-revert`, full gate and train included. Only a
  revert found on main afterwards is recorded in fn64-land-train/reverted.jsonl with the
  culprit's lane (from landed.jsonl); land.sh prints it to that lane at its next start.
Every outcome is a JSON line in fn64-main-watch/notices.jsonl.

`alive` is what the train asks before it accepts an affected-scope receipt: it needs a
live loop whose last completed pass is recent and that has seen main green recently, so a
stuck or failing watcher, or one that has only seen main red, stops vouching and landings
fall back to the full gate.
"""
import argparse
import contextlib
import fcntl
import importlib.util
import json
import os
import shlex
import signal
import subprocess
import sys
import tempfile
import types
import threading
import time
from pathlib import Path

HOLDER = "main-watch"
GATE = f"scripts/local-gate.sh --holder {HOLDER} --full"
LAND = "scripts/land.sh --holder main-watch-revert --full"
HEARTBEAT_S = 60
ALIVE_S = 600
PASS_MAX_S = 3 * 3600  # a full gate is ~25 min; a red cycle with its revert's gate fits too
GATE_TIMEOUT_S = 2 * 3600
STEP_TIMEOUT_S = 3600
LAND_TIMEOUT_S = 6 * 3600
FETCH_TIMEOUT_S = 300
KILL_GRACE_S = 30
NOSTEP_LIMIT = 3  # consecutive no-step gates on one head before the loud "cannot start" notice
ALERT_COMMITS = 3
TIMED_OUT = 124
HERE = Path(__file__).resolve().parent
SELF = "scripts/main-watch.py"


def log(msg):
    print(f"[main-watch] {msg}", file=sys.stderr, flush=True)


LOCK_FDS = []  # the watcher lock, passed to every child (git included) once taken


def git(*args, cwd, check=True, timeout=FETCH_TIMEOUT_S):
    r = subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True, timeout=timeout,
                       pass_fds=tuple(LOCK_FDS))
    if check and r.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed ({r.returncode}): {r.stderr.strip()}")
    return r.stdout.strip() if check else r


def pid_alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def proc_start(pid):
    """The process's start time as ps prints it, or "" when no such process runs: with the
    pid it names one process, since a recycled pid starts later. The heartbeat's writer and
    every reader (land.sh, the train, a lane's gate) must print it alike: ps renders it in the
    caller's TZ and locale, so both are pinned."""
    r = subprocess.run(["ps", "-o", "lstart=", "-p", str(pid)], capture_output=True, text=True,
                       env=dict(os.environ, TZ="UTC", LC_ALL="C"))
    return r.stdout.strip() if r.returncode == 0 else ""


def read_jsonl(path):
    out = []
    try:
        lines = Path(path).read_text().splitlines()
    except FileNotFoundError:
        return out
    for line in lines:
        try:
            rec = json.loads(line)
        except ValueError:
            continue
        if isinstance(rec, dict):
            out.append(rec)
    return out


def append_jsonl(path, rec):
    with open(path, "a") as fh:
        fh.write(json.dumps(rec) + "\n")
        fh.flush()
        os.fsync(fh.fileno())


def write_json(path, obj):
    tmp = path.with_name(path.name + f".{os.getpid()}.tmp")
    tmp.write_text(json.dumps(obj, indent=1) + "\n")
    os.replace(tmp, path)


def gate_timings_file(common):
    """Where pipeline-gate-run.py puts the gate's step records for HOLDER (it resets the
    file and overrides FN64_GATE_TIMINGS, so this is the only place to read them)."""
    spec = importlib.util.spec_from_file_location("pipeline_gate_run", HERE / "pipeline-gate-run.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod.timings_path(Path(common) / "fn64-gate-runs", HOLDER)


class Busy(Exception):
    pass


class Inconclusive(Exception):
    """A re-run that cannot say pass or fail: no revert may rest on it."""


class GateKilled(Exception):
    """The gate was stopped by a signal from outside: not a verdict on the head."""


class BuildPreflight(Exception):
    """The watcher cannot safely prepare its own checkout or Cargo target."""


class GateNoStep(Exception):
    """The gate failed before it ran any step (a checkout, PATH or disk that was not ready):
    nothing was tested, so it is not a verdict on the head either."""


class Watch:
    def __init__(self, cwd, gate=GATE, land=LAND, step_runner=None, has_receipt=None):
        self.cwd = Path(cwd)
        self.common = (self.cwd / git("rev-parse", "--git-common-dir", cwd=cwd)).resolve()
        self.root = self.common / "fn64-main-watch"
        if self.root.is_symlink():
            raise RuntimeError(f"refusing redirected watcher state: {self.root}")
        self.root.mkdir(parents=True, exist_ok=True)
        # Its own basename: pipeline-build-root.sh keys the cargo target dir by it, and the train
        # worktree is already ".../worktree".
        self.wt = self.root / "main-watch-wt"
        self.state_file = self.root / "state.json"
        self.heartbeat = self.root / "alive.json"
        self.notices = self.root / "notices.jsonl"
        self.red = self.common / "fn64-main-red.json"
        self.train = self.common / "fn64-land-train"
        self.reverted = self.train / "reverted.jsonl"
        # Found when gating, not here: `alive` must run as a lone copy of this file (land-train.py
        # feeds origin/main's to python on stdin, with no pipeline-gate-run.py beside it).
        self.timings = None
        self.gate, self.land = gate, land
        self.step_runner = step_runner or self.run_step
        self.has_receipt = has_receipt or self.receipt_for
        self.lock_fd = None
        self.started = None

    # -- exclusion and liveness -------------------------------------------------------

    def squatters(self):
        """Processes whose cwd is in the watcher worktree: a killed watcher's gate, bisect
        step or land.sh. lsof lists every process's cwd; filter by path prefix."""
        wt = os.path.realpath(self.wt)
        r = subprocess.run(["lsof", "-d", "cwd", "-Fpn"], capture_output=True, text=True)
        out, pid = [], None
        for line in r.stdout.splitlines():
            if line.startswith("p"):
                pid = int(line[1:])
            elif line.startswith("n") and pid and pid != os.getpid():
                path = line[1:]
                if path == wt or path.startswith(wt + os.sep):
                    out.append(pid)
        return out

    def lock(self):
        """One watcher per repository: it alone touches the watcher worktree and state. The
        lock goes to every child (pass_fds), and a child that closed it is still found by its
        cwd, so a watcher killed mid-gate blocks its successor until its leftovers exit."""
        fd = os.open(self.root / "watch.lock", os.O_RDWR | os.O_CREAT, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            os.close(fd)
            raise Busy(f"another main-watch (or its leftover child) holds {self.root / 'watch.lock'}")
        left = self.squatters()
        if left:
            os.close(fd)
            raise Busy(f"processes {left} from an earlier watcher still run in {self.wt}; wait or stop them")
        os.set_inheritable(fd, True)
        self.lock_fd = fd
        LOCK_FDS[:] = [fd]

    def unlock(self):
        if self.lock_fd is not None:
            LOCK_FDS.clear()
            os.close(self.lock_fd)
            self.lock_fd = None

    def beat(self):
        if self.started is None:
            self.started = proc_start(os.getpid())
        write_json(self.heartbeat, {"pid": os.getpid(), "started": self.started, "at": time.time()})

    def alive(self, now=None):
        now = now or time.time()
        try:
            hb = json.loads(self.heartbeat.read_text())
            pid, started, at = int(hb["pid"]), str(hb["started"]), float(hb["at"])
        except (OSError, ValueError, KeyError, TypeError):
            return False
        st = self.state()
        if now >= st.get("waiver_expiry", float("inf")):
            return False
        last, green = st.get("last_pass_at") or 0, st.get("last_green_at") or 0
        return pid_alive(pid) and proc_start(pid) == started and now - at < ALIVE_S and now - last < PASS_MAX_S and now - green < PASS_MAX_S

    # -- state ------------------------------------------------------------------------

    def state(self):
        try:
            return json.loads(self.state_file.read_text())
        except FileNotFoundError:
            return {"last_green": None, "last_checked": None}

    def save(self, st):
        write_json(self.state_file, st)

    def notify(self, kind, summary, **fields):
        rec = dict(fields, kind=kind, summary=summary, at=time.time())
        append_jsonl(self.notices, rec)
        log(f"{kind.upper()}: {summary}")
        return rec

    def alert(self, step: str, commits: list[str]):
        head = commits[-1]
        key = f"{step}:{head}"
        alerts = self.root / "alerts.jsonl"
        if any(r.get("alert_key") == key for r in read_jsonl(alerts)):
            return
        rec = self.notify("alert", f"{step} failed on {ALERT_COMMITS} consecutive main heads through {head[:12]}",
                          head=head, step=step, commits=commits, alert_key=key)
        append_jsonl(alerts, rec)
        hook = os.environ.get("FN64_MAIN_WATCH_ALERT_CMD", "").strip()
        if hook:
            try:
                subprocess.run(shlex.split(hook), input=json.dumps(rec) + "\n", text=True,
                               cwd=self.root, timeout=15, check=True)
            except (OSError, ValueError, subprocess.SubprocessError) as err:
                self.notify("alert-hook-failed", f"alert delivery failed ({type(err).__name__})", head=head, step=step)

    def record_failures(self, st: dict, head: str, steps: list[str]):
        """Count failed full gates, never individual replay or bisection probes."""
        previous = st.get("failures", {})
        current = {}
        for step in sorted(set(steps)):
            commits = previous.get(step, [])[:]
            if head not in commits:
                commits.append(head)
                if len(commits) == ALERT_COMMITS:
                    self.alert(step, commits)
            current[step] = commits
        st["failures"] = current
        self.save(st)

    # -- git and processes ------------------------------------------------------------

    def fetch_main(self):
        git("fetch", "-q", "--no-write-fetch-head", "origin", "+refs/heads/main:refs/remotes/origin/main", cwd=self.cwd)
        return git("rev-parse", "refs/remotes/origin/main^{commit}", cwd=self.cwd)

    def checkout(self, rev):
        left = self.squatters()
        if left:  # a timed-out step's descendant that outlived its group kill
            raise RuntimeError(f"processes {left} still run in {self.wt}; not resetting it under them")
        if self.root.is_symlink() or self.wt.is_symlink() or (self.wt / ".git").is_symlink():
            raise BuildPreflight(f"refusing redirected checkout {self.wt}")
        if not (self.wt / ".git").exists():
            git("worktree", "add", "-q", "--force", "--detach", str(self.wt), rev, cwd=self.cwd)
        self.verify_checkout()
        git("checkout", "-q", "--detach", "--force", rev, cwd=self.wt)
        git("reset", "-q", "--hard", rev, cwd=self.wt)
        keep = ["-e", "/target"]
        target = self.target()
        if target.parent == self.wt and target.name != "target":
            keep += ["-e", "/" + target.name]
        git("clean", "-q", "-fd", *keep, cwd=self.wt)

    def verify_checkout(self):
        # A copied .git file can point at another checkout's index. Check the backlink
        # before any destructive git command, including during bisection.
        admin = Path(git("rev-parse", "--absolute-git-dir", cwd=self.wt)).resolve()
        if admin.parent != self.common / "worktrees" or self.wt.resolve() != self.wt:
            raise BuildPreflight(f"not the watcher's linked worktree: {self.wt}")
        backlink = Path((admin / "gitdir").read_text().strip())
        if (admin / backlink).resolve() != self.wt / ".git":
            raise BuildPreflight(f"not the watcher's linked worktree: {self.wt}")

    def run(self, cmd, timeout, **kw):
        """Run CMD in its own process group holding the watcher lock; on timeout kill the
        group and return 124."""
        fds = (self.lock_fd,) if self.lock_fd is not None else ()
        p = subprocess.Popen(cmd, cwd=self.wt, stdin=subprocess.DEVNULL, start_new_session=True, pass_fds=fds, **kw)
        try:
            return p.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            log(f"timed out after {timeout}s, stopping: {cmd}")
            # The whole group, even after its leader exits: a descendant may ignore TERM.
            with contextlib.suppress(ProcessLookupError):
                os.killpg(p.pid, signal.SIGTERM)
            time.sleep(KILL_GRACE_S)
            with contextlib.suppress(ProcessLookupError):
                os.killpg(p.pid, signal.SIGKILL)
            p.wait()
            return TIMED_OUT

    def receipt_for(self, sha):
        r = subprocess.run(["python3", "scripts/land-train.py", "has-receipt", "--full", "--exhaustive", "--sha", sha],
                           cwd=self.cwd, capture_output=True, text=True)
        return r.returncode == 0

    # -- gate and bisect --------------------------------------------------------------

    def target(self) -> Path:
        return self.wt / (os.getenv("CARGO_TARGET_DIR") or os.getenv("CARGO_BUILD_TARGET_DIR") or "target")

    def check_dirs(self):
        for path in (self.wt, self.target()):
            if not path.is_dir() or not os.access(path, os.W_OK | os.X_OK):
                raise BuildPreflight(f"missing or unwritable directory: {path}")
            with tempfile.NamedTemporaryFile(dir=path, prefix=".main-watch-"):
                pass

    def repair_target(self):
        target = self.target()
        if target.exists():
            return  # never chmod, replace or remove existing contents
        local = self.wt / "target"
        if target.parent == self.wt:
            if git("ls-files", "--", target.name, cwd=self.wt):
                raise BuildPreflight("refusing to repair a tracked target")
            if target != local:
                target.mkdir()
                return
        root = self.wt / (os.getenv("FN64_BUILD_ROOT") or "/Volumes/External/fn64-builds")
        if root.is_dir():
            # Use the slot wrapper's physical-path key, never mkdir at readlink()'s destination.
            helper = HERE / "pipeline-build-root.sh"
            key = subprocess.check_output(["bash", "-c", 'source "$1" && fn64_build_root_key "$2"',
                                           "_", str(helper), str(self.wt)], text=True).strip()
            owned = root.resolve() / "targets" / key / "target"
            if target not in (local, owned):
                return
            if any(p.is_symlink() for p in (owned.parent.parent, owned.parent, owned)):
                raise BuildPreflight(f"redirected build root: {owned}")
            owned.mkdir(parents=True, exist_ok=True)
            if target.exists():
                return
            if target.is_symlink():
                target.unlink()  # only the dangling link in our verified checkout
            target.symlink_to(owned)
        elif target == local and not target.is_symlink():
            target.mkdir()

    def run_gate(self, head):
        """Retry this exact head once if the checkout or build directory needs repair."""
        try:
            for attempt in range(2):
                missing = not (self.wt / ".git").exists()
                self.checkout(head)
                try:
                    if missing:
                        raise BuildPreflight("recreated missing watcher checkout")
                    self.check_dirs()
                    return self.gate_attempt(head, attempt)
                except BuildPreflight as err:
                    if attempt or self.squatters():
                        raise
                    if not (self.wt / ".git").exists():
                        self.checkout(head)
                    self.verify_checkout()
                    self.repair_target()
                    self.check_dirs()
                    self.notify("repair", f"{err}; repaired, retrying {head[:12]} once", head=head)
        except (OSError, RuntimeError, subprocess.SubprocessError) as err:
            raise BuildPreflight(str(err)) from err

    def gate_attempt(self, head, attempt):
        if self.timings is None:
            self.timings = gate_timings_file(self.common)
        self.timings.parent.mkdir(parents=True, exist_ok=True)
        self.timings.write_text("")
        out = self.root / f"gate-{head[:12]}.log"
        if attempt and out.exists():
            out.replace(out.with_suffix(".first.log"))
        env = dict(os.environ, FN64_GATE_TIMINGS=str(self.timings), FN64_GATE_CLASS="watch",
                   FN64_MAIN_WATCH="1", PM_SLOT_CLASS="ci")
        env.pop("FN64_FLAGSHIP_PANEL", None)
        env.pop("FN64_GATE_RUN", None)  # its own gate run (process group, pidfile, timings)
        log(f"full gate on {head[:12]}, log {out}")
        with open(out, "w") as fh:
            rc = self.run(["bash", "-c", self.gate], GATE_TIMEOUT_S, env=env, stdout=fh, stderr=subprocess.STDOUT)
        steps = read_jsonl(self.timings)
        failed = [r for r in steps if r.get("exit") not in (0, None)]
        # Killed itself (negative), or a signal exit (128+N, pipeline-gate-run's report of a
        # direct kill) with no step recording a failure: an outside stop, not a red head.
        if rc < 0 or (rc > 128 and not failed):
            raise GateKilled(f"the gate on {head[:12]} was stopped by a signal (exit {rc}); see {out}")
        if rc != 0:
            self.check_dirs()  # a vanished build directory is never a reason to revert
        if rc != 0 and not steps:
            raise GateNoStep(f"the gate on {head[:12]} exited {rc} before running any step; see {out}")
        return rc == 0, failed, str(out)

    def run_step(self, argv):
        """A failed step's exact command; cargo work takes a build slot."""
        cmd = list(argv)
        if any("cargo" in a for a in cmd):
            cmd = ["scripts/pipeline-slot.sh", "--holder", "main-watch-bisect", "--", *cmd]
        env = dict(os.environ, FN64_MAIN_WATCH="1", PM_SLOT_CLASS="ci")
        env.pop("FN64_FLAGSHIP_PANEL", None)
        if "scripts/flagship-card.py" in cmd:
            # The original gate deleted its temporary receipt before bisection.
            with tempfile.TemporaryDirectory() as scratch:
                env["FN64_GATE_RUN_ID"] = f"watch-replay-{os.getpid()}"
                cmd = ["python3", "scripts/flagship-card.py", "--receipt", str(Path(scratch) / "receipt")]
                rc = self.run(cmd, STEP_TIMEOUT_S, env=env)
            if rc not in (0, 1):
                raise Inconclusive("invalid flagship replay or missing private setup")
        else:
            rc = self.run(cmd, STEP_TIMEOUT_S, env=env)
        if rc == TIMED_OUT:
            raise Inconclusive(f"{' '.join(argv)[:120]} timed out (a build-slot wait counts)")
        return rc == 0

    def step_passes(self, rev, argv):
        self.checkout(rev)
        return self.step_runner(argv)

    def bisect(self, commits, argv):
        """commits[-1] fails and the commit before commits[0] passed: the first one that fails."""
        lo, hi = -1, len(commits) - 1
        while hi - lo > 1:
            mid = (lo + hi) // 2
            log(f"bisect: {commits[mid][:12]} ({mid + 1}/{len(commits)})")
            if self.step_passes(commits[mid], argv):
                lo = mid
            else:
                hi = mid
        return commits[hi]

    def lane_of(self, commit):
        """The landed.jsonl record whose landed copy is COMMIT, or None (a direct push)."""
        for rec in reversed(read_jsonl(self.train / "landed.jsonl")):
            if rec.get("copy") == commit:
                return rec
        with contextlib.suppress(OSError, ValueError, TypeError, AttributeError):
            for e in json.loads((self.train / "inflight.json").read_text())["entries"]:
                for orig, copy in e.get("pairs", []):
                    if copy == commit:
                        return {"orig": orig, "copy": copy, "holder": e.get("holder"), "key": e.get("key")}
        return None

    def on_main(self, commit, main):
        return git("merge-base", "--is-ancestor", commit, main, cwd=self.cwd, check=False).returncode == 0

    def patch_id(self, commit):
        diff = git("show", "--format=", commit, cwd=self.cwd)
        r = subprocess.run(["git", "patch-id", "--stable"], cwd=self.cwd, input=diff, capture_output=True, text=True)
        return r.stdout.split()[0] if r.stdout.split() else None

    def revert_on_main(self, culprit, local, main):
        """The commit on MAIN that reverts CULPRIT with LOCAL's change, or None."""
        want = self.patch_id(local)
        for c in git("log", "--format=%H", "--fixed-strings", f"--grep=This reverts commit {culprit}.",
                     f"{culprit}..{main}", cwd=self.cwd).split():
            if want and self.patch_id(c) == want:
                return c
        return None

    def queued(self, sha):
        """True while a train entry for SHA is queued or claimed (a train may still push it)."""
        for d in ("queue", "claimed"):
            for f in (self.train / d).glob("*.json") if (self.train / d).is_dir() else ():
                with contextlib.suppress(OSError, ValueError):
                    if json.loads(f.read_text()).get("sha") == sha:
                        return True
        return False

    # -- one pass ---------------------------------------------------------------------

    def once(self):
        self.settle_pending()
        head = self.fetch_main()
        st = self.state()
        if head == st["last_checked"] and time.time() < st.get("waiver_expiry", float("inf")):
            return self.passed(st, "unchanged")
        # record_failures saves before diagnosis. Keep the deadline until a verdict
        # so an interrupted re-check of last_checked stays due on the next pass.
        if self.has_receipt(head):
            ok, failed, out = True, [], "full-gate receipt"
        else:
            try:
                ok, failed, out = self.run_gate(head)
            except BuildPreflight as err:
                previous = st.get("failures", {}).get("build-preflight", [])
                self.record_failures(st, head, ["build-preflight"])
                if head not in previous:
                    self.notify("preflight-failed", f"{head[:12]} cannot build: {err}", head=head)
                return "preflight"
            except GateKilled as err:
                # Not checked, not a pass: the next pass gates this head again.
                self.notify("inconclusive", f"{err}; no verdict, gating {head[:12]} again", head=head)
                return "killed"
            except GateNoStep as err:
                # Not checked and not a pass, so `alive` lapses if it never starts. Loud once
                # it has failed NOSTEP_LIMIT times running: a gate that cannot start is a
                # watcher fault to fix, never a red main.
                st = self.state()
                prev = st.get("nostep") or {}
                count = prev.get("count", 0) + 1 if prev.get("head") == head else 1
                st["nostep"] = {"head": head, "count": count}
                self.record_failures(st, head, ["gate-start"])
                if count < NOSTEP_LIMIT:
                    self.notify("inconclusive", f"{err}; no verdict, gating {head[:12]} again", head=head)
                elif count == NOSTEP_LIMIT:
                    self.notify("cannot-start", f"{err}; {count} gates running could not start: the watcher "
                                f"cannot test main until this is fixed", head=head)
                return "nostep"
        failed_names = [str(f.get("step") or "gate-infra") for f in failed]
        self.record_failures(st, head, [] if ok else failed_names or ["gate-infra"])
        if ok:
            st.pop("waiver_expiry", None)
            if self.red.exists():
                self.red.unlink()
                self.notify("green", f"main is green again at {head[:12]}", head=head)
            # A deadline can only force another gate. Admission always checks
            # the signed receipt and ledger through land-train.
            tree = git("rev-parse", f"{head}^{{tree}}", cwd=self.cwd)
            receipt = self.common / "fn64-gate-receipts" / tree
            if receipt.is_file():
                with contextlib.suppress(OSError, ValueError, TypeError, KeyError, AttributeError):
                    flagship = json.loads(receipt.read_bytes())["flagship"]
                    grants = (
                        list(flagship.get("waivers") or [])
                        + list(flagship.get("hd_picture_changes") or [])
                        + list(flagship.get("simulation_picture_changes") or [])
                    )
                    if grants:
                        st["waiver_expiry"] = min(int(w["expires"]) for w in grants)
            st.update(last_checked=head, last_green=head)
            log(f"{head[:12]} green ({out})")
            return self.passed(st, "green")
        write_json(self.red, {"head": head, "last_green": st["last_green"], "failed": [f.get("step") for f in failed],
                              "log": out, "since": time.time()})
        outcome = self.diagnose(head, st["last_green"], failed, out)
        st = self.state()
        st.pop("waiver_expiry", None)
        if st["last_green"] == head:
            st["last_green"] = None
            st.pop("last_green_at", None)
        st["last_checked"] = head
        return self.passed(st, outcome)

    def passed(self, st, outcome):
        st.pop("nostep", None)
        st["last_pass_at"] = time.time()
        if st["last_green"] == st["last_checked"]:
            st["last_green_at"] = st["last_pass_at"]
        self.save(st)
        return outcome

    def diagnose(self, head, good, failed, out):
        base = dict(head=head, log=out)
        try:
            return self.diagnose_steps(head, good, failed, out, base)
        except Inconclusive as err:
            self.notify("inconclusive", f"main is red at {head[:12]}; a re-run could not decide ({err}); not "
                        f"reverting", **base)
            return "red"

    def diagnose_steps(self, head, good, failed, out, base):
        bare = [f for f in failed if not (isinstance(f.get("argv"), list) and f["argv"])]
        if not failed or bare:
            what = f"step {bare[0].get('step')!r} has no command to re-run" if bare else "no gate step recorded a failure"
            self.notify("red", f"main is red at {head[:12]} and {what} (a self-test or setup failed, or the run was "
                        f"killed); not bisecting; see {out}", **base)
            return "red"
        # Every failed step is re-run (feature lanes go on after a failure): the first that
        # fails again is the one to bisect; if none does, the red was a flake.
        step = next((f for f in failed if not self.step_passes(head, f["argv"])), None)
        if step is None:
            names = "; ".join(str(f.get("step")) for f in failed)
            self.notify("flaky", f"{names} failed on {head[:12]} and passed when re-run; not reverting", **base)
            return "flaky"
        argv, name = step["argv"], step.get("step")
        base.update(step=name, argv=argv)
        if not good:
            self.notify("red", f"main is red at {head[:12]} and the watcher has no green head to bisect from; "
                        f"fix main by hand", **base)
            return "red"
        chain = git("rev-list", "--first-parent", "--reverse", f"{good}..{head}", cwd=self.cwd).split()
        first_parent = git("rev-parse", "-q", "--verify", f"{chain[0]}^1", cwd=self.cwd, check=False) if chain else None
        if not chain or first_parent.stdout.strip() != good:  # a root has no ^1: empty
            self.notify("red", f"main is red at {head[:12]}, but the last green {good[:12]} is not on its first-parent "
                        f"chain; not bisecting", **base)
            return "red"
        culprit = self.bisect(chain, argv)
        base.update(culprit=culprit)
        parent = git("rev-parse", f"{culprit}^1", cwd=self.cwd)
        # A flake at a bisect midpoint would name an innocent commit: confirm both edges.
        if self.step_passes(culprit, argv) or not self.step_passes(parent, argv):
            self.notify("inconclusive", f"bisect named {culprit[:12]} for {name}, but it did not fail again with its "
                        f"parent passing; not reverting", **base)
            return "red"
        lane = self.lane_of(culprit) or {}
        who = f"lane {lane['holder']}" if lane.get("holder") else "a direct push (no train record)"
        base.update(holder=lane.get("holder"))
        if len(git("rev-list", "--parents", "-n1", culprit, cwd=self.cwd).split()) > 2:
            self.notify("culprit", f"{culprit[:12]} from {who} breaks {name}; it is a merge, NOT reverted", **base)
            return "red"
        main = self.fetch_main()
        if main != head and self.step_passes(main, argv):
            self.notify("culprit", f"{culprit[:12]} from {who} broke {name}, but main {main[:12]} passes it now; "
                        f"NOT reverted", **base)
            return "red"
        # The revert is made on MAIN as just checked. A fix that lands after this check is
        # not seen; the revert then lands on top of it (the lane is told either way).
        return self.revert(culprit, main, lane, name, out, who, base)

    def revert(self, culprit, main, lane, name, out, who, base):
        if not self.on_main(culprit, main):
            self.notify("culprit", f"{culprit[:12]} from {who} is no longer on origin/main; NOT reverted", **base)
            return "red"
        self.checkout(main)
        subject = git("log", "-1", "--format=%s", culprit, cwd=self.cwd)
        r = git("revert", "--no-edit", "--no-commit", culprit, cwd=self.wt, check=False)
        if r.returncode != 0 or not git("diff", "--cached", "--name-only", cwd=self.wt):
            git("revert", "--abort", cwd=self.wt, check=False)
            why = f"does not apply on {main[:12]}: {r.stderr.strip()[:300]}" if r.returncode else f"is already undone on {main[:12]}"
            self.notify("culprit", f"{culprit[:12]} from {who} breaks {name}; its revert {why}; NOT reverted", **base)
            return "red"
        git("commit", "-q", "-m", f'Revert "{subject}"\n\nThis reverts commit {culprit}.\n\n'
            f"main-watch: the full gate failed on main and bisection named this commit.\n"
            f"Failing step: {name}\n", cwd=self.wt)
        rev = git("rev-parse", "HEAD", cwd=self.wt)
        git("checkout", "-q", "-B", f"main-watch/revert-{culprit[:12]}", rev, cwd=self.wt)
        st = self.state()
        st["pending"] = dict(culprit=culprit, lane=lane, step=name, log=out, who=who, local=rev, started=time.time())
        self.save(st)  # before land.sh: a watcher killed while landing settles it next start
        # Pass FN64_ALLOW_RED_CI=1 via env rather than --allow-red-ci so a revert of the
        # CI-gate commit itself still works against an older land.sh without that flag.
        env = dict(os.environ, PM_SLOT_CLASS="land", FN64_ALLOW_RED_CI="1")
        env.pop("FN64_MAIN_WATCH", None)
        rc = self.run(["bash", "-c", self.land], LAND_TIMEOUT_S, env=env)
        st = self.state()
        st["pending"]["land_rc"] = rc
        self.save(st)
        return self.settle_pending()

    def settle_pending(self):
        """Report a revert this watcher started: recorded for the lane only if it is on main."""
        st = self.state()
        p = st.get("pending")
        if not p:
            return None
        culprit, lane, rc = p["culprit"], p.get("lane") or {}, p.get("land_rc")
        landed = self.revert_on_main(culprit, p["local"], self.fetch_main())
        if not landed and self.queued(p["local"]) and time.time() - p.get("started", 0) < LAND_TIMEOUT_S:
            log(f"the revert of {culprit[:12]} is still with a train; settling it later")
            return None
        base = dict(culprit=culprit, holder=lane.get("holder"), step=p.get("step"), log=p.get("log"), land_rc=rc)
        if landed:
            append_jsonl(self.reverted, {"holder": lane.get("holder"), "key": lane.get("key"), "orig": lane.get("orig"),
                                         "landed": culprit, "revert": landed, "failing_step": p.get("step"),
                                         "log": p.get("log"), "at": time.time()})
            self.notify("reverted", f"{culprit[:12]} from {p.get('who')} broke {p.get('step')}; reverted by "
                        f"{landed[:12]}", revert=landed, **base)
            outcome = "reverted"
        else:
            why = "the watcher stopped while landing it" if rc is None else (
                f"land.sh exited {rc}" if rc else "land.sh succeeded but no revert of it is on main")
            self.notify("culprit", f"{culprit[:12]} from {p.get('who')} broke {p.get('step')}; NOT reverted: {why}",
                        **base)
            outcome = "red"
        st = self.state()
        st.pop("pending", None)
        self.save(st)
        return outcome

    # -- lane notices -----------------------------------------------------------------

    def show_reverts(self, holder, emit):
        """EMIT each revert of HOLDER's landings not yet shown, then mark it shown: under a
        lock, and marked only after EMIT returns, so a notice is never lost (it may repeat
        if land.sh dies in between)."""
        seen_file = self.train / "reverted.seen"
        self.train.mkdir(parents=True, exist_ok=True)
        with open(self.train / "reverted.seen.lock", "a") as lk:
            fcntl.flock(lk, fcntl.LOCK_EX)
            seen = set(seen_file.read_text().split()) if seen_file.exists() else set()
            new = [r for r in read_jsonl(self.reverted) if r.get("holder") == holder and r.get("revert") not in seen]
            for r in new:
                emit(r)
            if new:
                with open(seen_file, "a") as fh:
                    fh.write("".join(f"{r['revert']}\n" for r in new))
        return new

    def follow_main(self, argv, execv=os.execv):
        """Between passes: fast-forward this checkout to origin/main when it is clean and behind
        (other Studio agents run scripts from it), and re-exec when main-watch.py changed. The
        lock is released first; exec keeps the pid, so the heartbeat holds. Returns "moved",
        "restarted" (only with a stand-in EXECV) or None."""
        main = "refs/remotes/origin/main"
        target, head = git("rev-parse", main, cwd=self.cwd), git("rev-parse", "HEAD", cwd=self.cwd)
        if target == head:
            return None
        blob = lambda rev: git("rev-parse", "-q", "--verify", f"{rev}:{SELF}", cwd=self.cwd, check=False).stdout.strip()
        changed = blob(target) != blob(head)
        if git("status", "--porcelain", "--untracked-files=no", cwd=self.cwd) or not self.on_main(head, target):
            if changed:
                log(f"origin/main has a newer {SELF}, but {self.cwd} has local changes or is not behind it; "
                    f"not updating")
            return None
        git("checkout", "-q", "--detach", target, cwd=self.cwd)
        if not changed:
            return "moved"
        log(f"{SELF} changed on origin/main; restarting at {target[:12]}")
        self.unlock()
        execv(sys.executable, [sys.executable, str(self.cwd / SELF), *argv])
        return "restarted"

    def loop(self, interval, argv=()):
        self.lock()
        self.beat()
        stop = threading.Event()

        def heartbeat():
            while not stop.wait(HEARTBEAT_S):
                with contextlib.suppress(OSError):
                    self.beat()

        threading.Thread(target=heartbeat, daemon=True).start()
        try:
            while True:
                try:
                    print(self.once(), flush=True)
                except Exception as err:  # keep watching; `alive` lapses after PASS_MAX_S without a pass
                    log(f"pass failed: {err}")
                try:
                    self.follow_main(list(argv))
                except Exception as err:
                    log(f"self-update failed: {err}")
                time.sleep(interval)
        finally:
            stop.set()
            self.heartbeat.unlink(missing_ok=True)
            self.unlock()


def self_test():
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp).resolve()
        for key in list(os.environ):
            if key.startswith(("GIT_", "FN64_")) or key in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"):
                os.environ.pop(key)
        os.environ["FN64_BUILD_ROOT"] = str(tmp / "builds")
        (tmp / "builds").mkdir()
        for k, v in dict(GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t",
                         GIT_COMMITTER_EMAIL="t@t", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1").items():
            os.environ[k] = v

        def sh(cmd, cwd):
            subprocess.run(cmd, cwd=cwd, shell=True, check=True, capture_output=True)

        sh("git init -q --bare -b main origin.git", tmp)
        sh(f"git clone -q {tmp / 'origin.git'} main && cd main && echo 0 > base && echo /target > .gitignore && git add . && "
           f"git commit -qm base && git push -q origin main", tmp)
        main = tmp / "main"

        def commit(name, content="1"):
            sh(f"git pull -q --ff-only origin main && echo {content} > {name} && git add . && "
               f"git commit -qm {name} && git push -q origin HEAD:main", main)
            return git("rev-parse", "HEAD", cwd=main)

        def undo(name):
            sh(f"git pull -q --ff-only origin main && git rm -q {name} && git commit -qm un{name} && "
               f"git push -q origin HEAD:main", main)

        # Fake gate: the step is labelled, and its record carries the command to re-run.
        argv = ["test", "!", "-e", "bad"]
        once_flag = tmp / "signal-once"  # holds the signal exit to fake on the next gate only
        gate = (f"test \"${{PM_SLOT_CLASS:-}}\" = ci && test \"${{FN64_MAIN_WATCH:-}}\" = 1 || exit 99; "
                f"if [ -e {once_flag} ]; then rc=$(cat {once_flag}); rm {once_flag}; "
                f"[ \"$rc\" = kill ] && kill -KILL $$; "
                f"[ \"$rc\" = step137 ] && {{ echo '{{\"step\":\"s137\",\"exit\":137,\"argv\":[\"true\"]}}' "
                f">> \"$FN64_GATE_TIMINGS\"; exit 137; }}; exit $rc; fi; "
                # boom: a step ran and passed, then the gate failed with no failed step recorded
                # (a self-test or setup failure after the steps began).
                "echo '{\"step\":\"setup\",\"exit\":0,\"argv\":[\"true\"]}' >> \"$FN64_GATE_TIMINGS\"; "
                "test ! -e boom && python3 -c \"import json,os,subprocess; a=" + repr(argv).replace('"', "'") +
                "; rc=subprocess.run(a).returncode; open(os.environ['FN64_GATE_TIMINGS'],'a').write("
                "json.dumps({'step':'label, not a command','exit':rc,'argv':a})+chr(10)); raise SystemExit(rc)\"")
        receipts, script = set(), []

        def runner(a):
            if script:
                return script.pop(0)
            return subprocess.run(a, cwd=w.wt).returncode == 0

        w = Watch(main, gate=gate, land="git push -q origin HEAD:main", step_runner=runner,
                  has_receipt=lambda sha: sha in receipts)
        w.timings = tmp / "timings.jsonl"
        null, stderr = open(os.devnull, "w"), sys.stderr
        sys.stderr = null
        try:
            # One watcher: a second cannot lock, nor can one while a leftover child runs there.
            w.lock()
            try:
                Watch(main).lock()
                raise AssertionError("second watcher took the lock")
            except Busy:
                pass
            w.unlock()
            w.checkout(git("rev-parse", "HEAD", cwd=main))
            leftover = subprocess.Popen(["sleep", "30"], cwd=w.wt)
            try:
                try:
                    w.lock()
                    raise AssertionError("locked over a leftover child")
                except Busy:
                    pass
            finally:
                leftover.kill()
                leftover.wait()
            w.lock()

            # The heartbeat's start time reads the same whatever the reader's TZ and locale.
            tz = os.environ.get("TZ")
            try:
                os.environ["TZ"] = "Asia/Kolkata"
                east = proc_start(os.getpid())
                os.environ["TZ"] = "America/Los_Angeles"
                assert east and proc_start(os.getpid()) == east, "proc_start depends on the caller's TZ"
            finally:
                os.environ.pop("TZ") if tz is None else os.environ.__setitem__("TZ", tz)
            # alive: a live pid, a fresh heartbeat, and a recent completed pass.
            assert not w.alive()
            w.beat()
            assert not w.alive(), "alive before any pass"
            assert w.once() == "green" and w.alive()
            target = w.wt / "target"
            assert target.is_symlink()
            owned = target.resolve()

            # An expired waiver keeps this same head due until a verdict survives on disk.
            def expire_waiver():
                st = w.state()
                assert st["last_checked"] == st["last_green"]
                st["waiver_expiry"] = int(time.time()) - 1
                w.save(st)
                return st

            def check_retry(before):
                after = w.state()
                assert not w.alive()
                for key in ("last_checked", "last_pass_at", "last_green_at", "waiver_expiry"):
                    assert after.get(key) == before[key], key

            before = expire_waiver()
            (tmp / "builds").rename(tmp / "offline")
            for _ in range(3):
                assert w.once() == "preflight"
                check_retry(before)
            (tmp / "offline").rename(tmp / "builds")
            assert w.once() == "green" and "waiver_expiry" not in w.state()

            before = expire_waiver()
            w.step_runner = lambda a: (_ for _ in ()).throw(RuntimeError("diagnosis failed"))
            for _ in range(3):
                once_flag.write_text("step137")
                try:
                    w.once()
                    raise AssertionError("expected diagnosis to raise")
                except RuntimeError as err:
                    assert str(err) == "diagnosis failed"
                check_retry(before)
            w.step_runner = runner
            once_flag.write_text("step137")
            script[:] = [False]
            assert w.once() == "red" and not w.alive()
            st = w.state()
            assert "waiver_expiry" not in st and st["last_green"] is None and not st.get("last_green_at")
            assert w.once() == "unchanged" and not w.alive()
            commit("waiver-recovered")
            assert w.once() == "green" and w.alive()

            # Remove the physical build folder before a pass, then during a gate.
            owned.rmdir()
            head = commit("repair")
            assert w.once() == "green" and target.is_dir()
            assert read_jsonl(w.notices)[-1]["kind"] == "repair"
            assert read_jsonl(w.notices)[-1]["head"] == head == w.state()["last_green"]
            assert target.resolve() == owned
            target.unlink()
            target.symlink_to(tmp / "foreign" / "missing")
            commit("misdirected")
            assert w.once() == "green" and target.resolve() == owned and not (tmp / "foreign").exists()
            attempts = tmp / "attempts"
            w.gate = (f'git rev-parse HEAD >> "{attempts}"; '
                      f'if [ "$(wc -l < "{attempts}")" -eq 1 ]; then rmdir "$(readlink target)"; exit 1; fi; '
                      + gate)
            head = commit("vanish")
            assert w.once() == "green" and attempts.read_text().splitlines() == [head, head]
            assert read_jsonl(w.notices)[-1]["head"] == head and target.is_dir()
            w.gate = gate
            # A symlink to another checkout must never reach reset or clean.
            real_wt = w.wt
            w.wt = w.root / "redirect"
            w.wt.symlink_to(main)
            sentinel = main / "do-not-clean"
            sentinel.touch()
            try:
                w.run_gate(head)
                raise AssertionError("redirected worktree was accepted")
            except BuildPreflight:
                assert sentinel.is_file()
            finally:
                w.wt.unlink()
                sentinel.unlink()
                w.wt = real_wt

            alerts = w.root / "alerts.jsonl"
            hook = tmp / "hook"
            hook.write_text("#!/bin/sh\ncat >> delivered.jsonl\n")
            hook.chmod(0o755)
            os.environ["FN64_MAIN_WATCH_ALERT_CMD"] = shlex.quote(str(hook))
            external = tmp / "unowned"
            os.environ["CARGO_TARGET_DIR"] = str(external)
            heads = []
            for i in range(4):
                heads.append(commit(f"infra-{i}"))
                assert w.once() == w.once() == "preflight"
                assert not external.exists() and not w.red.exists()
                assert w.state()["failures"] == {"build-preflight": heads}
                assert len(read_jsonl(alerts)) == int(i >= 2)
            assert read_jsonl(alerts)[0]["commits"] == heads[:3]
            os.environ["CARGO_TARGET_DIR"] = str(owned)
            owned.rmdir()
            assert w.once() == "green" and not w.state()["failures"] and owned.is_dir()
            os.environ.pop("CARGO_TARGET_DIR")

            # A replay that flakes green still left the full gate broken on this head.
            step = "python3 scripts/test-sync-main.py"
            w.gate = f"echo '{json.dumps(dict(step=step, exit=1, argv=['true']))}' >> \"$FN64_GATE_TIMINGS\"; exit 1"
            heads = []
            for i in range(3):
                heads.append(commit(f"script-{i}"))
                assert w.once() == "flaky" and w.once() == "unchanged"
                assert w.state()["failures"] == {step: heads}
                assert len(read_jsonl(alerts)) == 1 + int(i == 2)
            assert read_jsonl(alerts)[-1]["commits"] == heads
            assert read_jsonl(w.root / "delivered.jsonl") == read_jsonl(alerts)
            assert [r for r in read_jsonl(w.notices) if r["kind"] == "alert"] == read_jsonl(alerts)
            os.environ.pop("FN64_MAIN_WATCH_ALERT_CMD")
            w.gate = gate
            commit("recovered")
            assert w.once() == "green" and not w.state()["failures"]
            assert not w.alive(now=time.time() + ALIVE_S + 1)
            st = w.state()
            st["last_pass_at"] = time.time() - PASS_MAX_S - 1
            w.save(st)
            assert not w.alive(), "alive while passes stalled"
            assert w.once() == "unchanged" and w.alive()
            write_json(w.heartbeat, {"pid": 2 ** 22 + 7, "at": time.time()})
            assert not w.alive()
            # A recycled pid: a live process, but not the one that wrote the heartbeat. ps prints
            # start times to the second, so a stand-in started in the writer's second would pass:
            # start it again until its second differs. A pid reused within that second goes undetected.
            other = subprocess.Popen(["sleep", "30"])
            while proc_start(other.pid) == w.started:
                other.kill()
                other.wait()
                time.sleep(0.2)
                other = subprocess.Popen(["sleep", "30"])
            try:
                write_json(w.heartbeat, {"pid": other.pid, "started": w.started, "at": time.time()})
                assert not w.alive(), "alive on a recycled pid"
                write_json(w.heartbeat, {"pid": other.pid, "started": proc_start(other.pid), "at": time.time()})
                assert w.alive(), "the recycled-pid check rejects the real process"
            finally:
                other.kill()
                other.wait()
            w.beat()
            # A pass that saw only red keeps passes recent but vouches for nothing.
            st = w.state()
            st["last_green_at"] = time.time() - PASS_MAX_S - 1
            w.save(st)
            commit("boom")
            assert w.once() == "red" and w.state()["last_pass_at"] > time.time() - 60
            assert not w.alive(), "alive on a red pass"
            assert w.once() == "unchanged" and not w.alive(), "alive on a re-check of a red head"
            undo("boom")
            assert w.once() == "green" and w.alive()

            # A gate stopped from outside (its bash killed, or pipeline-gate-run's 128+N for a
            # direct kill) is no verdict: no red marker, the head stays unchecked, no pass is
            # counted, and the next pass gates the same head again.
            for how in ("kill", "143"):
                head = commit(f"sig{how}")
                once_flag.write_text(how)
                st0 = w.state()
                assert w.once() == "killed" and not w.red.exists(), how
                st1 = w.state()
                assert (st1["last_checked"], st1.get("last_pass_at")) == (st0["last_checked"], st0.get("last_pass_at")), how
                assert read_jsonl(w.notices)[-1]["kind"] == "inconclusive", how
                assert w.once() == "green" and w.state()["last_checked"] == head, how
            # A gate that fails before any step (a getcwd EINTR at boot) is no verdict either:
            # no red, the head stays unchecked, and only the NOSTEP_LIMIT-th in a row is loud.
            head = commit("nostep")
            st0 = w.state()
            for i in range(1, NOSTEP_LIMIT + 2):
                once_flag.write_text("1")
                seen = len(read_jsonl(w.notices))
                assert w.once() == "nostep" and not w.red.exists(), ("a gate that ran no step read as red", i)
                st1 = w.state()
                assert (st1["last_checked"], st1.get("last_pass_at")) == (st0["last_checked"], st0.get("last_pass_at")), i
                want = ["inconclusive"] if i < NOSTEP_LIMIT else ["cannot-start"] if i == NOSTEP_LIMIT else []
                assert [n["kind"] for n in read_jsonl(w.notices)[seen:]] == want, (i, want)
            assert w.once() == "green" and w.state()["last_checked"] == head and "nostep" not in w.state()
            # A step that itself died of a signal (OOM's 137, recorded) is a step failure.
            commit("sig137")
            once_flag.write_text("step137")
            assert w.once() == "flaky", "a recorded step failure read as an outside stop"

            # A gate that fails before any step is red, never "flaky".
            commit("boom")
            assert w.once() == "red" and "no gate step" in read_jsonl(w.notices)[-1]["summary"]
            undo("boom")
            assert w.once() == "green" and not w.red.exists()

            # A head whose tree has a full receipt is green without a gate run.
            receipts.add(commit("r"))
            w.timings.write_text("sentinel")
            assert w.once() == "green" and w.timings.read_text() == "sentinel"

            # Red, then a passing re-run: flaky, nothing reverted.
            commit("bad")
            script[:] = [True]
            assert w.once() == "flaky" and not w.reverted.exists()
            assert w.once() == "unchanged", "a diagnosed red head is gated again"
            red_head = git("rev-parse", "HEAD", cwd=main)
            n = len(read_jsonl(w.notices))
            # A failed step without a command cannot be re-run, and a red with no green
            # head has nothing to bisect from: both are reported, never bisected.
            assert w.diagnose(red_head, None, [{"step": "x", "exit": 1}], "l") == "red"
            assert "no command to re-run" in read_jsonl(w.notices)[-1]["summary"]
            # The first failure flakes, the second is real: the real one is diagnosed.
            two = [{"step": "flake", "exit": 1, "argv": ["true"]}, {"step": "x", "exit": 1, "argv": argv}]
            assert w.diagnose(red_head, None, two, "l") == "red"
            assert "no green head" in read_jsonl(w.notices)[-1]["summary"] and len(read_jsonl(w.notices)) == n + 2
            # A last green that is no first parent of the range (here an unrelated root).
            root = git("commit-tree", git("hash-object", "-t", "tree", "/dev/null", cwd=main), "-m", "root", cwd=main)
            assert w.diagnose(red_head, root, two, "l") == "red"
            assert "first-parent chain" in read_jsonl(w.notices)[-1]["summary"]
            # A re-run that times out decides nothing.
            w.step_runner = lambda a: (_ for _ in ()).throw(Inconclusive("timed out"))
            assert w.diagnose(red_head, root, two, "l") == "red"
            assert read_jsonl(w.notices)[-1]["kind"] == "inconclusive"
            w.step_runner = runner
            undo("bad")
            assert w.once() == "green"

            # A flake at a bisect midpoint names an innocent commit; confirmation refuses it.
            good = git("rev-parse", "HEAD", cwd=main)
            commit("a1")
            commit("bad")
            commit("c1")
            script[:] = [False, False, True]  # head re-run fails, midpoint a1 "fails", a1 then passes
            assert w.once() == "red"
            assert read_jsonl(w.notices)[-1]["kind"] == "inconclusive" and not w.reverted.exists()
            assert w.state()["last_green"] == good
            undo("bad")
            assert w.once() == "green"

            # An exception mid-diagnosis leaves the head unchecked; the next pass redoes it.
            commit("bad")
            real = w.step_passes
            w.step_passes = lambda *a: (_ for _ in ()).throw(RuntimeError("checkout failed"))
            try:
                w.once()
                raise AssertionError("exception swallowed")
            except RuntimeError:
                pass
            w.step_passes = real
            assert w.state()["last_checked"] != git("rev-parse", "HEAD", cwd=main)
            undo("bad")
            assert w.once() == "green"

            # A culprit in the middle: bisected, confirmed, reverted, its lane told once.
            commit("a")
            bad = commit("bad")
            commit("c")
            w.train.mkdir(exist_ok=True)
            append_jsonl(w.train / "landed.jsonl", {"orig": "1" * 40, "copy": bad, "holder": "lane-bad", "key": "k1"})
            assert w.once() == "reverted"
            rec = read_jsonl(w.reverted)[-1]
            assert rec["landed"] == bad and rec["holder"] == "lane-bad" and rec["key"] == "k1", rec
            assert rec["failing_step"] == "label, not a command" and rec["orig"] == "1" * 40, rec
            files = git("ls-tree", "--name-only", "refs/remotes/origin/main", cwd=main).split()
            assert "bad" not in files and {"a", "c"} <= set(files), files
            assert rec["revert"] == git("rev-parse", "refs/remotes/origin/main", cwd=main)
            shown = []
            assert [r["landed"] for r in w.show_reverts("lane-bad", shown.append)] == [bad] and len(shown) == 1
            assert w.show_reverts("lane-bad", shown.append) == [] and w.show_reverts("other", shown.append) == []
            try:  # a notice whose display fails is shown again next time, never lost
                append_jsonl(w.reverted, dict(rec, revert="2" * 40))
                w.show_reverts("lane-bad", lambda r: (_ for _ in ()).throw(OSError("closed")))
            except OSError:
                pass
            assert len(w.show_reverts("lane-bad", shown.append)) == 1
            assert w.once() == "green" and not w.red.exists()

            # land.sh succeeds but no revert reaches main (only a commit quoting its message,
            # with another change): reported, never recorded.
            bad3 = commit("bad", "3")
            w.land = (f"git fetch -q origin && git checkout -q origin/main && echo q > quote && git add quote && "
                      f"git commit -qm 'This reverts commit {bad3}.' && git push -q origin HEAD:main")
            n = len(read_jsonl(w.reverted))
            assert w.once() == "red" and len(read_jsonl(w.reverted)) == n
            assert "no revert of it is on main" in read_jsonl(w.notices)[-1]["summary"]
            assert "pending" not in w.state()
            # ... and a watcher killed while landing: the next pass settles it from main.
            sh(f"git pull -q --ff-only origin main && git revert --no-edit {bad3}", main)
            local = git("rev-parse", "HEAD", cwd=main)
            st = w.state()
            st["pending"] = dict(culprit=bad3, lane={"holder": "lane3"}, step="s", log="l", who="lane lane3",
                                 local=local, started=time.time())
            w.save(st)
            # While a train still holds the revert, it is not settled as failed.
            (w.train / "claimed").mkdir(exist_ok=True)
            (w.train / "claimed" / "r.json").write_text(json.dumps({"sha": local}))
            assert w.settle_pending() is None and "pending" in w.state()
            (w.train / "claimed" / "r.json").unlink()
            sh("git push -q origin HEAD:main", main)
            w.land = "git push -q origin HEAD:main"
            assert w.once() == "green"
            assert read_jsonl(w.reverted)[-1]["holder"] == "lane3" and "pending" not in w.state()

            # Fixed on main while being diagnosed: not reverted.
            commit("bad", "4")
            fixed = {"n": 0}
            real_fetch = w.fetch_main

            def fetch_then_fix():
                fixed["n"] += 1
                if fixed["n"] == 2:  # once's fetch, then the pre-revert check sees the fix
                    undo("bad")
                return real_fetch()
            w.fetch_main = fetch_then_fix
            assert w.once() == "red" and "passes it now" in read_jsonl(w.notices)[-1]["summary"]
            w.fetch_main = real_fetch
            assert w.once() == "green"

            # A revert that conflicts with a later landing: reported, not reverted.
            bad2 = commit("bad", "2")
            sh("git pull -q --ff-only origin main && echo 3 > bad && git commit -qam edit && "
               "git push -q origin HEAD:main", main)
            n = len(read_jsonl(w.reverted))
            assert w.once() == "red"
            last = read_jsonl(w.notices)[-1]
            assert last["culprit"] == bad2 and "NOT reverted" in last["summary"] and "direct push" in last["summary"], last
            assert len(read_jsonl(w.reverted)) == n
            assert not git("status", "--porcelain", cwd=w.wt), "revert left the worktree dirty"

            # A copy whose train was killed before recording it is named from inflight.json.
            (w.train / "inflight.json").write_text(json.dumps({"entries": [
                {"holder": "lane-inflight", "key": "k9", "pairs": [["9" * 40, "8" * 40]]}]}))
            assert w.lane_of("8" * 40) == {"orig": "9" * 40, "copy": "8" * 40, "holder": "lane-inflight", "key": "k9"}
            (w.train / "inflight.json").unlink()

            # A timeout kills the whole group, even a TERM-ignoring descendant whose leader
            # already exited; checkout refuses to reset the worktree under any survivor.
            global KILL_GRACE_S
            KILL_GRACE_S = 0.3
            out = w.wt / "survivor"
            # The leader dies on TERM; its descendant ignores TERM and must die anyway.
            rc = w.run(["bash", "-c", f"(trap '' TERM; while :; do echo x >> {out}; sleep 0.05; done) & wait"], 0.5)
            assert rc == TIMED_OUT, rc
            time.sleep(0.3)
            size = out.stat().st_size
            time.sleep(0.3)
            assert out.stat().st_size == size, "a descendant survived the timeout kill"
            leftover = subprocess.Popen(["sleep", "30"], cwd=w.wt)
            try:
                try:
                    w.checkout("HEAD")
                    raise AssertionError("checkout reset the worktree under a running process")
                except RuntimeError:
                    pass
            finally:
                leftover.kill()
                leftover.wait()

            # Self-update: the clean checkout follows origin/main; a newer main-watch.py also
            # re-execs with the lock released. Local changes or a checkout ahead of main stay put.
            other = tmp / "other"
            sh(f"git clone -q {tmp / 'origin.git'} {other}", tmp)
            sh(f"mkdir -p scripts && echo v1 > {SELF} && git add . && git commit -qm v1 && git push -q origin HEAD:main",
               other)
            sh("git pull -q --ff-only origin main", main)
            w.fetch_main()
            assert w.follow_main(["loop"], execv=None) is None
            sh("echo u > util && git add util && git commit -qm util && git push -q origin HEAD:main", other)
            w.fetch_main()
            assert w.follow_main(["loop"], execv=None) == "moved"
            assert git("rev-parse", "HEAD", cwd=main) == git("rev-parse", "refs/remotes/origin/main", cwd=main)
            assert w.lock_fd is not None, "moving without a new main-watch.py released the lock"
            sh(f"echo v2 > {SELF} && git commit -qam v2 && git push -q origin HEAD:main", other)
            w.fetch_main()
            (main / SELF).write_text("dirty\n")
            assert w.follow_main(["loop"], execv=None) is None
            sh(f"git checkout -q -- {SELF}", main)
            calls = []
            assert w.follow_main(["loop"], execv=lambda *a: calls.append(a)) == "restarted"
            assert git("rev-parse", "HEAD", cwd=main) == git("rev-parse", "refs/remotes/origin/main", cwd=main)
            assert calls and calls[0][1][-2:] == [str(main / SELF), "loop"] and w.lock_fd is None, calls
            sh(f"echo v3 > {SELF} && git commit -qam v3", main)  # ahead of main: never moved back
            sh(f"echo v4 > {SELF} && git commit -qam v4 && git push -q origin HEAD:main", other)
            w.fetch_main()
            assert w.follow_main(["loop"], execv=None) is None

            # Only a full-scope receipt stands in for this gate: an affected-scope one relies on
            # this gate as its backstop, so counting it here would vouch for crates nobody ran.
            rq = tmp / "rq"
            sh(f"git clone -q {tmp / 'origin.git'} {rq}", tmp)
            (rq / "scripts" / "land-train.py").write_bytes((Path(__file__).resolve().parent / "land-train.py").read_bytes())
            # `alive` passes, so scope alone decides. land-train.py asks origin/main's copy.
            (rq / SELF).write_text("raise SystemExit(0)\n")
            sh("git commit -qam alive-stub && git push -q origin HEAD:main", rq)
            log = tmp / "rq.log"
            log.write_text("ok\n")
            head = git("rev-parse", "HEAD", cwd=rq)
            tree = git("rev-parse", "HEAD^{tree}", cwd=rq)

            def record(scope):
                sh(f"python3 scripts/land-train.py record-receipt --tree {tree} --head {head} --steps 1 "
                   f"--holder t --run-id r --log {log} --scope {scope} --crates c", rq)

            # Affected-scope receipts name the toolchain. A fixture rustc answers `-V`, since a
            # light gate step runs with a failing rustc first on PATH (scripts/gate-light.py).
            fake = tmp / "fake-bin"
            fake.mkdir()
            (fake / "rustc").write_text("#!/bin/sh\necho rustc 0.0.0-main-watch-self-test\n")
            (fake / "rustc").chmod(0o755)
            path = os.environ["PATH"]
            os.environ["PATH"] = f"{fake}{os.pathsep}{path}"
            try:
                probe = types.SimpleNamespace(cwd=rq)
                record("affected")
                assert not Watch.receipt_for(probe, head), "an affected-scope receipt counted as main's full gate"
                record("full")
                assert Watch.receipt_for(probe, head), "a full-scope receipt did not count"
            finally:
                os.environ["PATH"] = path

            # Slot-class env isolation: run_gate and real run_step force ci even under parent
            # PM_SLOT_CLASS=land, while revert forces land and clears FN64_MAIN_WATCH even under
            # parent PM_SLOT_CLASS=ci / FN64_MAIN_WATCH=1.
            saved_env = {k: os.environ.get(k) for k in ("PM_SLOT_CLASS", "FN64_MAIN_WATCH")}
            try:
                gate_seen = tmp / "gate-env"
                land_seen = tmp / "revert-env"
                w_cls = Watch(
                    rq,
                    gate=(f'printf "%s|%s" "${{PM_SLOT_CLASS-unset}}" "${{FN64_MAIN_WATCH-unset}}" > {gate_seen} && '
                          f'echo \'{{"step":"ok","exit":0,"argv":["true"]}}\' >> "$FN64_GATE_TIMINGS"'),
                    land=f'printf "%s|%s" "${{PM_SLOT_CLASS-unset}}" "${{FN64_MAIN_WATCH-unset}}" > {land_seen} && git push -q origin HEAD:main',
                    has_receipt=lambda sha: False,
                )
                w_cls.timings = tmp / "cls-timings.jsonl"
                os.environ["PM_SLOT_CLASS"] = "land"
                os.environ.pop("FN64_MAIN_WATCH", None)
                ok_g, _, _ = w_cls.run_gate(head)
                assert ok_g and gate_seen.read_text() == "ci|1", gate_seen.read_text()
                assert w_cls.run_step(["bash", "-c", 'test "${PM_SLOT_CLASS:-}" = ci && test "${FN64_MAIN_WATCH:-}" = 1'])

                os.environ["PM_SLOT_CLASS"] = "ci"
                os.environ["FN64_MAIN_WATCH"] = "1"
                sh("echo bad > slot_revert_probe && git add slot_revert_probe && git commit -qm slot_revert_probe && git push -q origin HEAD:main", rq)
                bad_rev = git("rev-parse", "HEAD", cwd=rq)
                w_cls.fetch_main()
                assert w_cls.revert(bad_rev, bad_rev, {}, "slot-step", "log", "lane t", {"head": bad_rev}) == "reverted"
                assert land_seen.read_text() == "land|unset", land_seen.read_text()
            finally:
                for k, v in saved_env.items():
                    os.environ.pop(k, None) if v is None else os.environ.__setitem__(k, v)
        finally:
            sys.stderr = stderr
    print("main-watch self-test ok")
    return 0


def main(argv):
    if argv == ["--self-test"]:
        return self_test()
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("once")
    sub.add_parser("loop").add_argument("--interval", type=int, default=120)
    sub.add_parser("alive")
    sub.add_parser("status")
    sub.add_parser("reverts").add_argument("--holder", required=True)
    ns = ap.parse_args(argv)
    w = Watch(os.getcwd())
    if ns.cmd == "alive":
        return 0 if w.alive() else 1
    if ns.cmd == "status":
        print(json.dumps({"alive": w.alive(), "state": w.state(),
                          "red": json.loads(w.red.read_text()) if w.red.exists() else None}, indent=1))
        return 0
    if ns.cmd == "reverts":
        def emit(r):
            print(f"main-watch REVERTED your landing {str(r.get('landed'))[:12]} (your commit "
                  f"{str(r.get('orig'))[:12]}) with {str(r.get('revert'))[:12]}: the full gate on main failed "
                  f"{r.get('failing_step')}. Log: {r.get('log')}. Fix it and land again.", flush=True)
        w.show_reverts(ns.holder, emit)
        return 0
    try:
        if ns.cmd == "once":
            w.lock()
            print(w.once())
            return 0
        w.loop(ns.interval, argv)
    except Busy as err:
        print(f"main-watch: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
