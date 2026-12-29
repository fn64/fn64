#!/usr/bin/env python3
"""One utilization sample for the Studio pipeline, appended to a jsonl file.

    pipeline-util-log.py [--out PATH] [--repo PATH]     take one sample (run it every minute)
    pipeline-util-log.py summary [--out PATH] [--hours N]   queue wait and load over the last N hours
    pipeline-util-log.py --self-test

Default output: ~/.local/state/pm/fn64-util.jsonl (0600). One record per sample:
  t (epoch s), load1/5/15, build and run slot pools {active, capacity, waiting}, ship_lock
  {holder, age_s, waiters}, gates_running (live fn64-gate-runs pidfiles), rustc {procs, cores}
  (cores the rustc processes visible now used since the previous sample, all of it for one born
  since then; a rustc that starts and ends between samples is missed, and most do), sccache
  {cores} (compile CPU the sccache server reaped since the previous sample, every compile it ran:
  the measure to use, since sccache is the global rustc-wrapper; null off macOS or across a
  server restart), trial (what the build-pool concurrency trial's minute check did:
  pipeline_trial.py, which relies on this sampler to roll it back), landing_queue (entries
  waiting in the merge train), disk {data_free_gib, external_free_gib, warn}: warn is true below
  DISK_WARN_GIB (50) free on the Data volume, and a sample with warn also prints one line to stderr.
"waiting" is the number of `build-slot.mjs exec --pool X` processes beyond the pool's live
holders: those are queued behind it. The goal state ("only more hardware would help") is CPU
near capacity (load1 near the core count) with waiting, ship-lock waiters and lock age near zero.
"""
from __future__ import annotations

import argparse
import contextlib
import io
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gate_measure  # noqa: E402

STATE = Path.home() / ".local" / "state" / "pm"
DEFAULT_OUT = STATE / "fn64-util.jsonl"
SLOT_CLI = Path.home() / ".config" / "pm" / "bin" / "build-slot.mjs"
SHIP_LOCK = Path.home() / ".config" / "pm" / "bin" / "ship-lock.mjs"
DEFAULT_REPO = str(Path(os.environ.get("FN64_CODE_ROOT") or "/Volumes/External/Code") / "fn64")
DATA_VOLUME = "/System/Volumes/Data"
EXTERNAL_VOLUME = os.environ.get("FN64_EXTERNAL_VOLUME") or "/Volumes/External"
DISK_WARN_GIB = 50


NODE = shutil.which("node") or "/opt/homebrew/bin/node"


def run(*cmd: str, timeout: float = 10) -> str:
    try:
        return subprocess.run(cmd, capture_output=True, text=True, timeout=timeout).stdout
    except (OSError, subprocess.SubprocessError):
        return ""


def pool_status(pool: str) -> dict:
    try:
        d = json.loads(run(NODE, str(SLOT_CLI), "status", "--pool", pool))
        return {"active": d["active"], "capacity": d["capacity"]}
    except (ValueError, KeyError):
        return {"active": None, "capacity": None}


def ps_rows() -> list[tuple[int, int, float, str, str]]:
    """(pid, ppid, cpu_s, comm, args) for every process."""
    rows = []
    for line in run("ps", "-A", "-o", "pid=,ppid=,time=,comm=,args=").splitlines():
        f = line.split(None, 4)
        if len(f) < 5:
            continue
        parts = f[2].replace("-", ":").split(":")
        cpu = sum(float(p) * m for p, m in zip(reversed(parts), (1, 60, 3600, 86400)))
        rows.append((int(f[0]), int(f[1]), cpu, f[3], f[4]))
    return rows


def count_waiters(rows, pool: str) -> int:
    return sum(1 for _, _, _, comm, args in rows if "build-slot.mjs" in args and f"exec --pool {pool}" in args and comm.endswith("node"))


def ship_lock(repo: str) -> dict:
    try:
        status = json.loads(run(NODE, str(SHIP_LOCK), "status", "--repo", repo)) or {}
    except ValueError:
        status = {}
    owner = status.get("owner") or {}
    age = round(time.time() - owner["acquired_ms"] / 1000) if owner.get("acquired_ms") else None
    return {"holder": owner.get("holder"), "age_s": age, "waiters": len(status.get("queue") or [])}


def gates_running(repo: str) -> int:
    n = 0
    for pidfile in Path(repo, ".git", "fn64-gate-runs").glob("*.pid"):
        try:
            pid = int(pidfile.read_text().split()[0])
            os.kill(pid, 0)
            n += 1
        except (OSError, ValueError, IndexError):
            pass
    return n


def landing_queue(repo: str) -> int:
    try:
        return len(list(Path(repo, ".git", "fn64-land-train", "queue").glob("*.json")))
    except OSError:
        return 0


