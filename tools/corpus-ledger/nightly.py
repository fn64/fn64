#!/usr/bin/env python3
"""Nightly corpus run on main: the queue of bulk corpus jobs, in priority order, off-hours.

    nightly.py tick [--repo R]        launchd entry, hourly: start or resume tonight inside the window
    nightly.py run [--date D] [--sha S] [--roms N] [--jobs ID,..] [--ignore-window]
                   [--ledger-dir DIR] [--summary F] [--detach]
    nightly.py status [--date D]
    nightly.py report --date D [--ledger-dir DIR] [--out F]   rewrite report.md, or write an early report to F
    nightly.py install [--repo R] | uninstall

The queue is `queue.json` beside the nights (docs/CORPUS-LEDGER.md#nightly):
lanes add, remove, enable or reorder jobs there. Each night pins one main sha,
exports it once (`src/`), builds its binaries with scripts/probe-at-main.sh,
runs the enabled jobs one after another by priority, records what they
measured in the ledger, runs the scoreboard and writes `report.md`.

Every step checkpoints under nightly/<date>/: a census keeps one row per ROM
and skips ROMs it already has, Stage D keeps each capture's run.json, a
command job must resume itself, and `state.json` marks finished jobs. A tick
that finds tonight unfinished picks it up where it stopped. A failure or a
window that closes on unfinished jobs writes FAILED, appends to alerts.jsonl
and raises a macOS notification.
"""
from __future__ import annotations

import argparse
import collections
import concurrent.futures as cf
import fcntl
import functools
import hashlib
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import threading
import time
import tomllib
from collections.abc import Callable
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import NoReturn
from xml.sax.saxutils import escape

# Job modules load from the night's export and `import nightly`; run as a
# script (or as launchd's nightly-main.py copy), that must be this module.
sys.modules.setdefault("nightly", sys.modules[__name__])

PM_STATE = Path.home() / ".local/state/pm"
DEFAULT_INDEX = PM_STATE / "fn64-corpus-audit/wave2/authorized-index-usa-full.json"
HOME = Path(os.environ.get("FN64_NIGHTLY_HOME", PM_STATE / "fn64-corpus-audit/nightly"))
COHORT_DIR = Path(os.environ.get("FN64_COHORT_DIR", PM_STATE / "fn64-corpus-audit/cohort"))
QUEUE = HOME / "queue.json"
ALERTS = HOME / "alerts.jsonl"
LABEL = "dev.fn64.corpus-nightly"
PLIST = Path.home() / "Library/LaunchAgents" / f"{LABEL}.plist"
CODE_ROOT = Path(os.environ.get("FN64_CODE_ROOT") or "/Volumes/External/Code")
DEFAULT_REPO = CODE_ROOT / "fn64"
RUN_SLOT_CLI = Path.home() / ".config/pm/bin/build-slot.mjs"
RUN_SLOT_WAIT_S = 7200
PROBE_ENV = {"FN64_MPROTECT_BARRIER": "1", "FN64_ABSENT_N64DD": "1", "FN64_NO_AUDIO": "1"}
CENSUS_FIELDS, CENSUS_TIMEOUT_S = 600, 120
CENSUS_FLAGS = ["--fields", str(CENSUS_FIELDS), "--timeout-secs", str(CENSUS_TIMEOUT_S), "--pace-60hz", "--press-a-at", "60"]
JOB_KINDS = ("census", "stage-d", "command", "perf", "stage-a", "cohort", "aot-parity")
# A Stage D job's explicit `coverage` (tools/corpus-ledger/README.md#full-stage-d-coverage).
COVERAGE_ALL = "all"
COVERAGE_SCHEMA = "fn64.nightly-stage-d-coverage.v1"
COVERAGE_RECEIPT = "coverage.json"
# Names a night uses in its own directory that a job id can spell, casefolded: macOS volumes ignore
# case, so a job called `failed` has the FAILED marker's path. Every report deletes reel-src.
NIGHT_NAMES = frozenset({"src", "reel-src", "pin-tickets", "no-census", "failed"})
POLL_S = 15
PAUSE_GRACE_S = 900
# A `fn64-discover build-aot-probe --profile` value (build_profile.rs).
PERF_PRESET = "play-o3-thin"
DEFAULT_QUEUE = {
    "window": {"start_utc": "06:00", "end_utc": "14:00"},
    "load_ceiling": 24,
    "jobs": [
        {"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "owner": "ledger",
         "args": [], "diag_census": True, "record": {"kind": "census-600f", "scope": "main"}},
        {"id": "census-host-kernel", "kind": "census", "priority": 20, "enabled": True, "owner": "lane11",
         "args": ["--host-kernel"], "diag_census": True, "diff_against": "census-default",
         "skip_if_sha_unchanged": True,
         "record": {"kind": "census-600f", "scope": "candidate", "label": "host-kernel"},
         "note": "HostKernel arm (Lane 11): the default arm plus exactly --host-kernel, until the host path is fixed or retired"},
        {"id": "census-entry-count-05s", "kind": "census", "priority": 21, "enabled": True, "owner": "lane11",
         "args": ["--diag-entry-count", "23437500"], "diag_census": True, "diff_against": "census-default",
         "skip_if_sha_unchanged": True,
         "record": {"kind": "census-600f", "scope": "candidate", "label": "entry-count-05s"},
         "note": "Entry CP0 Count sweep (Lane 11, docs/HARDWARE-AMBIGUITY.md #3): 0.5 s sensitivity probe"},
        {"id": "census-entry-count-10s", "kind": "census", "priority": 22, "enabled": True, "owner": "lane11",
         "args": ["--diag-entry-count", "46875000"], "diag_census": True, "diff_against": "census-default",
         "skip_if_sha_unchanged": True,
         "record": {"kind": "census-600f", "scope": "candidate", "label": "entry-count-10s"},
         "note": "Entry CP0 Count sweep (Lane 11): 1 s sensitivity probe"},
        {"id": "stage-d", "kind": "stage-d", "priority": 30, "enabled": True, "owner": "lead-2c",
         "select_from": "census-default", "record": {"kind": "stage-d", "scope": "main"}},
        {"id": "stage-a", "kind": "stage-a", "priority": 40, "enabled": False, "owner": "nightly",
         "work_dir": None, "parallel": 3, "record": {"kind": "aot-gate", "scope": "main", "mode": "aot"},
         "note": "Stage A, cold, at the night's sha on every index ROM; fill work_dir (an absolute build "
                 "directory, the perf job's to share its build), then enable"},
        {"id": "aot-parity", "kind": "aot-parity", "priority": 42, "enabled": False, "owner": "nightly",
         "work_dir": None, "preset": PERF_PRESET,
         "record": {"kind": "aot-600f", "scope": "main", "mode": "aot"},
         "note": "600-field AOT-vs-Dynamic parity on up to 20 Stage A ∩ Stage D ROMs/night "
                 "(nightly_aot_parity.py); fill work_dir (the perf job's to share its build), then enable"},
        {"id": "cohort", "kind": "cohort", "priority": 36, "enabled": False, "owner": "ledger",
         "work_dir": None, "parallel": 2, "skip_if_sha_unchanged": True,
         "note": "the approved cohorts' automated checks (nightly_cohort.py); fill work_dir (the perf job's, to "
                 "share its build), then enable"},
        {"id": "stage-a-sweep", "kind": "command", "priority": 45, "enabled": False, "owner": "lane7",
         "argv": None, "note": "Lane 7: the Stage A sweep resumed from its checkpoint; fill argv, cwd, env, "
                               "pause_file, done_file and budget_min, then enable"},
        {"id": "reel-missing-tiles", "kind": "command", "priority": 50, "enabled": True, "owner": "corpus-reel",
         "tools": ["corpus-reel"], "argv": ["bash", "-c", 'exec python3 "$FN64_NIGHTLY_SRC/tools/corpus-reel/grid.py" refresh'],
         "note": "the grid takes the night's Stage D snapshots, then the night's binary captures the live-VI "
                 "ROMs that still have no usable frame"},
        {"id": "perf-aot", "kind": "perf", "priority": 35, "enabled": False, "owner": "lane8",
         "cases": None, "work_dir": None, "preset": PERF_PRESET, "trials": 2,
         "skip_if_sha_unchanged": True,
         "record": {"kind": "perf-aot", "scope": "main", "mode": "aot"},
         "note": "AOT ms/VI and self-time hotspots for the perf ranks; fill cases (a private cases.json) and "
                 "work_dir (an absolute build directory), then enable"},
    ],
}
DONE_RE = re.compile(r"\[fn64-k10-probe\] done: .*vi_fields=(\d+) vi_irqs=(\d+) blank=(\w+) unique_presents=(\d+) "
                     r"gfx_tasks=(\d+) audio_tasks=(\d+).*first_gfx_field=(-?\d+) first_nonuniform_field=(-?\d+) "
                     r"elapsed=([\d.]+)")
PANIC_RE = re.compile(r"\[fn64-k10-probe\] panic_counters: vi_fields=(\d+) vi_irqs=(\d+) blank=(\w+) "
                      r"unique_presents=(\d+) gfx_tasks=(\d+) audio_tasks=(\d+) first_gfx_field=(-?\d+) "
                      r"first_nonuniform_field=(-?\d+)")
DIAG_SCHEMA = "fn64.diag-census.v1"
# The census rows' input schedule and shape, part of each result's identity.
CENSUS_POLICY = "k10-pace60-press-a-at-60"
CENSUS_ROW_SCHEMA = "fn64.nightly-census-row.v1"
# docs/UNMODELED-CENSUS.md#ranking: these kinds (render modes only when refused)
# are the work queue; render features, OS calls, messages and exceptions are context.
DIAG_WORK_KINDS = ("refusal", "unmodeled", "never_written")
# fn64-abi's FREE_RUNNING_COUNTERS (pi/timing.rs), by `counter.read:<physical>` id.
COUNTER_NAMES = {"counter.read:04100010": "DPC_CLOCK", "counter.read:04400010": "VI_CURRENT"}
COUNTERS = ("vi_fields", "vi_irqs", "blank", "unique_presents", "gfx_tasks", "audio_tasks", "first_gfx_field",
            "first_nonuniform_field")


class NightlyError(Exception):
    pass


class JobPaused(Exception):
    """A pausable command job stopped because its pause file appeared while the
    window was still open: someone paused it on purpose, so the night moves on."""


def utc_now() -> datetime:
    return datetime.now(timezone.utc)


def private_dir(path: Path) -> Path:
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(path, 0o700)
    return path


def write_json(path: Path, value) -> None:
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text(json.dumps(value, indent=1, sort_keys=True) + "\n")
    os.chmod(tmp, 0o600)
    tmp.replace(path)


def append_jsonl(path: Path, value) -> None:
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    with os.fdopen(fd, "a") as f:
        f.write(json.dumps(value, sort_keys=True) + "\n")


def log(night: Path | None, msg: str) -> None:
    line = f"{utc_now():%Y-%m-%dT%H:%M:%SZ} {msg}"
    print(line, flush=True)
    if night is not None:
        with open(night / "nightly.log", "a") as f:
            f.write(line + "\n")


# --- queue ------------------------------------------------------------------------

def _hhmm(text: str) -> tuple[int, int]:
    m = re.fullmatch(r"(\d\d):(\d\d)", text or "")
    if not m or int(m.group(1)) > 23 or int(m.group(2)) > 59:
        raise NightlyError(f"queue window time {text!r} is not HH:MM (UTC)")
    return int(m.group(1)), int(m.group(2))


def load_queue(path: Path | None = None) -> dict:
    """The queue file, validated: a bad entry stops the night loudly rather than
    being skipped. A missing file is created from DEFAULT_QUEUE."""
    path = path or QUEUE
    if not path.exists():
        private_dir(path.parent)
        write_json(path, DEFAULT_QUEUE)
    try:
        q = json.loads(path.read_text())
    except ValueError as err:
        raise NightlyError(f"{path}: not JSON ({err})") from None
    for key in ("window", "load_ceiling", "jobs"):
        if key not in q:
            raise NightlyError(f"{path}: missing {key!r}")
    _hhmm(q["window"].get("start_utc")), _hhmm(q["window"].get("end_utc"))
    if "max_slots" in q and not (isinstance(q["max_slots"], int) and not isinstance(q["max_slots"], bool)
                                 and q["max_slots"] >= 1):
        raise NightlyError(f"{path}: max_slots, when set, must be a positive integer (default: the run pool's capacity)")
    if not (isinstance(q["load_ceiling"], (int, float)) and 0 < q["load_ceiling"] <= 24):
        raise NightlyError(f"{path}: load_ceiling must be in (0, 24]")
    ids = set()
    for job in q["jobs"]:
        jid = job.get("id")
        if not isinstance(jid, str) or not re.fullmatch(r"[a-z0-9][a-z0-9-]*", jid) or jid in ids:
            raise NightlyError(f"{path}: job id {jid!r} is missing, repeated or not [a-z0-9-]")
        ids.add(jid)
        if job.get("kind") not in JOB_KINDS:
            raise NightlyError(f"{path}: job {jid}: kind must be one of {', '.join(JOB_KINDS)}")
        if not isinstance(job.get("priority"), int):
            raise NightlyError(f"{path}: job {jid}: priority must be an integer (lower runs first)")
        if job.get("enabled") and job["kind"] == "command" and not (
                isinstance(job.get("argv"), list) and job["argv"] and all(isinstance(a, str) for a in job["argv"])):
            raise NightlyError(f"{path}: job {jid}: an enabled command job needs argv (a list of strings)")
        for key in ("cwd", "pause_file", "done_file"):
            if job.get(key) is not None and not (isinstance(job[key], str) and os.path.isabs(job[key])):
                raise NightlyError(f"{path}: job {jid}: {key} must be an absolute path")
        if not (isinstance(job.get("env", {}), dict) and all(isinstance(v, str) for v in job.get("env", {}).values())):
            raise NightlyError(f"{path}: job {jid}: env must map names to strings")
        tools = job.get("tools", [])
        if not (isinstance(tools, list) and all(isinstance(t, str) and re.fullmatch(r"[a-z0-9][a-z0-9-]*", t) for t in tools)
                and (not tools or job["kind"] == "command")):
            raise NightlyError(f"{path}: job {jid}: tools (probe-at-main tool names) are for command jobs")
        if (job.get("pause_file") or job.get("done_file")) and job["kind"] != "command":
            raise NightlyError(f"{path}: job {jid}: pause_file and done_file are for command jobs")
        budget = job.get("budget_min")
        if budget is not None and not (isinstance(budget, (int, float)) and not isinstance(budget, bool) and budget > 0
                                       and job.get("pause_file")):
            raise NightlyError(f"{path}: job {jid}: budget_min (minutes, > 0) is for a job with a pause_file")
        if job.get("enabled") and job.get("pause_file") and budget is None:
            raise NightlyError(f"{path}: job {jid}: an enabled job with a pause_file needs budget_min, so it "
                               "cannot hold the window from the jobs after it")
        if job.get("enabled") and job["kind"] in ("stage-a", "cohort", "aot-parity") and not (
                isinstance(job.get("work_dir"), str) and os.path.isabs(job["work_dir"])
                and isinstance(job.get("parallel", 3), int) and job.get("parallel", 3) >= 1):
            raise NightlyError(f"{path}: job {jid}: an enabled {job['kind']} job needs work_dir (an absolute path) and "
                               "parallel (a positive integer) if given")
        if "skip_if_sha_unchanged" in job and not isinstance(job["skip_if_sha_unchanged"], bool):
            raise NightlyError(f"{path}: job {jid}: skip_if_sha_unchanged must be a boolean")
        if job.get("canaries") is not None and not (
                job["kind"] == "aot-parity" and isinstance(job["canaries"], str) and os.path.isabs(job["canaries"])):
            raise NightlyError(f"{path}: job {jid}: canaries (an absolute path) is for aot-parity jobs")
        if job.get("enabled") and job["kind"] == "perf":
            for key in ("cases", "work_dir"):
                if not (isinstance(job.get(key), str) and os.path.isabs(job[key])):
                    raise NightlyError(f"{path}: job {jid}: an enabled perf job needs {key} (an absolute path)")
            if not (isinstance(job.get("trials", 2), int) and job.get("trials", 2) >= 1):
                raise NightlyError(f"{path}: job {jid}: trials must be a positive integer")
        if job["kind"] == "census" and not all(isinstance(a, str) for a in job.get("args", [])):
            raise NightlyError(f"{path}: job {jid}: args must be strings")
        if job.get("roms_file") is not None and not (job["kind"] == "census" and isinstance(job["roms_file"], str)
                                                     and os.path.isabs(job["roms_file"])):
            raise NightlyError(f"{path}: job {jid}: roms_file (an absolute path) is for census jobs")
        if "coverage" in job:
            check_coverage_job(path, job)
    for w in q.get("watch", []):
        if not (isinstance(w, dict) and isinstance(w.get("rom"), str) and re.fullmatch(r"[0-9a-f]{12,64}", w["rom"])
                and isinstance(w.get("good_run"), int) and w["good_run"] > 0 and isinstance(w.get("note", ""), str)
                and re.fullmatch(r"[0-9a-f]{7,40}", str(w.get("resolved", "0" * 7)))):
            raise NightlyError(f"{path}: watch entry {w!r}: needs rom (a 12-64 hex sha256 prefix), good_run "
                               "(the ledger run where it was last good), an optional note and an optional "
                               "resolved (the fixing commit, 7-40 hex)")
    by_id = {job["id"]: job for job in q["jobs"]}
    for job in q["jobs"]:
        for ref in ("diff_against", "select_from"):
            if job.get(ref) and job[ref] not in ids:
                raise NightlyError(f"{path}: job {job['id']}: {ref} names unknown job {job[ref]!r}")
        # An A/B arm differs from its base by its args alone.
        base = by_id.get(job.get("diff_against"))
        if base and bool(base.get("diag_census")) != bool(job.get("diag_census")):
            raise NightlyError(f"{path}: job {job['id']}: diag_census must match {base['id']}'s, so the arms "
                               "differ only by their args")
        if "coverage" in job:
            census = by_id.get(job.get("select_from")) or {}
            if census.get("kind") != "census" or census.get("roms_file") or census.get("diff_against") \
                    or census_identity("", census) != census_identity("", default_census_job()):
                raise NightlyError(f"{path}: job {job['id']}: coverage needs select_from to name a whole-index census "
                                   "job with census-default's settings")
    return q


