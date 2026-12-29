#!/usr/bin/env python3
"""The build-pool concurrency trial (docs/PIPELINE.md, gate-speed item 6), with its own rollback.

    pipeline_trial.py start [--hours N] [--date YYYY-MM-DD]   start it; refused until the nightly is done
    pipeline_trial.py status                                  state, last checks, baseline and trial reports
    pipeline_trial.py stop [--reason TEXT]                    end it now and roll back (exit 1 if that failed)
    pipeline_trial.py --self-test

The trial runs the shared `build` pool at 2 ordinary slots instead of 3 (the ship-lock
holder's reserved slot stays on top: pm's landingCapacity) and makes each gate match its
nextest threads to the CARGO_BUILD_JOBS it picks (local-gate.sh reads the flag file
<git-common-dir>/fn64-gate-runs/trial-nextest-match). It is judged by
`scripts/gate_measure.py report`: `start` saves the report for the N hours before it,
rollback the report for the trial window.

The pool value is pm's: ~/.config/pm/bin/capacity-policy.json (what build-slot.mjs reads),
installed from the pm repo by its Studio daemon sync. The trial writes only `slots.build`
(3 to 2, and back) plus its marker key `fn64Trial` {id}; pm's readers look up their own keys
only. Every write re-reads the file just before the atomic replace and gives up if it
changed; a writer that lands between that re-read and the replace is not detected (pm has no
policy lock).

Checks: the minute utilization sampler (pipeline-util-log.py, launchd, every 60 s) calls
check() with its load1, so no process of the trial's own has to stay alive. check() rolls
back when load1 was above LOAD_LIMIT at LOAD_MINUTES samples in a row, when the window has
ended, or when it finds the marker on a pool no active trial owns (a crash mid-start, a lost
state file). A policy rewritten without the marker (a pm sync) ends the trial without writing
the policy. A rollback that cannot write the policy stays pending: the trial stays active,
every check retries, and each failure prints an alert to the sampler's stderr log and posts a
macOS notification. `start` refuses unless the corpus-ledger nightly for --date has finished
(state.json finished_at; a FAILED night may still retry), the policy is byte for byte what pm
installed (pool 3, no marker), and the sampler's launchd job is loaded with its last three
records a minute apart, the newest under SAMPLER_MAX_AGE_S old, each with `trial` idle; after
the write it requires build-slot.mjs to report capacity 2, else it rolls back.

State, 0700: ~/.local/state/pm/fn64-corpus-audit/gate-speed/trial/ (trial.json, events.jsonl,
lock). Transitions hold an exclusive flock on `lock`.
"""
from __future__ import annotations

import argparse
import contextlib
import fcntl
import hashlib
import io
import json
import math
import os
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gate_measure import git_common_dir  # noqa: E402

POLICY = Path.home() / ".config/pm/bin/capacity-policy.json"
STATE = Path.home() / ".local/state/pm/fn64-corpus-audit/gate-speed/trial"
NIGHTLY = Path.home() / ".local/state/pm/fn64-corpus-audit/nightly"
SAMPLES = Path.home() / ".local/state/pm/fn64-util.jsonl"
SLOT_CLI = Path.home() / ".config/pm/bin/build-slot.mjs"
PM_ACTIVE = Path.home() / ".config/pm/capacity-trial-active"  # pm's daemon sync warns while it exists
PM_INSTALLED = Path.home() / ".config/pm/installed.json"
PM_REPO = Path(os.environ.get("FN64_CODE_ROOT") or "/Volumes/External/Code") / "pm"
POLICY_SRC, POLICY_DEST = "src/lib/capacity-policy.json", "bin/capacity-policy.json"
FLAG_NAME = "trial-nextest-match"
MARKER = "fn64Trial"
BASELINE, TRIAL = 3, 2
LOAD_LIMIT = 28.0
LOAD_MINUTES = 10
MAX_HOURS = 24.0
SAMPLER_MAX_AGE_S = 180


class Refused(Exception):
    pass


def now_iso(t):
    return datetime.fromtimestamp(t, timezone.utc).isoformat(timespec="seconds")


def flag_path(start=".") -> Path:
    return git_common_dir(start) / "fn64-gate-runs" / FLAG_NAME


def alert(msg):
    print(f"pipeline-trial: ALERT: {msg}", file=sys.stderr, flush=True)
    with contextlib.suppress(OSError, subprocess.SubprocessError):
        subprocess.run(["osascript", "-e", f"display notification {json.dumps(msg)} with title \"fn64 concurrency trial\""],
                       capture_output=True, timeout=10)


def pool_capacity() -> int | None:
    try:
        r = subprocess.run(["node", str(SLOT_CLI), "status", "--pool", "build"], capture_output=True, text=True, timeout=30)
        return int(json.loads(r.stdout)["capacity"])
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError):
        return None


SAMPLER_JOB = "dev.fn64.pipeline-util-log"
SAMPLER_RUNS = 3  # one hand-run sample is not a ticker: three, a minute apart


def sampler_loaded() -> str | None:
    r = subprocess.run(["launchctl", "print", f"gui/{os.getuid()}/{SAMPLER_JOB}"], capture_output=True, timeout=10)
    return None if r.returncode == 0 else f"launchd job {SAMPLER_JOB} is not loaded"


