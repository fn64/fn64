#!/usr/bin/env python3
"""Lane babysitter: name the stalls nobody is watching, once per hour per lane and condition.

A lane once sat idle for two hours on a fixed, gated commit because land.sh refused while main was briefly red.
`scan` collects the live pipeline state, evaluates seven conditions, writes the full result to
~/.local/state/pm/fn64-corpus-audit/lane-watch.json and prints one line per condition that fires and is
past its cooldown, so a quiet loop prints nothing.

  (a) unlanded    a lane worktree has commits main lacks, its owner is idle and nothing is gating it (commits
                  whose subject says "never land", "do not land", "do not merge" or "(local" never count)
  (b) main-red    main-watch holds a red marker (failing step, known-flaky or not)
  (c) refused     (a known main breakage from `known_breakage`, matched by reason text and time window, is named as
                  "not the lane's fault" with the owner of the fix) the train ejected a landing, the lane has not retried within refused_retry_min and has not
                  landed since (ejections older than refused_max_hours are history)
  (d) stuck-slot  a build/run slot held past slot_hold_min whose process tree used < slot_cpu_pct_max % CPU over
                  slot_window_min and whose target dir wrote nothing in that window
  (e) idle-lane   a lane with an open assignment (lane-assignments.json: lane, item, assigned_at, thread, not_before)
                  whose owning thread is idle or completed (no background task, not awaiting input) for lane_idle_min.
                  Thread status comes from lane-thread-status.json, which only the steward can fill (t3_thread_list ->
                  status-update); when it is missing or older than status_fresh_min and the lane is quiet in git and
                  processes, the finding is `status-check`, a request to refresh it. Git quiet alone never fires idle
  (f) lock-load   ship-lock held past ship_lock_min, or load1 above load_max for load_min minutes
  (g') launchd-stale a periodic writer (heartbeats in the settings: the util sampler's fn64-util.jsonl, main-watch's alive.json)
                  has not touched its file for max_min minutes: a stuck job, which writes nothing and so never trips (g)
  (h) queue       the ledger's impact queue (nightly/impact-queue.json, read-only here) against lane-assignments.json,
                  for the CoS only: a top-queue_top_n item whose owner has no open lane (owner label -> lane through
                  owner_lanes; an issue number named in an open assignment also counts as owned), two open assignments
                  naming the same issue, and a lane whose only issue sits in the bottom half of the queue while a
                  top item is unowned. Owners are labels, not threads, so this names a route and never nudges a lane
  (g) launchd-tcc a launchd job's last tick logged EINTR, "Interrupted system call" or "Unable to read current working
                  directory" (the tick is what follows the last launchd_ok_markers line of its log; a log older than
                  launchd_fresh_min is history)

Settings: .github/ci/lane-watch.json (lanes, skip_paths, parked, known_flaky, thresholds); keys in the untracked
~/.local/state/pm/fn64-corpus-audit/lane-watch-local.json override them (`parked` entries are added to the tracked ones) (extra_repos lives there: a path that names a
retail title must not enter git). Optional
~/.local/state/pm/fn64-corpus-audit/lane-assignments.json: [{"lane", "item", "assigned_at" (epoch s)}]; without it
(e) is skipped, never guessed. (a) trusts the owning thread's status when it is fresh and otherwise falls back to
process cwds and worktree activity, because a script cannot read thread status itself.

  lane-watch.py scan [--repo DIR] [--no-write]      collect, evaluate, print new findings
  lane-watch.py status-update < threads.json        store a thread status snapshot (see below)
  lane-watch.py ack JOB REASON                      acknowledge a launchd-tcc failure: (g) stays quiet for JOB until a
                                                    healthy launchd tick (launchd_clear_markers) appears after this point,
                                                    and speaks again if the job's escalation lines appear (launchd_escalate)
                                                    or its night misses its start (night_checks)
  lane-watch.py unack JOB
  lane-watch.py --self-test
"""
from __future__ import annotations

import argparse
import calendar
import fnmatch
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path


def default_repo(checkout: Path) -> Path:
    if (checkout / ".git").exists():
        return checkout
    # The installed launcher copies the scripts to a cache outside Git.
    return Path(os.environ.get("FN64_CODE_ROOT") or "/Volumes/External/Code") / "fn64"


REPO = default_repo(Path(__file__).resolve().parent.parent)
STATE_DIR = Path(os.environ.get("FN64_WATCH_STATE") or "~/.local/state/pm/fn64-corpus-audit").expanduser()
OUT_FILE = STATE_DIR / "lane-watch.json"
COOLDOWN_FILE = STATE_DIR / "lane-watch-state.json"
SAMPLES_FILE = STATE_DIR / "lane-watch-cpu.json"
LOCAL_CONFIG = STATE_DIR / "lane-watch-local.json"
STATUS_FILE = STATE_DIR / "lane-thread-status.json"
DEFAULTS = {"status_fresh_min": 10, "known_breakage": [], "ignore_holders": [], "launchd_fresh_min": 30, "launchd_ok_markers": {},
            "launchd_clear_markers": {}, "launchd_escalate": {}, "night_checks": {}, "heartbeats": {},
            "queue_top_n": 5, "queue_max_age_h": 48, "owner_lanes": []}
QUEUE_FILE = STATE_DIR / "nightly/impact-queue.json"
ASSIGNMENTS_FILE = STATE_DIR / "lane-assignments.json"
ACKS_FILE = STATE_DIR / "lane-watch-acks.json"
UTIL_LOG = Path.home() / ".local/state/pm/fn64-util.jsonl"
PM_BIN = Path.home() / ".config/pm/bin"
GATING_COMMANDS = ("land.sh", "local-gate.sh", "land-train", "cargo", "nextest", "rustc")
NOT_LANDABLE = re.compile(r"never land|do not land|do not merge|\(local\b|^\d+ wip\b", re.IGNORECASE)
TCC_PATTERN = re.compile(r"Interrupted system call|\bEINTR\b|Unable to read current working directory")


@dataclass(frozen=True)
class WorktreeState:
    path: str
    branch: str
    lane: str
    unlanded: int
    last_activity: float
    busy: bool
    gating: bool


@dataclass(frozen=True)
class SlotState:
    pool: str
    holder: str
    pid: int
    acquired_at: float
    alive: bool
    cpu_pct: float | None
    target_idle_s: float | None


@dataclass(frozen=True)
class Ejection:
    holder: str
    reason: str
    at: float


@dataclass(frozen=True)
class Assignment:
    lane: str
    item: str
    assigned_at: float
    thread: str | None = None
    not_before: float = 0.0
    open: bool = True


@dataclass(frozen=True)
class ThreadStatus:
    status: str
    updated_at: float
    pending_tasks: int = 0
    waiting_for_input: bool = False
    checked_at: float | None = None


@dataclass(frozen=True)
class Ack:
    reason: str
    lines_since: list[str]
    night_dates: frozenset[str] = frozenset()