def check_coverage_job(path: Path, job: dict) -> None:
    jid = job["id"]
    if job["kind"] != "stage-d" or job["coverage"] != COVERAGE_ALL:
        raise NightlyError(f"{path}: job {jid}: coverage must be {COVERAGE_ALL!r}, on a stage-d job")
    if jid.casefold() in NIGHT_NAMES | {j["id"] for j in DEFAULT_QUEUE["jobs"]}:
        raise NightlyError(f"{path}: job {jid}: a coverage job needs its own id; the night, the corpus reel or AOT "
                           "parity uses that directory for something else")
    if extra := [k for k in ("record", "reuse", "skip_if_sha_unchanged") if k in job]:
        raise NightlyError(f"{path}: job {jid}: a coverage job takes no {', '.join(extra)}: it measures every input "
                           "afresh and stays out of the ledger")


def window(q: dict, day: datetime) -> tuple[datetime, datetime]:
    sh, sm = _hhmm(q["window"]["start_utc"])
    eh, em = _hhmm(q["window"]["end_utc"])
    start = day.replace(hour=sh, minute=sm, second=0, microsecond=0)
    end = day.replace(hour=eh, minute=em, second=0, microsecond=0)
    return start, end if end > start else end + timedelta(days=1)


# --- alerts -----------------------------------------------------------------------

def raise_alert(night: Path | None, what: str, *, alert_key: str | None = None) -> bool:
    """Loud: FAILED marker, alerts.jsonl line, macOS notification, stderr.

    When `alert_key` is provided and already present in `ALERTS`, skip duplicate
    emission and return False so replayed runs never double-alert."""
    private_dir(HOME)
    if alert_key is not None and ALERTS.is_file():
        for line in ALERTS.read_text(errors="replace").splitlines():
            if not line.strip():
                continue
            try:
                existing = json.loads(line)
            except ValueError:
                continue
            if isinstance(existing, dict) and existing.get("alert_key") == alert_key:
                return False
    rec = {"at": utc_now().isoformat(timespec="seconds"), "night": night.name if night else None, "alert": what}
    if alert_key is not None:
        rec["alert_key"] = alert_key
    append_jsonl(ALERTS, rec)
    if night is not None:
        (night / "FAILED").write_text(what + "\n")
    print(f"NIGHTLY ALERT: {what}", file=sys.stderr, flush=True)
    if shutil.which("osascript") and not os.environ.get("FN64_NIGHTLY_QUIET"):
        text = what.replace("\\", "/").replace('"', "'")[:200]
        subprocess.run(["osascript", "-e", f'display notification "{text}" with title "fn64 nightly FAILED" sound name "Basso"'],
                       capture_output=True)
    return True


# --- the night --------------------------------------------------------------------