def sampler_ready(now: float, samples=SAMPLES, loaded=sampler_loaded) -> str | None:
    """None when the scheduled minute sampler is alive and runs the trial check, else why not."""
    why = loaded()
    if why:
        return why
    try:
        with open(samples, "rb") as fh:
            fh.seek(0, os.SEEK_END)
            fh.seek(max(0, fh.tell() - 16384))
            tail = [json.loads(x) for x in fh.read().decode(errors="replace").strip().splitlines()[-SAMPLER_RUNS:]]
        last = tail[-1]
    except (OSError, ValueError, IndexError) as e:
        return f"no readable sampler record in {samples}: {e}"
    ts = [r.get("t") if isinstance(r, dict) else None for r in tail]
    if not all(isinstance(t, (int, float)) and math.isfinite(t) for t in ts):
        ts = [math.nan]
    age = now - ts[-1] if math.isfinite(ts[-1]) else math.inf
    if not 0 <= age < SAMPLER_MAX_AGE_S:
        return f"the sampler's last record is not from the last {SAMPLER_MAX_AGE_S} s (age {age:.0f} s)"
    if any(not isinstance(r, dict) or "trial" not in r for r in tail):
        return "the sampler does not run the trial check yet (its checkout predates it)"
    if any(r.get("external_readable") is not True for r in tail):
        return "the sampler cannot read the repository holding the trial flag (external_readable)"
    if any(r["trial"] != "idle" for r in tail):
        return f"the sampler's last trial checks did not all report idle: {[r['trial'] for r in tail]!r}"
    if len(tail) < SAMPLER_RUNS or any(not 30 <= b - a <= 90 for a, b in zip(ts, ts[1:])):
        return f"the last {SAMPLER_RUNS} sampler records are not a minute apart"
    return None


def pm_installed_policy(installed=PM_INSTALLED, repo=PM_REPO, cache=None) -> bytes:
    """The capacity policy bytes pm's last sync installed: from installed.json's commit, checked
    against the hash it recorded. `cache` keeps the last verified bytes (start fills it from a
    shell), so a rollback from the launchd sampler needs git only when a sync changed the hash."""
    inst = json.loads(Path(installed).read_text())
    want = inst["files"][POLICY_DEST]
    if cache is not None:
        with contextlib.suppress(OSError):
            data = Path(cache).read_bytes()
            if hashlib.sha256(data).hexdigest() == want:
                return data
    data = subprocess.run(["git", "-C", str(repo), "show", f"{inst['sha']}:{POLICY_SRC}"], capture_output=True,
                          check=True, timeout=30).stdout
    if hashlib.sha256(data).hexdigest() != want:
        raise Refused(f"{POLICY_SRC} at {inst['sha'][:12]} does not match installed.json's hash")
    if cache is not None:
        with contextlib.suppress(OSError):
            tmp = Path(cache).with_suffix(".tmp")
            tmp.write_bytes(data)
            tmp.chmod(0o600)
            os.replace(tmp, cache)
    return data


def gate_report(hours: float) -> str:
    """`gate_measure.py report` for the last `hours`; a failure is recorded, never raised."""
    try:
        r = subprocess.run([sys.executable, str(Path(__file__).with_name("gate_measure.py")), "report", "--hours", f"{hours:.3f}"],
                           capture_output=True, text=True, timeout=60, cwd=Path(__file__).resolve().parent)
        return r.stdout if r.returncode == 0 else f"report failed ({r.returncode}): {r.stderr[-300:]}"
    except (OSError, subprocess.SubprocessError) as e:
        return f"report failed: {e!r}"