@dataclass
class Snapshot:
    now: float
    worktrees: list[WorktreeState] = field(default_factory=list)
    red: dict | None = None
    ejections: list[Ejection] = field(default_factory=list)
    landed_at: dict[str, float] = field(default_factory=dict)
    slots: list[SlotState] = field(default_factory=list)
    ship_lock_holder: str | None = None
    ship_lock_age_s: float | None = None
    load_series: list[tuple[float, float]] = field(default_factory=list)
    launchd_tails: dict[str, tuple[float, list[str]]] = field(default_factory=dict)
    assignments: list[Assignment] | None = None
    remote_activity: dict[str, float] = field(default_factory=dict)
    thread_status: dict[str, ThreadStatus] = field(default_factory=dict)
    thread_status_at: float | None = None
    acks: dict[str, Ack] = field(default_factory=dict)
    heartbeat_at: dict[str, float | None] = field(default_factory=dict)
    queue: list[dict] | None = None


@dataclass(frozen=True)
class Finding:
    condition: str
    lane: str
    detail: str
    action: str

    @property
    def key(self) -> str:
        return f"{self.lane}|{self.condition}"

    def line(self) -> str:
        return f"[{self.condition}] {self.lane}: {self.detail} -> {self.action}"


def parked_now(entry: object, config: dict, now: float) -> bool:
    """A parked branch stays quiet for parked_hours after its parked_at stamp, then fires again."""
    if not isinstance(entry, dict):
        return False
    stamp = calendar.timegm(time.strptime(entry["parked_at"], "%Y-%m-%dT%H:%M:%SZ"))
    return now < stamp + config["parked_hours"] * 3600


def breakage_for(config: dict, reason: str, at: float) -> dict | None:
    """A known main breakage that explains an ejection: reason text plus the window main was broken in. The train's
    reason names the failed gate, not the failing step, so the window is what ties an ejection to the breakage."""
    for b in config["known_breakage"]:
        start = calendar.timegm(time.strptime(b["from"], "%Y-%m-%dT%H:%M:%SZ"))
        end = calendar.timegm(time.strptime(b["until"], "%Y-%m-%dT%H:%M:%SZ")) if b.get("until") else float("inf")
        if b["reason_contains"] in reason and start <= at <= end:
            return b
    return None


def ack_state(job: str, ack: Ack, now: float, config: dict) -> tuple[str, str]:
    """('lapsed'|'quiet'|'escalated', why): a healthy launchd tick after the ack lapses it; bridge-ticker failure or a late night escalates."""
    clear = config["launchd_clear_markers"].get(job)
    if clear and any(re.search(clear, line) for line in ack.lines_since):
        return "lapsed", "a healthy launchd tick followed"
    esc = config["launchd_escalate"].get(job)
    if esc and any(re.search(esc, line) for line in ack.lines_since):
        return "escalated", "the bridge ticker also failed"
    night = config["night_checks"].get(job)
    if night:
        utc = time.gmtime(now)
        minute = utc.tm_hour * 60 + utc.tm_min
        start = int(night["start_utc"][:2]) * 60 + int(night["start_utc"][3:])
        end = int(night["end_utc"][:2]) * 60 + int(night["end_utc"][3:])
        if start + night["grace_min"] < minute < end and time.strftime("%Y-%m-%d", utc) not in ack.night_dates:
            return "escalated", f"tonight's run has not started {night['grace_min']}+ min after {night['start_utc']}Z"
    return "quiet", ""


def lane_name(path: str, config: dict) -> str:
    for lane in config["lanes"]:
        if any(fnmatch.fnmatch(path, g) for g in lane["path_globs"]):
            return lane["name"]
    return Path(path).name


def thread_verdict(snap: Snapshot, thread: str | None, config: dict) -> tuple[str, float]:
    """('unknown'|'active'|'idle', minutes idle). Idle means the thread is idle or completed, runs no background task and
    waits for no input; a status snapshot older than status_fresh_min is no evidence at all."""
    ts = snap.thread_status.get(thread or "")
    checked = ts.checked_at if ts is not None and ts.checked_at is not None else snap.thread_status_at
    if ts is None or checked is None or snap.now - checked > config["status_fresh_min"] * 60:
        return "unknown", 0.0
    if ts.status not in ("idle", "completed") or ts.pending_tasks or ts.waiting_for_input:
        return "active", 0.0
    return "idle", max(0.0, (snap.now - ts.updated_at) / 60)