class Night:
    def __init__(self, ns, q: dict, date: str):
        self.q = q
        self.dir = private_dir(HOME / date)
        self.repo = Path(ns.repo)
        self.ledger_dir = ns.ledger_dir
        self.summary = ns.summary
        self.roms_limit = ns.roms
        self.only = set(ns.jobs.split(",")) if ns.jobs else None
        self.deadline = ns.deadline
        self.state_file = self.dir / "state.json"
        self.state = json.loads(self.state_file.read_text()) if self.state_file.exists() else {"jobs": {}}
        # A full sha that names a commit here, never an unchecked string.
        wanted = self.git("rev-parse", "--verify", f"{ns.sha}^{{commit}}") if ns.sha else None
        if wanted and self.state.get("sha") and wanted != self.state["sha"]:
            raise NightlyError(f"{self.dir.name} is pinned to {self.state['sha'][:12]}, not {wanted[:12]}")
        if not self.state.get("sha"):
            self.state["sha"] = wanted or self.git("rev-parse", "--verify", "origin/main^{commit}")
            self.state["started_at"] = utc_now().isoformat(timespec="seconds")
            self.save()
        self.sha = self.state["sha"]
        self.lock = threading.Lock()

    def save(self) -> None:
        write_json(self.state_file, self.state)

    def git(self, *argv) -> str:
        p = subprocess.run(["git", "-C", str(self.repo), *argv], capture_output=True, text=True)
        if p.returncode:
            raise NightlyError(f"git {' '.join(argv)}: {p.stderr.strip()}")
        return p.stdout.strip()

    def jobs(self) -> list[dict]:
        jobs = [j for j in self.q["jobs"] if j.get("enabled") and (self.only is None or j["id"] in self.only)]
        if self.only and (missing := self.only - {j["id"] for j in jobs}):
            raise NightlyError(f"--jobs names {', '.join(sorted(missing))}, not enabled in the queue")
        return sorted(jobs, key=lambda j: (j["priority"], j["id"]))

    def job_state(self, jid: str) -> dict:
        return self.state["jobs"].setdefault(jid, {"status": "pending"})

    # -- sources and binaries --

    def src(self) -> Path:
        """One `git archive` export of the night's sha: the ledger, Stage D
        driver and scripts all run from it, so they match what is measured."""
        src = self.dir / "src"
        if not (src / ".complete").exists():
            shutil.rmtree(src, ignore_errors=True)
            src.mkdir(mode=0o700)
            archive = subprocess.run(["git", "-C", str(self.repo), "archive", "--format=tar", self.sha],
                                     capture_output=True, check=True)
            subprocess.run(["tar", "-xf", "-", "-C", str(src)], input=archive.stdout, check=True)
            (src / ".complete").write_text(self.sha + "\n")
        return src

    def binary(self, tool: str) -> Path:
        cached = self.state.setdefault("binaries", {}).get(tool)
        if cached and Path(cached).is_file():
            return Path(cached)
        log(self.dir, f"building {tool} at {self.sha[:12]} (probe-at-main.sh, one build slot)")
        p = subprocess.run(["bash", str(self.src() / "scripts/probe-at-main.sh"), "--ref", self.sha, "--no-fetch",
                            "--tool", tool, "--holder", "nightly"], cwd=self.repo, capture_output=True, text=True)
        path = Path(p.stdout.strip()) if p.returncode == 0 else None
        if path is None or not path.is_file():
            raise NightlyError(f"probe-at-main.sh --tool {tool} failed ({p.returncode}): {p.stderr.strip()[-300:]}")
        self.state["binaries"][tool] = str(path)
        self.save()
        return path

    @staticmethod
    def index_path() -> Path:
        return Path(os.environ.get("FN64_LEDGER_INDEX", DEFAULT_INDEX))

    def subset_night(self) -> bool:
        """An ad hoc night over a chosen ROM index: its scoreboard counts that subset, so unless the
        night names a --summary it reads the board without writing latest-summary.json."""
        return self.summary is None and self.index_path().resolve() != DEFAULT_INDEX.resolve()

    def index(self, limit: bool = True) -> list[dict]:
        idx = self.index_path()
        entries = sorted(json.loads(idx.read_text())["entries"], key=lambda e: e["sha256"])
        return entries[: self.roms_limit] if self.roms_limit and limit else entries

    # -- pacing --

    @functools.cached_property
    def slots(self) -> int:
        """How many probes the night runs at once: the queue's max_slots when a
        lane caps it, else the Studio run pool's capacity. The pool's own FIFO
        and admit()'s load gate do the throttling."""
        return self.q.get("max_slots") or run_pool_capacity()

    def admit(self) -> None:
        """Start nothing while the host is busy; the run pool adds its own FIFO."""
        while os.getloadavg()[0] >= self.q["load_ceiling"]:
            self.check_deadline()
            time.sleep(30)

    def check_deadline(self) -> None:
        if self.deadline and utc_now() >= self.deadline:
            raise WindowClosed()

    # -- jobs --

    def census_entries(self, job: dict) -> list[dict]:
        """The night's index, or only the ROMs a job's roms_file names: a JSON
        {"roms": [sha256 prefix, 12+ hex]}. A prefix that names no ROM, or more
        than one, stops the job."""
        if not job.get("roms_file"):
            return self.index()
        everyone = self.index(limit=False)
        chosen = set()
        for prefix in json.loads(Path(job["roms_file"]).read_text())["roms"]:
            hits = [e["sha256"] for e in everyone if re.fullmatch(r"[0-9a-f]{12,64}", prefix)
                    and e["sha256"].startswith(prefix)]
            if len(hits) != 1:
                raise NightlyError(f"{job['id']}: roms_file {job['roms_file']}: {prefix!r} names {len(hits)} ROMs")
            chosen |= set(hits)
        return [e for e in self.index() if e["sha256"] in chosen]

    def run_census(self, job: dict) -> list[Path]:
        jdir = private_dir(self.dir / job["id"])
        rows_path = jdir / "census-600f.jsonl"
        done = set()
        if rows_path.exists():
            done = {json.loads(line)["sha256"] for line in rows_path.read_text().splitlines() if line.strip()}
        todo = [e for e in self.census_entries(job) if e["sha256"] not in done]
        k10 = self.binary("k10-probe")
        census_dir = private_dir(jdir / "diag-census") if job.get("diag_census") else None
        flags = " ".join(job.get("args", []))
        keyed = ["--policy", CENSUS_POLICY, "--seed", "none", f"--identity={json.dumps(census_identity(self.sha, job))}"]
        described = ["--mode", "dynamic", "--binary", file_sha256(k10), f"--flags={flags}", *keyed]
        if todo and job.get("reuse", True):
            todo = self.reuse(job, described, todo, rows_path, census_dir)
        log(self.dir, f"{job['id']}: {len(todo)} ROMs to run, {len(done)} already done")
        stop = threading.Event()
        selector = self.night_module("signature").combiner_selector

        def one(entry: dict) -> None:
            if stop.is_set():
                return
            self.admit()
            row = census_row(k10, entry, job.get("args", []), self.sha,
                             census_dir / f"{entry['sha256']}.json" if census_dir else None, selector)
            with self.lock:
                append_jsonl(rows_path, row)

        with cf.ThreadPoolExecutor(self.slots) as ex:
            futures = [ex.submit(one, e) for e in todo]
            try:
                for f in cf.as_completed(futures):
                    f.result()
            except BaseException:
                # Probes already running finish and keep their rows; nothing new starts.
                stop.set()
                ex.shutdown(wait=False, cancel_futures=True)
                raise
        # flags: the arm's own runtime flags, verbatim ("" for the default arm), as #370/#371 recorded them.
        command = " ".join([*(f"{k}={v}" for k, v in PROBE_ENV.items()), *CENSUS_FLAGS, *job.get("args", []),
                            *(["--diag-census <file>"] if census_dir else [])])
        self.record(job, rows_path, flags=flags, binary=k10,
                    knobs=f"nightly {self.dir.name}: {command}; up to {self.slots} run slots under load "
                          f"{self.q['load_ceiling']}", described=keyed)
        return [rows_path]

    def reuse_query(self, job: dict, described: list[str], rom_shas: list[str]) -> list[dict]:
        """Ask `ledger.py reuse` which ROMs in `rom_shas` already have a reusable
        main-scope result under this exact description."""
        if not rom_shas:
            return []
        roms = private_dir(self.dir / job["id"]) / "reuse-roms.txt"
        roms.write_text("".join(sha + "\n" for sha in rom_shas))
        p = subprocess.run([sys.executable, str(self.src() / "tools/corpus-ledger/ledger.py"), *self.ledger_args(False),
                            "reuse", "--kind", job["record"]["kind"], "--sha", self.sha, *described, "--roms", str(roms),
                            "--json"], capture_output=True, text=True, env={**os.environ, "FN64_LEDGER_REPO": str(self.repo)})
        line = next((x for x in p.stdout.splitlines() if x.startswith("{")), None)
        if p.returncode != 0 or line is None:
            raise NightlyError(f"{job['id']}: ledger reuse failed ({p.returncode}): {(p.stdout + p.stderr).strip()[-400:]}")
        return json.loads(line)["reused"]

    def reuse(self, job: dict, described: list[str], todo: list[dict], rows_path: Path,
              census_dir: Path | None) -> list[dict]:
        """Take from main every ROM whose result under this exact description
        is already there (ledger.py reuse); return the ROMs left to run."""
        found = self.reuse_query(job, described, [e["sha256"] for e in todo])
        for item in found:
            row = item["row"]
            if census_dir is not None:
                src = Path(row.get("diag_census_file") or "/nonexistent")
                dst = census_dir / f"{row['sha256']}.json"
                status = diag_census_status(src) if src.is_file() else "missing: reused row, census not kept"
                if status == "collected":
                    shutil.copyfile(src, dst)
                    os.chmod(dst, 0o600)
                    row["diag_census_file"] = str(dst)
                row["diag_census_status"] = status
            append_jsonl(rows_path, row)
        js = self.job_state(job["id"])
        js["reused"] = js.get("reused", 0) + len(found)
        self.save()
        if found:
            runs = sorted({f"#{item['row']['reused_from']['run_id']}" for item in found})
            log(self.dir, f"{job['id']}: {len(found)} ROMs reused from main run(s) {', '.join(runs)}")
        taken = {item["rom"] for item in found}
        return [e for e in todo if e["sha256"] not in taken]

    def run_stage_d(self, job: dict) -> list[Path]:
        coverage = "coverage" in job
        # Refused inputs stop the job before anything is built.
        roms = self.coverage_roms(job) if coverage else None
        src = self.src()
        sd = src / "tools/stage-d"
        stage_d_bin = self.binary("stage-d")
        bin_dir = private_dir(sd / "target/release")
        shutil.copy2(stage_d_bin, bin_dir / "fn64-stage-d")
        out = private_dir(self.dir / job["id"])
        if coverage:
            self.hold_coverage_epoch(job, sd)
        crit_path = sd / "criteria.toml"
        policy_path = sd / "policy/explore.toml"
        crit = tomllib.loads(crit_path.read_text())
        policy_doc = tomllib.loads(policy_path.read_text())
        policy_sha = file_sha256(policy_path)
        seed = str(policy_doc.get("seed", "1"))
        ident = stage_d_identity(self.sha, crit, policy_path, crit_path)
        keyed = ["--policy", policy_sha, "--seed", seed, f"--identity={json.dumps(ident)}"]
        described = ["--mode", "dynamic", "--binary", file_sha256(stage_d_bin), "--flags=", *keyed]
        if roms is None:
            roms = self.stage_c_roms(job)
        reused_verdicts: dict[str, dict] = {}
        reused_timing_by_rom: dict[str, list[dict]] = {}
        if roms and not coverage and job.get("reuse", True):
            found = self.reuse_query(job, described, [r["sha256"] for r in roms])
            reused_verdicts, reused_timing_by_rom = self._restore_reused_stage_d(found, out)
            js = self.job_state(job["id"])
            js["reused"] = len(reused_verdicts)
            self.save()
            if reused_verdicts:
                runs = sorted({f"#{v['reused_from']['run_id']}" for v in reused_verdicts.values() if v.get("reused_from")})
                log(self.dir, f"{job['id']}: {len(reused_verdicts)} ROMs reused from main run(s) {', '.join(runs)}")
        missing = [r for r in roms if r["sha256"] not in reused_verdicts]
        reused_run_ids = sorted({
            v["reused_from"]["run_id"]
            for v in reused_verdicts.values()
            if isinstance(v.get("reused_from"), dict) and v["reused_from"].get("run_id") is not None
        })
        if missing:
            write_json(out / "selection.json", {"seed": None, "pool": "nightly-coverage-all" if coverage else "nightly",
                                                "roms": missing})
            cmd = [sys.executable, str(sd / "stage_d.py"), "--out", str(out), "run",
                   "--max-parallel", str(self.slots), "--load-ceiling", str(self.q["load_ceiling"])]
            self.run_command(job, cmd, cwd=src)
            fresh_verdicts = json.loads((out / "verdicts.json").read_text()) if (out / "verdicts.json").is_file() else {}
            if reused_verdicts:
                fresh_timing_by_rom = _read_timing_verdicts_by_rom(out / "timing-verdicts.jsonl")
                merged_verdicts: dict[str, dict] = {}
                merged_timing_rows: list[dict] = []
                for entry in roms:
                    sha = entry["sha256"]
                    sha12 = sha[:12]
                    if sha in fresh_verdicts:
                        merged_verdicts[sha] = fresh_verdicts[sha]
                        merged_timing_rows.extend(fresh_timing_by_rom.get(sha12, []))
                    elif sha in reused_verdicts:
                        merged_verdicts[sha] = reused_verdicts[sha]
                        merged_timing_rows.extend(reused_timing_by_rom.get(sha12, []))
                write_json(out / "selection.json", {"seed": None, "pool": "nightly", "roms": roms})
                write_json(out / "verdicts.json", merged_verdicts)
                _write_timing_verdicts(out / "timing-verdicts.jsonl", merged_timing_rows)
                fresh_summary = json.loads((out / "summary.json").read_text()) if (out / "summary.json").is_file() else {}
                timing_summary = _stage_d_timing_summary(
                    merged_timing_rows, [r["sha256"] for r in roms], reused_run_ids,
                    (fresh_summary.get("timing") or {}).get("error")
                )
                write_json(out / "summary.json", {
                    **_stage_d_summary(merged_verdicts),
                    "criteria": crit,
                    "policy": policy_path.name,
                    "timing": timing_summary,
                })
        elif reused_verdicts:
            write_json(out / "selection.json", {"seed": None, "pool": "nightly", "roms": roms})
            ordered_verdicts = {r["sha256"]: reused_verdicts[r["sha256"]] for r in roms if r["sha256"] in reused_verdicts}
            merged_timing_rows = [
                row
                for r in roms
                for row in reused_timing_by_rom.get(r["sha256"][:12], [])
            ]
            write_json(out / "verdicts.json", ordered_verdicts)
            _write_timing_verdicts(out / "timing-verdicts.jsonl", merged_timing_rows)
            timing_summary = _stage_d_timing_summary(
                merged_timing_rows, [r["sha256"] for r in roms], reused_run_ids
            )
            write_json(out / "summary.json", {
                **_stage_d_summary(ordered_verdicts),
                "criteria": crit,
                "policy": policy_path.name,
                "timing": timing_summary,
            })
        else:
            if not (out / "selection.json").exists():
                write_json(out / "selection.json", {"seed": None, "pool": "nightly", "roms": roms})
            cmd = [sys.executable, str(sd / "stage_d.py"), "--out", str(out), "run",
                   "--max-parallel", str(self.slots), "--load-ceiling", str(self.q["load_ceiling"])]
            self.run_command(job, cmd, cwd=src)
        if coverage:
            self.hold_coverage_epoch(job, sd)
        self.record(job, out, flags="", binary=bin_dir / "fn64-stage-d",
                    knobs=f"nightly {self.dir.name}, stage_d.py run", described=keyed)
        return [out]

    def _source_dirs_for_runs(self, run_ids: list[int]) -> dict[int, Path]:
        if not run_ids:
            return {}
        tools = str(self.src() / "tools/corpus-ledger")
        if tools not in sys.path:
            sys.path.insert(0, tools)
        import store as S
        ldir = Path(self.ledger_dir) if self.ledger_dir else S.DEFAULT_DIR
        if not (ldir / "ledger.sqlite").is_file():
            return {}
        conn = S.connect(ldir)
        try:
            marks = ",".join("?" for _ in run_ids)
            rows = conn.execute(f"SELECT run_id, source_file FROM runs WHERE run_id IN ({marks})", run_ids).fetchall()
        finally:
            conn.close()
        out: dict[int, Path] = {}
        for row in rows:
            sf = row["source_file"]
            if not sf:
                continue
            p = Path(os.path.expanduser(sf))
            if p.is_file() and p.name == "verdicts.json":
                p = p.parent
            if p.is_dir():
                out[int(row["run_id"])] = p
        return out

    def _restore_reused_stage_d(self, found: list[dict], out: Path) -> tuple[dict[str, dict], dict[str, list[dict]]]:
        """Restore complete source Stage D verdicts, per-ROM timing rows, and driven replay
        artifacts across every referenced source run. Drops any ROM whose source artifacts
        are missing or incomplete so it is rerun cleanly."""
        if not found:
            return {}, {}
        run_ids = sorted({
            int(item["row"]["reused_from"]["run_id"])
            for item in found
            if isinstance(item.get("row", {}).get("reused_from"), dict)
            and item["row"]["reused_from"].get("run_id") is not None
        })
        src_dirs = self._source_dirs_for_runs(run_ids)
        verdicts_cache: dict[Path, dict[str, dict] | None] = {}
        timing_cache: dict[Path, dict[str, list[dict]] | None] = {}

        def load_verdicts(sdir: Path) -> dict[str, dict] | None:
            if sdir not in verdicts_cache:
                vpath = sdir / "verdicts.json"
                try:
                    doc = json.loads(vpath.read_text(encoding="utf-8")) if vpath.is_file() else None
                    verdicts_cache[sdir] = doc if isinstance(doc, dict) else None
                except (OSError, ValueError):
                    verdicts_cache[sdir] = None
            return verdicts_cache[sdir]

        def load_timing(sdir: Path) -> dict[str, list[dict]] | None:
            if sdir not in timing_cache:
                tpath = sdir / "timing-verdicts.jsonl"
                timing_cache[sdir] = _read_timing_verdicts_by_rom(tpath, strict=True) if tpath.is_file() else None
            return timing_cache[sdir]

        restored_verdicts: dict[str, dict] = {}
        restored_timing: dict[str, list[dict]] = {}
        dropped: list[tuple[str, str]] = []
        for item in found:
            sha = item["rom"]
            sha12 = sha[:12]
            rf = (item.get("row") or {}).get("reused_from")
            rid = int(rf["run_id"]) if isinstance(rf, dict) and rf.get("run_id") is not None else None
            sdir = src_dirs.get(rid) if rid is not None else None
            if sdir is None:
                dropped.append((sha12, f"source run #{rid} dir missing"))
                continue
            src_verdicts = load_verdicts(sdir)
            raw_v = src_verdicts.get(sha) if src_verdicts else None
            if not _is_complete_stage_d_verdict(raw_v):
                dropped.append((sha12, "source verdict missing or incomplete"))
                continue
            src_driven_dir = sdir / "runs" / sha12 / "driven"
            src_driven = src_driven_dir / "run.json"
            if not _is_valid_stage_d_driven(src_driven):
                dropped.append((sha12, "source driven/run.json missing or invalid"))
                continue
            src_timing = load_timing(sdir)
            t_rows = src_timing.get(sha12) if src_timing is not None else None
            if not t_rows or any(r.get("status") == "no_census" for r in t_rows):
                dropped.append((sha12, "source timing-verdicts.jsonl rows missing"))
                continue
            dst_driven_dir = private_dir(out / "runs" / sha12 / "driven")
            for fname in ("run.json", "diag-census.json"):
                src_f = src_driven_dir / fname
                if src_f.is_file():
                    dst_f = dst_driven_dir / fname
                    shutil.copyfile(src_f, dst_f)
                    os.chmod(dst_f, 0o600)
            for snap_f in sorted(src_driven_dir.glob("snap-*.png")):
                if snap_f.is_file():
                    dst_s = dst_driven_dir / snap_f.name
                    shutil.copyfile(snap_f, dst_s)
                    os.chmod(dst_s, 0o600)
            restored_verdicts[sha] = {**raw_v, "reused_from": rf}
            restored_timing[sha12] = t_rows
        if dropped:
            sample = ", ".join(f"{s} ({why})" for s, why in dropped[:5])
            more = f" +{len(dropped) - 5} more" if len(dropped) > 5 else ""
            log(self.dir, f"stage-d: dropped {len(dropped)} candidate reuse ROM(s) for rerun: {sample}{more}")
        return restored_verdicts, restored_timing

    def stage_c_roms(self, job: dict) -> list[dict]:
        """Stage D runs every ROM that rendered gfx or showed a picture in tonight's census
        (`select_from`), the census that just measured this sha."""
        src_job = job.get("select_from")
        if not src_job:
            raise NightlyError(f"{job['id']}: a Stage D job needs select_from (a census job of this night)")
        rows = [json.loads(line) for line in (self.dir / src_job / "census-600f.jsonl").read_text().splitlines() if line.strip()]
        index = {e["sha256"]: e for e in self.index()}
        return [{"sha256": r["sha256"], "path": index[r["sha256"]]["path"], "cart_id": index[r["sha256"]].get("cart_id")}
                for r in sorted(rows, key=lambda r: r["sha256"]) if _stage_c(r)]

    def coverage_roms(self, job: dict) -> list[dict]:
        """Every input of the authorized index, for a Stage D job with `coverage`: "all". Tonight's
        census must have exactly one well-formed row at this sha per index entry. Refusals give
        counts only: they reach alerts and notifications, which must not identify an input."""
        def refuse(why: str) -> NoReturn:
            raise NightlyError(f"{job['id']}: coverage refused: {why}")

        if job.get("coverage") != COVERAGE_ALL:
            refuse("unknown scope")
        if self.roms_limit is not None:
            refuse("--roms cuts the index, so the night cannot cover all of it")
        src_job = job.get("select_from")
        if not src_job or self.state["jobs"].get(src_job, {}).get("status") != "done":
            refuse("its select_from census has not finished tonight")
        try:
            index_bytes = self.index_path().read_bytes()
            census_bytes = (self.dir / src_job / "census-600f.jsonl").read_bytes()
        except OSError as err:
            refuse(f"cannot read the index or the census rows ({type(err).__name__})")
        index = coverage_index(index_bytes, refuse)
        rows, bad = [], 0
        for line in census_bytes.splitlines():
            if line.strip():
                try:
                    row = json.loads(line)
                except ValueError:
                    row = None
                if _is_valid_census_row(row):
                    rows.append(row)
                else:
                    bad += 1
        by_rom = {r["sha256"]: r for r in rows}
        faults = {"malformed": bad, "duplicate": len(rows) - len(by_rom), "outside the index": len(by_rom.keys() - index.keys()),
                  "at another sha": sum(r["fn64_sha"] != self.sha for r in rows), "missing": len(index.keys() - by_rom.keys())}
        if any(faults.values()):
            refuse("census rows " + ", ".join(f"{what}: {n}" for what, n in faults.items() if n))
        receipt = {
            "schema": COVERAGE_SCHEMA, "coverage": COVERAGE_ALL, "ledger": False, "fn64_sha": self.sha, "census_job": src_job,
            "census_sha256": hashlib.sha256(census_bytes).hexdigest(), "index_sha256": hashlib.sha256(index_bytes).hexdigest(),
            "index_is_default": self.index_path().resolve() == DEFAULT_INDEX.resolve(), "selected": len(index),
            "census_classes": dict(collections.Counter(map(_census_class, rows))),
        }
        path = private_dir(self.dir / job["id"]) / COVERAGE_RECEIPT
        prior = json.loads(path.read_text()) if path.exists() else {}
        if changed := prior.get("changed"):
            refuse(f"{', '.join(changed)} changed since this job started; use a new night")
        frozen = {k: prior.pop(k) for k in ("epoch", "seed") if k in prior}
        if prior and prior != receipt:
            refuse("the index or the census changed since this job started; use a new night")
        if not frozen and (path.parent / "runs").exists():
            refuse("its directory has captures of an unrecorded epoch; use a new night")
        write_json(path, receipt | frozen)
        return [{"sha256": sha, "path": index[sha]["path"], "cart_id": index[sha].get("cart_id")} for sha in sorted(index)]

    def hold_coverage_epoch(self, job: dict, sd: Path) -> None:
        """Freeze the job's epoch in its receipt, or stop when it is not the frozen one. stage_d.py keeps
        any capture it finds, whatever made it, so once a version changed the job never resumes, even
        with the old file back: captures of both may be there."""
        path = self.dir / job["id"] / COVERAGE_RECEIPT
        receipt, now = json.loads(path.read_text()), stage_d_epoch(sd)
        if "epoch" not in receipt:
            write_json(path, receipt | now)
            return
        changed = [k for k, v in now["epoch"].items() if v != receipt["epoch"][k]]
        if now["seed"] != receipt["seed"]:
            changed.append("seed")
        if changed:
            write_json(path, receipt | {"changed": changed})
            raise NightlyError(f"{job['id']}: coverage refused: {', '.join(changed)} changed since this job started; "
                               "use a new night")

    def run_perf(self, job: dict) -> list[Path]:
        return self.night_module("nightly_perf").PerfJob(self, job).run()

    def run_stage_a(self, job: dict) -> list[Path]:
        return self.night_module("nightly_stage_a").StageAJob(self, job).run()

    def run_cohort(self, job: dict) -> list[Path]:
        return self.night_module("nightly_cohort").CohortJob(self, job).run()

    def run_aot_parity(self, job: dict) -> list[Path]:
        return self.night_module("nightly_aot_parity").AotParityJob(self, job).run()

    def already_ran_at_sha(self, job: dict) -> str | None:
        """Prior evidence that `job` already completed at `self.sha` (for `skip_if_sha_unchanged`)."""
        spec = job.get("record")
        if spec:
            tools = str(self.src() / "tools/corpus-ledger")
            if tools not in sys.path:
                sys.path.insert(0, tools)
            import store as S
            ldir = Path(self.ledger_dir) if self.ledger_dir else S.DEFAULT_DIR
            if (ldir / "ledger.sqlite").is_file():
                conn = S.connect(ldir)
                try:
                    suffix = "-" + spec.get("label", job["id"])
                    rows = conn.execute(
                        "SELECT run_id, label FROM runs WHERE fn64_sha=? AND kind=? AND scope=? ORDER BY run_id DESC",
                        (self.sha, spec["kind"], spec.get("scope", "main")),
                    ).fetchall()
                    for r in rows:
                        if str(r["label"]).endswith(suffix):
                            return f"ledger run #{r['run_id']}"
                finally:
                    conn.close()
        if HOME.is_dir():
            for st_file in sorted(HOME.glob("*/state.json"), reverse=True):
                if st_file.parent == self.dir:
                    continue
                try:
                    st = json.loads(st_file.read_text())
                except (OSError, ValueError):
                    continue
                if st.get("sha") == self.sha and st.get("jobs", {}).get(job["id"], {}).get("status") == "done":
                    return f"night {st_file.parent.name}"
        return None

    def night_module(self, name: str):
        """A job module from the night's own export, like its ledger code."""
        tools = str(self.src() / "tools/corpus-ledger")
        if tools not in sys.path:
            sys.path.insert(0, tools)
        return __import__(name)

    def run_generic(self, job: dict) -> list[Path]:
        jdir = private_dir(self.dir / job["id"])
        env = {"FN64_NIGHTLY_SHA": self.sha, "FN64_NIGHTLY_SRC": str(self.src()), "FN64_NIGHTLY_DIR": str(jdir),
               "FN64_NIGHTLY_SLOTS": str(self.slots), "FN64_NIGHTLY_LOAD_CEILING": str(self.q["load_ceiling"]),
               **{tool_env(t): str(self.binary(t)) for t in job.get("tools", [])},
               **{k: str(v) for k, v in job.get("env", {}).items()}}
        self.run_command(job, job["argv"], cwd=Path(job.get("cwd") or jdir), env=env)
        if job.get("record"):
            source = Path(job["record"]["source"].replace("{dir}", str(jdir)))
            self.record(job, source, flags=job["record"].get("flags", ""), binary=None,
                        knobs=f"nightly {self.dir.name}, job {job['id']}")
        return [jdir]

    def run_command(self, job: dict, cmd: list[str], cwd: Path, env: dict | None = None) -> None:
        """A child in its own session, so the night can stop its whole group at
        the window's end; its own checkpoints make the next tick resume it.

        A job with a pause_file is a multi-night sweep that stops itself when
        that file exists: the night removes it at start, creates it when the
        window closes or its budget_min since the job first started tonight
        runs out (then allows PAUSE_GRACE_S for in-flight work before stopping
        the group), and creates it again whenever the job ends, so the sweep
        never runs outside the window on its own. A budget pause lets the
        night go on to the jobs after it."""
        pause = Path(job["pause_file"]) if job.get("pause_file") else None
        budget_end = None
        if pause and job.get("budget_min"):
            started = datetime.fromisoformat(self.job_state(job["id"]).get("started_at") or utc_now().isoformat())
            budget_end = started + timedelta(minutes=job["budget_min"])
        stop_why = None
        logf = open(private_dir(self.dir / job["id"]) / "job.log", "a")
        if pause:
            pause.unlink(missing_ok=True)
        closed_at = None
        try:
            proc = subprocess.Popen(cmd, cwd=cwd, env={**os.environ, **(env or {})}, stdout=logf,
                                    stderr=subprocess.STDOUT, start_new_session=True)
            while proc.poll() is None:
                now = utc_now()
                window_closed = self.deadline is not None and now >= self.deadline
                if closed_at is None and (window_closed or (budget_end is not None and now >= budget_end)):
                    closed_at, stop_why = now, "window" if window_closed else "budget"
                    if not pause:
                        os.killpg(proc.pid, 15)
                        proc.wait(timeout=120)
                        raise WindowClosed()
                    pause.touch()
                    why = "window closed" if window_closed else f"its {job['budget_min']} min budget is spent"
                    log(self.dir, f"job {job['id']}: {why}, {pause} set; {PAUSE_GRACE_S}s to stop")
                elif closed_at is not None and (now - closed_at).total_seconds() >= PAUSE_GRACE_S:
                    log(self.dir, f"job {job['id']}: still running {PAUSE_GRACE_S}s after its pause; stopping its group")
                    os.killpg(proc.pid, 15)
                    proc.wait(timeout=120)
                    break
                time.sleep(POLL_S)
            paused_outside = pause is not None and closed_at is None and pause.exists()
        finally:
            if pause:
                pause.touch()
            logf.close()
        if stop_why == "budget":
            raise JobPaused(f"{job['id']}: paused at its {job['budget_min']} min budget; the night goes on")
        if closed_at is not None:
            raise WindowClosed(paused=True)
        if proc.returncode != 0:
            if paused_outside:
                raise JobPaused(f"{job['id']}: {pause} appeared during the window; exit {proc.returncode}")
            raise NightlyError(f"{job['id']}: {cmd[0]} exited {proc.returncode} (see its job.log)")

    def record(self, job: dict, source: Path, flags: str, binary: Path | None, knobs: str,
               described: list[str] = ()) -> None:
        spec = job.get("record")
        js = self.job_state(job["id"])
        if not spec or js.get("run_id"):
            return
        cmd = [sys.executable, str(self.src() / "tools/corpus-ledger/ledger.py"), *self.ledger_args(), "record",
               "--kind", spec["kind"], "--sha", self.sha, "--scope", spec.get("scope", "main"), "--lane", "nightly",
               "--label", f"nightly-{self.dir.name}-{spec.get('label', job['id'])}", f"--knobs={knobs}", "--no-html"]
        if spec.get("scope") == "candidate":
            cmd += ["--base", self.sha] + (["--ab-arm"] if job.get("diff_against") else [])
        cmd += ["--mode", spec.get("mode", "dynamic"), f"--flags={flags}"]  # `=`: a value may itself start with "--"
        if binary is not None:
            cmd += ["--binary", str(binary)]
        cmd += described
        p = subprocess.run([*cmd, str(source)], capture_output=True, text=True,
                           env={**os.environ, "FN64_LEDGER_REPO": str(self.repo)})
        out = p.stdout + p.stderr
        (self.dir / job["id"] / "record.out").write_text(out)
        # A tick that died between record and save finds the run already there.
        m = re.search(r"recorded run #(\d+)", out) or re.search(r"already recorded as run (\d+)", out)
        if not m or (p.returncode != 0 and "already recorded" not in out):
            raise NightlyError(f"{job['id']}: ledger record failed ({p.returncode}): {out.strip()[-400:]}")
        js["run_id"] = int(m.group(1))
        self.save()
        if not job.get("diff_against"):
            self._alert_recorded_regressions(job, js["run_id"])

    def _alert_recorded_regressions(self, job: dict, run_id: int) -> int:
        """Emit one idempotent alert per regression logged for `run_id` when results are stored
        (never inside `write_report`, which reruns on demand)."""
        ldir = Path(self.ledger_dir) if self.ledger_dir else (self.night_module("store").DEFAULT_DIR)
        reg_path = ldir / "regressions.jsonl"
        if not reg_path.is_file():
            return 0
        emitted = 0
        for line in reg_path.read_text(errors="replace").splitlines():
            if not line.strip():
                continue
            try:
                rec = json.loads(line)
            except ValueError:
                continue
            if not isinstance(rec, dict) or rec.get("run_id") != run_id:
                continue
            rom = str(rec.get("rom") or "")
            rule = str(rec.get("rule") or "regression")
            detail = str(rec.get("regression") or rule)
            key = f"regression:{run_id}:{rom[:12]}:{rule}"
            what = f"{self.dir.name} {job['id']} run #{run_id} {rom[:12]} {rule}: {detail}"
            if raise_alert(None, what, alert_key=key):
                emitted += 1
        return emitted

    def ledger_args(self, summary: bool = True) -> list[str]:
        """Global ledger options. `summary=False` reads without writing the
        summary (the night's before-counts)."""
        args = ["--dir", str(self.ledger_dir)] if self.ledger_dir else []
        if not summary:
            return args + ["--no-summary"]
        return args + (["--summary", str(self.summary)] if self.summary else [])

    # -- the whole night --

    def run(self) -> bool:
        """True when every job finished and the report is written."""
        ledger = self.src() / "tools/corpus-ledger/ledger.py"
        if "board_before" not in self.state:
            self.state["board_before"] = scoreboard_json(ledger, self.ledger_args(summary=False), self.repo)
            self.save()
        runners = {"census": self.run_census, "stage-d": self.run_stage_d, "command": self.run_generic,
                   "perf": self.run_perf, "stage-a": self.run_stage_a, "cohort": self.run_cohort,
                   "aot-parity": self.run_aot_parity}
        closed = False
        for job in self.jobs():
            js = self.job_state(job["id"])
            if js["status"] in ("done", "paused"):
                continue
            if job.get("done_file") and Path(job["done_file"]).exists():
                js.update(status="done", note=f"{job['done_file']} exists; not run")
                self.save()
                continue
            if job.get("skip_if_sha_unchanged") and (prev := self.already_ran_at_sha(job)):
                js.update(status="done", skipped="sha unchanged",
                          note=f"skipped: {job['id']} already ran at {self.sha[:12]} ({prev})")
                self.save()
                log(self.dir, f"job {job['id']} skipped: sha {self.sha[:12]} unchanged ({prev})")
                continue
            js.update(status="running", started_at=js.get("started_at") or utc_now().isoformat(timespec="seconds"))
            self.save()
            log(self.dir, f"job {job['id']} ({job['kind']}) starts")
            try:
                runners[job["kind"]](job)
            except WindowClosed as stop:
                js["status"] = "paused" if stop.paused else "incomplete"
                self.save()
                closed = not stop.paused
                log(self.dir, f"job {job['id']} {js['status']} at the window's end")
                break
            except JobPaused as err:
                js.update(status="paused", note=str(err)[:500])
                self.save()
                log(self.dir, str(err))
                continue
            except Exception as err:  # every failure ends the night loudly; the next tick retries the job
                js.update(status="failed", error=str(err)[:500])
                self.save()
                raise
            earlier = js.pop("error", None)
            js.update(status="done", finished_at=utc_now().isoformat(timespec="seconds"))
            self.save()
            log(self.dir, f"job {job['id']} done" + (f" on a retry (earlier: {earlier[:200]})" if earlier else ""))
            if earlier and not any(self.job_state(j["id"])["status"] == "failed" for j in self.jobs()):
                # The marker was for the failure this retry got past; the log keeps it.
                (self.dir / "FAILED").unlink(missing_ok=True)
        if self.subset_night():
            log(self.dir, f"scoreboard: read only, the night's index is a subset ({self.index_path().name})")
        self.state["board_after"] = scoreboard_json(ledger, self.ledger_args(summary=not self.subset_night()), self.repo)
        if reason := self.state["board_after"].get("summary_pending"):
            log(self.dir, f"Summary withheld. {reason}")
        self.save()
        write_report(self)
        if closed:
            raise NightlyError("the window closed with jobs unfinished: "
                               + ", ".join(j["id"] for j in self.jobs() if self.job_state(j["id"])["status"] != "done"))
        self.state["finished_at"] = utc_now().isoformat(timespec="seconds")
        self.save()
        (self.dir / "FAILED").unlink(missing_ok=True)
        return True