def rustc_cores(rows, prev: dict[int, float], dt: float) -> tuple[dict, dict[int, float]]:
    # `ps -o comm=` next to `args=` is cut to 16 characters on macOS, so the executable is the
    # first word of args.
    now = {pid: cpu for pid, _, cpu, _, args in rows if args.split(None, 1)[0].endswith("/rustc")}
    used = sum(max(0.0, cpu - prev.get(pid, 0.0)) for pid, cpu in now.items())
    return {"procs": len(now), "cores": round(used / dt, 1) if dt > 0 else None}, now


def sccache_cores(rows, prev: dict[int, float], dt: float, reaped=gate_measure.reaped_children_s) -> tuple[dict, dict[int, float]]:
    table = {pid: gate_measure.Proc(ppid, cpu, os.path.basename(args.split(None, 1)[0]))
             for pid, ppid, cpu, _, args in rows}
    now = gate_measure.servers_reaped(table, reaped)
    used = gate_measure.reaped_delta(prev, now)
    return {"cores": round(used / dt, 1) if used is not None and dt > 0 else None}, now


TRIAL_DEADLINE_S = 20
SAMPLE_DEADLINE_S = 25


@contextlib.contextmanager
def deadline(seconds: int, what: str):
    """Abort a blocked call: under launchd an open() on an external disk can wait for removable-
    volume consent indefinitely. A raising SIGALRM handler ends it (PEP 475 retries only when the
    handler returns), as SIGTERM ended the git that hung there on 16 Dec."""
    def fire(*_):
        raise TimeoutError(f"{what} took over {seconds} s")
    old = signal.signal(signal.SIGALRM, fire)
    signal.alarm(seconds)
    try:
        yield
    finally:
        signal.alarm(0)
        signal.signal(signal.SIGALRM, old)


def external_readable(repo: str) -> bool:
    """Whether this process can read the repo's git directory (launchd agents can
    lose that consent; gates_running then reads 0 without complaint)."""
    try:
        os.listdir(Path(repo, ".git"))
        return True
    except OSError:
        return False


def trial_tick(load1: float, trial=None) -> str:
    """The concurrency trial's minute check; a failure is reported, never raised."""
    try:
        if trial is None:
            import pipeline_trial
            trial = pipeline_trial.Trial()
        with deadline(TRIAL_DEADLINE_S, "the trial check"):
            return trial.check(load1)
    except Exception as e:  # noqa: BLE001 - the sample is still written
        print(f"pipeline-util-log: ALERT: the concurrency trial check failed: {e!r}", file=sys.stderr)
        return f"error: {e!r}"


def free_gib(path: str) -> float | None:
    try:
        st = os.statvfs(path)
    except OSError:
        return None
    return round(st.f_bavail * st.f_frsize / 2**30, 1)


def disk() -> dict:
    data = free_gib(DATA_VOLUME)
    return {"data_free_gib": data, "external_free_gib": free_gib(EXTERNAL_VOLUME),
            "warn": data is not None and data < DISK_WARN_GIB}


def sample(repo: str, prev_state: Path, load=None) -> dict:
    rows = ps_rows()
    try:
        prev = json.loads(prev_state.read_text())
        prev_t, prev_cpu = prev["t"], {int(k): v for k, v in prev["cpu"].items()}
        prev_srv = {int(k): v for k, v in prev.get("sccache", {}).items()}
    except (OSError, ValueError, KeyError, AttributeError, TypeError):
        prev_t, prev_cpu, prev_srv = None, {}, {}
    now_t = time.time()
    dt = (now_t - prev_t) if prev_t else 0
    rustc, cpu_now = rustc_cores(rows, prev_cpu, dt)
    sccache, srv_now = sccache_cores(rows, prev_srv, dt)
    try:
        prev_state.write_text(json.dumps({"t": now_t, "cpu": cpu_now, "sccache": srv_now}))
    except OSError:
        pass
    load = load or os.getloadavg()
    pools = {}
    for pool in ("build", "run"):
        s = pool_status(pool)
        s["waiting"] = max(0, count_waiters(rows, pool) - (s["active"] or 0))
        pools[pool] = s
    readable = external_readable(repo)  # unreadable counts are unknown (null), not 0
    return {"t": int(now_t), "load1": round(load[0], 2), "load5": round(load[1], 2), "load15": round(load[2], 2),
            "build": pools["build"], "run": pools["run"], "ship_lock": ship_lock(repo),
            "gates_running": gates_running(repo) if readable else None, "rustc": rustc, "sccache": sccache,
            "landing_queue": landing_queue(repo) if readable else None, "disk": disk(), "external_readable": readable}