class Trial:
    def __init__(self, policy=POLICY, state=STATE, nightly=NIGHTLY, flag=None, clock=time.time,
                 report=gate_report, capacity=pool_capacity, ready=None, notify=alert,
                 pm_active=PM_ACTIVE, installed_bytes=None):
        self.policy, self.state, self.nightly = Path(policy), Path(state), Path(nightly)
        self._flag = Path(flag) if flag else None
        self.clock, self.report, self.capacity, self.notify = clock, report, capacity, notify
        self.ready = ready or (lambda: sampler_ready(self.clock()))
        self.pm_active = Path(pm_active)
        self.installed_bytes = installed_bytes or (lambda: pm_installed_policy(cache=self.state / "pm-policy.bytes"))
        self.file = self.state / "trial.json"
        self.events = self.state / "events.jsonl"

    @property
    def flag(self) -> Path:
        if self._flag is None:
            self._flag = flag_path(Path(__file__).resolve().parent)
        return self._flag

    @contextlib.contextmanager
    def locked(self):
        self.state.mkdir(parents=True, exist_ok=True, mode=0o700)
        try:
            fd = os.open(self.state / "lock", os.O_RDWR | os.O_CREAT, 0o600)
        except PermissionError:  # flock needs no write access: a read-only lock must not block a rollback
            fd = os.open(self.state / "lock", os.O_RDONLY)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            yield
        finally:
            os.close(fd)

    def log(self, event, **fields):
        fd = os.open(self.events, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
        try:
            os.write(fd, (json.dumps({"t": now_iso(self.clock()), "event": event, **fields}, sort_keys=True) + "\n").encode())
        finally:
            os.close(fd)

    def read_policy(self):
        raw = self.policy.read_bytes()
        return raw, json.loads(raw)

    def write_policy(self, expect_raw: bytes, doc):
        """`doc` is a dict to serialize, or the exact bytes to install."""
        mode = self.policy.stat().st_mode & 0o777
        fd, tmp = tempfile.mkstemp(dir=self.policy.parent, prefix=".capacity-policy.")
        try:
            data = doc if isinstance(doc, bytes) else (json.dumps(doc, indent=2) + "\n").encode()
            if os.write(fd, data) != len(data):
                raise Refused("short write of the policy; left alone")
            os.fchmod(fd, mode)
            os.close(fd)
            if self.policy.read_bytes() != expect_raw:
                raise Refused("the policy changed while the trial was writing it; left alone")
            os.replace(tmp, self.policy)
        except BaseException:
            with contextlib.suppress(OSError):
                os.close(fd)
            with contextlib.suppress(OSError):
                os.unlink(tmp)
            raise

    def nightly_done(self, date):
        night = self.nightly / date
        try:  # a FAILED night may still retry in its window, so only a finish counts
            return bool(json.loads((night / "state.json").read_text()).get("finished_at"))
        except (OSError, ValueError):
            return False

    def read_state(self):
        """(doc or None, error or None): a missing file is (None, None); an unreadable or
        malformed one is an error, so the caller falls back to the policy marker."""
        try:
            doc = json.loads(self.file.read_text())
        except FileNotFoundError:
            return None, None
        except (OSError, ValueError) as e:
            return None, repr(e)

        def num(v):
            try:
                return isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v)
            except OverflowError:  # an int too large for a float
                return False
        if not isinstance(doc, dict) or not isinstance(doc.get("active", False), bool):
            return None, "malformed trial state"
        if doc.get("active") and not doc.get("pending") and not (
                isinstance(doc.get("id"), str) and num(doc.get("started_t")) and num(doc.get("ends_t"))
                and isinstance(doc.get("high", 0), int)):
            return None, "malformed active trial state"
        return doc, None

    def save(self, doc):
        fd, tmp = tempfile.mkstemp(dir=self.state, prefix=".trial.")
        try:
            data = (json.dumps(doc, indent=2, sort_keys=True) + "\n").encode()
            if os.write(fd, data) != len(data):
                raise OSError("short write of the trial state")
            os.close(fd)
            fd = None
            os.replace(tmp, self.file)
        except BaseException:
            if fd is not None:
                with contextlib.suppress(OSError):
                    os.close(fd)
            with contextlib.suppress(OSError):
                os.unlink(tmp)
            raise

    def start(self, hours, date):
        if not (isinstance(hours, (int, float)) and math.isfinite(hours) and 0 < hours <= MAX_HOURS):
            raise Refused(f"--hours must be in (0, {MAX_HOURS:g}]")
        with self.locked():
            doc, err = self.read_state()
            if err:
                raise Refused(f"the trial state is unreadable ({err}); fix it by hand first")
            if doc and doc.get("active"):
                raise Refused(f"a trial is already running since {doc['started']}")
            if not self.nightly_done(date):
                raise Refused(f"the nightly for {date} has not finished ({self.nightly / date}); start after it")
            raw, policy = self.read_policy()
            if policy["slots"]["build"] != BASELINE or MARKER in policy:
                raise Refused(f"the build pool is {policy['slots']['build']} (marker {policy.get(MARKER)}), not the baseline {BASELINE}")
            # The rollback reinstalls pm's bytes, so any other edit would be lost: start only from them.
            try:
                pm = self.installed_bytes()
            except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError, Refused) as e:
                raise Refused(f"pm's installed policy cannot be read back ({e}); a rollback could not reinstall it")
            if raw != pm:
                raise Refused("the policy differs from what pm's last sync installed; the rollback would discard that edit")
            why = self.ready()
            if why:
                raise Refused(f"no rollback ticker: {why}")
            t = self.clock()
            tid = f"{now_iso(t)}-{os.getpid()}"
            policy["slots"]["build"] = TRIAL
            policy[MARKER] = {"id": tid}
            ours = (json.dumps(policy, indent=2) + "\n").encode()
            self.save({"active": True, "id": tid, "started": now_iso(t), "started_t": t, "ends_t": t + hours * 3600,
                       "high": 0, "baseline_report": self.report(hours), "wrote_sha": hashlib.sha256(ours).hexdigest()})
            try:
                self.pm_active.write_text(json.dumps({"id": tid, "by": "fn64 scripts/pipeline_trial.py",
                                                      "started": now_iso(t), "ends": now_iso(t + hours * 3600)}) + "\n")
                self.write_policy(raw, ours)
                self.flag.parent.mkdir(parents=True, exist_ok=True)
                self.flag.write_text(tid + "\n")
                got = self.capacity()
                if got != TRIAL:
                    raise Refused(f"build-slot.mjs reports capacity {got}, not {TRIAL}")
            except BaseException as e:
                self._rollback(f"start failed: {e!r}", tid)
                raise
            try:
                self.log("started", id=tid, hours=hours, nightly=date)
            except OSError as e:
                self.notify(f"the trial started but its event log was not written: {e}")
            return self.read_state()[0]

    def _rollback(self, reason, owner) -> bool:
        """Under the lock. True once the pool is back at 3 or was never the trial's. `owner` is the
        trial id whose marker may be removed; None is orphan recovery, for any marker."""
        doc, _ = self.read_state()
        doc = doc or {}
        other = wrote = ours = False
        try:
            raw, policy = self.read_policy()
            mark = (policy.get(MARKER) or {}).get("id")
            if mark is not None and owner is not None and mark != owner:
                restored = f"nothing to write: the marker is {mark}, not this trial's {owner}"
                other = True
            elif mark is not None and policy["slots"]["build"] == TRIAL:
                # Reinstall pm's bytes only over the exact policy this trial wrote: any other edit stays.
                ours = hashlib.sha256(raw).hexdigest() == doc.get("wrote_sha")
                del policy[MARKER]
                policy["slots"]["build"] = BASELINE
                self.write_policy(raw, policy)
                if self.read_policy()[1]["slots"]["build"] != BASELINE:
                    raise Refused("the policy does not read back as 3")
                restored, wrote = f"build {BASELINE}", True
                if not ours:
                    self.notify("the trial's policy was edited during the trial (or its record is lost): "
                                "build is back at 3, but pm's installed bytes were not reinstalled")
            elif mark is not None:
                raise Refused(f"the marked policy has build {policy['slots']['build']}, not {TRIAL}; left alone")
            else:
                restored = f"nothing to write: the policy has no trial marker (build {policy['slots']['build']})"
        except (OSError, ValueError, KeyError, TypeError, AttributeError, Refused) as e:
            self.notify(f"rollback failed, pool may still be {TRIAL}: {e}")
            doc.update(active=True, pending=reason or "rollback", pending_owner=owner, error=repr(e))
            with contextlib.suppress(OSError):
                self.save(doc)
                self.log("rollback_failed", reason=reason, error=repr(e))
            return False
        # Only a policy this rollback just wrote is replaced: an unmarked one is pm's or a person's.
        reinstalled = (self.reinstall() if wrote and ours else
                       "skipped: edited during the trial" if wrote else "skipped: this rollback wrote nothing")
        if not other:
            self.pm_active.unlink(missing_ok=True)
        flag_left = False
        try:
            self.flag.unlink(missing_ok=True)
        except OSError as e:
            flag_left = True
            self.notify(f"the pool is back at {BASELINE} but the nextest flag remains: {e}")
        hours = max(0.0, (self.clock() - doc.get("started_t", self.clock())) / 3600)
        doc.update(active=False, pending=None, pending_owner=None, error=None, ended=now_iso(self.clock()), reason=reason,
                   restored=restored, reinstalled=reinstalled, trial_report=self.report(hours), flag_left=flag_left)
        try:
            self.save(doc)
            self.log("rolled_back", reason=reason, restored=restored, reinstalled=reinstalled)
        except OSError as e:
            self.notify(f"the pool is back at {BASELINE} but the trial record was not saved: {e}")
        return True

    def reinstall(self) -> str:
        """After the pool is back: put back the exact bytes pm's last sync installed (installed.json's
        commit and hash), so whatever a sync racing the trial wrote is reapplied. Not a pm sync: it installs nothing pm has not installed already."""
        try:
            want = self.installed_bytes()
            raw, now = self.read_policy()
            if MARKER in now:
                raise Refused("the policy still carries a trial marker")
            if raw == want:
                result = "already as pm installed it"
            else:
                self.write_policy(raw, want)
                if self.policy.read_bytes() != want:
                    raise Refused("the policy does not read back as pm installed it")
                result = "reinstalled as pm installed it"
        except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError, Refused) as e:
            result = f"not reinstalled: {e}"
            self.notify(f"the policy was not reinstalled as pm installed it: {e}")
        return result

    def stop(self, reason) -> bool:
        with self.locked():
            doc, _ = self.read_state()
            active = bool(doc and doc.get("active"))
            if not active and MARKER not in self.read_policy()[1]:
                return True  # nothing runs: the last trial's record stays as it ended
            owner = doc.get("pending_owner", doc.get("id")) if active else None
            return self._rollback(reason, owner)

    def check(self, load1: float) -> str:
        """One minute's check (the sampler calls it); returns a short status for its record."""
        with self.locked():
            doc, err = self.read_state()
            try:
                mark = (self.read_policy()[1].get(MARKER) or {}).get("id")
            except (OSError, ValueError, AttributeError) as e:
                mark, perr = None, e
            else:
                perr = None
            if err or not doc or not doc.get("active"):
                if mark is not None:
                    ok = self._rollback(f"the policy carries trial {mark} but no active trial owns it ({err or 'no state'})", None)
                    return "orphan rolled back" if ok else "rollback pending"
                if err:
                    self.notify(f"the trial state is unreadable: {err}")
                    return "state unreadable"
                # Idle touches only ~/.config and ~/.local: the flag lives on an external disk, where a
                # launchd read can block, so it is visited only when a rollback left it behind.
                if doc and doc.get("flag_left"):
                    try:
                        self.flag.unlink(missing_ok=True)
                    except OSError as e:
                        self.notify(f"no trial runs but the nextest flag remains: {e}")
                        return "idle, flag remains"
                    doc["flag_left"] = False
                    self.save(doc)
                    return "idle, flag removed"
                return "idle"
            if doc.get("pending"):
                ok = self._rollback(doc["pending"], doc.get("pending_owner"))
                return "rolled back" if ok else "rollback pending"
            if perr is not None:  # unseen, a high minute would go uncounted: roll back, pending until readable
                ok = self._rollback(f"the policy is unreadable during the trial: {perr!r}", doc["id"])
                return "rolled back" if ok else "rollback pending"
            if mark != doc["id"]:
                self.flag.unlink(missing_ok=True)
                self.pm_active.unlink(missing_ok=True)
                hours = max(0.0, (self.clock() - doc["started_t"]) / 3600)
                doc.update(active=False, ended=now_iso(self.clock()), trial_report=self.report(hours),
                           reason=f"the policy was rewritten outside the trial (marker {mark}); not written")
                self.save(doc)
                self.log("ended", reason=doc["reason"])
                return "ended: policy rewritten"
            if self.clock() >= doc["ends_t"]:
                return "ended" if self._rollback("the trial window ended", doc["id"]) else "rollback pending"
            doc["high"] = doc.get("high", 0) + 1 if load1 > LOAD_LIMIT else 0
            if doc["high"] >= LOAD_MINUTES:
                ok = self._rollback(f"load1 above {LOAD_LIMIT:g} at {LOAD_MINUTES} samples in a row", doc["id"])
                return "rolled back: load" if ok else "rollback pending"
            try:
                self.save(doc)
            except OSError as e:  # an uncounted minute could hide the tenth high one
                ok = self._rollback(f"the trial state cannot be saved: {e!r}", doc["id"])
                return "rolled back: state" if ok else "rollback pending"
            if not self.flag.exists():  # a crash between the policy write and the flag
                try:
                    self.flag.parent.mkdir(parents=True, exist_ok=True)
                    self.flag.write_text(doc["id"] + "\n")
                except OSError as e:
                    ok = self._rollback(f"the nextest flag cannot be restored: {e!r}", doc["id"])
                    return "rolled back: flag" if ok else "rollback pending"
            return f"running, high {doc['high']}"