def evaluate(snap: Snapshot, config: dict) -> list[Finding]:
    found: list[Finding] = []
    now = snap.now
    flaky = config.get("known_flaky", {})

    lane_thread = {a.lane: a.thread for a in (snap.assignments or []) if a.thread}
    for wt in snap.worktrees:
        idle_min = (now - wt.last_activity) / 60
        verdict, thread_idle = thread_verdict(snap, lane_thread.get(wt.lane), config)
        owner_idle = (thread_idle >= config["idle_min"]) if verdict != "unknown" else (
            not wt.busy and idle_min >= config["idle_min"])
        if (wt.unlanded > 0 and not wt.gating and owner_idle and verdict != "active"
                and not parked_now(config["parked"].get(wt.branch), config, now)):
            found.append(Finding("unlanded", wt.lane, f"{wt.branch or wt.path} has {wt.unlanded} commit(s) not on main, "
                                 f"idle {idle_min:.0f} min, nothing gating it",
                                 "nudge the lane to run land.sh" + (" (main is red: wait for green)" if snap.red else "")))

    if snap.red:
        failed = ", ".join(str(s) for s in snap.red.get("failed", [])) or "unknown step"
        owner = next((o for k, o in flaky.items() if k in failed), None)
        verdict = f"known flake (owner {owner})" if owner else "not a known flake"
        found.append(Finding("main-red", "main", f"red at {str(snap.red.get('head', '?'))[:12]}: {failed}; {verdict}",
                             "tell lanes the failing step is a known flake" if owner else "escalate to the CoS"))

    latest = {}
    for e in snap.ejections:
        latest[e.holder] = max(latest.get(e.holder, 0.0), e.at)
    for holder, at in latest.items():
        if any(fnmatch.fnmatch(holder, g) for g in config["ignore_holders"]):
            continue
        age = (now - at) / 60
        if config["refused_retry_min"] <= age < config["refused_max_hours"] * 60 and snap.landed_at.get(holder, 0.0) < at:
            reason = next(e.reason for e in snap.ejections if e.holder == holder and e.at == at)
            retried = any(w.gating or w.busy for w in snap.worktrees if holder in (w.lane, Path(w.path).name))
            known = breakage_for(config, reason, at)
            if known and not retried:
                found.append(Finding("refused", holder, f"known main breakage, not the lane's fault ({known['what']}); ejected {age:.0f} min ago",
                                     f"re-run land.sh on the same tree once the fix ({known['owner']}) is on main"))
            elif not retried:
                found.append(Finding("refused", holder, f"train ejected the landing {age:.0f} min ago, no retry: {reason[:140]}",
                                     "tell the lane to rebase on origin/main and run land.sh again"))

    for s in snap.slots:
        held = (now - s.acquired_at) / 60
        if not s.alive:
            found.append(Finding("stuck-slot", s.holder, f"{s.pool} slot held by dead pid {s.pid}", "release the stale slot"))
        elif (held >= config["slot_hold_min"] and s.cpu_pct is not None and s.cpu_pct < config["slot_cpu_pct_max"]
              and s.target_idle_s is not None and s.target_idle_s >= config["slot_window_min"] * 60):
            found.append(Finding("stuck-slot", s.holder, f"{s.pool} slot held {held:.0f} min, tree CPU {s.cpu_pct:.1f}% "
                                 f"over {config['slot_window_min']} min, target dir quiet {s.target_idle_s / 60:.0f} min (pid {s.pid})",
                                 "probable hang; look before anything is killed"))

    if snap.ship_lock_age_s is not None and snap.ship_lock_age_s >= config["ship_lock_min"] * 60:
        found.append(Finding("lock-load", "ship-lock", f"held {snap.ship_lock_age_s / 60:.0f} min by {snap.ship_lock_holder}",
                             "check the train; tell the holder if its gate hung"))
    window = [v for t, v in snap.load_series if now - t <= config["load_min"] * 60]
    span = max((t for t, _ in snap.load_series), default=0) - min((t for t, _ in snap.load_series if now - t <= config["load_min"] * 60), default=0)
    if len(window) >= 5 and span >= config["load_min"] * 60 * 0.8 and min(window) > config["load_max"]:
        found.append(Finding("lock-load", "load", f"load1 above {config['load_max']:.0f} for {config['load_min']} min "
                             f"(min {min(window):.1f}, max {max(window):.1f})", "hold new gates; check build-slot holders"))

    if snap.assignments is not None:
        for a in snap.assignments:
            if not a.open or now < a.not_before:
                continue
            lane_trees = [w for w in snap.worktrees if w.lane == a.lane]
            active = max([w.last_activity for w in lane_trees] + [snap.remote_activity.get(a.lane, 0.0)], default=a.assigned_at)
            git_idle = (now - max(active, a.assigned_at, a.not_before)) / 60
            git_quiet = not any(w.busy or w.gating for w in lane_trees) and git_idle >= config["lane_idle_min"]
            verdict, thread_idle = thread_verdict(snap, a.thread, config)
            if verdict == "idle" and thread_idle >= config["lane_idle_min"]:
                found.append(Finding("idle-lane", a.lane, f"owning thread idle/completed {thread_idle:.0f} min with open item {a.item}",
                                     "ask the lane for status or reassign"))
            elif verdict == "unknown" and a.thread and git_quiet:
                found.append(Finding("status-check", a.lane, f"thread {a.thread} status unknown or stale; no git/process activity "
                                     f"for {git_idle:.0f} min with open item {a.item}",
                                     "refresh thread status (t3_thread_list -> lane-watch.py status-update), then rescan"))
            elif verdict == "unknown" and not a.thread and git_quiet:
                found.append(Finding("idle-lane", a.lane, f"no activity for {git_idle:.0f} min with open item {a.item} (no thread id)",
                                     "ask the lane for status or reassign"))

    for job, (mtime, tail) in snap.launchd_tails.items():
        ack_note = ""
        if job in snap.acks:
            state, why = ack_state(job, snap.acks[job], now, config)
            if state == "quiet":
                continue
            if state == "escalated":
                ack_note = f" (acknowledged as \"{snap.acks[job].reason}\", but {why})"
        marker = config["launchd_ok_markers"].get(job)
        last_tick = tail
        if marker:
            healthy = [i for i, line in enumerate(tail) if re.search(marker, line)]
            last_tick = tail[healthy[-1] + 1:] if healthy else tail
        if now - mtime <= config["launchd_fresh_min"] * 60 and any(TCC_PATTERN.search(line) for line in last_tick):
            found.append(Finding("launchd-tcc", job, "its last tick logged EINTR / Interrupted system call / Unable to read current "
                                 "working directory on the External volume" + ack_note, "TCC stall: tell the job's lane, check the plist's working directory, retry the tick"))
    for name, at in snap.heartbeat_at.items():
        limit = config["heartbeats"][name]["max_min"]
        if at is None or now - at > limit * 60:
            since = "never written" if at is None else f"silent {(now - at) / 60:.0f} min"
            found.append(Finding("launchd-stale", name, f"periodic writer {since} (limit {limit} min)",
                                 "a stuck launchd job: find its process (git under launchd?), tell the owning lane, restart the job"))
    return found + queue_findings(snap, config)


def queue_findings(snap: Snapshot, config: dict) -> list[Finding]:
    """(h): the impact queue against the open assignments. Flags go to the CoS; nothing here nudges a lane."""
    if snap.queue is None or snap.assignments is None:
        return []
    open_items = [a for a in snap.assignments if a.open]
    issues_of = {a.lane: set(re.findall(r"#(\d+)", a.item)) for a in open_items}
    open_lanes = {a.lane for a in open_items}
    rules = [(re.compile(r["match"]), r["lane"]) for r in config["owner_lanes"]]

    def owned(item: dict) -> bool:
        lane = next((ln for rx, ln in rules if rx.search(str(item.get("owner") or ""))), None)
        issue = str(item.get("issue") or "")
        return lane in open_lanes or bool(issue and any(issue in nums for nums in issues_of.values()))

    top = [i for i in snap.queue if i["rank"] <= config["queue_top_n"]]
    unowned: dict[str, list[dict]] = {}
    for item in top:
        if not owned(item):
            unowned.setdefault(str(item.get("owner") or "none"), []).append(item)
    found = [Finding("queue", f"unowned:{owner}", "rank " + ", ".join(f"{i['rank']} ({i['signature'][:50]}, {i['roms']} ROMs)" for i in items)
                     + f" in the top {config['queue_top_n']} with no open lane for \"{owner}\"", "tell the CoS only: assign or re-route the owner")
             for owner, items in unowned.items()]
    by_issue: dict[str, list[str]] = {}
    for lane, nums in issues_of.items():
        for n in nums:
            by_issue.setdefault(n, []).append(lane)
    for n, lanes in sorted(by_issue.items()):
        if len(lanes) > 1:
            found.append(Finding("queue", f"duplicate:#{n}", f"lanes {', '.join(sorted(lanes))} both have #{n} in their open item",
                                 "tell the CoS only: two lanes on one failure"))
    if unowned:
        half = len(snap.queue) / 2
        for lane, nums in sorted(issues_of.items()):
            ranks = [i["rank"] for i in snap.queue if str(i.get("issue") or "") in nums]
            if ranks and min(ranks) > half:
                found.append(Finding("queue", f"bottom-half:{lane}", f"{lane}'s issue(s) rank {min(ranks)} of {len(snap.queue)} while a top item is unowned",
                                     "tell the CoS only: consider re-pointing the lane"))
    return found


def due(findings: list[Finding], cooldown: dict[str, float], now: float, cooldown_min: float) -> list[Finding]:
    fire = []
    for f in findings:
        if now - cooldown.get(f.key, 0.0) >= cooldown_min * 60:
            fire.append(f)
    return fire


def run(cmd: list[str], cwd: Path | None = None) -> str:
    r = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
    return r.stdout.strip() if r.returncode == 0 else ""


