#!/usr/bin/env python3
"""Lifecycle and CPU records for each local gate.

    gate_measure.py wrap --holder NAME -- COMMAND...   run one gate and record it (local-gate.sh does this)
    gate_measure.py report [--hours N]                 wait, run and CPU quantiles per class, mode and scope,
                                                       then the merge train's landings per hour and
                                                       enqueue-to-push p50/p90
    gate_measure.py --self-test

local-gate.sh re-execs itself under `wrap` once per gate (it skips the wrapper when
$FN64_GATE_KEY is set), after the supervisor (pipeline-gate-run.py) and before the slot. The
wrapper only measures: it runs the gate as a child in its own process group (no new group),
does nothing on SIGINT/SIGTERM/SIGHUP (the gate's group gets them: every stop in this pipeline
signals the group, and a standalone gate's own pid is still the supervisor's), and exits the
way the gate did, by the same signal if the gate died of one. A measurement fault prints a
warning and never changes the gate's result.

Records: one JSON line per event in <git-common-dir>/fn64-gate-runs/gate-events.jsonl
($FN64_GATE_EVENTS for the gate's steps), kept across runs; the events of one gate share
$FN64_GATE_KEY.
    queued    the gate started: holder, class, argv, head
    admitted  the gate holds its build slot: target_dir, jobs (local-gate.sh)
    started   the gate knows its mode and scope (local-gate.sh)
    ended     rc (negative: died of that signal), cpu
`class` is $FN64_GATE_CLASS: land (land.sh), train (the merge train), watch (main-watch), else
standalone. A fixture or self-test clears FN64_GATE_* first, like the step timings
(scripts/test-gate-self-test-timings.py checks both).

CPU: rustc runs under the sccache server (the global rustc-wrapper, a daemon), not under the
cargo that asked for it, so a gate's own rusage misses its compiles, and a once-a-minute
sampler misses most rustc processes, which live seconds. `ended.cpu` therefore has:
    tree_s         the gate's own process tree as reaped (wait4 rusage of the gate)
    compile_s      compiles the sccache server ran for this gate: a poller matches the server's
                   child processes every POLL_S by the --out-dir / -o path the gate's own sccache
                   client passed. A lower bound: a compile shorter than a poll is missed, and so
                   is the last poll interval of each. Two gates sharing one target dir would
                   share deps/ and be mixed up, and a reused pid whose name and CPU do not
                   go down keeps its old argv. null when the poller did not finish or ps
                   never answered.
    compile_procs  how many server children were attributed
    server_all_s   everything the server compiled over the same interval, for every gate and
                   caller (macOS proc_pid_rusage ri_child_*; null elsewhere or across a restart)
"""
from __future__ import annotations

import contextlib
import ctypes
import io
import json
import os
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import NamedTuple

EVENTS_ENV = "FN64_GATE_EVENTS"
KEY_ENV = "FN64_GATE_KEY"
CLASS_ENV = "FN64_GATE_CLASS"
EVENTS_NAME = "gate-events.jsonl"
SERVER = "sccache"
OUT_FLAGS = ("--out-dir", "-o")
POLL_S = 1.0
PS_TIMEOUT_S = 3
JOIN_S = 2 * PS_TIMEOUT_S + 1
STOPS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)


def warn(msg):
    print(f"gate-measure: {msg}", file=sys.stderr, flush=True)


def append_event(event: str, fields: dict, env=os.environ) -> None:
    path, key = env.get(EVENTS_ENV), env.get(KEY_ENV)
    if not path or not key:
        return
    line = (json.dumps({"event": event, "key": key, "t": round(time.time(), 1), **fields}, sort_keys=True) + "\n").encode()
    try:
        # Nonblocking and regular-file only: a FIFO or device here must not hang or feed a gate.
        fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT | os.O_NONBLOCK | os.O_NOFOLLOW, 0o600)
        try:
            if not stat.S_ISREG(os.fstat(fd).st_mode):
                raise OSError("not a regular file")
            if os.write(fd, line) != len(line):
                raise OSError("short write; the file may now hold a partial line")
        finally:
            os.close(fd)
    except OSError as e:
        warn(f"{event} record not written to {path}: {e}")