SLOT_CLIS = ("$FN64_BUILD_SLOT_CLI", "~/.config/pm/bin/build-slot.mjs", str(CODE_ROOT / "pm/scripts/build-slot.mjs"))


def tool_env(tool: str) -> str:
    """The variable a command job reads its `tools` binary from: corpus-reel is FN64_NIGHTLY_BIN_CORPUS_REEL."""
    return "FN64_NIGHTLY_BIN_" + tool.upper().replace("-", "_")


def run_pool_capacity() -> int:
    """The Studio `run` pool's capacity, from the same build-slot CLI that
    scripts/pipeline-slot.sh uses."""
    cli = next((p for p in (os.path.expanduser(os.path.expandvars(c)) for c in SLOT_CLIS)
                if not p.startswith("$") and os.path.isfile(p)), None)
    if cli is None:
        raise NightlyError("no build-slot CLI found for the run pool's capacity; set max_slots in the queue "
                           "or FN64_BUILD_SLOT_CLI")
    p = subprocess.run(["node", cli, "status", "--pool", "run"], capture_output=True, text=True, timeout=60)
    try:
        cap = int(json.loads(p.stdout)["capacity"])
    except (ValueError, KeyError, TypeError):
        raise NightlyError(f"run pool status unreadable ({p.returncode}): {(p.stdout + p.stderr).strip()[-300:]}") from None
    if cap < 1:
        raise NightlyError(f"run pool capacity is {cap}")
    return cap


class WindowClosed(Exception):
    def __init__(self, paused: bool = False):
        super().__init__("window closed")
        self.paused = paused


# The run-pool wrapper (build-slot, pm 9d3c654a and later) exits 128+signo for a child killed by a
# signal and names it on stderr.
BUILD_SLOT_SIGNAL_RE = re.compile(r"build-slot: child killed by signal:(SIG[A-Z0-9]+) \(exit (\d+)\)")


def census_row(k10: Path, entry: dict, extra: list[str], sha: str, diag: Path | None = None,
               selector: Callable[[str], str | None] | None = None) -> dict:
    """One k10-probe run, parsed the way the census rows in the ledger always
    were. With `diag`, the probe writes its unmodeled-path census there
    (docs/UNMODELED-CENSUS.md) and the row says whether it was collected."""
    if diag is not None:
        diag.unlink(missing_ok=True)
        extra = [*extra, "--diag-census", str(diag)]
    cmd = ["nice", "-n", "10", str(k10), "--rom", entry["path"], *CENSUS_FLAGS, *extra]
    wait = 0
    if os.environ.get("FN64_RUN_SLOT") != "off":
        if not RUN_SLOT_CLI.is_file():
            raise NightlyError(f"{RUN_SLOT_CLI} not found; set FN64_RUN_SLOT=off on a host without the run pool")
        cmd = ["node", str(RUN_SLOT_CLI), "exec", "--pool", "run", "--holder", "nightly",
               "--wait-sec", str(RUN_SLOT_WAIT_S), "--", *cmd]
        wait = RUN_SLOT_WAIT_S
    try:
        p = subprocess.run(cmd, env={**os.environ, **PROBE_ENV}, capture_output=True, text=True,
                           timeout=CENSUS_TIMEOUT_S + 60 + wait)
        rc, txt = p.returncode, p.stdout + p.stderr
    except subprocess.TimeoutExpired:
        rc, txt = -999, ""
    txt = txt.replace(entry["path"], "<rom>")
    row = {"fn64_sha": sha, "sha256": entry["sha256"], "rc": rc}
    if rc > 0:
        for m in BUILD_SLOT_SIGNAL_RE.finditer(txt):
            if int(m.group(2)) == rc:
                row["signal"] = m.group(1)
                break
    if m := DONE_RE.search(txt):
        row.update(_counters(m.groups()[:8]), elapsed=float(m.group(9)), counters_from="done")
        end = txt.find("\n", m.start())
        done_line = txt[m.start():end if end >= 0 else None]
        if k := re.search(r"\bkernel_authority=(\w+)", done_line):
            row["kernel_authority"] = k.group(1)
        if c := re.search(r"\bpump_thread_cpu_ms_per_field=([\d.]+)", done_line):
            row["pump_thread_cpu_ms_per_field"] = float(c.group(1))
    elif m := PANIC_RE.search(txt):
        row.update(_counters(m.groups()), counters_from="panic_hook")
    row["diag"] = [line.split("] ", 1)[1] for line in txt.splitlines() if line.startswith("[fn64-k10-probe] diag:")]
    row["census"] = [line.split("] ", 1)[1] for line in txt.splitlines() if line.startswith("[fn64-k10-probe] census.")]
    if rc != 0 and (pm := re.search(r"panicked at ([^\n]*):\n([^\n]{0,300})", txt)):
        row["panic_loc"], row["panic_msg"] = pm.group(1).split("/crates/")[-1], pm.group(2)
        # panic_msg is cut before a combiner refusal's selector; carry it whole (docs/CORPUS-LEDGER.md).
        if selector and (s := selector(txt[pm.start():])):
            row["combiner_selector"] = s
    if diag is not None:
        if diag.exists():
            os.chmod(diag, 0o600)
        row.update(diag_census_status=diag_census_status(diag), diag_census_file=str(diag))
    return row