def pid_alive(pid: int, table: dict) -> bool:
    """The ps table is taken before the slot status, so a holder that started in between is missing from it: ask the
    kernel too (EPERM still means the process exists)."""
    if pid in table:
        return True
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def cwd_map() -> dict[int, str]:
    out = run(["lsof", "-d", "cwd", "-Fpn"])
    mapping: dict[int, str] = {}
    pid = 0
    for line in out.splitlines():
        if line.startswith("p"):
            pid = int(line[1:])
        elif line.startswith("n"):
            mapping[pid] = line[1:]
    return mapping


def process_table() -> dict[int, tuple[int, str, float]]:
    table = {}
    for line in run(["ps", "-axo", "pid=,ppid=,time=,command="]).splitlines():
        parts = line.split(None, 3)
        if len(parts) == 4:
            table[int(parts[0])] = (int(parts[1]), parts[3], cpu_seconds(parts[2]))
    return table


def cpu_seconds(text: str) -> float:
    days, _, rest = text.rpartition("-")
    fields = [float(x) for x in rest.split(":")]
    secs = 0.0
    for x in fields:
        secs = secs * 60 + x
    return secs + (float(days) * 86400 if days else 0.0)


def tree_cpu(table: dict[int, tuple[int, str, float]], root: int) -> float:
    kids: dict[int, list[int]] = {}
    for pid, (ppid, _, _) in table.items():
        kids.setdefault(ppid, []).append(pid)
    total, stack = 0.0, [root]
    while stack:
        pid = stack.pop()
        total += table.get(pid, (0, "", 0.0))[2]
        stack.extend(kids.get(pid, []))
    return total


def collect_worktrees(repo: Path, config: dict, now: float, cwds: dict[int, str], table: dict,
                      lane_override: str | None = None) -> list[WorktreeState]:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import importlib.util
    spec = importlib.util.spec_from_file_location("mbp_poll", Path(__file__).with_name("mbp-poll.py"))
    mbp = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mbp)
    landed = mbp.landed_keys(repo)
    trees: list[WorktreeState] = []
    blocks: list[dict[str, str]] = [{}]
    for line in run(["git", "-C", str(repo), "worktree", "list", "--porcelain"]).splitlines():
        if not line:
            blocks.append({})
            continue
        k, _, v = line.partition(" ")
        blocks[-1][k] = v
    # Git lists the primary checkout first. Extra repositories keep their own filters.
    for block in (blocks[1:] if lane_override is None else blocks):
        path = block.get("worktree", "")
        if path and os.path.isdir(path) and "prunable" not in block and not any(fnmatch.fnmatch(path, g) for g in config["skip_paths"]):
            branch = block.get("branch", "").removeprefix("refs/heads/")
            unlanded = 0
            if run(["git", "-C", path, "rev-parse", "--verify", "-q", "HEAD"]) and subprocess.run(
                    ["git", "-C", path, "merge-base", "--is-ancestor", "HEAD", "origin/main"], capture_output=True).returncode != 0:
                for cl in run(["git", "-C", path, "cherry", "origin/main", "HEAD"]).splitlines():
                    if not cl.startswith("+"):
                        continue
                    stamp = run(["git", "-C", path, "log", "-1", "--format=%at %s", cl.split()[1]])
                    unlanded += stamp not in landed and not NOT_LANDABLE.search(stamp)
            gitdir = run(["git", "--no-optional-locks", "-C", path, "rev-parse", "--absolute-git-dir"])
            marks = [os.path.getmtime(p) for p in (f"{gitdir}/HEAD", f"{gitdir}/logs/HEAD") if os.path.exists(p)]
            for st in run(["git", "--no-optional-locks", "-C", path, "status", "--porcelain"]).splitlines()[:50]:
                f = os.path.join(path, st[3:].split(" -> ")[-1])
                if os.path.exists(f):
                    marks.append(os.path.getmtime(f))
            inside = [pid for pid, c in cwds.items() if c == path or c.startswith(path + "/")]
            gating = any(any(g in table.get(pid, (0, "", 0))[1] for g in GATING_COMMANDS) for pid in inside)
            trees.append(WorktreeState(path, branch, lane_override or lane_name(path, config), unlanded, max(marks, default=0.0), bool(inside), gating))
    return trees


def collect_slots(now: float, cwds: dict[int, str], table: dict, samples: dict[str, list[list[float]]]) -> list[SlotState]:
    slots = []
    for pool in ("build", "run"):
        raw = run(["node", str(PM_BIN / "build-slot.mjs"), "status", "--pool", pool])
        try:
            holders = json.loads(raw).get("holders", [])
        except ValueError:
            continue
        for h in holders:
            pid = int(h["pid"])
            acquired = time.mktime(time.strptime(h["acquired_at"][:19], "%Y-%m-%dT%H:%M:%S")) - time.timezone
            alive = pid_alive(pid, table)
            cpu = None
            if alive:
                series = samples.setdefault(f"{pool}:{pid}", [])
                series.append([now, tree_cpu(table, pid)])
                del series[:-40]
                old = [s for s in series if now - s[0] >= 540]
                if old:
                    base = old[-1]
                    cpu = max(0.0, 100.0 * (series[-1][1] - base[1]) / max(1.0, series[-1][0] - base[0]))
            target_idle = None
            tree_pids = [p for p in table if p == pid or table[p][0] == pid]
            cwd = next((cwds[p] for p in tree_pids if p in cwds and "/fn64" in cwds[p]), None)
            if cwd and os.path.isdir(os.path.join(cwd, "target")):
                newest = 0.0
                tdir = os.path.realpath(os.path.join(cwd, "target"))
                for sub in ("debug/deps", "debug/.fingerprint", "debug/incremental", "debug"):
                    p = os.path.join(tdir, sub)
                    if os.path.isdir(p):
                        newest = max(newest, os.path.getmtime(p))
                target_idle = now - newest if newest else None
            slots.append(SlotState(pool, h["holder"], pid, acquired, alive, cpu, target_idle))
    return slots