def read_events(path) -> dict[str, dict]:
    """Key -> {event name: record}; a malformed line is skipped."""
    gates: dict[str, dict] = {}
    try:
        lines = Path(path).read_text(encoding="utf-8").splitlines()
    except (OSError, UnicodeDecodeError):
        return gates
    for line in lines:
        try:
            rec = json.loads(line)
            gates.setdefault(str(rec["key"]), {})[str(rec["event"])] = rec
        except (ValueError, KeyError, TypeError):
            continue
    return gates


def quantile(xs, q):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(q * len(xs)))] if xs else None


def report(path, since: float) -> str:
    """Wait and run are timed only for gates that recorded `admitted` (a gate refused before its
    slot has neither); CPU only where `ended` has it."""
    rows = {}
    for ev in read_events(path).values():
        q, a, s, e = (ev.get(k) for k in ("queued", "admitted", "started", "ended"))
        if not q or not e or q["t"] < since:
            continue
        group = (q.get("class", "?"), (s or {}).get("mode", "-"), ((s or {}).get("scope") or "-").split(":")[0])
        r = rows.setdefault(group, {"n": 0, "pass": 0, "wait": [], "run": [], "tree": [], "compile": []})
        r["n"] += 1
        r["pass"] += e.get("rc") == 0
        if a:
            r["wait"].append(a["t"] - q["t"])
            r["run"].append(e["t"] - a["t"])
        cpu = e.get("cpu") or {}
        for field, name in (("tree_s", "tree"), ("compile_s", "compile")):
            if isinstance(cpu.get(field), (int, float)):
                r[name].append(cpu[field])
    if not rows:
        return "no gates in the window"

    def pq(xs):
        return "-" if not xs else f"{quantile(xs, .5):.0f}/{quantile(xs, .9):.0f}"
    out = ["class mode scope: gates (passed)  wait p50/p90 s  run p50/p90 s  tree cpu p50/p90 s  compile cpu p50/p90 s"]
    for (cls, mode, scope), r in sorted(rows.items()):
        out.append(f"{cls} {mode} {scope}: {r['n']} ({r['pass']})  {pq(r['wait'])}  {pq(r['run'])}  {pq(r['tree'])}  {pq(r['compile'])}")
    return "\n".join(out)


def train_report(results_dir, since: float, now: float) -> str:
    """The merge train's results (<git-common-dir>/fn64-land-train/results/*.json): landings per
    hour over the window and enqueue-to-push (enqueued to resolved) for landed entries. Results
    written before the train recorded `enqueued` count as landings but have no latency."""
    landed, other, waits = 0, 0, []
    for f in Path(results_dir).glob("*.json"):
        try:
            r = json.loads(f.read_text())
            at = float(r["at"])
        except (OSError, ValueError, KeyError, TypeError):
            continue
        if at < since:
            continue
        if r.get("status") != "landed":
            other += 1
            continue
        landed += 1
        if isinstance(r.get("enqueued"), (int, float)):
            waits.append(at - r["enqueued"])
    hours = max((now - since) / 3600, 1e-9)
    lat = "-" if not waits else f"{quantile(waits, .5):.0f}/{quantile(waits, .9):.0f} s over {len(waits)}"
    return f"train: {landed} landed ({landed / hours:.2f}/h), {other} not landed; enqueue-to-push p50/p90 {lat}"


def cpu_seconds(field: str) -> float:
    """ps time: [[dd-]hh:]mm:ss[.cc]."""
    parts = field.replace("-", ":").split(":")
    return sum(float(p) * m for p, m in zip(reversed(parts), (1, 60, 3600, 86400)))


class Proc(NamedTuple):
    ppid: int
    cpu_s: float
    name: str