def _stage_c(row: dict) -> bool:
    """A census row that rendered gfx, or presented a non-uniform image without gfx tasks: a game may
    draw with the CPU alone. `blank` does not count against a row. It describes only the last frame,
    which can be a fade, and a ROM that stops showing a picture must not leave Stage D for it."""
    first = row.get("first_nonuniform_field")
    return (row.get("gfx_tasks") or 0) > 0 or (first if first is not None else -1) >= 0


def coverage_index(index_bytes: bytes, refuse: Callable[[str], NoReturn]) -> dict[str, dict]:
    try:
        doc = json.loads(index_bytes)
    except ValueError:
        refuse("the index is not JSON")
    entries = doc.get("entries") if isinstance(doc, dict) else None
    if not isinstance(entries, list) or not entries:
        refuse("the index has no entries")
    if "total" in doc and not (_is_int(doc["total"]) and doc["total"] == len(entries)):
        refuse("the index total does not match its entries")
    if bad := sum(not (_has_rom_sha(e) and isinstance(e.get("path"), str) and os.path.isabs(e["path"])) for e in entries):
        refuse(f"{bad} malformed index entries")
    index = {e["sha256"]: e for e in entries}
    if len(index) != len(entries):
        refuse(f"{len(entries) - len(index)} duplicate index entries")
    return index


def _has_rom_sha(value: object) -> bool:
    return isinstance(value, dict) and isinstance(value.get("sha256"), str) \
        and re.fullmatch(r"[0-9a-f]{64}", value["sha256"]) is not None


def _is_valid_census_row(row: object) -> bool:
    """The shape census_row writes: all of COUNTERS when the probe reported them, else none (a
    timeout, or a death before the first report)."""
    if not _has_rom_sha(row) or not isinstance(row.get("fn64_sha"), str) or not _is_int(row.get("rc")):
        return False
    if "counters_from" not in row:
        return not any(k in row for k in COUNTERS)
    return row["counters_from"] in ("done", "panic_hook") and all(
        isinstance(row.get(k), bool) if k == "blank" else _is_int(row.get(k)) and row[k] >= (-1 if k.startswith("first_") else 0)
        for k in COUNTERS)


def _census_class(row: dict) -> str:
    if "counters_from" not in row:
        return "no counters"
    return ("gfx" if row["gfx_tasks"] > 0 else "no gfx") + (", nonuniform" if row["first_nonuniform_field"] >= 0 else ", uniform")


def default_census_job() -> dict:
    return next(j for j in DEFAULT_QUEUE["jobs"] if j["id"] == "census-default")


def canonical_census() -> tuple[str, dict]:
    """The headline's census (views.evidence_only): the default queue's census-default job, as its
    policy and its identity without the base. A main census run recording other settings is evidence only."""
    ident = census_identity("", default_census_job())
    del ident["base"]
    return CENSUS_POLICY, {**ident, "instrumentation": sorted(set(ident["instrumentation"]))}


def census_identity(sha: str, job: dict) -> dict:
    """Everything besides the build a census result depends on (store.parse_identity)."""
    return {"base": sha, "horizon_fields": CENSUS_FIELDS, "timeout_s": CENSUS_TIMEOUT_S,
            "knobs": [*CENSUS_FLAGS, *job.get("args", [])],
            "instrumentation": ["diag-census"] if job.get("diag_census") else [],
            "env": dict(PROBE_ENV), "schema": CENSUS_ROW_SCHEMA}


# The only kind of Stage D record that is reused; one with a shifted clock has another.
STAGE_D_RUN_SCHEMA = "fn64.stage-d.run.v1"


def stage_d_identity(sha: str, crit: dict, policy_path: Path, crit_path: Path | None = None) -> dict:
    """Everything besides the build a Stage D result depends on (store.parse_identity)."""
    crit_path = crit_path or (policy_path.parent.parent / "criteria.toml")
    return {
        "base": sha,
        "horizon_fields": int(crit["driven_s"]) * 60,
        "timeout_s": 900,
        "knobs": [f"policy_sha256={file_sha256(policy_path)}", f"criteria_sha256={file_sha256(crit_path)}"],
        "instrumentation": ["diag-census"],
        "env": {},
        "schema": STAGE_D_RUN_SCHEMA,
    }


def stage_d_epoch(sd: Path) -> dict:
    """What a coverage aggregate was measured with: the sha256 of each file stage_d.py runs, reads or
    is, in its own directory `sd`, and the policy's seed."""
    policy_path = sd / "policy/explore.toml"
    return {"epoch": {"binary_sha": file_sha256(sd / "target/release/fn64-stage-d"), "policy_id": file_sha256(policy_path),
                      "criteria_id": file_sha256(sd / "criteria.toml"), "scorer_id": file_sha256(sd / "stage_d.py")},
            "seed": str(tomllib.loads(policy_path.read_text()).get("seed", "1"))}


STAGE_D_BAD_BLOCKERS = frozenset({
    "timeout",
    "probe_timeout",
    "probe_missing",
    "control_missing",
    "no_record",
    "short_run",
    "nondeterministic",
    "muted_run_failed",
})


def _is_complete_stage_d_verdict(v) -> bool:
    if not isinstance(v, dict) or not v:
        return False
    for k in ("d0", "d1", "d2"):
        if not isinstance(v.get(k), bool):
            return False
    if not v["d0"] or v.get("timed_out") is not False:
        return False
    if v.get("crash") is not None or v.get("control_crash") is not None:
        return False
    fields = v.get("fields")
    if isinstance(fields, bool) or not isinstance(fields, int) or fields <= 0:
        return False
    blocker = v.get("blocker")
    if blocker is not None:
        if not isinstance(blocker, str) or not blocker:
            return False
        if blocker.startswith(("crash:", "late_crash:", "probe_crash:")) or blocker in STAGE_D_BAD_BLOCKERS:
            return False
    if not v["d2"] and not blocker:
        return False
    for detail_key in ("d1_detail", "probe_detail"):
        detail = v.get(detail_key)
        if isinstance(detail, dict) and detail.get("verdict") in ("muted_run_failed", "nondeterministic"):
            return False
    return True


def _is_int(v: object) -> bool:
    return isinstance(v, int) and not isinstance(v, bool)


def load_stage_d_driven_holds(path: Path) -> list[dict] | None:
    """Load and validate non-empty Stage D driven holds from a run.json, or None if missing/malformed.
    Shared by Stage D reuse restoration and AOT parity replay restoration."""
    if not path.is_file():
        return None
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(doc, dict) or doc.get("schema") != STAGE_D_RUN_SCHEMA:
        return None
    trace = doc.get("trace")
    if not isinstance(trace, dict):
        return None
    holds = trace.get("holds")
    if not isinstance(holds, list) or not holds:
        return None
    for h in holds:
        if not isinstance(h, dict):
            return None
        if not _is_int(h.get("from")) or not _is_int(h.get("to")):
            return None
        if h["from"] < 0 or h["to"] < h["from"]:
            return None
        if not _is_int(h.get("buttons")):
            return None
        stick = h.get("stick")
        if not (isinstance(stick, list) and len(stick) == 2 and all(_is_int(v) for v in stick)):
            return None
    return holds


def _is_valid_stage_d_driven(path: Path) -> bool:
    return load_stage_d_driven_holds(path) is not None


def _read_timing_verdicts_by_rom(path: Path, *, strict: bool = False) -> dict[str, list[dict]] | None:
    if not path.is_file():
        return None if strict else {}
    by_rom: dict[str, list[dict]] = {}
    try:
        for line in path.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            row = json.loads(line)
            if not isinstance(row, dict) or not isinstance(row.get("rom"), str):
                if strict:
                    return None
                continue
            by_rom.setdefault(row["rom"], []).append(row)
    except (OSError, ValueError):
        return None if strict else {}
    return by_rom


def _write_timing_verdicts(path: Path, rows: list[dict]) -> None:
    if not rows:
        path.unlink(missing_ok=True)
        return
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text("".join(json.dumps(r, sort_keys=True) + "\n" for r in rows), encoding="utf-8")
    os.chmod(tmp, 0o600)
    tmp.replace(path)


def _stage_d_timing_summary(timing_rows: list[dict], rom_shas: list[str],
                            reused_run_ids: list[int] | None = None, error: str | None = None) -> dict:
    """Recompute canonical Stage D timing summary matching stage_d.py:timing_check. `error` is why the
    ROMs run tonight have no timing rows."""
    rom_ids = sorted({s[:12] for s in rom_shas})
    by_rom: dict[str, list[dict]] = {}
    for row in timing_rows:
        rid = str(row.get("rom") or "")
        if rid:
            by_rom.setdefault(rid, []).append(row)
    measured = 0
    missing_census = 0
    failing: dict[str, int] = {}
    for rid in rom_ids:
        rrows = by_rom.get(rid)
        if not rrows or any(r.get("status") == "no_census" for r in rrows):
            missing_census += 1
            continue
        measured += 1
        for r in rrows:
            if r.get("status") == "fail":
                inv = str(r["invariant"])
                failing[inv] = failing.get(inv, 0) + 1
    out: dict = {"roms": measured, "missing_census": missing_census}
    if measured > 0 or failing:
        out["failing_roms_by_invariant"] = dict(sorted(failing.items()))
    if reused_run_ids:
        out["reused_from_runs"] = sorted(set(reused_run_ids))
    if error:
        out["error"] = error
    return out


def _stage_d_summary(verdicts: dict[str, dict]) -> dict:
    """Same aggregate counters as tools/stage-d/stage_d.py:summarize."""
    blockers = collections.Counter(v.get("blocker", "none") for v in verdicts.values() if not v.get("d2"))
    crash_sites = collections.Counter(
        v["crash"]["site"] for v in verdicts.values() if v.get("crash") and v["crash"].get("site")
    )
    return {
        "roms": len(verdicts),
        "d0_survived": sum(bool(v.get("d0")) for v in verdicts.values()),
        "d1_input_responsive": sum(bool(v.get("d1")) for v in verdicts.values()),
        "d2_sustained_play": sum(bool(v.get("d2")) for v in verdicts.values()),
        "d2_except_audio": sum(
            (bool(v.get("d1")) and v.get("d2_failed") == ["audio_silent"]) or bool(v.get("d2"))
            for v in verdicts.values()
        ),
        "blockers": dict(blockers.most_common()),
        "crash_sites": dict(crash_sites.most_common()),
    }


def file_sha256(path: Path) -> str:
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def diag_census_status(path: Path) -> str:
    if not path.exists():
        return "missing"
    try:
        doc = json.loads(path.read_text())
    except ValueError as err:
        return f"corrupt: {err}"[:120]
    if doc.get("schema") != DIAG_SCHEMA or not isinstance(doc.get("entries"), list):
        return f"corrupt: schema {doc.get('schema')!r}"
    return "collected"


def _counters(groups) -> dict:
    out = {}
    for key, value in zip(COUNTERS, groups):
        out[key] = value == "true" if key == "blank" else int(value)
    return out


def scoreboard_json(ledger: Path, ledger_args: list[str], repo: Path) -> dict:
    p = subprocess.run([sys.executable, str(ledger), *ledger_args, "scoreboard"], capture_output=True, text=True,
                       env={**os.environ, "FN64_LEDGER_REPO": str(repo)})
    # Exit 3 means the ledger wrote the board but withheld the summary.
    if p.returncode not in (0, 3):
        raise NightlyError(f"ledger scoreboard failed ({p.returncode}): {(p.stdout + p.stderr).strip()[-400:]}")
    path = re.search(r"scoreboard: (\S+scoreboard\.json)", p.stdout)
    if not path:
        raise NightlyError("ledger scoreboard printed no scoreboard.json path")
    board = json.loads(Path(path.group(1).rstrip(";")).read_text())
    if p.returncode == 3:
        board["summary_pending"] = p.stderr.strip().splitlines()[-1].removeprefix("ledger: ")
    return board


# --- report -----------------------------------------------------------------------

REPORT_COUNTS = (("A", "stage_a_passed"), ("B", "stage_b_live_vi"), ("C", "stage_c_rendered_gfx"),
                 ("NU", "stage_c_nonuniform"), ("D1", "stage_d1_input_responsive"), ("D2", "stage_d_playable"))


def stage_count_lines(before: dict, after: dict) -> list[str]:
    def show_rows(board: dict) -> bool:
        return board.get("distinct", {}).get("total") != board.get("rows", {}).get("total")

    def count(board: dict, basis: str, key: str) -> int | None:
        return board.get(basis, {}).get(key)

    def display(board: dict, key: str) -> str:
        if key == "stage_a_passed" and not board.get("stage_a_reference", {}).get("complete"):
            return "incomplete cold coverage"
        values = []
        for basis in ("distinct", "rows") if show_rows(board) else ("distinct",):
            value = count(board, basis, key)
            total = count(board, basis, "total")
            values.append(f"{value}/{total}" if key == "stage_d_playable" and total is not None else str(value))
        return " [".join(values) + ("]" if len(values) == 2 else "")

    comparable_rows = (show_rows(before) and show_rows(after)
                       and count(before, "rows", "total") == count(after, "rows", "total"))
    heading = "before (distinct [rows])" if show_rows(before) else "before"
    after_heading = "after (distinct [rows])" if show_rows(after) else "after"
    lines = ["", "## Stage counts (cold A, latest main per ROM for later stages)", "",
             f"| stage | {heading} | {after_heading} | delta |", "|---|---|---|---|"]
    for name, key in REPORT_COUNTS:
        b, a = count(before, "distinct", key), count(after, "distinct", key)
        cold_pending = key == "stage_a_passed" and any(
            not board.get("stage_a_reference", {}).get("complete") for board in (before, after))
        delta = ""
        if a is not None and b is not None and not cold_pending:
            delta = f"{a - b:+d}"
            if comparable_rows:
                rb, ra = count(before, "rows", key), count(after, "rows", key)
                if rb is not None and ra is not None:
                    delta += f" [{ra - rb:+d}]"
        lines.append(f"| {name} | {display(before, key)} | {display(after, key)} | {delta} |")
    return lines