def self_test() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        d = Path(tmp)
        policy = d / "capacity-policy.json"
        base = {"slots": {"ollama": 6, "build": 3, "run": 6}, "cpuCores": 18}
        policy.write_text(json.dumps(base, indent=2) + "\n")
        policy.chmod(0o600)
        nightly = d / "nightly"
        clock = [1000.0]
        cap = [TRIAL]
        notes = []
        ready = [None]
        pm_bytes = [policy.read_bytes()]

        def installed():
            if isinstance(pm_bytes[0], Exception):
                raise pm_bytes[0]
            return pm_bytes[0]
        tr = Trial(policy, d / "state", nightly, d / "runs" / FLAG_NAME, clock=lambda: clock[0],
                   report=lambda h: f"report {h:g} h", capacity=lambda: cap[0], ready=lambda: ready[0],
                   notify=notes.append, pm_active=d / "pm-active", installed_bytes=installed)

        def refused(fn):
            try:
                fn()
            except Refused as e:
                return str(e)
            raise AssertionError("not refused")

        def build():
            return json.loads(policy.read_text())["slots"]["build"]
        for bad in (0, -1, float("nan"), float("inf"), 25):
            assert "--hours" in refused(lambda: tr.start(bad, "2026-12-16")), bad
        assert "has not finished" in refused(lambda: tr.start(1, "2026-12-16"))
        (nightly / "2026-12-16").mkdir(parents=True)
        (nightly / "2026-12-16" / "state.json").write_text(json.dumps({"finished_at": None}))
        assert "has not finished" in refused(lambda: tr.start(1, "2026-12-16"))
        (nightly / "2026-12-16" / "FAILED").write_text("x")
        assert "has not finished" in refused(lambda: tr.start(1, "2026-12-16"))
        (nightly / "2026-12-16" / "state.json").write_text(json.dumps({"finished_at": "2026-12-16T12:00:00+00:00"}))
        ready[0] = "the sampler's last record is 900 s old"
        assert "no rollback ticker" in refused(lambda: tr.start(1, "2026-12-16"))
        ready[0] = None
        assert build() == 3 and not tr.flag.exists() and tr.check(5.0) == "idle"

        doc = tr.start(2, "2026-12-16")
        assert doc["active"] and doc["baseline_report"] == "report 2 h" and build() == 2 and tr.flag.exists(), doc
        assert json.loads(policy.read_text())[MARKER]["id"] == doc["id"] and json.loads(policy.read_text())["cpuCores"] == 18
        assert oct(policy.stat().st_mode & 0o777) == "0o600"
        assert json.loads(tr.pm_active.read_text())["id"] == doc["id"]
        assert "already running" in refused(lambda: tr.start(2, "2026-12-16"))
        # Nine samples above the limit then one below: running. Ten in a row: rollback.
        for _ in range(9):
            assert tr.check(30.0).startswith("running"), tr.read_state()
        assert tr.check(28.0) == "running, high 0"  # at the limit is not above it
        for _ in range(9):
            tr.check(28.01)
        assert tr.check(28.01) == "rolled back: load" and build() == 3 and MARKER not in json.loads(policy.read_text())
        assert not tr.flag.exists() and tr.read_state()[0]["trial_report"] == "report 0 h"
        assert json.loads(policy.read_text()) == base and not tr.pm_active.exists()
        assert tr.read_state()[0]["reinstalled"] == "already as pm installed it"
        assert tr.check(50.0) == "idle"

        # A pm sync that raced the trial's write is lost from the file but not from installed.json:
        # the rollback puts back pm's bytes exactly.
        tr.start(1, "2026-12-16")
        newer = json.dumps(dict(base, slots={**base["slots"], "run": 7}), indent=2).encode() + b"\n"
        pm_bytes[0] = newer
        assert tr.stop("stop: test") and policy.read_bytes() == newer and not tr.pm_active.exists()
        assert tr.read_state()[0]["reinstalled"] == "reinstalled as pm installed it"
        # pm's bytes cannot be read: the pool is still back at 3, with an alert.
        tr.start(1, "2026-12-16")
        pm_bytes[0], notes[:] = Refused("hash mismatch"), []
        assert tr.stop("stop: test") and build() == 3 and not tr.pm_active.exists()
        assert tr.read_state()[0]["reinstalled"] == "not reinstalled: hash mismatch" and len(notes) == 1, notes
        policy.write_text(json.dumps(base, indent=2) + "\n")
        pm_bytes[0] = policy.read_bytes()
        # A stop with nothing to roll back leaves a hand-edited, unmarked policy byte for byte, and
        # the last trial's record as it ended.
        hand = json.dumps(dict(base, slots={**base["slots"], "build": 4})).encode()
        policy.write_bytes(hand)
        before = tr.file.read_bytes()
        assert tr.stop("stop: test") and policy.read_bytes() == hand and tr.file.read_bytes() == before
        policy.write_bytes(pm_bytes[0])
        # An edit to the marked policy during the trial survives the rollback, with an alert.
        tr.start(1, "2026-12-16")
        raw, doc = tr.read_policy()
        doc["slots"]["run"] = 9
        policy.write_text(json.dumps(doc))
        notes.clear()
        assert tr.stop("stop: test") and build() == 3 and json.loads(policy.read_text())["slots"]["run"] == 9
        assert tr.read_state()[0]["reinstalled"] == "skipped: edited during the trial" and len(notes) == 1, notes
        policy.write_bytes(pm_bytes[0])
        # Start refuses a policy pm did not install, and one whose installed bytes cannot be read.
        policy.write_text(json.dumps(dict(base, slots={**base["slots"], "run": 5}), indent=2) + "\n")
        assert "differs from what pm" in refused(lambda: tr.start(1, "2026-12-16")) and build() == 3
        policy.write_bytes(pm_bytes[0])
        pm_bytes[0] = Refused("no installed.json")
        assert "cannot be read back" in refused(lambda: tr.start(1, "2026-12-16")) and not tr.pm_active.exists()
        pm_bytes[0] = policy.read_bytes()
        # A flag that cannot be removed does not undo the rollback or the reinstall.
        tr.start(1, "2026-12-16")
        pm_bytes[0], notes[:] = newer, []
        os.chmod(tr.flag.parent, 0o500)
        try:
            assert tr.stop("stop: test") and policy.read_bytes() == newer and tr.flag.exists()
            assert any("flag remains" in n for n in notes), notes
            assert tr.check(1.0) == "idle, flag remains" and tr.flag.exists()
        finally:
            os.chmod(tr.flag.parent, 0o700)
        assert tr.check(1.0) == "idle, flag removed" and not tr.flag.exists() and tr.check(1.0) == "idle"
        policy.write_text(json.dumps(base, indent=2) + "\n")
        pm_bytes[0] = policy.read_bytes()

        # Idle never visits the flag (on an external disk, where a launchd read can block).
        class NoExternal(Trial):
            @property
            def flag(self):
                raise AssertionError("idle touched the flag")
        quiet = NoExternal(policy, d / "state", nightly, d / "runs" / FLAG_NAME, clock=lambda: clock[0],
                           report=lambda h: "r", capacity=lambda: cap[0], ready=lambda: None, notify=notes.append,
                           pm_active=d / "pm-active", installed_bytes=installed)
        assert quiet.check(50.0) == "idle"

        # The window ends.
        tr.start(1, "2026-12-16")
        clock[0] += 3600
        assert tr.check(1.0) == "ended" and build() == 3

        # A pm sync rewrites the policy without the marker: the trial ends, nothing is written.
        tr.start(1, "2026-12-16")
        policy.write_bytes(pm_bytes[0])
        assert tr.check(1.0) == "ended: policy rewritten" and build() == 3 and not tr.flag.exists()
        assert not tr.pm_active.exists() and tr.read_state()[0]["trial_report"].startswith("report")
        assert not tr.read_state()[0]["active"]

        # Any failure after the first state save rolls back: here pm's trial marker cannot be written.
        good_active, tr.pm_active = tr.pm_active, d / "absent-dir" / "pm-active"
        try:
            refused_or = None
            try:
                tr.start(1, "2026-12-16")
            except OSError as e:
                refused_or = e
            assert refused_or and build() == 3 and not tr.read_state()[0]["active"], tr.read_state()
        finally:
            tr.pm_active = good_active
        # build-slot does not report 2 after the write: start rolls back and refuses.
        cap[0] = 3
        assert "reports capacity 3" in refused(lambda: tr.start(1, "2026-12-16"))
        assert build() == 3 and not tr.flag.exists() and not tr.read_state()[0]["active"]
        cap[0] = TRIAL

        # A crash after the policy write leaves the marker and a lost or malformed state: the next
        # check rolls back by the marker.
        for broken in ("{ corrupt", '{"active": true}', "[1]", '{"active": true, "id": "x", "started_t": 1, "ends_t": NaN}'):
            tr.start(1, "2026-12-16")
            tr.file.write_text(broken)
            assert tr.check(1.0) == "orphan rolled back" and build() == 3, broken
            tr.file.unlink()
            assert tr.check(1.0) == "idle"
        # The flag lost after the policy write comes back at the next check.
        tr.start(1, "2026-12-16")
        tr.flag.unlink()
        assert tr.check(1.0).startswith("running") and tr.flag.exists()
        # A flag that cannot be restored ends the trial, after the window and load checks.
        assert tr.stop("stop: test") and build() == 3
        tr.start(1, "2026-12-16")
        tr.flag.unlink()
        os.chmod(tr.flag.parent, 0o500)
        try:
            assert tr.check(1.0) == "rolled back: flag" and build() == 3, tr.read_state()
        finally:
            os.chmod(tr.flag.parent, 0o700)
        tr.start(1, "2026-12-16")
        tr.file.write_text(json.dumps(dict(tr.read_state()[0], ends_t=10 ** 400)))
        assert tr.check(1.0) == "orphan rolled back" and build() == 3
        tr.file.unlink()
        tr.start(1, "2026-12-16")
        # A pending rollback for this trial never removes another trial's marker.
        raw, doc = tr.read_policy()
        doc[MARKER] = {"id": "someone-else"}
        policy.write_text(json.dumps(doc))
        assert tr.stop("stop: test") and build() == 2 and json.loads(policy.read_text())[MARKER]["id"] == "someone-else"
        assert tr.read_state()[0]["reinstalled"].startswith("skipped") and tr.pm_active.exists()
        policy.write_bytes(pm_bytes[0])

        # The state cannot be saved during the trial: the minute's count would be lost, so it rolls back.
        tr.start(1, "2026-12-16")
        os.chmod(tr.state, 0o500)
        try:
            assert tr.check(30.0) == "rolled back: state" and build() == 3, tr.read_state()
            try:  # while it stays unwritable, every check fails loudly (the sampler alerts); the pool stays 3
                tr.check(1.0)
                raise AssertionError("an unwritable state passed silently")
            except PermissionError:
                pass
            assert build() == 3
        finally:
            os.chmod(tr.state, 0o700)
        assert tr.check(1.0) == "ended: policy rewritten" and tr.check(1.0) == "idle"

        # A policy unreadable during the trial: roll back, pending until it reads again.
        tr.start(1, "2026-12-16")
        policy.chmod(0o000)
        try:
            assert tr.check(1.0) == "rollback pending" and tr.read_state()[0]["pending"]
        finally:
            policy.chmod(0o600)
        assert tr.check(1.0) == "rolled back" and build() == 3 and not tr.read_state()[0]["active"]

        # A read-only lock file does not block a rollback; an empty stop reason still stays pending.
        tr.start(1, "2026-12-16")
        (tr.state / "lock").chmod(0o400)
        try:
            os.chmod(policy.parent, 0o500)
            try:
                assert tr.stop("") is False and tr.read_state()[0]["pending"]
            finally:
                os.chmod(policy.parent, 0o700)
            assert tr.check(1.0) == "rolled back" and build() == 3
        finally:
            (tr.state / "lock").chmod(0o600)

        # A rollback that cannot write stays pending, alerts, and retries on the next check.
        tr.start(1, "2026-12-16")
        notes.clear()
        os.chmod(policy.parent, 0o500)  # no temp file can be created beside the policy
        try:
            assert tr.stop("stop: test") is False and build() == 2 and tr.read_state()[0]["active"]
            assert tr.check(1.0) == "rollback pending" and len(notes) == 2 and tr.flag.exists(), notes
        finally:
            os.chmod(policy.parent, 0o700)
        assert tr.check(1.0) == "rolled back" and build() == 3 and not tr.read_state()[0]["active"]

        # A writer that changes the policy while the trial writes it: the trial gives up.
        raw, doc = tr.read_policy()
        policy.write_text(json.dumps(dict(base, slots={**base["slots"], "build": 4})))
        assert "changed while" in refused(lambda: tr.write_policy(raw, doc)) and build() == 4
        assert "not the baseline" in refused(lambda: tr.start(1, "2026-12-16")) and build() == 4
        assert not list(policy.parent.glob(".capacity-policy.*"))

        # A marked pool at some other value is never written.
        policy.write_text(json.dumps(dict(base, slots={**base["slots"], "build": 4}, **{MARKER: {"id": "x"}})))
        assert tr.check(1.0) == "rollback pending" and build() == 4 and tr.read_state()[0]["active"]
        assert "left alone" in tr.read_state()[0]["error"]

        # pm_installed_policy: the bytes at installed.json's commit, only when they hash as recorded.
        repo = d / "pm"
        git_env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        git_env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        (repo / "src/lib").mkdir(parents=True)
        (repo / POLICY_SRC).write_bytes(b'{"slots": {"build": 3}}\n')
        for cmd in (["init", "-q"], ["add", "."], ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "p"]):
            subprocess.run(["git", "-C", str(repo), *cmd], check=True, env=git_env)
        sha = subprocess.run(["git", "-C", str(repo), "rev-parse", "HEAD"], capture_output=True, text=True,
                             check=True, env=git_env).stdout.strip()
        inst = d / "installed.json"
        good = hashlib.sha256(b'{"slots": {"build": 3}}\n').hexdigest()
        inst.write_text(json.dumps({"sha": sha, "files": {POLICY_DEST: good}}))
        assert pm_installed_policy(inst, repo) == b'{"slots": {"build": 3}}\n'
        inst.write_text(json.dumps({"sha": sha, "files": {POLICY_DEST: "0" * 64}}))
        assert "does not match" in refused(lambda: pm_installed_policy(inst, repo))
        # The cache serves the verified bytes without git; a changed hash goes back to git.
        inst.write_text(json.dumps({"sha": sha, "files": {POLICY_DEST: good}}))
        cache = d / "pm-policy.bytes"
        assert pm_installed_policy(inst, repo, cache) == cache.read_bytes() == b'{"slots": {"build": 3}}\n'
        assert oct(cache.stat().st_mode & 0o777) == "0o600"
        assert pm_installed_policy(inst, d / "no-repo", cache) == b'{"slots": {"build": 3}}\n'
        inst.write_text(json.dumps({"sha": sha, "files": {POLICY_DEST: "1" * 64}}))
        try:
            pm_installed_policy(inst, d / "no-repo", cache)
            raise AssertionError("a changed hash was served from the cache")
        except subprocess.CalledProcessError:
            pass

        # The common dir is found without the git binary, for a checkout and for a worktree's gitfile.
        real_run, subprocess.run = subprocess.run, None
        try:
            main = d / "repo"
            (main / ".git" / "worktrees" / "w").mkdir(parents=True)
            (main / ".git" / "worktrees" / "w" / "commondir").write_text("../..\n")
            (d / "w" / "scripts").mkdir(parents=True)
            (d / "w" / ".git").write_text(f"gitdir: {main / '.git' / 'worktrees' / 'w'}\n")
            assert flag_path(d / "w" / "scripts") == (main / ".git").resolve() / "fn64-gate-runs" / FLAG_NAME
            assert flag_path(main) == (main / ".git").resolve() / "fn64-gate-runs" / FLAG_NAME
            import gate_measure
            with contextlib.redirect_stdout(io.StringIO()) as out:
                assert gate_measure.main(["report", "--hours", "1"]) == 0
            assert out.getvalue(), "report printed nothing without git"
        finally:
            subprocess.run = real_run
        here = Path(__file__).resolve().parent
        git_common = subprocess.run(["git", "rev-parse", "--git-common-dir"], cwd=here, capture_output=True, text=True,
                                    timeout=30).stdout.strip()
        if git_common:  # in a checkout: agrees with git
            assert git_common_dir(here) == (here / git_common).resolve(), (git_common_dir(here), git_common)

        events = [json.loads(x)["event"] for x in tr.events.read_text().splitlines()]
        assert events.count("started") == 19 and events.count("rolled_back") == 19 and events.count("rollback_failed") == 5, events
        assert oct(tr.events.stat().st_mode & 0o777) == "0o600"
        ok = lambda: None  # noqa: E731
        assert "not loaded" in sampler_ready(0, d / "absent.jsonl", lambda: "launchd job x is not loaded")
        assert "no readable sampler record" in sampler_ready(0, d / "absent.jsonl", ok)
        samples = d / "u.jsonl"
        def recs(*rows):
            samples.write_text("".join(json.dumps(r) + "\n" for r in rows))
        idle = [{"t": t, "trial": "idle", "external_readable": True} for t in (-20, 40, 100)]
        recs(*idle[:2], {"t": 100})
        assert "does not run the trial check" in sampler_ready(150, samples, ok)
        assert "age 300 s" in sampler_ready(400, samples, ok) and "age -50 s" in sampler_ready(50, samples, ok)
        recs(*idle[:2], {"t": 100, "trial": "error: ImportError()", "external_readable": True})
        assert "did not all report idle" in sampler_ready(150, samples, ok)
        recs(*idle[:2], {"t": "x", "trial": "idle", "external_readable": True})
        assert "age inf" in sampler_ready(150, samples, ok)
        recs(idle[2])  # one hand-run sample
        assert "not a minute apart" in sampler_ready(150, samples, ok)
        recs(*idle[:2], {"t": 50, "trial": "idle", "external_readable": True})
        assert "not a minute apart" in sampler_ready(150, samples, ok)
        recs({"t": -86400, "trial": "idle", "external_readable": True}, {"t": -86340, "trial": "idle", "external_readable": True}, idle[2])  # day-old, then a hand run
        assert "not a minute apart" in sampler_ready(150, samples, ok)
        recs(*idle[:2], dict(idle[2], external_readable=False))
        assert "cannot read the repository" in sampler_ready(150, samples, ok)
        recs({"t": 0}, *idle)  # an older record before the last three does not count
        assert sampler_ready(150, samples, ok) is None
    print("pipeline_trial self-test ok")
    return 0


def main(argv) -> int:
    if argv == ["--self-test"]:
        return self_test()
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("start")
    s.add_argument("--hours", type=float, default=6.0)
    s.add_argument("--date", default=datetime.now(timezone.utc).strftime("%Y-%m-%d"))
    sub.add_parser("status")
    st = sub.add_parser("stop")
    st.add_argument("--reason", default="stopped by hand")
    ns = ap.parse_args(argv)
    tr = Trial()
    try:
        if ns.cmd == "start":
            doc = tr.start(ns.hours, ns.date)
            print(f"pipeline-trial: build pool {TRIAL} until {now_iso(doc['ends_t'])} (trial {doc['id']})")
        elif ns.cmd == "stop":
            ok = tr.stop(ns.reason)
            print(json.dumps(tr.read_state()[0], indent=2))
            return 0 if ok else 1
        elif ns.cmd == "status":
            doc, err = tr.read_state()
            print(json.dumps(doc, indent=2) if not err else f"state unreadable: {err}")
            if tr.events.exists():
                print("\n".join(tr.events.read_text().splitlines()[-5:]))
    except Refused as e:
        print(f"pipeline-trial: refused: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