def ps_table() -> dict[int, Proc]:
    try:
        out = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,time=,comm="], capture_output=True, timeout=PS_TIMEOUT_S).stdout
    except (OSError, subprocess.SubprocessError):
        return {}
    rows = {}
    for line in out.decode(errors="replace").splitlines():
        f = line.split(None, 3)
        if len(f) == 4:
            try:
                rows[int(f[0])] = Proc(int(f[1]), cpu_seconds(f[2]), os.path.basename(f[3].strip()))
            except ValueError:
                continue
    return rows


def ps_args(pids) -> dict[int, list[str]]:
    """Whitespace-split argv: ps does not quote, see out_paths."""
    if not pids:
        return {}
    try:
        out = subprocess.run(["ps", "-o", "pid=,args=", "-p", ",".join(map(str, pids))],
                             capture_output=True, timeout=PS_TIMEOUT_S).stdout
    except (OSError, subprocess.SubprocessError):
        return {}
    got = {}
    for line in out.decode(errors="replace").splitlines():
        f = line.split()
        if f and f[0].isdigit():
            got[int(f[0])] = f[1:]
    return got


def out_paths(argv) -> set[str]:
    """Output paths after --out-dir / -o. A value is kept only when the next word is a flag or
    the end, so a path with a space (split by ps into two words) is dropped, not cut short."""
    got = set()
    for i, a in enumerate(argv[:-1]):
        if a in OUT_FLAGS and (i + 2 >= len(argv) or argv[i + 2].startswith("-")):
            got.add(argv[i + 1])
    return got


def descendants(rows: dict[int, Proc], root: int) -> set[int]:
    kids: dict[int, list[int]] = {}
    for pid, p in rows.items():
        kids.setdefault(p.ppid, []).append(pid)
    seen, todo = set(), [root]
    while todo:
        pid = todo.pop()
        if pid not in seen and (pid == root or pid in rows):
            seen.add(pid)
            todo.extend(kids.get(pid, ()))
    return seen


def servers(rows: dict[int, Proc]) -> set[int]:
    """sccache server processes: daemonized, so their parent is init/launchd."""
    return {pid for pid, p in rows.items() if p.name == SERVER and p.ppid == 1}


_TIMEBASE = None


def reaped_children_s(pid: int) -> float | None:
    """CPU seconds of every child `pid` has reaped; None where unsupported (not macOS) or the
    process is gone."""
    global _TIMEBASE
    if sys.platform != "darwin":
        return None
    try:
        lib = ctypes.CDLL("/usr/lib/libproc.dylib")
        lib.proc_pid_rusage.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]
        if _TIMEBASE is None:
            tb = (ctypes.c_uint32 * 2)()
            ctypes.CDLL("/usr/lib/libSystem.B.dylib").mach_timebase_info(tb)
            _TIMEBASE = tb[0] / tb[1] / 1e9
        buf = ctypes.create_string_buffer(512)
        if lib.proc_pid_rusage(pid, 2, buf) != 0:  # RUSAGE_INFO_V2
            return None
    except (OSError, AttributeError):
        return None
    # rusage_info_v2: 16-byte uuid, then uint64s; ri_child_user_time and ri_child_system_time
    # are the 11th and 12th, in mach absolute time units.
    v = struct.unpack_from("<12Q", buf.raw, 16)
    return (v[10] + v[11]) * _TIMEBASE


def servers_reaped(rows, reaped=reaped_children_s) -> dict[int, float]:
    got = {}
    for pid in servers(rows):
        s = reaped(pid)
        if s is not None:
            got[pid] = s
    return got


def reaped_delta(before: dict[int, float], after: dict[int, float]) -> float | None:
    """Only servers alive at both ends: a restarted server's counter starts again from zero."""
    both = before.keys() & after.keys()
    return round(sum(max(0.0, after[p] - before[p]) for p in both), 1) if both else None