def collect(repo: Path, config: dict) -> tuple[Snapshot, dict]:
    now = time.time()
    cwds, table = cwd_map(), process_table()
    samples = json.loads(SAMPLES_FILE.read_text()) if SAMPLES_FILE.exists() else {}
    snap = Snapshot(now=now)
    snap.worktrees = collect_worktrees(repo, config, now, cwds, table)
    for extra in config.get("extra_repos", []):
        if os.path.isdir(extra["path"]):
            snap.worktrees += collect_worktrees(Path(extra["path"]), config, now, cwds, table, extra["name"])
    for line in run(["git", "-C", str(repo), "for-each-ref", "--format=%(committerdate:unix) %(refname)", "refs/remotes/origin/mbp/"]).splitlines():
        stamp, _, ref = line.partition(" ")
        lane = ref.split("/")[4] if ref.count("/") >= 4 else ""
        snap.remote_activity[lane] = max(snap.remote_activity.get(lane, 0.0), float(stamp))
    snap.slots = collect_slots(now, cwds, table, samples)
    common = Path(run(["git", "-C", str(repo), "rev-parse", "--path-format=absolute", "--git-common-dir"]))
    red = common / "fn64-main-red.json"
    snap.red = json.loads(red.read_text()) if red.exists() else None
    for f in (common / "fn64-land-train" / "results").glob("*.json"):
        d = json.loads(f.read_text())
        if d.get("status") == "landed":
            snap.landed_at[str(d.get("holder"))] = max(snap.landed_at.get(str(d.get("holder")), 0.0), float(d.get("at", 0)))
        if d.get("status") == "ejected":
            snap.ejections.append(Ejection(str(d.get("holder")), str(d.get("reason", "")), float(d.get("at", 0))))
    try:
        lock = json.loads(run(["node", str(PM_BIN / "ship-lock.mjs"), "status", "--repo", str(repo)]) or "{}")
        owner = lock.get("owner") or {}
        if lock.get("locked") and owner.get("acquired_ms"):
            snap.ship_lock_holder = owner.get("holder")
            snap.ship_lock_age_s = now - owner["acquired_ms"] / 1000
    except ValueError:
        pass
    if UTIL_LOG.exists():
        for line in UTIL_LOG.read_text().splitlines()[-40:]:
            try:
                row = json.loads(line)
                snap.load_series.append((float(row["t"]), float(row["load1"])))
            except (ValueError, KeyError):
                continue
    for name, hb in config["heartbeats"].items():
        hp = Path(os.path.expanduser(hb["path"].replace("{common}", str(common))))
        snap.heartbeat_at[name] = hp.stat().st_mtime if hp.exists() else None
    snap.launchd_tails = log_tails(config["launchd_logs"])
    for job, ack in (json.loads(ACKS_FILE.read_text()) if ACKS_FILE.exists() else {}).items():
        log = config["launchd_logs"].get(job)
        if not log or not log.exists():
            continue
        lines = log.read_text(errors="replace").splitlines()
        night = config["night_checks"].get(job)
        dates = frozenset(m.group(1) for line in lines for m in [re.search(night["line_regex"], line)] if m) if night else frozenset()
        snap.acks[job] = Ack(str(ack["reason"]), lines[int(ack["offset"]):], dates)
    if ASSIGNMENTS_FILE.exists():
        snap.assignments = [Assignment(a["lane"], a["item"], float(a["assigned_at"]), a.get("thread"), float(a.get("not_before", 0)), bool(a.get("open", True)))
                            for a in json.loads(ASSIGNMENTS_FILE.read_text())]
    if QUEUE_FILE.exists() and now - QUEUE_FILE.stat().st_mtime <= config["queue_max_age_h"] * 3600:
        snap.queue = json.loads(QUEUE_FILE.read_text()).get("queue")
    if STATUS_FILE.exists():
        raw = json.loads(STATUS_FILE.read_text())
        snap.thread_status_at = float(raw["written_at"])
        snap.thread_status = {t: ThreadStatus(v["status"], float(v["updated_at"]), int(v.get("pending_tasks", 0)),
                                              bool(v.get("waiting_for_input", False)), v.get("checked_at")) for t, v in raw["threads"].items()}
    return snap, samples