def write_report(night: Night, dest: Path | None = None) -> None:
    os.environ["FN64_LEDGER_REPO"] = str(night.repo)
    tools = night.src() / "tools/corpus-ledger"
    sys.path.insert(0, str(tools))
    # The night's own ledger code: a module cached from another export (an earlier night in this
    # process) would read that night's files, or files since deleted.
    for name in ("ledger", "store", "views", "impact", "normalize", "signature", "reconcile", "romkey"):
        mod = sys.modules.get(name)
        if mod is not None and Path(getattr(mod, "__file__", "") or "").parent != tools:
            del sys.modules[name]
    import ledger as L  # noqa: E402
    import store as S  # noqa: E402
    import views as V  # noqa: E402
    ldir = Path(night.ledger_dir) if night.ledger_dir else S.DEFAULT_DIR
    conn = S.connect(ldir)
    state = V.load_state(conn, [])
    st = night.state
    before, after = st.get("board_before", {}), st.get("board_after")
    early = after is None and not st.get("finished_at")
    if early:
        after = scoreboard_json(night.src() / "tools/corpus-ledger/ledger.py", night.ledger_args(summary=False), night.repo)
    out = [f"# fn64 nightly {night.dir.name}", "",
           f"main {night.sha[:12]}; started {st.get('started_at')}; report {utc_now().isoformat(timespec='seconds')}."
           + (" Early report: the night is still running; `after` is the ledger so far." if early else ""), "",
           "## Jobs", "", "| job | kind | status | ledger run | ROMs reused from main |", "|---|---|---|---|---|"]
    for job in night.jobs():
        js = night.job_state(job["id"])
        status = "not reached" if js["status"] == "pending" else js["status"]
        out.append(f"| {job['id']} | {job['kind']} | {status} | {('#' + str(js['run_id'])) if js.get('run_id') else '-'} | "
                   f"{js.get('reused', '-')} |")
    out += stage_count_lines(before, after)
    if reason := after.get("summary_pending"):
        out += ["", f"**Summary withheld.** {reason}"]
    if ev := after.get("evidence_only"):
        reasons: dict[str, list[str]] = {}
        for e in ev:
            reasons.setdefault(e["reason"], []).append(f"#{e['run_id']}")
        out += ["", f"Evidence only, not in these counts: {len(ev)} main run(s)."]
        out += [f"- {why}: {', '.join(ids)}" for why, ids in reasons.items()]
    for job in night.jobs():
        if "coverage" in job:
            out += ["", f"## Stage D coverage: {job['id']} (explicit; not in the counts above or the ledger)", ""]
            out += coverage_section(night, job)
    out += ["", "## Impact queue (top 15)", ""] + impact_section(night, L, conn)
    out += ["", "## Playable cohort", ""] + cohort_section()
    # An A/B arm's drops against its own base are the A/B section, not regressions.
    run_ids = {night.job_state(j["id"]).get("run_id") for j in night.jobs() if not j.get("diff_against")} - {None}
    regs = [r for k, r in L.logged_regressions(ldir / "regressions.jsonl").items() if k[0] in run_ids]
    base_job = next((j for j in night.jobs() if j["kind"] == "census" and not j.get("diff_against")), None)
    reel = reel_review(night, V, state, base_job)
    out += ["", "## Regressions", ""]
    if not regs and not reel["tier_drops"]:
        out.append("None logged for tonight's runs.")
    for prev_sha, group in _by_prev(regs).items():
        out.append(f"Against main {prev_sha[:12] if prev_sha else '?'}: {len(group)}. {attribution(night, prev_sha)}")
        out += [f"- {r['rom'][:12]} {r['regression']} (run #{r['prev_run_id']} -> #{r['run_id']}); now: {r.get('signature') or 'no signature'}"
                for r in group]
    if reel["tier_drops"]:
        out += [f"Approved frames whose ROM's Stage D tier dropped since approval: {len(reel['tier_drops'])}."]
        out += reel["tier_drops"]
    if night.q.get("watch"):
        tonight = night.job_state(base_job["id"]).get("run_id") if base_job else None
        out += ["", "## Watch list", ""] + watch_section(night, V, state, tonight)
    for job in night.jobs():
        other = job.get("diff_against")
        a_id, b_id = night.job_state(other or "").get("run_id"), night.job_state(job["id"]).get("run_id")
        if other and a_id and b_id:
            rows = [census_rows(night.dir / j / "census-600f.jsonl") for j in (other, job["id"])]
            out += ["", f"## A/B: {job['id']} vs {other} (runs #{a_id} -> #{b_id})", ""] + ab_diff(*rows)
    run_id = night.job_state(base_job["id"]).get("run_id") if base_job else None
    out += ["", "## Top blocker clusters", ""]
    out += clusters(state, run_id) if run_id else ["No default census run tonight."]
    out += ["", "## Crashes (default census, rc not 0, by first-failure signature)", ""]
    out += crash_list(state, run_id) if run_id else ["No default census run tonight."]
    if base_job and base_job.get("diag_census"):
        out += ["", "## Unmodeled paths (default census, ranked by ROM count)", ""] + unmodeled_section(night, base_job)
        out += ["", "## Frozen registers (default census, ranked by ROM count)", ""] + frozen_section(night, base_job)
    out += ["", "## Pin clusters (corpus reel, open pins)", ""] + reel["pins"]
    out += ["", "## Approved drift (corpus reel approvals)", ""] + reel["drift"]
    perf_run = next((night.job_state(j["id"]).get("run_id") for j in night.jobs() if j["kind"] == "perf"), None)
    if perf_run:
        out += ["", "## Perf (AOT ms/VI)", ""] + perf_section(night, V, state, perf_run, regs)
    parity_job = next((j for j in night.jobs() if j["kind"] == "aot-parity"), None)
    if parity_job and (night.dir / parity_job["id"] / "aot-600f.jsonl").is_file():
        out += ["", "## AOT parity (600f)", ""] + aot_parity_section(night, parity_job)
    report = dest or night.dir / "report.md"
    report.write_text("\n".join(out) + "\n")
    os.chmod(report, 0o600)


def coverage_section(night: Night, job: dict) -> list[str]:
    """Aggregate counts only: which inputs they were stays in the job's own directory."""
    jdir = night.dir / job["id"]
    if night.job_state(job["id"])["status"] != "done" or not (jdir / COVERAGE_RECEIPT).is_file():
        return ["Not finished: no coverage result."]
    receipt, summary = (json.loads((jdir / name).read_text()) for name in (COVERAGE_RECEIPT, "summary.json"))
    if "epoch" not in receipt:
        return ["Totals withheld: the result names no epoch."]
    unmeasured = summary["blockers"].get("no_record", 0)
    classes = "; ".join(f"{name}: {n}" for name, n in sorted(receipt["census_classes"].items()))
    return [f"Scope: all {receipt['selected']} inputs of the {'authorized' if receipt['index_is_default'] else 'overridden'} "
            f"index, from the complete {receipt['census_job']} census at this sha ({classes}).",
            f"D0 {summary['d0_survived']}, D1 {summary['d1_input_responsive']}, D2 {summary['d2_sustained_play']} "
            f"of {summary['roms']}; no record: {unmeasured}.",
            "Epoch: " + ", ".join(f"{k} `{v}`" for k, v in receipt["epoch"].items()) + f"; seed {receipt['seed']}.",
            "The normal Stage D job runs only the ROMs that rendered gfx or showed a picture, so do not compare these totals with its own."]


def impact_section(night: Night, L, conn) -> list[str]:
    """The ranked signature queue every lane takes its next item from; the full queue goes to
    <night>/impact-queue.json and nightly/impact-queue.json (the latest)."""
    if not hasattr(L, "impact_queue"):
        return [f"The night's code ({night.sha[:12]}) has no impact queue; `ledger.py impact` on main has it."]
    import impact  # the night's own, next to its ledger.py

    doc = L.impact_queue(conn, night.index(limit=False), COHORT_DIR)
    doc.update(night=night.dir.name, fn64_sha=night.sha)
    for path in (night.dir / "impact-queue.json", HOME / "impact-queue.json"):
        write_json(path, doc)
    if hasattr(impact, "cohort_signatures"):
        write_cohort_signatures(impact.cohort_signatures(doc))
    return impact.top_lines(doc) + ["", f"Full queue: {night.dir / 'impact-queue.json'}; each cohort ROM's blocking "
                                         "signatures are in its `cohort` list and its cohort file."]


COHORT_MARK = {True: "pass", False: "FAIL", None: "?"}
COHORT_CHECKS = ("boots", "in_game", "play_10min", "full_speed", "audio_correct", "saves_persist")


def write_cohort_signatures(by_rom: dict[tuple[str, str], list[str]]) -> None:
    """Each cohort ROM's blocking signatures (corpus and its own failed checks) into its cohort file."""
    for path in sorted(COHORT_DIR.glob("cohort-*.json")) if COHORT_DIR.is_dir() else []:
        doc = json.loads(path.read_text())
        changed = False
        for c in doc.get("roms", []):
            sigs = by_rom.get((doc.get("name"), c["rom"][:12]))
            if sigs is not None and c.get("signatures") != sigs:
                c["signatures"], changed = sigs, True
        if changed:
            write_json(path, doc)


def cohort_status(signatures: list) -> str:
    """BLOCKED by the first blocking signature (a string, or a {"signature": ...} item), else clear."""
    if not signatures:
        return "clear"
    first = signatures[0]["signature"] if isinstance(signatures[0], dict) else signatures[0]
    more = f" +{len(signatures) - 1}" if len(signatures) > 1 else ""
    return f"BLOCKED `{first[:60].replace('|', chr(92) + '|')}`{more}"


def cohort_section() -> list[str]:
    """The approved cohorts' checks, as the cohort job last measured them."""
    out = []
    for path in sorted(COHORT_DIR.glob("cohort-*.json")) if COHORT_DIR.is_dir() else []:
        doc = json.loads(path.read_text())
        if doc.get("status") != "approved":
            continue
        out += [f"{doc['name']}: ? is unmeasured or not scored; p95 can be diagnostic only; audio_correct is a proxy that can only fail; saves_persist "
                "reloads the play run's save files.", "",
                "| ROM | measured at | " + " | ".join(COHORT_CHECKS) + " | p95 ms/VI | status |",
                "|---|---|" + "---|" * len(COHORT_CHECKS) + "---|---|"]
        for c in doc["roms"]:
            checks = c.get("checks") or {}
            at = (c.get("measured") or {}).get("fn64_sha", "")[:10] or "never"
            rate = f"{c['ms_per_vi_p95']:.2f}" if c.get("ms_per_vi_p95") is not None else "?"
            out.append(f"| {c['rom'][:12]} | {at} | " + " | ".join(COHORT_MARK[checks.get(k)] for k in COHORT_CHECKS)
                       + f" | {rate} | {cohort_status(c.get('signatures') or [])} |")
        out.append("")
    return out or ["No approved cohort."]


STAGE_ORDER = ("none", "B", "C", "NU")


def reached(row: dict) -> str:
    """The furthest stage a census row shows: NU (a non-uniform image), C (gfx
    tasks), B (live VI) or none."""
    return next((s for s in ("NU", "C", "B") if AB_METRICS[s](row)), "none")


def rank_unmodeled(census_dir: Path, rows: dict[str, dict]) -> list[dict]:
    """Each work-queue id with the ROMs that reached it, its total hits and
    the furthest stage those ROMs got to, most ROMs first."""
    ids: dict[tuple[str, str], dict] = {}
    for path in sorted(census_dir.glob("*.json")):
        rom = path.stem
        if rom not in rows or diag_census_status(path) != "collected":
            continue
        for e in json.loads(path.read_text())["entries"]:
            if e["kind"] in DIAG_WORK_KINDS or (e["kind"] == "render_mode" and e["tag"] == "refused"):
                d = ids.setdefault((e["kind"], e["id"]), {"kind": e["kind"], "id": e["id"], "roms": [], "hits": 0,
                                                          "furthest": "none"})
                d["roms"].append(rom)
                d["hits"] += int(e["count"])
                d["furthest"] = max(d["furthest"], reached(rows[rom]), key=STAGE_ORDER.index)
    return sorted(ids.values(), key=lambda d: (-len(d["roms"]), d["kind"], d["id"]))


def unmodeled_section(night: Night, job: dict, top: int = 25) -> list[str]:
    jdir = night.dir / job["id"]
    rows = census_rows(jdir / "census-600f.jsonl")
    statuses = [r.get("diag_census_status") for r in rows.values()]
    ranked = rank_unmodeled(jdir / "diag-census", rows)
    write_json(night.dir / "unmodeled-rank.json", {"path": "dynamic", "fn64_sha": night.sha, "job": job["id"],
                                                    "ids": [{**d, "roms": [r[:12] for r in d["roms"]]} for d in ranked]})
    out = [f"Censuses collected for {statuses.count('collected')} of {len(rows)} ROMs"
           + (f" ({len(rows) - statuses.count('collected')} missing or corrupt)" if statuses.count("collected") < len(rows) else "")
           + ". Work-queue kinds only (refusal, unmodeled, never_written, refused render modes; "
             "docs/UNMODELED-CENSUS.md#ranking); `furthest` is the furthest stage any of those ROMs reached. "
           + f"All {len(ranked)} ids: `unmodeled-rank.json`.", "",
           "| # | kind | id | ROMs | furthest | hits | example ROMs |", "|---|---|---|---|---|---|---|"]
    for n, d in enumerate(ranked[:top], 1):
        ident = d["id"] if len(d["id"]) <= 120 else d["id"][:117] + "..."
        out.append(f"| {n} | {d['kind']} | `{ident.replace('|', chr(92) + '|')}` | {len(d['roms'])} | {d['furthest']} | {d['hits']} | "
                   f"{', '.join(r[:12] for r in d['roms'][:3])} |")
    if not ranked:
        out.append("| - | - | none | 0 | - | - | - |")
    return out


def rank_frozen(census_dir: Path, rows: dict[str, dict]) -> list[dict]:
    """Each free-running counter some ROM re-read after device time moved without
    ever seeing it change (`stale` reads, no `advanced` read), with those ROMs."""
    regs: dict[str, dict] = {}
    for path in sorted(census_dir.glob("*.json")):
        rom = path.stem
        if rom not in rows or diag_census_status(path) != "collected":
            continue
        tags: dict[str, dict[str, int]] = {}
        for e in json.loads(path.read_text())["entries"]:
            if e["kind"] == "counter_read":
                tags.setdefault(e["id"], {})[e["tag"]] = int(e["count"])
        for ident, t in tags.items():
            if t.get("stale", 0) and not t.get("advanced", 0):
                d = regs.setdefault(ident, {"id": ident, "name": COUNTER_NAMES.get(ident, "?"), "roms": [], "stale": 0, "reads": 0})
                d["roms"].append(rom)
                d["stale"] += t["stale"]
                d["reads"] += sum(t.values())
    return sorted(regs.values(), key=lambda d: (-len(d["roms"]), d["id"]))


def frozen_section(night: Night, job: dict) -> list[str]:
    jdir = night.dir / job["id"]
    ranked = rank_frozen(jdir / "diag-census", census_rows(jdir / "census-600f.jsonl"))
    out = ["Registers hardware advances on its own that a ROM read again after device time moved and never saw "
           "change (`counter_read`, docs/UNMODELED-CENSUS.md). `stale` counts those reads; `reads` counts every "
           "read of the register in those ROMs.", "",
           "| register | id | ROMs | stale | reads | example ROMs |", "|---|---|---|---|---|---|"]
    out += [f"| {d['name']} | `{d['id']}` | {len(d['roms'])} | {d['stale']} | {d['reads']} | "
            f"{', '.join(r[:12] for r in d['roms'][:3])} |" for d in ranked]
    if not ranked:
        out.append("| none | - | 0 | 0 | 0 | - |")
    return out