class CompileSampler:
    """Compile CPU the sccache server spent for the process tree under `root`."""

    def __init__(self, root: int, table=ps_table, args=ps_args):
        self.root, self.table, self.args = root, table, args
        self.keys: set[str] = set()
        self.argv: dict[int, tuple[str, list[str]]] = {}
        self.live: dict[int, float] = {}
        self.done_s = 0.0
        self.procs = 0
        self.snapshots = 0
        self.probes = self.answered = 0

    def poll(self) -> None:
        rows = self.table()
        if not rows:
            return
        self.snapshots += 1
        for pid, (name, _) in list(self.argv.items()):
            # A pid that is gone, renamed or whose CPU went down is a different process now.
            if pid not in rows or rows[pid].name != name or rows[pid].cpu_s < self.live.get(pid, 0.0):
                del self.argv[pid]
                if pid in self.live:
                    self.done_s += self.live.pop(pid)
        for pid in [p for p in self.live if p not in rows]:
            self.done_s += self.live.pop(pid)
        tree = descendants(rows, self.root)
        clients = [pid for pid in tree if rows[pid].name == SERVER]
        served = [pid for pid, p in rows.items() if pid not in tree and p.ppid in rows
                  and rows[p.ppid].name == SERVER and rows[p.ppid].ppid == 1]
        want = [p for p in clients + served if p not in self.argv]
        got = self.args(want)
        if want:
            self.probes += 1
            self.answered += bool(got)
        self.argv.update({pid: (rows[pid].name, argv) for pid, argv in got.items() if pid in rows})
        for pid in clients:
            self.keys |= out_paths(self.argv.get(pid, ("", []))[1])
        for pid in served:
            if out_paths(self.argv.get(pid, ("", []))[1]) & self.keys:
                if pid not in self.live:
                    self.procs += 1
                self.live[pid] = max(self.live.get(pid, 0.0), rows[pid].cpu_s)

    def total_s(self) -> float:
        return round(self.done_s + sum(self.live.values()), 1)


class Poller:
    """The sampler on its own thread; every fault stays here."""

    def __init__(self, root: int, table=ps_table, args=ps_args, reaped=reaped_children_s, poll_s=POLL_S):
        self.sampler = CompileSampler(root, table, args)
        self.table, self.reaped, self.poll_s = table, reaped, poll_s
        self.stop = threading.Event()
        self.servers0 = self.servers1 = None
        self.ok = False
        self.thread = threading.Thread(target=self.loop, daemon=True)

    def loop(self):
        try:
            self.servers0 = servers_reaped(self.table(), self.reaped)
            while not self.stop.wait(self.poll_s):
                self.sampler.poll()
            self.servers1 = servers_reaped(self.table(), self.reaped)
            self.ok = True
        except Exception as e:  # noqa: BLE001 - a measurement fault must not reach the gate
            warn(f"compile CPU sampling stopped: {e!r}")

    def finish(self, join_s=JOIN_S) -> dict:
        self.stop.set()
        self.thread.join(join_s)
        s = self.sampler
        if self.thread.is_alive() or not self.ok:
            return {"compile_s": None, "compile_procs": None, "server_all_s": None}
        server = reaped_delta(self.servers0, self.servers1)  # needs no ps argv
        if not s.snapshots or (s.probes and not s.answered):
            return {"compile_s": None, "compile_procs": None, "server_all_s": server}
        return {"compile_s": s.total_s(), "compile_procs": s.procs, "server_all_s": server}


def head_sha():
    try:
        r = subprocess.run(["git", "rev-parse", "HEAD"], capture_output=True, text=True, timeout=PS_TIMEOUT_S)
        return r.stdout.strip() if r.returncode == 0 else None
    except (OSError, subprocess.SubprocessError):
        return None


def git_common_dir(start) -> Path:
    """The repository's common git dir, read from `.git` (a dir, or a worktree's gitfile and its
    `commondir`) without the git binary: under launchd, git's open() of a gitfile that points into
    /Volumes/External blocks (macOS removable-volume consent), while Python's own reads do not."""
    for d in (Path(start).resolve(), *Path(start).resolve().parents):
        dot = d / ".git"
        if dot.is_dir():
            return dot
        if dot.is_file():
            text = dot.read_text().strip()
            if not text.startswith("gitdir:"):
                raise ValueError(f"{dot} is not a gitfile")
            gitdir = (d / text.split(":", 1)[1].strip()).resolve()
            common = gitdir / "commondir"
            return (gitdir / common.read_text().strip()).resolve() if common.exists() else gitdir
    raise FileNotFoundError(f"no .git above {start}")