def tick(repo: str, prev_state: Path, load, trial=None, sampler=None) -> dict:
    """One minute: the trial check first, so no sampling failure can skip a rollback."""
    status = trial_tick(load[0], trial)
    try:
        with deadline(SAMPLE_DEADLINE_S, "sampling"):
            record = (sampler or sample)(repo, prev_state, load)
    except Exception as e:
        print(f"pipeline-util-log: ALERT sampling failed: {e!r}", file=sys.stderr)
        record = {"t": int(time.time()), "error": repr(e), "disk": {"warn": False}}
    record["trial"] = status
    return record


def append(out: Path, record: dict) -> None:
    out.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    fd = os.open(out, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
    try:
        os.write(fd, (json.dumps(record, sort_keys=True) + "\n").encode())
    finally:
        os.close(fd)


def summary(out: Path, hours: float) -> str:
    cutoff = time.time() - hours * 3600
    recs = []
    for line in out.read_text().splitlines():
        try:
            r = json.loads(line)
        except ValueError:
            continue
        if r.get("t", 0) >= cutoff:
            recs.append(r)
    failed = sum(1 for r in recs if "error" in r)
    recs = [r for r in recs if "error" not in r]
    if not recs:
        return f"no samples in the window ({failed} failed)"
    def mean(xs):
        xs = [x for x in xs if x is not None]
        return round(sum(xs) / len(xs), 1) if xs else None
    def frac(pred):
        return round(100 * sum(1 for r in recs if pred(r)) / len(recs))
    load1 = sorted(r["load1"] for r in recs)
    lines = [
        f"{len(recs)} samples over {hours:g} h" + (f" ({failed} failed, left out)" if failed else ""),
        f"load1 mean {mean(load1)}, p90 {load1[int(0.9 * (len(load1) - 1))]}, max {load1[-1]}; above 24 for {frac(lambda r: r['load1'] > 24)}% of samples",
        f"build slots waiting: mean {mean([r['build']['waiting'] for r in recs])}, nonzero {frac(lambda r: r['build']['waiting'] > 0)}% of samples",
        f"run slots waiting: mean {mean([r['run']['waiting'] for r in recs])}, nonzero {frac(lambda r: r['run']['waiting'] > 0)}% of samples",
        f"ship-lock held {frac(lambda r: r['ship_lock']['holder'])}% of samples, mean age when held {mean([r['ship_lock']['age_s'] for r in recs if r['ship_lock']['holder']])} s, waiters mean {mean([r['ship_lock']['waiters'] for r in recs])}",
        f"gates running: mean {mean([r['gates_running'] for r in recs])}; landing queue mean {mean([r['landing_queue'] for r in recs])}",
        f"rustc cores: mean {mean([r['rustc']['cores'] for r in recs])}; sccache compile cores: mean {mean([(r.get('sccache') or {}).get('cores') for r in recs])}",
        f"Data volume free: min {min((r['disk']['data_free_gib'] for r in recs if r.get('disk', {}).get('data_free_gib') is not None), default=None)} GiB; below {DISK_WARN_GIB} GiB in {frac(lambda r: r.get('disk', {}).get('warn'))}% of samples",
    ]
    return "\n".join(lines)


def self_test() -> int:
    assert ps_rows(), "ps returned nothing"
    rows = [(1, 0, 0.0, "/usr/bin/node", "node /x/build-slot.mjs exec --pool build --holder a -- cargo"),
            (2, 0, 0.0, "/usr/bin/node", "node /x/build-slot.mjs exec --pool build --holder b -- cargo"),
            (3, 0, 0.0, "/usr/bin/node", "node /x/build-slot.mjs exec --pool run --holder c -- x"),
            (4, 1, 5.0, "/x/rustc", "/x/rustc a"), (5, 1, 9.0, "/x/rustc", "/x/rustc b"),
            (7, 1, 4.0, "/opt/homebrew/bi", "/opt/homebrew/bin/sccache rustc c"),
            (8, 9, 2.0, "/x/rustc", "/x/rustc born")]
    assert count_waiters(rows, "build") == 2 and count_waiters(rows, "run") == 1
    cores, cpu = rustc_cores(rows, {4: 3.0, 5: 9.0, 6: 1.0}, 2.0)
    assert cores == {"procs": 3, "cores": 2.0} and cpu == {4: 5.0, 5: 9.0, 8: 2.0}, (cores, cpu)
    srv = rows + [(20, 1, 0.0, "/opt/homebrew/bi", "/opt/homebrew/bin/sccache")]
    counter = {20: 130.0}
    assert sccache_cores(srv, {20: 100.0}, 10.0, counter.get) == ({"cores": 3.0}, {20: 130.0})
    assert sccache_cores(srv, {}, 10.0, counter.get)[0] == {"cores": None}  # first sample
    assert sccache_cores(srv, {19: 50.0}, 10.0, counter.get)[0] == {"cores": None}  # server restarted
    assert sccache_cores(srv, {20: 100.0}, 10.0, lambda pid: None) == ({"cores": None}, {})  # counter unreadable
    assert sccache_cores(rows, {20: 100.0}, 10.0, counter.get)[0] == {"cores": None}  # no server
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "sub" / "u.jsonl"
        for load in (10.0, 30.0):
            append(out, {"t": int(time.time()), "load1": load, "load5": load, "load15": load, "build": {"waiting": 0},
                         "run": {"waiting": 1}, "ship_lock": {"holder": "x", "age_s": 60, "waiters": 1},
                         "gates_running": 2, "rustc": {"cores": 4.0}, "landing_queue": 1,
                         "disk": {"data_free_gib": 10.0 if load > 20 else 200.0, "external_free_gib": 500.0, "warn": load > 20}})
        assert oct(out.stat().st_mode & 0o777) == "0o600"
        text = summary(out, 1)
        assert "2 samples" in text and "above 24 for 50%" in text and "mean age when held 60.0 s" in text, text
        assert "min 10.0 GiB" in text and "below 50 GiB in 50%" in text, text
        append(out, {"t": int(time.time()), "error": "TypeError()", "disk": {"warn": False}, "trial": "idle"})
        assert "2 samples over 1 h (1 failed, left out)" in summary(out, 1), summary(out, 1)
        assert free_gib("/") > 0 and free_gib("/nonexistent-xyz") is None
        rec = sample(DEFAULT_REPO if Path(DEFAULT_REPO).is_dir() else tmp, Path(tmp) / "prev.json")
        assert {"t", "load1", "build", "run", "ship_lock", "gates_running", "rustc", "sccache", "disk"} <= set(rec), rec
        blind = sample(tmp, Path(tmp) / "prev2.json")  # no .git here: unreadable, so unknown counts
        assert blind["external_readable"] is False and blind["gates_running"] is None and blind["landing_queue"] is None, blind
        assert rec["sccache"]["cores"] is None, rec  # no previous sample

    class FakeTrial:
        def check(self, load1):
            if load1 > 100:
                raise OSError("boom")
            return f"running at {load1}"
    assert trial_tick(5.0, FakeTrial()) == "running at 5.0"
    with contextlib.redirect_stderr(io.StringIO()) as err:
        assert trial_tick(500.0, FakeTrial()) == "error: OSError('boom')"
    assert "trial check failed" in err.getvalue()

    def broken(*_):
        raise TypeError("prev is null")
    with contextlib.redirect_stderr(io.StringIO()) as err:
        rec = tick("/x", Path("/nonexistent/prev"), (5.0, 0, 0), FakeTrial(), broken)
    assert rec["trial"] == "running at 5.0" and "prev is null" in rec["error"] and "ALERT" in err.getvalue(), rec
    with tempfile.TemporaryDirectory() as tmp:
        prev = Path(tmp) / "u.prev"
        prev.write_text("null")
        assert "build" in sample("/x", prev, (1.0, 1.0, 1.0)) and json.loads(prev.read_text())["t"]
    # A deadline ends a read that would block forever (a pipe nobody writes, as an External open
    # waiting for consent), and the trial check reports it instead of hanging the sampler.
    global TRIAL_DEADLINE_S
    r_fd, w_fd = os.pipe()

    class BlockedTrial:
        def check(self, load1):
            return os.read(r_fd, 1)
    saved, TRIAL_DEADLINE_S = TRIAL_DEADLINE_S, 1
    try:
        t0 = time.monotonic()
        with contextlib.redirect_stderr(io.StringIO()):
            got = trial_tick(1.0, BlockedTrial())
        assert got.startswith("error: TimeoutError") and time.monotonic() - t0 < 5, got
        assert signal.getsignal(signal.SIGALRM) in (signal.SIG_DFL, None) and signal.alarm(0) == 0
    finally:
        TRIAL_DEADLINE_S = saved
        os.close(r_fd)
        os.close(w_fd)
    with tempfile.TemporaryDirectory() as tmp:
        assert external_readable(tmp) is False
        Path(tmp, ".git").mkdir()
        assert external_readable(tmp) is True
    print("pipeline-util-log self-test ok")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("cmd", nargs="?", choices=["summary"])
    parser.add_argument("--out", default=str(DEFAULT_OUT))
    parser.add_argument("--repo", default=DEFAULT_REPO)
    parser.add_argument("--hours", type=float, default=1.0)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    out = Path(args.out)
    if args.cmd == "summary":
        print(summary(out, args.hours))
        return 0
    load = os.getloadavg()  # one reading: the record rounds it, the trial check gets it raw
    record = tick(args.repo, out.with_name(out.stem + ".prev"), load)
    append(out, record)
    if record["disk"]["warn"]:
        print(f"pipeline-util-log: WARNING Data volume has {record['disk']['data_free_gib']} GiB free (< {DISK_WARN_GIB})", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