def aot_parity_section(night: Night, job: dict) -> list[str]:
    """Summary of tonight's 600-field AOT-vs-Dynamic parity checks."""
    rows = [json.loads(x) for x in (night.dir / job["id"] / "aot-600f.jsonl").read_text().splitlines() if x.strip()]
    if not rows:
        return ["No AOT parity rows tonight."]
    passed = sum(bool(r.get("parity_ok")) for r in rows)
    out = [f"{passed} of {len(rows)} ROMs matched dynamic K10 across 600 fields.", "",
           "| ROM | bucket | status | vi_fields | gfx_tasks | first_diff | aot ms/VI | dyn ms/VI |",
           "|---|---|---|---|---|---|---|---|"]
    for r in rows:
        ams = f"{r['aot_ms_per_vi']:.2f}" if r.get("aot_ms_per_vi") is not None else "-"
        dms = f"{r['dynamic_ms_per_vi']:.2f}" if r.get("dynamic_ms_per_vi") is not None else "-"
        diff = str(r["first_diff_field"]) if r.get("first_diff_field") is not None else "-"
        out.append(f"| {r['sha256'][:12]} | {r.get('selection_bucket', '-')} | {r.get('parity_status', '-')} | "
                   f"{r.get('vi_fields', '-')} | {r.get('gfx_tasks', '-')} | {diff} | {ams} | {dms} |")
    return out


def perf_section(night: Night, V, state, run_id: int, regs: list[dict]) -> list[str]:
    """Tonight's ms/VI per rank against the previous main perf run, the
    rises past the threshold with tonight's commit range, and the hotspots."""
    trend = V.perf_trend(state)
    runs = [r["run_id"] for r in trend["runs"]]
    prev = state.run(runs[runs.index(run_id) - 1]) if run_id in runs and runs.index(run_id) > 0 else None
    out = [f"Threshold: a rise over {V.PERF_REGRESSION * 100:.0f}% against the previous main perf run"
           + (f" (#{prev['run_id']} at {prev['fn64_sha'][:12]})." if prev else "; this is the first one, so nothing compares."), "",
           "| rank | ROM | previous | tonight | change | trials | frames match | top self time |", "|---|---|---|---|---|---|---|---|"]
    tonight = state.results[run_id]
    for rom, row in sorted(tonight.items(), key=lambda kv: json.loads(kv[1]["raw"] or "{}").get("rank", 0)):
        raw = json.loads(row["raw"] or "{}")
        before = state.results[prev["run_id"]].get(rom) if prev else None
        a, b = (before["ms_per_vi"] if before else None), row["ms_per_vi"]
        change = f"{(b / a - 1) * 100:+.1f}%" if a and b else ""
        if a and b and b > a * (1 + V.PERF_REGRESSION):
            change += " REGRESSION"
        hot = (V.perf_hotspots(row) or [{}])[0]
        out.append(f"| {raw.get('rank', '?')} | {rom[:12]} | {f'{a:.2f}' if a else '-'} | "
                   f"{f'{b:.2f}' if b else (row['signature'] or 'not measured')} | {change} | "
                   f"{' / '.join(f'{t:.2f}' for t in raw.get('trials_ms', []))} | "
                   f"{'' if raw.get('trials_match') is None else ('yes' if raw['trials_match'] else 'NO')} | "
                   f"{hot.get('frame', '')} {f'{hot['share'] * 100:.1f}%' if hot else ''} |")
    perf_regs = [r for r in regs if r["run_id"] == run_id]
    if perf_regs and prev:
        out += ["", f"{len(perf_regs)} perf regression(s). {attribution(night, prev['fn64_sha'])}"]
        try:
            log_lines = night.git("log", "--oneline", "--first-parent", f"{prev['fn64_sha']}..{night.sha}").splitlines()
        except NightlyError:
            log_lines = []
        if log_lines:
            out += ["", *(f"    {line}" for line in log_lines[:30])] + ([f"    ... {len(log_lines) - 30} more"] if len(log_lines) > 30 else [])
    out += ["", "Shared hotspots (mean self-time share across the ranks that measured):", "",
            "| share | frame | ranks with it |", "|---|---|---|"]
    out += [f"| {h['share'] * 100:.2f}% | `{h['frame']}` | {h['ranks']} |" for h in trend["shared"]] or ["| - | none | - |"]
    for rom, row in sorted(tonight.items(), key=lambda kv: json.loads(kv[1]["raw"] or "{}").get("rank", 0)):
        hs = V.perf_hotspots(row)
        if hs:
            out += ["", f"Rank {json.loads(row['raw'])['rank']} ({rom[:12]}) top {len(hs)} self time: "
                    + "; ".join(f"`{h['frame']}` {h['share'] * 100:.1f}%" for h in hs)]
    return out


def _by_prev(regs: list[dict]) -> dict:
    out: dict = {}
    for r in sorted(regs, key=lambda r: (r.get("prev_fn64_sha") or "", r["rom"])):
        out.setdefault(r.get("prev_fn64_sha"), []).append(r)
    return out


def fn64_range(night: Night, since: str | None, until: str) -> str:
    if not since:
        return "range unknown (the approval names no fn64 commit)"
    try:
        n = len(night.git("rev-list", "--first-parent", f"{since}..{until}").split())
    except NightlyError:
        return f"{since[:12]}..{until[:12]} is not on main's first-parent chain"
    return f"range {since[:12]}..{until[:12]}, {n} main commit(s)"


def reel_code(night: Night):
    """reel_review and the reel's parsers from origin/main (FN64_NIGHTLY_REEL_REF), not the night's
    pinned export: the reel's files are live data, written by the reel's current code, whose schema
    can be newer than the night's sha."""
    ref = os.environ.get("FN64_NIGHTLY_REEL_REF", "origin/main")
    dest = night.dir / "reel-src"
    shutil.rmtree(dest, ignore_errors=True)
    private_dir(dest)
    p = subprocess.run(["git", "-C", str(night.repo), "archive", ref, "tools/corpus-reel", "tools/corpus-ledger"],
                       capture_output=True)
    if p.returncode:
        raise NightlyError(f"git archive {ref} for the reel review: {p.stderr.decode().strip()[-300:]}")
    with tarfile.open(fileobj=io.BytesIO(p.stdout)) as tar:
        tar.extractall(dest, filter="data")
    # The same module names may already be loaded from the night's export.
    for name in ("reel_review", "library", "pins", "approvals"):
        sys.modules.pop(name, None)
    spec = importlib.util.spec_from_file_location("reel_review", dest / "tools/corpus-ledger/reel_review.py")
    RR = importlib.util.module_from_spec(spec)
    sys.modules["reel_review"] = RR
    spec.loader.exec_module(RR)
    return RR


def reel_review(night: Night, V, state, base_job: dict | None) -> dict:
    """The corpus reel's open pins and approvals, read only: report lines for Pin clusters and
    Approved drift, and the approved frames whose Stage D tier dropped (they count as regressions).
    A log that does not parse is an alert, not a skipped section."""
    RR = reel_code(night)
    pins_m, appr_m, lib_m = RR.reel_modules()
    root = RR.reel_root()
    if not (root / "library.json").is_file():
        line = f"No reel library at {root}; `grid.py build` makes one."
        return {"pins": [line], "drift": [line], "tier_drops": []}
    try:
        entries = {e.id: e for e in lib_m.read_library(root)}
        built = json.loads((root / "library.json").read_text()).get("built_at")
        open_pins = [p for p in pins_m.PinStore(root / "pins.jsonl").current().values() if p.status == "open"]
        approved = [a for a in appr_m.ApprovalStore(root / "approvals.jsonl").current() if a.status == "approved"]
        ff = RR.ffmpeg()
        drift = RR.approved_drift(approved, entries, root, (lambda p: appr_m.image_phash(ff, p)) if ff else None,
                                  appr_m.hamming)
    except (pins_m.PinError, appr_m.ApprovalError, SystemExit, ValueError, KeyError, TypeError) as err:
        what = f"the corpus reel's library, pins or approvals under {root} do not read: {err}"
        raise_alert(None, f"nightly {night.dir.name}: {what}")
        line = f"ERROR: {what}. This section stays empty until they read."
        return {"pins": [line], "drift": [line], "tier_drops": []}
    return {"pins": pin_cluster_lines(night, RR, V, state, base_job, open_pins, entries),
            "drift": drift_lines(night, drift, built, ff),
            "tier_drops": [f"- {d['rom']} frame {d['frame']}: Stage D {d['tier'][0]} -> {d['tier'][1]} (approval "
                           f"{d['approval']}); {fn64_range(night, d['approved_fn64'], night.sha)}."
                           for d in drift if d["tier_drop"]]}


def pin_cluster_lines(night: Night, RR, V, state, base_job: dict | None, open_pins: list, entries: dict) -> list[str]:
    if not open_pins:
        return ["No open pins."]
    keys = {e.id: e.key for e in entries.values() if e.id in {p.rom_sha12 for p in open_pins}}
    census = night.dir / base_job["id"] / "diag-census" if base_job else night.dir / "no-census"
    diag = RR.diag_by_rom(census, state.key_of, DIAG_WORK_KINDS, COUNTER_NAMES)
    clusters = RR.pin_clusters(open_pins, entries, RR.ledger_rows(V, state, keys), diag)
    out = [f"{len(open_pins)} open pins on {len({p.rom_sha12 for p in open_pins})} ROMs in {len(clusters)} clusters, "
           f"most ROMs first. A group of {RR.FILE_MIN_ROMS}+ ROMs sharing a signature is ready to file: its draft "
           "goes to `pin-tickets/`, and nothing is filed. Stages and signatures are the latest main; unmodeled "
           "and frozen come from tonight's diag census.", "",
           "| # | cluster | route | ROMs | pins | shared (ROMs) | ready |", "|---|---|---|---|---|---|---|"]
    drafts = []
    for n, c in enumerate(clusters, 1):
        shared = "; ".join(f"`{RR._short(g['shared'] or 'no signature', 50)}` ({len(g['roms'])})" for g in c["groups"][:3])
        ready = [g for g in c["groups"] if g["ready"]]
        label = RR.cluster_label(c).replace("|", chr(92) + "|")
        out.append(f"| {n} | {label} | {c['route']} | {len(c['roms'])} | {len(c['pins'])} | {shared} | {len(ready) or ''} |")
        for g in ready:
            path = night.dir / "pin-tickets" / f"{n:02d}-{len(drafts) + 1:02d}.md"
            private_dir(path.parent)
            path.write_text(RR.draft_ticket(c, g, night.dir.name, night.sha))
            os.chmod(path, 0o600)
            drafts.append(f"- Ready to file: cluster {n}, `{RR._short(g['shared'], 80)}` on {len(g['roms'])} ROMs "
                          f"({c['route']}); draft `pin-tickets/{path.name}`.")
    out += [""] + (drafts or ["No group is ready to file yet."]) + ["", "ROMs per cluster:"]
    for n, c in enumerate(clusters, 1):
        for r in c["roms"]:
            extra = "; ".join(x for x in (", ".join(r["unmodeled"]), "frozen " + ", ".join(r["frozen"]) if r["frozen"] else "") if x)
            out.append(f"- {n}: {r['rom']} [{r['stages'] or '?'}; Stage D {r['d_tier'] or '-'}"
                       f"{'; ' + r['blocker'] if r['blocker'] else ''}] {RR._short(r['signature'] or 'no signature', 90)}"
                       f"{'; ' + extra if extra else ''}")
    return out


def drift_lines(night: Night, drift: list[dict], built: str | None, ff: str | None) -> list[str]:
    if not drift:
        return ["No approved frames."]
    count = lambda state: sum(d["state"] == state for d in drift)
    cands = [d for d in drift if d["candidate"]]
    out = [f"{len(drift)} approved frames against the library built {built}: unchanged {count('unchanged')}; "
           f"perceptual match, other bytes {count('perceptual_match')} (informational); missing {count('missing')}"
           + (f"; changed, not compared {count('changed')} (no ffmpeg)" if not ff else "")
           + f"; regression candidates {len(cands)} (perceptual mismatch {count('perceptual_mismatch')}, "
           f"tier drop {sum(d['tier_drop'] for d in drift)})."]
    for d in cands:
        why = [f"{d['distance']} of 64 hash bits differ" if d["state"] == "perceptual_mismatch" else "",
               f"Stage D {d['tier'][0]} -> {d['tier'][1]}" if d["tier_drop"] else ""]
        out.append(f"- REGRESSION CANDIDATE {d['rom']} frame {d['frame']}: {'; '.join(w for w in why if w)}; "
                   f"{fn64_range(night, d['approved_fn64'], d['current_fn64'] or night.sha)}.")
    out += [f"- {d['rom']} frame {d['frame']}: {d['state'].replace('_', ' ')}"
            + (f", {d['distance']} bits" if d["distance"] is not None else "") + "."
            for d in drift if not d["candidate"] and d["state"] != "unchanged"]
    return out


def watch_section(night: Night, V, state, tonight: int | None) -> list[str]:
    """Each watched ROM (queue `watch`) against the run where it was last good:
    whether tonight's default census reproduces the drop, and if so the
    bisect range, from that run to the first headline census-600f run that
    shows it (a regression from the good row, or the same crash signature).
    A resolved entry is still checked, so a fix that stops holding is loud."""
    out = []
    for w in night.q["watch"]:
        rom, note = w["rom"], f" ({w['note']})" if w.get("note") else ""
        fixed = w.get("resolved")
        good_run = next((r for r in state.runs if r["run_id"] == w["good_run"]), None)
        good = next((v for k, v in state.results.get(w["good_run"], {}).items() if k.startswith(rom)), None)
        if good_run is None or good is None:
            out.append(f"- {rom[:12]}{note}: run #{w['good_run']} has no row for it; fix the watch entry.")
            continue
        row = next((v for k, v in state.results.get(tonight, {}).items() if k.startswith(rom)), None) if tonight else None
        if row is None:
            out.append(f"- {rom[:12]}{note}: not measured tonight (no default census row).")
            continue
        found = V.regression(good, row, "census-600f")
        if not found:
            verdict = f"resolved by {fixed[:12]}, holds tonight" if fixed else "does not reproduce tonight"
            out.append(f"- {rom[:12]}{note}: {verdict} (rc {row['rc']}, {row['vi_fields']} fields); "
                       f"now: {row['signature'] or 'no signature'}.")
            continue
        later = [r for r in state.headline_runs() if r["kind"] == "census-600f"
                 and state.order[r["run_id"]] > state.order[good_run["run_id"]]]
        first_bad = next(r for r in later + [state.run(tonight)] if (b := next(
            (v for k, v in state.results[r["run_id"]].items() if k.startswith(rom)), None)) is not None
            and (V.regression(good, b, "census-600f") or (V.crashed(b) and b["signature"] == row["signature"])))
        try:
            n = len(night.git("rev-list", "--first-parent", f"{good_run['fn64_sha']}..{first_bad['fn64_sha']}").split())
            span = f"{n} main commit(s)"
        except NightlyError:
            span = "not on main's first-parent chain"
        again = f"RECURS despite its fix {fixed[:12]}" if fixed else "REPRODUCES"
        out.append(f"- {rom[:12]}{note}: {again}, {found} (run #{good_run['run_id']} -> #{tonight}); now: "
                   f"{row['signature'] or 'no signature'}. Bisect target: {good_run['fn64_sha'][:12]}.."
                   f"{first_bad['fn64_sha'][:12]} ({span}; first bad in run #{first_bad['run_id']}).")
    return out