def events_path():
    try:
        common = subprocess.run(["git", "rev-parse", "--git-common-dir"], capture_output=True, text=True,
                                timeout=PS_TIMEOUT_S, check=True).stdout.strip()
        d = Path(common).resolve() / "fn64-gate-runs"
        d.mkdir(parents=True, exist_ok=True)
        return str(d / EVENTS_NAME)
    except (OSError, subprocess.SubprocessError) as e:
        warn(f"no lifecycle records for this gate: {e}")
        return None


def wrap(holder: str, command: list[str], poller=Poller, spawn=subprocess.Popen) -> int:
    started = datetime.now(timezone.utc).isoformat(timespec="seconds")
    # The key is set even when records are unavailable: local-gate.sh wraps only once per gate.
    env = dict(os.environ, **{KEY_ENV: f"{started}-{os.getpid()}"})
    env.pop(EVENTS_ENV, None)
    path = events_path()
    if path:
        env[EVENTS_ENV] = path
    append_event("queued", {"holder": holder, "class": env.get(CLASS_ENV) or "standalone",
                            "argv": command, "head": head_sha()}, env)
    # A handler, not SIG_IGN: exec resets it for the gate. A stop sent to the group before the
    # gate exists would reach no one, so it is latched and sent to the gate once it does; one
    # that lands while Popen returns may reach the gate twice, which only stops it sooner.
    early, child = [], None

    def latch(signum, _frame):
        if child is None:
            early.append(signum)
    for s in STOPS:
        signal.signal(s, latch)
    child = spawn(command, env=env)
    for s in early[:1]:
        with contextlib.suppress(ProcessLookupError):
            os.kill(child.pid, s)
    watch = None
    try:
        watch = poller(child.pid)
        watch.thread.start()
    except Exception as e:  # noqa: BLE001
        warn(f"compile CPU sampling not started: {e!r}")
        watch = None
    status, usage = None, None
    try:
        _, status, usage = os.wait4(child.pid, 0)
    except ChildProcessError:
        pass
    rc = os.waitstatus_to_exitcode(status) if status is not None else 1
    child.returncode = rc
    try:
        cpu = {"tree_s": round(usage.ru_utime + usage.ru_stime, 1) if usage else None}
        cpu.update(watch.finish() if watch else {"compile_s": None, "compile_procs": None, "server_all_s": None})
        append_event("ended", {"rc": rc, "cpu": cpu}, env)
    except Exception as e:  # noqa: BLE001
        warn(f"ended record not written: {e!r}")
    for s in STOPS:
        signal.signal(s, signal.SIG_DFL)
    if rc < 0:
        with contextlib.suppress(OSError, ValueError):
            signal.signal(-rc, signal.SIG_DFL)  # SIGPIPE, say: Python ignores it by default
        os.kill(os.getpid(), -rc)
        return 128 - rc
    return rc