def write_private(path: Path, payload: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump(payload, f, indent=1)
    os.replace(tmp, path)


def apply_status_update(rows: list[dict], now: float, previous: dict | None = None) -> dict:
    """rows: the fields of a t3_thread_list entry (threadId, status, updatedAt ISO, pendingBackgroundTasks, waitingForInput).
    Each row is stamped when it was read and merged over the previous snapshot, so refreshing one environment's threads
    never makes another environment's look fresh."""
    threads = dict((previous or {}).get("threads", {}))
    threads.update({r["threadId"]: {
        "status": r["status"],
        "updated_at": calendar.timegm(time.strptime(r["updatedAt"][:19], "%Y-%m-%dT%H:%M:%S")),
        "pending_tasks": len(r.get("pendingBackgroundTasks") or []),
        "waiting_for_input": bool(r.get("waitingForInput")),
        "checked_at": now} for r in rows})
    return {"written_at": now, "threads": threads}


def log_tails(logs: dict[str, Path]) -> dict[str, tuple[float, list[str]]]:
    tails = {}
    for job, path in logs.items():
        try:
            tails[job] = (path.stat().st_mtime, path.read_text(errors="replace").splitlines()[-60:])
        except FileNotFoundError:
            continue
    return tails


def load_config(repo: Path) -> dict:
    config = json.loads(run(["git", "-C", str(repo), "show", "origin/main:.github/ci/lane-watch.json"]) or
                        (Path(__file__).resolve().parent.parent / ".github/ci/lane-watch.json").read_text())
    config = {**DEFAULTS, **config}
    if LOCAL_CONFIG.exists():
        local = json.loads(LOCAL_CONFIG.read_text())
        config["parked"] = {**config.get("parked", {}), **local.pop("parked", {})}
        config.update(local)
    config["launchd_logs"] = {job: STATE_DIR / Path(path).expanduser()
                              for job, path in config["launchd_logs"].items()}
    return config


def scan(repo: Path, write: bool) -> list[Finding]:
    config = load_config(repo)
    snap, samples = collect(repo, config)
    findings = evaluate(snap, config)
    lapsed = [j for j, a in snap.acks.items() if ack_state(j, a, snap.now, config)[0] == "lapsed"]
    cooldown = json.loads(COOLDOWN_FILE.read_text()) if COOLDOWN_FILE.exists() else {}
    fire = due(findings, cooldown, snap.now, config["cooldown_min"])
    if write:
        if lapsed:
            acks = json.loads(ACKS_FILE.read_text())
            write_private(ACKS_FILE, {j: a for j, a in acks.items() if j not in lapsed})
        for f in fire:
            cooldown[f.key] = snap.now
        write_private(COOLDOWN_FILE, cooldown)
        write_private(SAMPLES_FILE, samples)
        write_private(OUT_FILE, {"scan_at": snap.now, "assignments_configured": snap.assignments is not None,
                                 "active": [f.line() for f in findings], "fired": [f.line() for f in fire]})
    return fire


def self_test() -> None:
    config = {**DEFAULTS, **json.loads((Path(__file__).resolve().parent.parent / ".github/ci/lane-watch.json").read_text())}
    now = 1_000_000.0
    mins = lambda m: now - m * 60  # noqa: E731

    def wt(**kw) -> WorktreeState:
        base = dict(path="/w/a", branch="fix/x", lane="lane2", unlanded=1, last_activity=mins(60), busy=False, gating=False)
        return WorktreeState(**{**base, **kw})

    def conds(snap: Snapshot) -> set[str]:
        return {f.condition for f in evaluate(snap, config)}

    assert conds(Snapshot(now)) == set(), "an empty snapshot is quiet"
    assert conds(Snapshot(now, worktrees=[wt()])) == {"unlanded"}, "(a) idle unlanded lane"
    for quiet in (wt(unlanded=0), wt(busy=True), wt(gating=True), wt(last_activity=mins(5))):
        assert conds(Snapshot(now, worktrees=[quiet])) == set(), f"(a) must stay quiet for {quiet}"
    stamp = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now - 3600))
    parked = {**config, "parked": {"fix/x": {"why": "deliberate", "parked_at": stamp}}}
    assert evaluate(Snapshot(now, worktrees=[wt()]), parked) == [], "(a) a parked branch is quiet"
    assert conds(Snapshot(now + 73 * 3600, worktrees=[wt(last_activity=mins(60))])) == {"unlanded"}
    assert evaluate(Snapshot(now + 73 * 3600, worktrees=[wt(last_activity=mins(60))]), parked) != [], "(a) a parked branch fires after 72 h"
    assert evaluate(Snapshot(now + 70 * 3600, worktrees=[wt(last_activity=mins(60))]), parked) == [], "(a) still parked at 70 h"

    red = {"head": "abcdef0123456789", "failed": ["nextest: transport::tests::offers"]}
    flaky = {**config, "known_flaky": {"transport::tests": "Lane 4"}}
    f = evaluate(Snapshot(now, red=red), flaky)
    assert [x.condition for x in f] == ["main-red"] and "known flake (owner Lane 4)" in f[0].detail, "(b) known flake named"
    assert "not a known flake" in evaluate(Snapshot(now, red=red), config)[0].detail, "(b) unknown failure"
    assert any("wait for green" in x.action for x in evaluate(Snapshot(now, red=red, worktrees=[wt()]), config)), "(a) names red main"

    eject = Ejection("lane2", "commit does not apply", mins(30))
    assert conds(Snapshot(now, ejections=[eject])) == {"refused"}, "(c) ejected 30 min ago, no retry"
    assert conds(Snapshot(now, ejections=[Ejection("lane2", "x", mins(5))])) == set(), "(c) too recent to nag"
    assert conds(Snapshot(now, ejections=[eject], worktrees=[wt(unlanded=0, gating=True)])) == set(), "(c) the lane retried"
    broke = {**config, "known_breakage": [{"reason_contains": "--fast` failed", "from": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(mins(120))),
                                           "until": None, "what": "gate-timings self-test", "owner": "gate-speed"}]}
    fast = Ejection("lane2", "`scripts/local-gate.sh --fast` failed with this commit on main abc", mins(30))
    hit = evaluate(Snapshot(now, ejections=[fast]), broke)
    assert len(hit) == 1 and "known main breakage, not the lane's fault" in hit[0].detail and "re-run land.sh on the same tree" in hit[0].action
    plain = evaluate(Snapshot(now, ejections=[fast]), config)
    assert "known main breakage" not in plain[0].detail, "(c) no entry, no excuse"
    old = Ejection("lane2", fast.reason, mins(300))
    assert evaluate(Snapshot(now, ejections=[old]), {**broke, "refused_max_hours": 99}) != [] and "known main breakage" not in evaluate(
        Snapshot(now, ejections=[old]), {**broke, "refused_max_hours": 99})[0].detail, "(c) an ejection before the window is the lane's"
    closed = {**broke, "known_breakage": [{**broke["known_breakage"][0], "until": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(mins(60)))}]}
    assert "known main breakage" not in evaluate(Snapshot(now, ejections=[fast]), closed)[0].detail, "(c) after the fix landed it is real again"
    assert conds(Snapshot(now, ejections=[eject], landed_at={"lane2": mins(10)})) == set(), "(c) landed since the ejection"
    assert conds(Snapshot(now, ejections=[eject], landed_at={"lane2": mins(40)})) == {"refused"}, "(c) an older landing does not clear it"
    assert conds(Snapshot(now, ejections=[Ejection("lane2", "x", mins(60 * 20))])) == set(), "(c) abandoned long ago"

    def slot(**kw) -> SlotState:
        base = dict(pool="build", holder="fn64-lane2", pid=7, acquired_at=mins(60), alive=True, cpu_pct=1.0, target_idle_s=900.0)
        return SlotState(**{**base, **kw})

    assert conds(Snapshot(now, slots=[slot()])) == {"stuck-slot"}, "(d) hung slot"
    for ok in (slot(acquired_at=mins(10)), slot(cpu_pct=60.0), slot(target_idle_s=30.0), slot(cpu_pct=None), slot(target_idle_s=None)):
        assert conds(Snapshot(now, slots=[ok])) == set(), f"(d) must stay quiet for {ok}"
    assert "dead pid" in evaluate(Snapshot(now, slots=[slot(alive=False, acquired_at=mins(1))]), config)[0].detail

    assert conds(Snapshot(now, ship_lock_holder="lane4", ship_lock_age_s=700)) == {"lock-load"}, "(f) lock held 11+ min"
    assert conds(Snapshot(now, ship_lock_holder="lane4", ship_lock_age_s=300)) == set(), "(f) short lock"
    hot = [(mins(m), 31.0) for m in range(11, 0, -1)]
    assert conds(Snapshot(now, load_series=hot)) == {"lock-load"}, "(f) sustained load"
    assert conds(Snapshot(now, load_series=hot[:-3] + [(mins(1), 12.0)])) == set(), "(f) a dip clears it"
    assert conds(Snapshot(now, load_series=[(mins(1), 40.0)])) == set(), "(f) one hot sample is not sustained"

    asg = [Assignment("lane2", "#301", mins(120))]
    assert conds(Snapshot(now, assignments=asg, worktrees=[wt(unlanded=0, last_activity=mins(50))])) == {"idle-lane"}, "(e)"
    assert conds(Snapshot(now, assignments=asg, worktrees=[wt(unlanded=0, last_activity=mins(50), busy=True)])) == set()
    assert conds(Snapshot(now, assignments=[Assignment("lane5", "A/B", mins(120))], remote_activity={"lane5": mins(10)})) == set(), "(e) a recent push is activity"
    assert conds(Snapshot(now, assignments=[Assignment("lane5", "A/B", mins(120))], remote_activity={"lane5": mins(90)})) == {"idle-lane"}
    assert conds(Snapshot(now, assignments=None, worktrees=[wt(unlanded=0, last_activity=mins(50))])) == set(), "(e) unconfigured"

    bad = ["nightly: outside the window", "fatal: Unable to read current working directory: Interrupted system call", "Traceback (most recent call last):"]
    nightly = {**config, "launchd_ok_markers": {"nightly": "outside the window|done"}}
    assert conds(Snapshot(now, launchd_tails={"nightly": (mins(2), bad)})) == {"launchd-tcc"}, "(g) failure in the last tick"
    assert evaluate(Snapshot(now, launchd_tails={"nightly": (mins(2), bad)}), nightly)[0].condition == "launchd-tcc"
    assert evaluate(Snapshot(now, launchd_tails={"nightly": (mins(2), bad + ["x"] * 9)}), nightly)[0].condition == "launchd-tcc", "(g) deep in the tail"
    assert conds(Snapshot(now, launchd_tails={"nightly": (mins(2), bad + ["nightly: outside the window"])})) == {"launchd-tcc"}, "(g) no marker, still in tail"
    assert evaluate(Snapshot(now, launchd_tails={"nightly": (mins(2), bad + ["nightly: outside the window"])}), nightly) == [], "(g) a healthy tick since clears it"
    assert evaluate(Snapshot(now, launchd_tails={"nightly": (mins(45), bad)}), nightly) == [], "(g) a stale log is history"
    assert conds(Snapshot(now, launchd_tails={"nightly": (mins(2), ["fatal: Unable to read current working directory"])})) == {"launchd-tcc"}
    assert conds(Snapshot(now, launchd_tails={"nightly": (mins(2), ["gate green"])})) == set()
    nc = {**nightly, "launchd_clear_markers": {"nightly": "^nightly: "}, "launchd_escalate": {"nightly": "bridge tick rc=[1-9]|NIGHTLY ALERT"},
          "night_checks": {"nightly": {"start_utc": "06:00", "end_utc": "14:00", "grace_min": 15, "line_regex": r"night (\d{4}-\d\d-\d\d) at"}}}
    at = lambda hh, mm: calendar.timegm((2026, 12, 16, hh, mm, 0))  # noqa: E731
    today = frozenset({"2026-12-16"})

    def acked(lines_since, when=at(7, 0), dates=today, tail=bad):
        return evaluate(Snapshot(when, launchd_tails={"nightly": (when - 120, tail)}, acks={"nightly": Ack("awaiting FDA", lines_since, dates)}), nc)

    assert acked([]) == [], "(g) acknowledged and nothing new: quiet"
    assert acked(["2026-12-16T07:05:00Z bridge tick", "2026-12-16T07:05:01Z night 2026-12-16 at abc"]) == [], "(g) bridge ticker healthy: quiet"
    assert "bridge ticker also failed" in acked(["bridge tick rc=1"])[0].detail, "(g) bridge ticker failure escalates"
    assert acked(["NIGHTLY ALERT: probe failed"])[0].condition == "launchd-tcc"
    assert "has not started" in acked([], when=at(6, 20), dates=frozenset())[0].detail, "(g) late night escalates"
    assert acked([], when=at(6, 10), dates=frozenset()) == [], "(g) within the 15 min grace"
    assert acked([], when=at(15, 0), dates=frozenset()) == [], "(g) after the window: no night expected"
    assert acked(["nightly: outside the window"], tail=bad)[0].condition == "launchd-tcc", "(g) healthy launchd tick lapses the ack"
    assert ack_state("nightly", Ack("r", ["nightly: ok"]), at(7, 0), nc)[0] == "lapsed"

    hb = {**config, "heartbeats": {"util": {"path": "x", "max_min": 10}}}
    assert evaluate(Snapshot(now, heartbeat_at={"util": mins(2)}), hb) == [], "(g') a recent write is quiet"
    assert evaluate(Snapshot(now, heartbeat_at={"util": mins(11)}), hb)[0].condition == "launchd-stale", "(g') silent past the limit"
    assert evaluate(Snapshot(now, heartbeat_at={"util": None}), hb)[0].condition == "launchd-stale", "(g') never written"

    closed_item = Snapshot(now, assignments=[Assignment("lane2", "awaiting CoS assignment", mins(300), "t-lane2", 0.0, False)],
                           worktrees=[wt(unlanded=0, last_activity=mins(120))], thread_status={"t-lane2": ThreadStatus("completed", mins(90))}, thread_status_at=mins(1))
    assert conds(closed_item) == set(), "(e) an assignment marked not open never fires"

    findings = evaluate(Snapshot(now, worktrees=[wt()]), config)
    assert due(findings, {}, now, 60) == findings
    assert due(findings, {findings[0].key: mins(30)}, now, 60) == [], "cooldown: once per lane and condition per hour"
    assert due(findings, {findings[0].key: mins(61)}, now, 60) == findings

    assert NOT_LANDABLE.search("1797393822 diag(local, never land): trace DP freeze sources")
    assert NOT_LANDABLE.search("1797400000 WIP: HostKernel held thread switch opens an interrupt window") and not NOT_LANDABLE.search("1 render: wipe the TMEM tag")
    assert NOT_LANDABLE.search("1 wip(local): scratch") and not NOT_LANDABLE.search("1 cpu-runtime: charge stalls (#357)")
    upd = apply_status_update([{"threadId": "t1", "status": "waiting", "updatedAt": "2026-12-16T04:51:59.954Z",
                                "pendingBackgroundTasks": [{"taskId": "x"}], "waitingForInput": False}], now)
    assert upd["threads"]["t1"] == {"status": "waiting", "updated_at": 1797396719, "pending_tasks": 1, "waiting_for_input": False, "checked_at": now}

    def with_thread(status: ThreadStatus | None, age_min: float = 1, **kw) -> Snapshot:
        asg = [Assignment("lane2", "#301", mins(300), "t-lane2", kw.pop("not_before", 0.0))]
        return Snapshot(now, assignments=asg, worktrees=[wt(unlanded=0, last_activity=mins(120))], thread_status=(
            {"t-lane2": status} if status else {}), thread_status_at=mins(age_min), **kw)

    assert conds(with_thread(ThreadStatus("completed", mins(40)))) == {"idle-lane"}, "(e) completed 40 min, open item"
    assert conds(with_thread(ThreadStatus("completed", mins(10)))) == set(), "(e) completed only 10 min ago"
    assert conds(with_thread(ThreadStatus("running", mins(90)))) == set(), "(e) a running thread is not idle"
    assert conds(with_thread(ThreadStatus("waiting", mins(90), pending_tasks=1))) == set(), "(e) waiting on a background task"
    assert conds(with_thread(ThreadStatus("completed", mins(90), waiting_for_input=True))) == set(), "(e) waiting for input"
    assert conds(with_thread(ThreadStatus("completed", mins(90)), age_min=45)) == {"status-check"}, "(e) stale status asks for a refresh"
    assert conds(with_thread(None)) == {"status-check"}, "(e) unknown thread asks for a refresh"
    assert conds(with_thread(ThreadStatus("completed", mins(90)), not_before=now + 600)) == set(), "(e) before not_before"
    busy_lane = with_thread(None)
    busy_lane.worktrees = [wt(unlanded=0, busy=True)]
    assert conds(busy_lane) == set(), "(e) git/process activity keeps a stale-status lane quiet"
    owned = with_thread(ThreadStatus("running", mins(1)))
    owned.worktrees = [wt(unlanded=1, last_activity=mins(300))]
    assert conds(owned) == set(), "(a) a running owner thread suppresses unlanded"
    owned = with_thread(ThreadStatus("completed", mins(90)))
    owned.worktrees = [wt(unlanded=1, last_activity=mins(5))]
    assert conds(owned) == {"unlanded", "idle-lane"}, "(a) a completed owner thread flags unlanded despite recent git activity"
    assert pid_alive(os.getpid(), {}) and pid_alive(5, {5: (0, "x", 0.0)}) and not pid_alive(2**22 + 12345, {}), "pid_alive asks the kernel"
    assert evaluate(Snapshot(now, ejections=[eject]), {**config, "ignore_holders": ["lane*"]}) == [], "(c) ignore_holders"
    assert cpu_seconds("1:02.50") == 62.5 and cpu_seconds("1-00:00:01") == 86401.0 and cpu_seconds("2:03:04.0") == 7384.0
    table = {1: (0, "a", 5.0), 2: (1, "b", 7.0), 3: (2, "c", 1.0), 4: (99, "d", 100.0)}
    assert tree_cpu(table, 1) == 13.0

    with tempfile.TemporaryDirectory() as td:
        path = Path(td) / "out.json"
        write_private(path, {"ok": True})
        assert json.loads(path.read_text()) == {"ok": True} and oct(path.stat().st_mode & 0o777) == "0o600"
    first = apply_status_update([{"threadId": "a", "status": "running", "updatedAt": "2026-12-16T00:00:00Z"}], now)
    second = apply_status_update([{"threadId": "b", "status": "completed", "updatedAt": "2026-12-16T00:00:00Z"}], now + 900, first)
    assert second["threads"]["a"]["checked_at"] == now and second["threads"]["b"]["checked_at"] == now + 900, "per-thread stamps survive a merge"
    stale = Snapshot(now + 900, assignments=[Assignment("lane6", "x", mins(300), "a")], worktrees=[wt(unlanded=0, last_activity=mins(120))],
                     thread_status={"a": ThreadStatus("completed", mins(90), checked_at=now)}, thread_status_at=now + 899)
    assert conds(stale) == {"status-check"}, "(e) a thread read 15 min ago is not evidence, whatever the file's write time"
    fresh = Snapshot(now + 300, assignments=stale.assignments, worktrees=stale.worktrees,
                     thread_status={"a": ThreadStatus("completed", mins(90), checked_at=now)}, thread_status_at=now + 299)
    assert conds(fresh) == {"idle-lane"}, "(e) read 5 min ago: fires"
    qcfg = {**config, "owner_lanes": [{"match": "^Lane 3", "lane": "lane3"}, {"match": "^MBP Lane 6", "lane": "lane6"}]}
    q = [{"rank": 1, "owner": "Lane 3 (x)", "issue": None, "signature": "refuse:a", "roms": 9},
         {"rank": 2, "owner": "Lane 2C (renderer)", "issue": 279, "signature": "task_batch.rs:9", "roms": 15},
         {"rank": 3, "owner": "Lane 4 (early boot)", "issue": None, "signature": "stall:no-vi", "roms": 5},
         {"rank": 4, "owner": "MBP Lane 6 (#271)", "issue": 271, "signature": "zmode", "roms": 4}]
    asg = [Assignment("lane3", "regressions", mins(60), "t3"), Assignment("lane6", "#271 ZMODE_INTER", mins(60), "t6"),
           Assignment("lane5", "#271 explore", mins(60), "t5")]
    got = {f.lane: f for f in evaluate(Snapshot(now, queue=q, assignments=asg), qcfg) if f.condition == "queue"}
    assert set(got) == {"unowned:Lane 4 (early boot)", "unowned:Lane 2C (renderer)", "duplicate:#271", "bottom-half:lane5", "bottom-half:lane6"}, f"(h) {sorted(got)}"
    assert "rank 3" in got["unowned:Lane 4 (early boot)"].detail, "(h) names the rank"
    asg2 = asg[:1] + [Assignment("lane5", "#279 raw dpc", mins(60), "t5")]
    assert {f.lane for f in evaluate(Snapshot(now, queue=q, assignments=asg2), qcfg) if f.condition == "queue"} == {"unowned:Lane 4 (early boot)", "unowned:MBP Lane 6 (#271)"}, "(h) an issue named by a lane is owned"
    asg3 = asg[:1] + [Assignment("lane5", "#271", mins(60), "t5", open=False)]
    assert not [f for f in evaluate(Snapshot(now, queue=q[:2], assignments=asg3), qcfg) if f.condition == "queue" and f.lane.startswith("duplicate")], "(h) closed items do not count"
    low = q + [{"rank": n, "owner": "x", "issue": 900 + n, "signature": "s", "roms": 1} for n in range(5, 12)]
    asg4 = asg[:1] + [Assignment("lane5", "#909", mins(60), "t5")]
    assert "bottom-half:lane5" in {f.lane for f in evaluate(Snapshot(now, queue=low, assignments=asg4), qcfg)}, "(h) bottom-half lane while a top item is unowned"
    assert [f for f in evaluate(Snapshot(now, queue=None, assignments=asg), qcfg) if f.condition == "queue"] == [], "(h) no queue file, no opinion"
    global LOCAL_CONFIG
    saved = LOCAL_CONFIG
    with tempfile.TemporaryDirectory() as d:
        LOCAL_CONFIG = Path(d) / "local.json"
        LOCAL_CONFIG.write_text(json.dumps({"parked": {"other/x": {"why": "w", "parked_at": "2026-12-16T00:00:00Z"}}, "extra_repos": []}))
        root = Path(d).resolve()
        (root / ".git").touch()
        assert default_repo(root) == root
        merged = load_config(root)
        assert merged["launchd_logs"]["main-watch"] == STATE_DIR / "gate-speed/main-watch-loop.log"
        log = root / "watch.log"
        log.write_text("tick\n")
        LOCAL_CONFIG.write_text(json.dumps({"launchd_logs": {"missing": "~/absent.log", "test": str(log)}}))
        logs = load_config(root)["launchd_logs"]
        assert logs["missing"] == Path.home() / "absent.log"
        assert log_tails({"test": logs["test"], "missing": root / "absent.log"}) == {"test": (log.stat().st_mtime, ["tick"])}
        LOCAL_CONFIG = saved
    assert "other/x" in merged["parked"] and set(config["parked"]) <= set(merged["parked"]), "local parked entries add to the tracked ones"
    print("lane-watch self-test: ok")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--self-test", action="store_true")
    sub = ap.add_subparsers(dest="cmd")
    sub.add_parser("status-update", help="read a JSON list of t3_thread_list entries on stdin and store the snapshot")
    a = sub.add_parser("ack")
    a.add_argument("job")
    a.add_argument("reason")
    a.add_argument("--repo", type=Path, default=REPO)
    u = sub.add_parser("unack")
    u.add_argument("job")
    s = sub.add_parser("scan")
    s.add_argument("--repo", type=Path, default=REPO)
    s.add_argument("--no-write", action="store_true")
    args = ap.parse_args()
    if args.self_test:
        self_test()
        return 0
    if args.cmd == "status-update":
        write_private(STATUS_FILE, apply_status_update(json.load(sys.stdin), time.time(),
                                                       json.loads(STATUS_FILE.read_text()) if STATUS_FILE.exists() else None))
        return 0
    if args.cmd in ("ack", "unack"):
        acks = json.loads(ACKS_FILE.read_text()) if ACKS_FILE.exists() else {}
        if args.cmd == "unack":
            acks.pop(args.job, None)
        else:
            log = load_config(args.repo)["launchd_logs"][args.job]
            acks[args.job] = {"reason": args.reason, "offset": len(log.read_text(errors="replace").splitlines()), "since": time.time()}
        write_private(ACKS_FILE, acks)
        return 0
    if args.cmd != "scan":
        ap.print_help()
        return 2
    for f in scan(args.repo, not args.no_write):
        print(f.line())
    return 0


if __name__ == "__main__":
    sys.exit(main())