def attribution(night: Night, prev_sha: str | None) -> str:
    """The main commits between the baseline run and tonight, naming any that
    docs/CORPUS-LEDGER.md lists under Behavior changes."""
    if not prev_sha or prev_sha == night.sha:
        return "Same sha as its baseline: a measurement difference, not a code change."
    try:
        shas = night.git("rev-list", "--first-parent", f"{prev_sha}..{night.sha}").split()
    except NightlyError:
        return "The range to its baseline is not on main's first-parent chain."
    doc = (night.src() / "docs/CORPUS-LEDGER.md").read_text()
    rows = re.findall(r"^\| ([0-9a-f]{7,40}) \|", doc, re.M)
    named = [r for r in rows if any(s.startswith(r) for s in shas)]
    return (f"{len(shas)} main commit(s) in range" + (f"; Behavior changes rows in range: {', '.join(named)}" if named
                                                      else "; no Behavior changes row in range") + ".")


def census_rows(path: Path) -> dict[str, dict]:
    rows: dict[str, dict] = {}
    for line in path.read_text().splitlines() if path.exists() else []:
        if line.strip():
            r = json.loads(line)
            rows.setdefault(r["sha256"], r)
    return rows


AB_METRICS = {
    "B": lambda r: (r.get("vi_irqs") or 0) > 0,
    "C": lambda r: (r.get("gfx_tasks") or 0) > 0,
    "NU": lambda r: (r.get("first_nonuniform_field") if r.get("first_nonuniform_field") is not None else -1) >= 0,
}


def ab_diff(base: dict[str, dict], arm: dict[str, dict]) -> list[str]:
    """Per metric, ROMs the arm wins, loses or ties against the base arm; a row
    without counters (a crash that printed none) has shown nothing. ROMs whose
    base already booted GuestKernel are the expected ties."""
    roms = sorted(set(base) & set(arm))
    lines = [f"{len(roms)} ROMs in both arms.", "", "| metric | wins | losses | ties |", "|---|---|---|---|"]
    moved: dict[str, list[str]] = {}
    for name, shown in AB_METRICS.items():
        w = [r for r in roms if shown(arm[r]) and not shown(base[r])]
        lo = [r for r in roms if shown(base[r]) and not shown(arm[r])]
        lines.append(f"| {name} | {len(w)} | {len(lo)} | {len(roms) - len(w) - len(lo)} |")
        for r in w:
            moved.setdefault(r, []).append(f"{name} won")
        for r in lo:
            moved.setdefault(r, []).append(f"{name} lost")
    gw = sum((arm[r].get("gfx_tasks") or 0) > (base[r].get("gfx_tasks") or 0) for r in roms)
    gl = sum((arm[r].get("gfx_tasks") or 0) < (base[r].get("gfx_tasks") or 0) for r in roms)
    lines.append(f"| gfx_tasks count | {gw} | {gl} | {len(roms) - gw - gl} |")
    ratios = sorted(arm[r]["pump_thread_cpu_ms_per_field"] / base[r]["pump_thread_cpu_ms_per_field"] for r in roms
                    if (arm[r].get("pump_thread_cpu_ms_per_field") or 0) > 0 and (base[r].get("pump_thread_cpu_ms_per_field") or 0) > 0)
    median = (ratios[len(ratios) // 2] if len(ratios) % 2 else (ratios[len(ratios) // 2 - 1] + ratios[len(ratios) // 2]) / 2) if ratios else None
    lines += ["", f"CPU per field (pump thread), arm / base: median {median:.3f} over {len(ratios)} ROMs measured in both "
              "(rows reused from main carry no timing)."
              if median is not None else "CPU per field: no ROM printed it in both arms."]
    guest = [r for r in roms if base[r].get("kernel_authority") == "guest"]
    lines.append(f"Base arm already GuestKernel (expected ties): {len(guest)}, of which moved: "
                 f"{sum(r in moved for r in guest)}.")
    if moved:
        lines += ["", "Moved:"] + [f"- {r[:12]} {', '.join(v)}" for r, v in sorted(moved.items())[:60]]
        if len(moved) > 60:
            lines.append(f"- ... {len(moved) - 60} more")
    return lines


def clusters(state, run_id: int, top: int = 5) -> list[str]:
    groups: dict[str, list[str]] = {}
    for rom, row in state.results[run_id].items():
        if row["signature"]:
            groups.setdefault(row["signature"], []).append(rom)
    ranked = sorted(groups.items(), key=lambda kv: (-len(kv[1]), kv[0]))[:top]
    if not ranked:
        return ["No failure signatures in tonight's default census."]
    return [f"{i}. {rom_count(state, run_id, roms)}: `{sig}` (e.g. {', '.join(r[:12] for r in sorted(roms)[:3])})"
            for i, (sig, roms) in enumerate(ranked, 1)]


def rom_count(state, run_id: int, roms: list[str]) -> str:
    """Distinct ROMs, with the index files behind them when byte-order twins make those more:
    the run's own rows count files, so a bare ROM count reads as a mismatch against it."""
    keys = set(roms)
    raw = state.raw.results.get(run_id, {}) if state.raw is not None else {}
    files = sum(1 for r in raw if state.key_of(r) in keys) or len(keys)
    return f"{len(keys)} ROMs" + (f" ({files} index files)" if files != len(keys) else "")


def crash_list(state, run_id: int) -> list[str]:
    """Every default-census ROM that exited nonzero, grouped by the ledger's
    first-failure signature, groups with the most ROMs first."""
    groups: dict[str, list[tuple[str, dict]]] = {}
    for rom, row in state.results[run_id].items():
        if row["rc"] not in (0, None):
            groups.setdefault(row["signature"] or "no signature", []).append((rom, row))
    if not groups:
        return ["No ROM exited nonzero in tonight's default census."]
    out = [f"{rom_count(state, run_id, [r for g in groups.values() for r, _ in g])} in {len(groups)} signature(s)."]
    for i, (sig, roms) in enumerate(sorted(groups.items(), key=lambda kv: (-len(kv[1]), kv[0])), 1):
        out += ["", f"{i}. {rom_count(state, run_id, [r for r, _ in roms])}: `{sig}`"]
        out += [f"   - {rom[:12]}: rc {row['rc']}, {row['vi_fields'] if row['vi_fields'] is not None else '?'} fields"
                for rom, row in sorted(roms)]
    return out


# --- commands ---------------------------------------------------------------------

def take_lock():
    private_dir(HOME)
    fh = open(HOME / "nightly.lock", "w")
    try:
        fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        return None
    return fh


def cmd_run(ns) -> int:
    if ns.detach:
        log_path = private_dir(HOME) / "detached.log"
        argv = [sys.executable, os.path.abspath(__file__), *[a for a in sys.argv[1:] if a != "--detach"]]
        with open(log_path, "a") as f:
            proc = subprocess.Popen(argv, stdout=f, stderr=subprocess.STDOUT, start_new_session=True)
        print(f"nightly: detached pid {proc.pid}, log {log_path}")
        return 0
    lock = take_lock()
    if lock is None:
        print("nightly: another nightly run holds the lock; nothing to do")
        return 0
    q = load_queue()
    now = utc_now()
    date = ns.date or f"{now:%Y-%m-%d}"
    start, end = window(q, now.replace(hour=0, minute=0, second=0, microsecond=0))
    ns.deadline = None if ns.ignore_window else end
    if not ns.ignore_window and not (start <= now < end):
        left = HOME / date / "state.json"
        repause(q, left)
        if now >= end and left.exists() and not json.loads(left.read_text()).get("finished_at") \
                and not (HOME / date / "FAILED").exists():
            # The run died (outage, reboot) and no tick inside the window finished it.
            raise_alert(HOME / date, f"{date}: the window closed and the night never finished")
            return 1
        print(f"nightly: outside the window {start:%H:%M}-{end:%H:%M}Z; nothing to do")
        return 0
    night = None
    try:
        if shutil.which("cargo") is None:
            raise NightlyError(f"cargo is not on PATH ({os.environ.get('PATH')}); the probes cannot be built")
        night = Night(ns, q, date)
        if night.state.get("finished_at"):
            print(f"nightly: {date} finished at {night.state['finished_at']}")
            return 0
        log(night.dir, f"night {date} at {night.sha[:12]}")
        night.run()
        log(night.dir, f"night {date} done: {night.dir / 'report.md'}")
        return 0
    except Exception as err:
        raise_alert(night.dir if night else None, f"{date}: {err}")
        return 1


def repause(q: dict, state_path: Path) -> None:
    """A night that died while a pausable job ran left its sweep unpaused (the
    child has its own session); outside the window the tick sets it again."""
    if not state_path.exists():
        return
    jobs = json.loads(state_path.read_text()).get("jobs", {})
    for job in q["jobs"]:
        pause = job.get("pause_file")
        if pause and jobs.get(job["id"], {}).get("status") == "running" and not Path(pause).exists():
            Path(pause).touch()
            log(state_path.parent, f"job {job['id']}: the night stopped while it ran; {pause} set again")


def cmd_tick(ns) -> int:
    ns.date, ns.sha, ns.roms, ns.jobs, ns.ignore_window, ns.detach = None, None, None, None, False, False
    ns.ledger_dir = ns.summary = None
    subprocess.run(["git", "-C", str(ns.repo), "fetch", "-q", "origin", "main"], capture_output=True)
    return cmd_run(ns)


def cmd_report(ns) -> int:
    """Rewrite a night's report.md from its state and the ledger, with this code.
    With --out, write an early report elsewhere instead, without the lock, so a
    running night can be read before it ends."""
    if not (HOME / ns.date / "state.json").exists():
        raise NightlyError(f"no night {ns.date}")
    if ns.out:
        ns.sha, ns.roms, ns.jobs, ns.deadline, ns.summary = None, None, None, None, None
        write_report(Night(ns, load_queue(), ns.date), Path(ns.out))
        print(f"nightly: wrote {ns.out}")
        return 0
    lock = take_lock()
    if lock is None:
        raise NightlyError("a nightly run holds the lock; report again once it ends")
    with lock:
        ns.sha, ns.roms, ns.jobs, ns.deadline, ns.summary = None, None, None, None, None
        night = Night(ns, load_queue(), ns.date)
        write_report(night)
    print(f"nightly: rewrote {night.dir / 'report.md'}")
    return 0


def cmd_status(ns) -> int:
    date = ns.date or f"{utc_now():%Y-%m-%d}"
    path = HOME / date / "state.json"
    if not path.exists():
        print(f"nightly: no night {date}")
        return 1
    st = json.loads(path.read_text())
    print(f"{date} main {st['sha'][:12]} started {st.get('started_at')} finished {st.get('finished_at')}")
    for jid, js in st["jobs"].items():
        print(f"  {jid:24s} {js['status']:10s} {('#' + str(js['run_id'])) if js.get('run_id') else ''} {js.get('error', '')}")
    return 0


# launchd's entry. It runs python3 directly, with no shell wrapper, from HOME rather
# than the external volume, the same shape as dev.fn64.main-watch: macOS (TCC)
# attributes volume access to the job's own program. Each tick runs origin/main's
# nightly.py, so a landed fix applies the next hour.
BOOT = HOME / "nightly-boot.py"
BOOT_TEXT = """\
import os, subprocess, sys
repo, script = sys.argv[1], os.path.join(os.path.dirname(os.path.abspath(__file__)), "nightly-main.py")
subprocess.run(["git", "-C", repo, "fetch", "-q", "origin", "main"], check=True, timeout=600)
src = subprocess.run(["git", "-C", repo, "show", "origin/main:tools/corpus-ledger/nightly.py"],
                     check=True, capture_output=True, timeout=120).stdout
with open(script + ".tmp", "wb") as fh:
    fh.write(src)
os.replace(script + ".tmp", script)
os.execv(sys.executable, [sys.executable, script, "tick", "--repo", repo])
"""
PYTHON = "/opt/homebrew/bin/python3"
# The probes are built with cargo, which rustup installs outside launchd's default PATH.
TICK_PATH = ":".join(["/opt/homebrew/opt/rustup/bin", str(Path.home() / ".cargo/bin"), "/opt/homebrew/bin",
                      "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"])


def plist_text(repo: Path) -> str:
    args = "".join(f"<string>{escape(a)}</string>" for a in (PYTHON, str(BOOT), str(repo)))
    return f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>{args}</array>
  <key>WorkingDirectory</key><string>{escape(str(HOME))}</string>
  <key>StartCalendarInterval</key><dict><key>Minute</key><integer>5</integer></dict>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>{escape(TICK_PATH)}</string></dict>
  <key>StandardOutPath</key><string>{escape(str(HOME / 'launchd.log'))}</string>
  <key>StandardErrorPath</key><string>{escape(str(HOME / 'launchd.log'))}</string>
</dict>
</plist>
"""


def cmd_install(ns) -> int:
    private_dir(HOME)
    load_queue()
    BOOT.write_text(BOOT_TEXT)
    os.chmod(BOOT, 0o600)
    PLIST.write_text(plist_text(Path(ns.repo)))
    uid = os.getuid()
    subprocess.run(["launchctl", "bootout", f"gui/{uid}/{LABEL}"], capture_output=True)
    p = subprocess.run(["launchctl", "bootstrap", f"gui/{uid}", str(PLIST)], capture_output=True, text=True)
    if p.returncode:
        raise SystemExit(f"nightly: launchctl bootstrap failed: {p.stderr.strip()}")
    print(f"nightly: {LABEL} installed; ticks hourly at :05, runs inside the queue window")
    return 0


def cmd_uninstall(_ns) -> int:
    subprocess.run(["launchctl", "bootout", f"gui/{os.getuid()}/{LABEL}"], capture_output=True)
    PLIST.unlink(missing_ok=True)
    print(f"nightly: {LABEL} removed")
    return 0


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    t = sub.add_parser("tick")
    t.add_argument("--repo", default=str(DEFAULT_REPO))
    t.set_defaults(func=cmd_tick)
    r = sub.add_parser("run")
    r.add_argument("--repo", default=str(DEFAULT_REPO))
    r.add_argument("--date", help="night name (default: today, UTC)")
    r.add_argument("--sha", help="main commit to measure (default: origin/main when the night starts)")
    r.add_argument("--roms", type=int, help="first N index ROMs only (self-test)")
    r.add_argument("--jobs", help="comma-separated job ids (default: every enabled job)")
    r.add_argument("--ignore-window", action="store_true", help="run now, with no window deadline")
    r.add_argument("--ledger-dir", help="ledger directory (default: the live ledger)")
    r.add_argument("--summary", help="latest-summary.json the scoreboard writes (default: the live one)")
    r.add_argument("--detach", action="store_true", help="run in a new session and return at once")
    r.set_defaults(func=cmd_run)
    rp = sub.add_parser("report", help="rewrite a night's report.md with this code (no jobs run)")
    rp.add_argument("--date", required=True)
    rp.add_argument("--repo", default=str(DEFAULT_REPO))
    rp.add_argument("--ledger-dir", help="ledger directory (default: the live ledger)")
    rp.add_argument("--out", help="write the report here, without the lock, while the night still runs")
    rp.set_defaults(func=cmd_report)
    s = sub.add_parser("status")
    s.add_argument("--date")
    s.set_defaults(func=cmd_status)
    i = sub.add_parser("install")
    i.add_argument("--repo", default=str(DEFAULT_REPO))
    i.set_defaults(func=cmd_install)
    sub.add_parser("uninstall").set_defaults(func=cmd_uninstall)
    ns = ap.parse_args(argv)
    try:
        return ns.func(ns)
    except NightlyError as err:
        print(f"nightly: {err}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