def self_test() -> int:
    assert cpu_seconds("1-02:03:04") == 86400 + 7384 and cpu_seconds("0:01.50") == 1.5
    assert out_paths(["rustc", "--out-dir", "/t/a", "-C", "x", "-o", "/t/b.o"]) == {"/t/a", "/t/b.o"}
    assert out_paths(["rustc", "--out-dir", "/b/one", "lane/deps", "-C", "x"]) == set()
    rows = {1: Proc(0, 0, "launchd"), 10: Proc(1, 0, "python3"), 11: Proc(10, 0, "cargo"), 12: Proc(11, 1, "sccache"),
            13: Proc(11, 1, "sccache"), 20: Proc(1, 50, "sccache"), 21: Proc(20, 4, "rustc"), 22: Proc(20, 3, "rustc"),
            23: Proc(20, 2, "cc"), 30: Proc(1, 0, "zsh"), 31: Proc(30, 0, "sccache")}
    assert descendants(rows, 10) == {10, 11, 12, 13} and servers(rows) == {20}
    argv = {12: ["sccache", "rustc", "--out-dir", "/mine/deps", "-C", "m"], 13: ["sccache", "cc", "-o", "/mine/out/a.o", "-c", "a.c"],
            21: ["rustc", "--out-dir", "/mine/deps", "-C", "m"], 22: ["rustc", "--out-dir", "/theirs/deps", "-C", "m"],
            23: ["cc", "-o", "/mine/out/a.o", "-c", "a.c"], 31: ["sccache", "rustc", "--out-dir", "/theirs/deps", "-C", "m"]}
    asked = []
    s = CompileSampler(10, table=lambda: rows, args=lambda pids: (asked.append(sorted(pids)), {p: argv[p] for p in pids})[1])
    s.poll()
    assert s.keys == {"/mine/deps", "/mine/out/a.o"} and s.total_s() == 6.0 and s.procs == 2, (s.keys, s.total_s())
    assert asked == [[12, 13, 21, 22, 23]], asked
    rows[21] = Proc(20, 9, "rustc")
    del rows[23]
    s.poll()
    assert s.total_s() == 11.0 and s.procs == 2 and 23 not in s.argv and asked[-1] == [], (s.total_s(), asked)
    # pid 21 is reused between polls by another gate's compile (CPU went down): its 9 s stay
    # counted, the new process is looked up again and not attributed.
    rows[21] = Proc(20, 0.5, "rustc")
    argv[21] = ["rustc", "--out-dir", "/theirs/deps", "-C", "m"]
    s.poll()
    assert s.total_s() == 9.0 + 2.0 and s.procs == 2 and asked[-1] == [21], (s.total_s(), asked)
    del rows[21]
    rows[24] = Proc(20, 1, "rustc")
    argv[24] = ["rustc", "--out-dir", "/mine/deps", "-C", "m"]
    s.poll()
    assert s.total_s() == 12.0 and s.procs == 3, s.total_s()
    assert reaped_delta({1: 5.0, 2: 9.0}, {1: 8.0, 3: 1.0}) == 3.0 and reaped_delta({1: 1.0}, {2: 1.0}) is None
    counters = iter([{20: 100.0}, {20: 130.0}])
    p = Poller(10, table=lambda: rows, args=lambda pids: {q: argv[q] for q in pids},
               reaped=lambda pid: next(counters)[pid], poll_s=0.01)
    p.thread.start()
    time.sleep(0.1)
    got = p.finish()
    assert got["server_all_s"] == 30.0 and got["compile_s"] == 1.0 and got["compile_procs"] == 1, got

    def boom():
        raise RuntimeError("ps exploded")
    with contextlib.redirect_stderr(io.StringIO()) as err:
        p = Poller(10, table=boom, poll_s=0.01)
        p.thread.start()
        assert p.finish() == {"compile_s": None, "compile_procs": None, "server_all_s": None}
    assert "ps exploded" in err.getvalue(), err.getvalue()
    for blind in ({"table": lambda: {}}, {"table": lambda: rows, "args": lambda pids: {}}):  # ps never answers
        counters = iter([100.0, 130.0])
        p = Poller(10, reaped=lambda pid: next(counters), poll_s=0.01, **blind)
        p.thread.start()
        argv_case = blind["table"]() != {}
        for _ in range(200):
            if (p.sampler.probes if argv_case else p.sampler.snapshots == 0 and _ >= 5):
                break
            time.sleep(0.01)
        assert p.sampler.probes > 0 or not argv_case, "the argv-failure case never probed"
        server = None if blind["table"]() == {} else 30.0  # the server delta needs no argv
        assert p.finish() == {"compile_s": None, "compile_procs": None, "server_all_s": server}, blind
    if sys.platform == "darwin":
        assert subprocess.run([sys.executable, "-c", "sum(range(3*10**6))"]).returncode == 0
        mine = reaped_children_s(os.getpid())
        assert mine is not None and mine > 0, mine
        assert reaped_children_s(2**22 + 12345) is None
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / EVENTS_NAME
        env = {EVENTS_ENV: str(path), KEY_ENV: "k1"}
        append_event("queued", {"class": "land", "holder": "h"}, env)
        append_event("admitted", {}, env)
        append_event("started", {"mode": "full", "scope": "affected: 3 crates"}, env)
        append_event("ended", {"rc": 0, "cpu": {"tree_s": 100.0, "compile_s": 40.0}}, env)
        append_event("queued", {"class": "land"}, dict(env, **{KEY_ENV: "k2"}))
        append_event("ended", {"rc": 1, "cpu": {"tree_s": None}}, dict(env, **{KEY_ENV: "k2"}))
        append_event("ignored", {}, {EVENTS_ENV: str(path)})
        path.write_text(path.read_text() + "not json\n")
        assert oct(path.stat().st_mode & 0o777) == "0o600"
        gates = read_events(path)
        assert set(gates) == {"k1", "k2"} and set(gates["k1"]) == {"queued", "admitted", "started", "ended"}
        text = report(path, 0).splitlines()
        assert text[1].startswith("land - -: 1 (0)  -  -  -  -"), text
        assert text[2].startswith("land full affected: 1 (1)") and text[2].endswith("100/100  40/40"), text
        assert report(path, time.time() + 60) == "no gates in the window"
        res = Path(tmp) / "results"
        res.mkdir()
        for i, (status, at, enq) in enumerate([("landed", 7200, 7000), ("landed", 7100, 6500), ("landed", 6000, None),
                                               ("ejected", 7000, 6900), ("landed", 100, 50)]):
            (res / f"{i}.json").write_text(json.dumps({"status": status, "at": at, "enqueued": enq}))
        (res / "bad.json").write_text("{")
        assert train_report(res, 3600, 7200) == "train: 3 landed (3.00/h), 1 not landed; enqueue-to-push p50/p90 600/600 s over 2", \
            train_report(res, 3600, 7200)
        fifo = Path(tmp) / "fifo"
        os.mkfifo(fifo)
        with contextlib.redirect_stderr(io.StringIO()) as err:
            append_event("x", {}, {EVENTS_ENV: str(Path(tmp) / "absent" / "e.jsonl"), KEY_ENV: "k"})
            append_event("y", {}, {EVENTS_ENV: str(fifo), KEY_ENV: "k"})
        assert "x record not written" in err.getvalue() and "y record not written" in err.getvalue(), err.getvalue()

        # The wrapper: exit status and signal death pass through; one queued and one ended record
        # per gate under a fresh key; a group SIGTERM reaches the gate, not a wrapper death.
        me = [sys.executable, os.path.abspath(__file__)]
        repo = Path(tmp) / "repo"
        # No GIT_DIR and the like: the fixture repo, not whatever the caller points git at.
        clean = {k: v for k, v in os.environ.items() if not k.startswith(("FN64_GATE", "GIT_"))}
        subprocess.run(["git", "init", "-q", str(repo)], check=True, env=clean)
        events = repo / ".git" / "fn64-gate-runs" / EVENTS_NAME
        common = subprocess.run(["git", "rev-parse", "--git-common-dir"], cwd=repo, env=clean,
                                capture_output=True, text=True, check=True).stdout.strip()
        assert (repo / common).resolve() == (repo / ".git").resolve(), common
        seen = Path(tmp) / "seen"
        r = subprocess.run(me + ["wrap", "--holder", "h1", "--", "bash", "-c", f'echo "$FN64_GATE_KEY $FN64_GATE_EVENTS" > {seen}; exit 7'],
                           cwd=repo, env=dict(clean, FN64_GATE_CLASS="train"))
        assert r.returncode == 7, r
        (g,) = read_events(events).values()
        assert seen.read_text().split() == [g["queued"]["key"], str(events.resolve())], (seen.read_text(), g)
        assert g["queued"]["class"] == "train" and g["queued"]["holder"] == "h1" and g["ended"]["rc"] == 7, g
        assert g["ended"]["cpu"]["tree_s"] is not None and "compile_s" in g["ended"]["cpu"], g
        ready = Path(tmp) / "ready"
        p = subprocess.Popen(me + ["wrap", "--holder", "h2", "--", "bash", "-c",
                                   f"trap 'echo trapped > {seen}; exit 5' TERM; : > {ready}; sleep 30 & wait"],
                             cwd=repo, env=clean, start_new_session=True)
        try:
            for _ in range(400):
                if ready.exists():
                    break
                time.sleep(0.05)
            assert ready.exists(), "the fixture gate never installed its trap"
            os.killpg(p.pid, signal.SIGTERM)
            got = None
            for _ in range(200):  # bounded: a stalled fixture fails here, then is swept below
                got = os.waitid(os.P_PID, p.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
                if got:
                    break
                time.sleep(0.05)
            assert got and got.si_code == os.CLD_EXITED and got.si_status == 5 and seen.read_text().strip() == "trapped", got
        finally:
            # The leader is never reaped before this sweep (alive, or a zombie under WNOWAIT), so
            # its pgid cannot have been reused by another process group.
            with contextlib.suppress(ProcessLookupError, PermissionError):
                os.killpg(p.pid, signal.SIGKILL)
            p.wait(10)
        p = subprocess.Popen(me + ["wrap", "--holder", "h3", "--", "bash", "-c", "kill -TERM $$"], cwd=repo, env=clean)
        assert p.wait(10) == -signal.SIGTERM, p.returncode
        p = subprocess.Popen(me + ["wrap", "--holder", "h4", "--", "bash", "-c", "kill -PIPE $$"], cwd=repo, env=clean)
        assert p.wait(10) == -signal.SIGPIPE, p.returncode
        # A group stop that lands before the gate exists is latched and sent to the gate.
        early = ("import os, signal, subprocess, sys; sys.path.insert(0, sys.argv[1]); import gate_measure as g\n"
                 "def spawn(cmd, env):\n    os.kill(os.getpid(), signal.SIGTERM)\n    return subprocess.Popen(cmd, env=env)\n"
                 "sys.exit(g.wrap('h5', ['bash', '-c', 'trap \"exit 6\" TERM; sleep 5 & wait'], spawn=spawn))")
        r = subprocess.run([sys.executable, "-c", early, os.path.dirname(os.path.abspath(__file__))], cwd=repo, env=clean, timeout=20)
        assert r.returncode in (6, -signal.SIGTERM), r.returncode
        ended = {x["queued"]["holder"]: x["ended"]["rc"] for x in read_events(events).values()}
        assert ended.pop("h5") in (6, -signal.SIGTERM), ended
        assert ended == {"h1": 7, "h2": 5, "h3": -signal.SIGTERM, "h4": -signal.SIGPIPE}, ended
    print("gate_measure self-test ok")
    return 0


def main(argv) -> int:
    if argv == ["--self-test"]:
        return self_test()
    if argv[:1] == ["report"]:
        hours = float(argv[2]) if argv[1:2] == ["--hours"] else 24.0
        try:  # no git: the trial's rollback asks for this report from the launchd sampler
            events = git_common_dir(Path(__file__).resolve().parent) / "fn64-gate-runs" / EVENTS_NAME
            path = str(events) if events.exists() else None
        except (OSError, ValueError) as e:
            path = None
            warn(f"no gate records: {e}")
        now = time.time()
        print(report(path, now - hours * 3600) if path else "no records")
        if path:
            print(train_report(Path(path).parent.parent / "fn64-land-train" / "results", now - hours * 3600, now))
        return 0
    if argv[:2] == ["wrap", "--holder"] and len(argv) >= 5 and argv[3] == "--":
        return wrap(argv[2], argv[4:])
    sys.exit("usage: gate_measure.py wrap --holder NAME -- COMMAND... | report [--hours N] | --self-test")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
