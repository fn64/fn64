#!/usr/bin/env python3
"""Merge train for scripts/land.sh: lanes waiting on ship-lock land together on one gate.

    land-train.py enqueue --holder NAME --sha SHA [--pid PID]   queue SHA (needs a full-gate receipt); prints the key
    land-train.py check-ci [--allow-red-ci] [--repo REPO] [--workflow WF]...   fail closed when main CI is red
    land-train.py run --key KEY        under ship-lock: run a train unless KEY is already resolved
    land-train.py status --key KEY     print KEY's result: exit 0 landed, 1 ejected, 2 none, 3 claimed by a running train
    land-train.py withdraw --key KEY   drop KEY if no train has claimed it (land.sh's exit path)
    land-train.py finish --key KEY --lock-rc N   after the lock: wait for KEY's result, or withdraw it
    land-train.py --self-test
    land-train.py --self-test-evict    only eviction's guards, on a fake process table

Every landing used to rebase and gate alone under ship-lock, so N waiting lanes paid N
serial `--fast` gates. Now each land.sh queues the commit its full gate passed, then
waits for the lock. The holder claims every live queued entry (oldest first, at most
MAX_TRAIN), stacks them on origin/main, gates the tip once, and fast-forwards main to it.
A lane whose entry an earlier train resolved finds the result once it gets the lock.

The train works in its own worktree, <git-common-dir>/fn64-land-train/worktree, never in
a lane's checkout: a lane may keep editing while it waits, and a killed train leaves
nothing behind in anyone's branch. The train worktree keeps its build cache between
trains, and each train starts by resetting it to origin/main.

Receipts: an entry needs a full-gate receipt for its own tree (fn64-gate-receipts/, a JSON
record with the tree, head, step count, exit status 0, gate log path and an HMAC under a
per-host key, written only by a passing full local-gate.sh) to queue or be claimed. A
receipt that does not parse, names another tree, has no log, or fails the HMAC is rejected,
so a hand-written file does not count. The plain `full v2` files of the previous format
still count until RECEIPT_V2_ACCEPT_UNTIL, because every branch cut before the v3 format writes
one after a full gate and rejecting it would cost that lane a second gate; the empty files older scripts
wrote, some by --fast passes, are not trusted. A receipt covers the
queued commit's whole tree, so commits under it that were never queued land with it, as
with rebase-and-push. A tip that passes the train's --fast gate gets a train receipt
(fn64-train-receipts/), which skips the gate for the same tree in a later train but never
stands in for a full one. The tip is gated unless its tree has a full or train receipt (a
lone entry on an unmoved main is its own, fully gated tree).

Stacking rebases each entry's commits since its merge-base with main. An entry is ejected
(its land.sh prints the reason and exits 1) when it does not rebase cleanly; when it
contains a merge commit; when it contains an entry this train ejected; or when the gate fails.
On a failing tip, binary search over the prefixes (the empty prefix, origin/main, is taken
as passing) finds an adjacent pair where one entry turns a passing prefix into a failing
one; the passing prefix lands, that entry is ejected, and the entries behind it form the
next train. With flaky or non-monotonic failures this boundary need not be the first. Pushes are plain
fast-forwards, never forced.

State: <git-common-dir>/fn64-land-train/{queue,claimed,results}/, one JSON file per entry.
Only the ship-lock holder claims, so a claim is an atomic rename. A claim with no result
(a train that died) goes back to the queue on the next run, except the runner's own entry
when its train fails: that land.sh reports the failure, so no later train may land it.
Results stay until the same key is queued again, and are pruned after RESULT_TTL_S.

Stopping: ship-lock releases the lock as soon as this process exits, so on SIGTERM,
SIGINT or SIGHUP the runner forwards the signal to the gate's session, waits for it
(SIGKILL after STOP_GRACE_S), finishes the git command in flight, and exits 128+signal.
The runner holds an flock on fn64-land-train/worktree.lock and passes that descriptor to
the gate and to git, so the lock is held while any of them lives. A train takes it before
it touches the worktree: if a runner is killed outright (ship-lock's SIGKILL 5 s after it
forwards a stop) and its gate or git outlives it, the next train waits for them, and fails
loudly after WORKTREE_WAIT_S, instead of sharing the worktree with them.

Replays: a train cherry-picks only commits that never landed. landed.jsonl (never pruned,
written only after a confirmed push) maps every original commit a train replayed to its
copy; commits whose patch main already has are skipped as a plain rebase would. So a retry,
an entry queued twice, or a lane landing more work from its un-rebased branch never replays
a landed original, which, where its copy dropped hunks main already had, would bring back
lines a later commit removed. Before a push the train writes inflight.json; a push that
reports failure but is on main counts as landed; one that fails without a clear rejection
stops the train, and the next train records it once main shows it, or waits up to
UNCONFIRMED_PUSH_S for that. After it takes the worktree lock a train kills what an earlier,
killed runner's gate left: its recorded process group (gate.json) and any process whose
cwd is in the train worktree (lsof; if lsof fails the train fails).

Reporting is conservative: a result says "landed" only after the push succeeded, and
"ejected" only for a commit no train pushed. A train stopped or killed between the remote
taking its push and recording the result leaves those commits without a result, so their
land.sh may report a failure for a commit that is on main. Landing it again is safe: the
next train finds nothing new in it and reports it landed.
"""
import argparse
import contextlib
import fcntl
import hashlib
import hmac
import json
import os
import re
import runpy
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import NamedTuple

FAST_GATE = "scripts/local-gate.sh --fast"
MAX_TRAIN = 8
PUSH_RETRIES = 2
RESULT_TTL_S = 7 * 24 * 3600
GENERATED_DOCS = "scripts/generated-docs.json"
APPEND_TABLES = "scripts/append-tables.json"
RUNNER_PATH = "scripts/land-train.py"
WATCH_PATH = "scripts/main-watch.py"
LOCK_POLL_S = 5
FETCH_TIMEOUT_S = 300  # a fetch that hangs under ship-lock would hold every lane's landing
STALL_S = 1800  # a waiting land.sh gives up when the train state has not moved for this long
LOCK_WAIT_CAP_S = 6 * 3600  # ship-lock's own backstop; the stall check normally decides
STOP_GRACE_S = 3  # under ship-lock's 5 s SIGKILL of its child, so the runner reaps its gate first
MAX_PID = 2**31 - 1
WORKTREE_WAIT_S = 600
UNCONFIRMED_PUSH_S = 600
EVICT_ROUNDS = 20
# More matches than this in one eviction round and none is killed. A killed gate leaves at
# most one cargo/nextest run's jobs (about 40 on an 18-core host); a match that has gone
# wrong takes the whole process table (hundreds).
EVICT_MAX = 64
REJECTED = ("[rejected]", "non-fast-forward", "fetch first", "stale info", "[remote rejected]")
_INHERIT = ()  # the worktree lock, passed to every git and gate child while it is held
ENTRY_FIELDS = {"key": str, "holder": str, "sha": str, "tree": str, "pid": int, "enqueued": (int, float)}

CI_DEFAULT_REPO = "fn64/fn64"
CI_DEFAULT_WORKFLOWS = ("scheduled-main.yml", "ci.yml", "portable-tests.yml")
CI_SCHEDULED_WORKFLOW = "scheduled-main.yml"
CI_PUSH_WORKFLOWS = frozenset({"ci.yml", "portable-tests.yml"})
CI_SCHEDULED_EVENTS = frozenset({"schedule", "workflow_dispatch"})
CI_RUN_JSON_FIELDS = "databaseId,workflowName,headSha,status,conclusion,createdAt,url,event"
CI_CONCLUSIVE_STATUSES = ("success", "failure", "timed_out", "startup_failure")
CI_DEFAULT_BRANCH = "main"
CI_RUN_LIMIT = 30
CI_GH_TIMEOUT_S = 20
CI_GH_RETRIES = 1
CI_GH_RETRY_DELAY_S = 1.0
CI_TRACKED_MARKER = "known-failing"
CI_GREEN_CONCLUSIONS = frozenset({"success"})
CI_IGNORE_CONCLUSIONS = frozenset({"cancelled", "skipped", "neutral", ""})
CI_BAD_JOB_CONCLUSIONS = frozenset({"failure", "timed_out", "startup_failure", "action_required"})
CI_EXIT_OK = 0
CI_EXIT_RED = 1
CI_EXIT_ERROR = 3
_CI_AUTH_PATTERNS = (
    "not logged into",
    "gh auth login",
    "authentication",
    "bad credentials",
    "http 401",
    "http 403",
    "requires authentication",
)
_CI_TRANSIENT_PATTERNS = (
    "http 500",
    "http 502",
    "http 503",
    "http 504",
    "http 429",
    "connection reset",
    "connection refused",
    "broken pipe",
    "timed out",
    "timeout",
    "temporary failure",
    "eof",
    "tls handshake",
    "no such host",
    "network is unreachable",
    "server error",
    "bad gateway",
    "service unavailable",
)


class CIGateError(RuntimeError):
    """Distinct from a confirmed RED CI run: gh could not be run, authenticated, or parsed."""

    def __init__(self, kind, message):
        super().__init__(message)
        self.kind = kind


def allow_red_ci_from_env(env=None):
    raw = (os.environ if env is None else env).get("FN64_ALLOW_RED_CI", "")
    val = raw.strip().lower()
    if val in ("", "0", "false", "no", "off"):
        return False
    if val in ("1", "true", "yes", "on"):
        return True
    raise ValueError(f"land-train: invalid FN64_ALLOW_RED_CI={raw!r} (expected 0/1/true/false)")


def _classify_gh_error(stderr):
    low = (stderr or "").lower()
    if any(p in low for p in _CI_AUTH_PATTERNS):
        return "auth", False
    if any(p in low for p in _CI_TRANSIENT_PATTERNS):
        return "network", True
    return "api", False


def run_gh_json(args, *, timeout=CI_GH_TIMEOUT_S, retries=CI_GH_RETRIES, retry_delay=CI_GH_RETRY_DELAY_S, runner=None):
    """Run `gh <args>` and parse stdout as JSON. Retries transient network/timeout errors."""
    run_cmd = runner or subprocess.run
    cmd = ["gh", *args]
    for attempt in range(retries + 1):
        try:
            r = run_cmd(cmd, capture_output=True, text=True, timeout=timeout)
        except FileNotFoundError as err:
            raise CIGateError("missing_gh", "gh CLI not found on PATH (install GitHub CLI and run `gh auth login`)") from err
        except subprocess.TimeoutExpired as err:
            if attempt < retries:
                if retry_delay > 0:
                    time.sleep(retry_delay)
                continue
            raise CIGateError("timeout", f"`gh {' '.join(args[:4])}` timed out after {timeout}s") from err
        except OSError as err:
            raise CIGateError("os", f"could not execute gh: {err}") from err
        if r.returncode == 0:
            try:
                return json.loads(r.stdout)
            except ValueError as err:
                raise CIGateError("parse", f"gh returned invalid JSON: {err}") from err
        detail = (r.stderr or r.stdout or "").strip() or f"exit {r.returncode}"
        kind, transient = _classify_gh_error(detail)
        if transient and attempt < retries:
            if retry_delay > 0:
                time.sleep(retry_delay)
            continue
        raise CIGateError(kind, f"gh failed ({kind}): {detail}")
    raise AssertionError("unreachable")


def _run_sort_key(run):
    return (str(run.get("createdAt") or ""), int(run.get("databaseId") or 0))


def _workflow_event_policy(wf):
    """Return `(gh_event_flag_or_None, allowed_events_or_None)` for workflow `wf`.

    Push-triggered workflows (`ci.yml`, `portable-tests.yml`) are queried with
    `--event push` AND filtered to `event == "push"` so manual `workflow_dispatch`,
    `pull_request`, or `workflow_call` runs can never shadow or mislead push CI.
    `scheduled-main.yml` keeps `schedule` (and manual maintainer `workflow_dispatch`).
    """
    name = Path(str(wf)).name
    if name in CI_PUSH_WORKFLOWS:
        return "push", frozenset({"push"})
    if name == CI_SCHEDULED_WORKFLOW:
        return None, CI_SCHEDULED_EVENTS
    return None, None


def _filter_runs_by_event(runs, allowed_events):
    if allowed_events is None:
        return list(runs)
    return [r for r in runs if (r.get("event") or "").lower() in allowed_events]


def latest_completed_run(runs, *, allowed_events=None):
    """From GitHub Actions run records, pick the newest completed non-cancelled run.

    When `allowed_events` is provided, runs whose `event` is not in `allowed_events`
    are ignored so non-push runs never shadow push runs.
    Returns (selected_run_or_None, in_progress_count, cancelled_newer_count).
    """
    eligible = _filter_runs_by_event(runs, allowed_events)
    ordered = sorted(eligible, key=_run_sort_key, reverse=True)
    in_progress = sum(1 for r in ordered if (r.get("status") or "").lower() != "completed")
    selected = None
    cancelled_newer = 0
    for r in ordered:
        status = (r.get("status") or "").lower()
        if status != "completed":
            continue
        conclusion = (r.get("conclusion") or "").lower()
        if conclusion in CI_IGNORE_CONCLUSIONS:
            cancelled_newer += 1
            continue
        selected = r
        break
    return selected, in_progress, cancelled_newer


def _fetch_buried_conclusive_run(
    repo, branch, wf, *, event=None, allowed_events=None, timeout, retries, retry_delay, runner
):
    """When the initial run window holds only cancelled/in-progress runs, query each conclusive
    status with --limit 1 and return the newest conclusive run (or None)."""
    candidates = []
    for status in CI_CONCLUSIVE_STATUSES:
        args = ["run", "list", "--repo", repo, "--branch", branch, "--workflow", wf]
        if event:
            args.extend(["--event", event])
        args.extend(["--status", status, "--limit", "1", "--json", CI_RUN_JSON_FIELDS])
        found = run_gh_json(
            args,
            timeout=timeout,
            retries=retries,
            retry_delay=retry_delay,
            runner=runner,
        )
        if not isinstance(found, list):
            raise CIGateError("parse", f"expected list of runs for {wf} ({status}), got {type(found).__name__}")
        for r in _filter_runs_by_event(found, allowed_events):
            if (r.get("status") or "").lower() == "completed" and (r.get("conclusion") or "").lower() not in CI_IGNORE_CONCLUSIONS:
                candidates.append(r)
    return max(candidates, key=_run_sort_key) if candidates else None


def real_failing_jobs(jobs):
    """Partition failed jobs into (required_failures, tracked_known_failing_failures)."""
    real, tracked = [], []
    for j in jobs:
        if (j.get("conclusion") or "").lower() not in CI_BAD_JOB_CONCLUSIONS:
            continue
        if CI_TRACKED_MARKER in (j.get("name") or ""):
            tracked.append(j)
        else:
            real.append(j)
    return real, tracked


def _scheduled_failure_push_workflows(red_rec):
    """When a failed scheduled-main.yml run had a green `sanitizers` job AND failed
    exclusively with strict `conclusion == 'failure'` in jobs covered by push workflows
    (`ci / ...` or `portable / ...`), return the set of those push workflow filenames.
    Otherwise return None so missing/cancelled/skipped/failed sanitizers, timeouts,
    startup failures, cancelled/unknown jobs, or unreadable job lists NEVER supersede."""
    if not isinstance(red_rec, dict) or red_rec.get("conclusion") != "failure":
        return None
    if red_rec.get("jobs_err"):
        return None
    all_jobs = red_rec.get("all_jobs")
    if not isinstance(all_jobs, list) or not all_jobs:
        return None
    san_jobs = [j for j in all_jobs if isinstance(j, dict) and "sanitizer" in str(j.get("name") or "").lower()]
    if not san_jobs:
        return None
    if any(
        (j.get("status") or "").lower() != "completed" or (j.get("conclusion") or "").lower() != "success"
        for j in san_jobs
    ):
        return None
    needed = set()
    for job in all_jobs:
        if not isinstance(job, dict):
            return None
        name = str(job.get("name") or "")
        status = (job.get("status") or "").lower()
        conclusion = (job.get("conclusion") or "").lower()
        if CI_TRACKED_MARKER in name:
            continue
        if conclusion in CI_GREEN_CONCLUSIONS and status == "completed":
            continue
        if conclusion == "skipped" and status == "completed":
            if name.startswith("ci / ") or name.startswith("portable / "):
                continue
            return None
        if conclusion == "failure" and status == "completed":
            if name.startswith("ci / "):
                needed.add("ci.yml")
                continue
            if name.startswith("portable / "):
                needed.add("portable-tests.yml")
                continue
            return None
        return None
    return needed or None


def _commit_ancestry_allows_supersede(older_sha, newer_sha, repo_cwd):
    """When both commits exist locally in repo_cwd, require older_sha to be a strict
    ancestor of newer_sha so an unrelated or out-of-order push run cannot supersede
    a scheduled failure."""
    if not older_sha or not newer_sha or older_sha == newer_sha:
        return False
    if not repo_cwd:
        return True
    if not (re.fullmatch(r"[0-9a-f]{40}", older_sha) and re.fullmatch(r"[0-9a-f]{40}", newer_sha)):
        return True
    has_old = git("cat-file", "-e", f"{older_sha}^{{commit}}", cwd=repo_cwd, check=False).returncode == 0
    has_new = git("cat-file", "-e", f"{newer_sha}^{{commit}}", cwd=repo_cwd, check=False).returncode == 0
    if not (has_old and has_new):
        return True
    return git("merge-base", "--is-ancestor", older_sha, newer_sha, cwd=repo_cwd, check=False).returncode == 0


def evaluate_main_ci(
    *,
    repo=None,
    workflows=None,
    branch=CI_DEFAULT_BRANCH,
    limit=CI_RUN_LIMIT,
    allow_red_ci=False,
    main_head=None,
    repo_cwd=None,
    runner=None,
    timeout=CI_GH_TIMEOUT_S,
    retries=CI_GH_RETRIES,
    retry_delay=CI_GH_RETRY_DELAY_S,
):
    """Check latest completed non-cancelled GitHub Actions runs on main for authoritative workflows.

    Returns (exit_code, message) where exit_code is:
      - CI_EXIT_OK (0): main CI is green (or overridden via allow_red_ci)
      - CI_EXIT_RED (1): at least one authoritative workflow's latest completed run is red
      - CI_EXIT_ERROR (3): gh auth/network/parse error or zero completed runs across all workflows
    """
    repo = repo or CI_DEFAULT_REPO
    wf_list = tuple(workflows) if workflows else CI_DEFAULT_WORKFLOWS
    ok_parts = []
    empty_workflows = []
    red_runs = []
    query_errors = []
    fetched = {}

    for wf in wf_list:
        event_flag, allowed_events = _workflow_event_policy(wf)
        try:
            list_args = ["run", "list", "--repo", repo, "--branch", branch, "--workflow", wf]
            if event_flag:
                list_args.extend(["--event", event_flag])
            list_args.extend(["--limit", str(limit), "--json", CI_RUN_JSON_FIELDS])
            runs = run_gh_json(
                list_args,
                timeout=timeout,
                retries=retries,
                retry_delay=retry_delay,
                runner=runner,
            )
            if not isinstance(runs, list):
                raise CIGateError("parse", f"expected list of runs for {wf}, got {type(runs).__name__}")
            selected, in_progress, _cancelled = latest_completed_run(runs, allowed_events=allowed_events)
            if selected is None and runs:
                selected = _fetch_buried_conclusive_run(
                    repo, branch, wf,
                    event=event_flag, allowed_events=allowed_events,
                    timeout=timeout, retries=retries, retry_delay=retry_delay, runner=runner,
                )
        except CIGateError as err:
            query_errors.append((wf, err))
            continue
        fetched[wf] = (selected, in_progress)

    def judge_workflow(wf, selected, in_progress):
        run_id = selected.get("databaseId")
        wf_name = selected.get("workflowName") or wf
        sha = str(selected.get("headSha") or "")
        conclusion = (selected.get("conclusion") or "").lower()
        url = str(selected.get("url") or f"https://github.com/{repo}/actions/runs/{run_id}")
        created = str(selected.get("createdAt") or "")
        in_prog_note = f" [{in_progress} in progress]" if in_progress else ""

        if conclusion in CI_GREEN_CONCLUSIONS:
            return True, f"{wf}: success @ {sha[:8]}{in_prog_note}", None

        jobs = None
        jobs_err = None
        if run_id is not None:
            try:
                view = run_gh_json(
                    ["run", "view", str(run_id), "--repo", repo, "--json", "jobs"],
                    timeout=timeout,
                    retries=retries,
                    retry_delay=retry_delay,
                    runner=runner,
                )
                if isinstance(view, dict) and isinstance(view.get("jobs"), list):
                    jobs = view["jobs"]
                else:
                    jobs_err = "unexpected job payload from gh run view"
            except CIGateError as err:
                jobs_err = str(err)

        if jobs is not None:
            real_bad, tracked_bad = real_failing_jobs(jobs)
            # Only a normal `failure` whose failed jobs are exclusively tracked `known-failing`
            # lanes counts as non-red (consistent with ci-main-status.sh and ci-scheduled-report.py).
            if jobs and conclusion == "failure" and not real_bad and tracked_bad:
                return True, f"{wf}: ok (tracked-only failure) @ {sha[:8]}{in_prog_note}", None
        else:
            real_bad = []

        return False, None, {
            "workflow": wf,
            "workflow_name": wf_name,
            "run_id": run_id,
            "head_sha": sha,
            "created_at": created,
            "conclusion": conclusion or "unknown",
            "url": url,
            "failing_jobs": real_bad,
            "all_jobs": jobs,
            "jobs_err": jobs_err,
        }

    # Evaluate scheduled-main.yml first: it calls both ci.yml and portable-tests.yml, so a newer
    # green scheduled-main.yml run supersedes older push-triggered runs of those two workflows.
    green_scheduled = None
    scheduled_verdict = None
    scheduled_sel_info = None
    if CI_SCHEDULED_WORKFLOW in fetched:
        sched_sel, sched_in_prog = fetched[CI_SCHEDULED_WORKFLOW]
        scheduled_sel_info = (sched_sel, sched_in_prog)
        if sched_sel is not None:
            scheduled_verdict = judge_workflow(CI_SCHEDULED_WORKFLOW, sched_sel, sched_in_prog)
            if scheduled_verdict[0] and sched_sel.get("createdAt"):
                green_scheduled = (_run_sort_key(sched_sel), str(sched_sel.get("headSha") or ""))

    push_verdicts = {}
    deferred_sched_red = None
    for wf in wf_list:
        if wf not in fetched:
            continue
        selected, in_progress = fetched[wf]
        in_prog_note = f" [{in_progress} in progress]" if in_progress else ""

        if wf == CI_SCHEDULED_WORKFLOW:
            if selected is None:
                note = f"{wf}: no completed run" + (f" ({in_progress} in progress)" if in_progress else "")
                empty_workflows.append(note)
            else:
                is_ok, ok_note, red_rec = scheduled_verdict
                if is_ok:
                    ok_parts.append(ok_note)
                else:
                    deferred_sched_red = (selected, in_progress, red_rec)
            continue

        if wf in CI_PUSH_WORKFLOWS and green_scheduled is not None:
            sched_key, sched_sha = green_scheduled
            if selected is None or (selected.get("createdAt") and _run_sort_key(selected) < sched_key):
                ok_parts.append(f"{wf}: superseded by {CI_SCHEDULED_WORKFLOW} @ {sched_sha[:8]}{in_prog_note}")
                continue

        if selected is None:
            note = f"{wf}: no completed run" + (f" ({in_progress} in progress)" if in_progress else "")
            empty_workflows.append(note)
            continue

        is_ok, ok_note, red_rec = judge_workflow(wf, selected, in_progress)
        if wf in CI_PUSH_WORKFLOWS:
            push_verdicts[wf] = (selected, is_ok)
        if is_ok:
            ok_parts.append(ok_note)
        else:
            red_runs.append(red_rec)

    # Symmetric check: an older-SHA scheduled-main.yml failure whose failed jobs were ONLY
    # push-covered `ci / ...` or `portable / ...` jobs (never sanitizers, timeouts, startup
    # failures, or failures on current origin/main HEAD) is superseded when every checked push
    # workflow is already GREEN on a strictly newer run for a different commit.
    if deferred_sched_red is not None:
        sched_sel, sched_in_prog, sched_red_rec = deferred_sched_red
        sched_sha = str(sched_sel.get("headSha") or "")
        needed_push = _scheduled_failure_push_workflows(sched_red_rec)
        required_push = ((CI_PUSH_WORKFLOWS & set(wf_list)) | needed_push) if needed_push else set()
        superseded = (
            bool(needed_push)
            and bool(sched_sha)
            and bool(sched_sel.get("createdAt"))
            and not (main_head and sched_sha == main_head)
            and not query_errors
            and bool(required_push)
            and all(
                pwf in push_verdicts
                and push_verdicts[pwf][1] is True
                and bool(push_verdicts[pwf][0].get("createdAt"))
                and bool(push_verdicts[pwf][0].get("headSha"))
                and str(push_verdicts[pwf][0].get("headSha") or "") != sched_sha
                and _run_sort_key(push_verdicts[pwf][0]) > _run_sort_key(sched_sel)
                and _commit_ancestry_allows_supersede(
                    sched_sha, str(push_verdicts[pwf][0].get("headSha") or ""), repo_cwd
                )
                for pwf in required_push
            )
        )
        if superseded:
            in_prog_note = f" [{sched_in_prog} in progress]" if sched_in_prog else ""
            by = ", ".join(
                f"{pwf} @ {str(push_verdicts[pwf][0].get('headSha') or '')[:8]}"
                for pwf in sorted(required_push)
            )
            ok_parts.insert(
                0,
                f"{CI_SCHEDULED_WORKFLOW}: older failure @ {sched_sha[:8]} superseded by newer green push CI ({by}){in_prog_note}",
            )
        else:
            red_runs.insert(0, sched_red_rec)

    if red_runs:
        lines = []
        if allow_red_ci:
            lines.append("land-train: WARNING: allowing landing despite RED main CI (--allow-red-ci / FN64_ALLOW_RED_CI=1):")
        else:
            lines.append("land-train: refusing to land because main CI is RED:")
        for r in red_runs:
            sha_short = r["head_sha"][:12] if r["head_sha"] else "unknown"
            when = f" ({r['created_at']})" if r["created_at"] else ""
            lines.append(f"  workflow: {r['workflow_name']} ({r['workflow']}) — {r['conclusion']} @ {sha_short}{when}")
            lines.append(f"  run:      {r['url']}")
            if r["failing_jobs"]:
                for j in r["failing_jobs"]:
                    jurl = f"  {j['url']}" if j.get("url") else ""
                    lines.append(f"    FAILED job: {j.get('name', '<unnamed>')} ({j.get('conclusion', 'failure')}){jurl}")
            elif r["jobs_err"]:
                lines.append(f"    (could not fetch job list: {r['jobs_err']})")
            else:
                lines.append(f"    (no failing jobs reported; workflow conclusion: {r['conclusion']})")
        if not allow_red_ci:
            lines.append("If this commit fixes the failing CI, land with: scripts/land.sh --allow-red-ci (or FN64_ALLOW_RED_CI=1).")
            return CI_EXIT_RED, "\n".join(lines)
        return CI_EXIT_OK, "\n".join(lines)

    if query_errors:
        detail = "; ".join(f"{wf}: {err}" for wf, err in query_errors)
        if allow_red_ci:
            return CI_EXIT_OK, (
                f"land-train: WARNING: could not verify main CI via gh ({detail}); "
                f"continuing because --allow-red-ci / FN64_ALLOW_RED_CI=1 is set"
            )
        return CI_EXIT_ERROR, (
            f"land-train: could not verify main CI via gh ({detail}). "
            f"Check network and `gh auth status` (this is a query error, not a confirmed red CI run). "
            f"If landing an urgent CI-recovery commit, override with --allow-red-ci or FN64_ALLOW_RED_CI=1."
        )

    if not ok_parts:
        detail = "; ".join(empty_workflows) or ", ".join(wf_list)
        if allow_red_ci:
            return CI_EXIT_OK, (
                f"land-train: WARNING: no completed non-cancelled main CI run found ({detail}); "
                f"continuing because --allow-red-ci / FN64_ALLOW_RED_CI=1 is set"
            )
        return CI_EXIT_ERROR, (
            f"land-train: refusing to land because no completed non-cancelled main CI run was found ({detail}). "
            f"Wait for a run to complete or override with --allow-red-ci / FN64_ALLOW_RED_CI=1."
        )

    summary = "; ".join([*ok_parts, *empty_workflows])
    return CI_EXIT_OK, f"land-train: main CI ok ({summary})"


class Stopped(Exception):
    def __init__(self, signum):
        super().__init__(f"stopped by signal {signum}")
        self.signum = signum


def log(msg):
    print(f"[land-train] {msg}", file=sys.stderr, flush=True)


def git(*args, cwd, check=True, timeout=None, env=None):
    try:
        r = subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True, pass_fds=_INHERIT, timeout=timeout, env=env)
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"git {' '.join(args)} did not finish in {timeout} s") from None
    if r.returncode < 0:
        # Killed by a signal (a group stop reaches git too): never read that as a conflict
        # or "not an ancestor", which would eject a clean commit.
        raise Stopped(-r.returncode)
    if check and r.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed ({r.returncode}): {r.stderr.strip()}")
    return r.stdout.strip() if check else r


def proc_start(pid):
    """A process's start time as a sortable string, or None if it is gone."""
    out = subprocess.run(["ps", "-o", "lstart=", "-p", str(pid)], capture_output=True, text=True,
                         env=dict(os.environ, LC_ALL="C")).stdout.strip()
    if not out:
        return None
    return time.strftime("%Y%m%d%H%M%S", time.strptime(out, "%a %b %d %H:%M:%S %Y"))


def valid_entry(e):
    return (isinstance(e, dict) and all(isinstance(e.get(k), t) and not isinstance(e.get(k), bool)
                                        for k, t in ENTRY_FIELDS.items())
            and 0 < e["pid"] <= MAX_PID
            and all(re.fullmatch(r"[0-9a-f]{40,64}", e[k]) for k in ("sha", "tree")))


def rustc_version():
    try:
        return subprocess.run(["rustc", "-V"], capture_output=True, text=True, timeout=30).stdout.strip()
    except (OSError, subprocess.SubprocessError):
        return ""


def pid_alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except (ProcessLookupError, OverflowError):
        return False
    except PermissionError:
        return True





class Proc(NamedTuple):
    pid: int
    ppid: int
    pgid: int
    uid: int
    cwd: "str | None"  # None when lsof could not read it


def process_table():
    """Every process ps lists, with its cwd from lsof."""
    ls = subprocess.run(["lsof", "-n", "-w", "-d", "cwd", "-F", "pn"], capture_output=True, text=True)
    if ls.returncode not in (0, 1) or (ls.returncode == 1 and ls.stderr.strip()):
        raise RuntimeError(f"land-train: lsof failed ({ls.returncode}), so the train worktree cannot be checked: {ls.stderr.strip()}")
    cwds, pid = {}, None
    for line in ls.stdout.splitlines():
        if line.startswith("p"):
            pid = int(line[1:])
        elif line.startswith("n") and pid is not None:
            cwds[pid] = line[1:]
    ps = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,pgid=,uid="], capture_output=True, text=True, check=True).stdout
    return [Proc(pid, ppid, pgid, uid, cwds.get(pid))
            for pid, ppid, pgid, uid in (map(int, line.split()) for line in ps.splitlines() if line.strip())]


def inside(path, root):
    """PATH, resolved, is ROOT (already resolved) or below it. The only match eviction makes."""
    if not path:
        return False
    real = os.path.realpath(path)
    return real == root or real.startswith(root + os.sep)


def contained(path, root):
    """The check made again just before a kill, written apart from inside() so that one wrong
    comparison in either cannot by itself reach a process outside the worktree."""
    return path is not None and Path(os.path.realpath(path)).is_relative_to(root)


def cwd_of(pid):
    """PID's cwd now (lsof), or None."""
    r = subprocess.run(["lsof", "-a", "-n", "-w", "-p", str(pid), "-d", "cwd", "-F", "n"], capture_output=True, text=True)
    return next((line[1:] for line in r.stdout.splitlines() if line.startswith("n")), None)


def patch_key(cwd, base, head):
    """What a lane changes on top of BASE, independent of where BASE is: the verbatim diff
    (whitespace, modes, renames off, binary in full) with only hunk line numbers and blob ids
    removed. git patch-id is not used: --stable ignores whitespace, which in Python is code.
    Context lines stay, so a base that changed next to the patch gives another key."""
    diff = subprocess.run(["git", "-c", "diff.renames=false", "diff", "--no-ext-diff", "--no-textconv", "--no-color",
                           "--binary", "--full-index", "-U3", base, head],
                          cwd=cwd, capture_output=True, check=True).stdout
    if not diff:
        return None
    lines = [re.sub(rb"^@@ -\d+(,\d+)? \+\d+(,\d+)? @@", b"@@", line) for line in diff.split(b"\n")
             if not line.startswith(b"index ")]
    return hashlib.sha256(b"\n".join(lines)).hexdigest()


def kill_pid(pid):
    os.kill(pid, signal.SIGKILL)


RECEIPT_SCHEMA = "fn64.gate-receipt.v3"
PATCH_RECEIPT_SCHEMA = "fn64.patch-receipt.v1"
MAIN_REF = "refs/remotes/origin/main"
# Branches cut before the v3 receipt format still write `full v2`; accept it until they drain,
# then delete the v2 path (2026-12-17 06:00 EST).
RECEIPT_V2_ACCEPT_UNTIL = 1797505200


# A lane commit that carries a stale copy of a file (a squash onto a moved ref, a file copied
# from an older checkout) silently undoes what main landed after the copy was taken, and a
# rebase applies that inverse cleanly. revert_findings judges each commit that actually lands
# (the train: the commits it replays onto its tip; land.sh and the standalone gate: the lane's
# commits since its merge-base) on its own change, parent -> commit. For each regular file that
# commit changes, it takes up to REVERT_WINDOW of main's recent commits on the file that removed
# a non-blank line, from HISTORY (main as the train or the lane sees it, never the lane's own
# commits). The commit undoes such a C when its file becomes the file as it was before C, or
# when C's patch applies in reverse to the parent (it has C) and forward to the commit but not
# forward to the parent (so repeated context does not count). Dropping lines main only added
# is ordinary work; a rewrite of C's lines breaks C's context. Not covered: merges, renames,
# deletions, type changes, gitlinks. A commit that is `git revert X` and nothing else (its
# message names X and its patch is X's inverted) is not judged; one that only names X exempts X.
# An `Allow-Revert: C reason` trailer on a commit that lands exempts exactly C. This is a net for
# accidents: crafted histories (an earlier lane edit breaking C's context, main passing through an
# old state twice, repeated blocks) can slip past it; docs/PIPELINE.md lists them.
REVERT_WINDOW = 8
REVERT_SCAN = 40
REVERT_DAYS = 14
GIT_TIMEOUT_S = 120
REVERTS_RE = re.compile(r"This reverts commit ([0-9a-f]{7,64})")
ALLOW_RE = re.compile(r"^Allow-Revert: ([0-9a-f]{40}) (\S.*)$", re.M)


def git_bytes(*args, cwd):
    """stdout of a git command that must succeed; RuntimeError (never None) on failure."""
    try:
        r = subprocess.run(["git", *args], cwd=cwd, capture_output=True, pass_fds=_INHERIT, timeout=GIT_TIMEOUT_S)
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"git {' '.join(args)} did not finish in {GIT_TIMEOUT_S} s") from None
    if r.returncode < 0:
        raise Stopped(-r.returncode)
    if r.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed ({r.returncode}): {r.stderr.decode(errors='replace').strip()}")
    return r.stdout


def regular_changes(cwd, old, new):
    """Paths NEW modifies as a regular file on both sides (no renames, gitlinks, symlinks)."""
    raw = git_bytes("diff", "--raw", "-z", "--no-renames", "--no-abbrev", old, new, cwd=cwd).split(b"\0")
    out = []
    for meta, path in zip(raw[0::2], raw[1::2]):
        fields = meta.lstrip(b":").split()
        if len(fields) == 5 and fields[4] == b"M" and {fields[0], fields[1]} <= {b"100644", b"100755"}:
            out.append((os.fsdecode(path), fields[3].decode()))
    return out


def removed_lines(patch):
    """Non-blank lines PATCH removes, read inside hunks only (a removed `-- x` is content)."""
    out, in_hunk = [], False
    for line in patch.splitlines():
        if line.startswith(b"@@"):
            in_hunk = True
        elif line.startswith(b"diff --git"):
            in_hunk = False
        elif in_hunk and line.startswith(b"-") and line[1:].strip():
            out.append(line[1:])
    return out


class RevertCheck:
    def __init__(self, cwd, scratch):
        self.cwd, self.root, self.patches = cwd, Path(scratch), {}

    def patch(self, commit, path):
        key = (commit, path)
        if key not in self.patches:
            self.patches[key] = git_bytes("diff-tree", "-p", "--root", "--no-color", "--no-ext-diff", "--no-commit-id",
                                          commit, "--", f":(literal){path}", cwd=self.cwd)
        return self.patches[key]

    def applies(self, patch, path, blob, reverse):
        target = (self.root / "f" / path).resolve()
        if self.root.resolve() not in target.parents:
            raise RuntimeError(f"path {path!r} leaves the scratch directory")
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(git_bytes("cat-file", "blob", blob, cwd=self.cwd))
        try:
            r = subprocess.run(["git", "apply", "--check", *(["-R"] if reverse else []), "-"], cwd=self.root / "f",
                               input=patch, capture_output=True, timeout=GIT_TIMEOUT_S,
                               env=dict(os.environ, GIT_CEILING_DIRECTORIES=str(self.root)))
        finally:
            target.unlink()
        if r.returncode < 0:
            raise Stopped(-r.returncode)
        return r.returncode == 0

    def blob(self, rev, path):
        return git("rev-parse", "-q", "--verify", f"{rev}:{path}", cwd=self.cwd, check=False,
                   timeout=GIT_TIMEOUT_S).stdout.strip()

    def findings(self, old, new, history):
        """[(main commit, path, how)] for HISTORY's recent commits that OLD -> NEW undoes."""
        found = []
        for path, post in regular_changes(self.cwd, old, new):
            at_old = self.blob(old, path)
            recent = git("log", "--no-merges", f"-n{REVERT_SCAN}", f"--since={REVERT_DAYS}.days", "--format=%H",
                         history, "--", f":(literal){path}", cwd=self.cwd, timeout=GIT_TIMEOUT_S).split()
            considered = 0
            for c in recent:
                if considered == REVERT_WINDOW:
                    break
                patch = self.patch(c, path)
                if not removed_lines(patch):
                    continue
                considered += 1
                before = self.blob(f"{c}^", path)
                if before == post:
                    # A state main itself went back to after C (C reverted, then re-landed) is main's.
                    if before not in {self.blob(n, path) for n in recent[:recent.index(c)]}:
                        found.append((c, path, "is the file as it was before"))
                elif (self.applies(patch, path, at_old, True) and self.applies(patch, path, post, False)
                      and not self.applies(patch, path, at_old, False)):
                    found.append((c, path, "undoes"))
        return found


def lane_messages(cwd, base, head):
    return git("log", "--format=%B", f"{base}..{head}", cwd=cwd, timeout=GIT_TIMEOUT_S) if base != head else ""


def revert_findings(cwd, commits, history):
    """[(commit, main commit, path, how)]: what each of COMMITS undoes of HISTORY's recent commits."""
    messages = {c: git("log", "-1", "--format=%B", c, cwd=cwd, timeout=GIT_TIMEOUT_S) for c in commits}
    allowed = {x for m in messages.values() for x, _ in ALLOW_RE.findall(m)}
    found = []
    with tempfile.TemporaryDirectory() as scratch:
        check = RevertCheck(cwd, scratch)
        for c in commits:
            named = full_commits(REVERTS_RE.findall(messages[c]), cwd)
            if len(named) == 1 and pure_revert(cwd, c, named[0]):
                continue
            exempt = allowed | set(named)
            found += [(c, *f) for f in check.findings(f"{c}^", c, history) if f[0] not in exempt]
    return found


def full_commits(names, cwd):
    out = [git("rev-parse", "-q", "--verify", f"{n}^{{commit}}", cwd=cwd, check=False,
               timeout=GIT_TIMEOUT_S).stdout.strip() for n in names]
    return [x for x in out if x]


def pure_revert(cwd, c, x):
    """C is `git revert X` and nothing else: its change is X's, inverted. A squash that kept the
    "This reverts commit X." line alongside other work is not, and is judged with only X exempt."""
    ids = [subprocess.run(["git", "patch-id", "--stable"], cwd=cwd, capture_output=True, timeout=GIT_TIMEOUT_S,
                          input=git_bytes("diff", "--no-color", "--no-ext-diff", a, b, cwd=cwd)).stdout.split()[:1]
           for a, b in ((f"{c}^", c), (x, f"{x}^"))]
    return bool(ids[0]) and ids[0] == ids[1]


def landing_commits(cwd, old, new):
    return git("rev-list", "--reverse", "--no-merges", f"{old}..{new}", cwd=cwd, timeout=GIT_TIMEOUT_S).split()


def lane_revert_findings(cwd, sha, main=MAIN_REF):
    """The lane's own view (land.sh, the standalone gate): its commits since its merge-base with MAIN."""
    base = git("merge-base", sha, main, cwd=cwd, check=False, timeout=GIT_TIMEOUT_S).stdout.strip()
    if not base or base == sha:
        return []
    return revert_findings(cwd, landing_commits(cwd, base, sha), base)


def allowed_reverts(cwd, sha, main=MAIN_REF):
    """[{commit, reason}] from the lane's Allow-Revert trailers, for its receipt."""
    base = git("merge-base", sha, main, cwd=cwd, check=False, timeout=GIT_TIMEOUT_S).stdout.strip()
    if not base:
        return []
    return [{"commit": c, "reason": r.strip()} for c, r in ALLOW_RE.findall(lane_messages(cwd, base, sha))]


def describe_reverts(cwd, sha, found):
    lines = [f"{sha[:12]} undoes commits main landed before it, most likely through a stale copy of a file:"]
    for lane_c, c, path, how in found:
        subject = git("log", "-1", "--format=%s", c, cwd=cwd, timeout=GIT_TIMEOUT_S)
        lines.append(f"  {lane_c[:12]}: {path} {how} {c[:12]} ({subject})")
    undone = sorted({c for _, c, _, _ in found})
    lines.append("Rebuild the commit on origin/main: squash onto `git merge-base HEAD origin/main`, never onto "
                 "origin/main itself. If the revert is intended, land with: "
                 'scripts/land.sh --allow-revert "<reason>" (it adds an Allow-Revert trailer to HEAD per commit above), '
                 "or add them yourself: git commit --amend " +
                 " ".join(f'--trailer "Allow-Revert: {c} <reason>"' for c in undone))
    return "\n".join(lines)

# This runner also executes from a standalone copy of origin/main.
FLAGSHIP_PREFIXES = tuple("crates/fn64-" + name + "/" for name in (
    "abi", "app", "audio", "boot-harness", "cpu-runtime", "cpu-runtime-codegen",
    "diag", "discover", "discover-core", "extension-host", "net", "recomp", "rom-intake",
    "runtime", "save-format", "session", "shell", "timing-trace", "title", "ui", "relay-local", "release-harness",
)) + ("crates/fn64-render", "vendor/", ".cargo/", "tools/k10-probe/")


def flagship_paths(paths):
    inputs = {"Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "tools/corpus-reel/src/boot.rs",
              "scripts/build-aot-gate.sh", "scripts/flagship-card.py"}
    return any(p.startswith(FLAGSHIP_PREFIXES) or p in inputs for p in paths)


WEEK = 7 * 86400
WAIVABLE = re.compile(r"scene [1-6](?: \+ pack)? (?:hd_fields|ws_fields|HD/SD switches|instructions/field)")
SCENE_LABEL = re.compile(r"scene [1-6](?: \+ pack)?")
SIM_PICTURE_CHANGE = re.compile(r"^(scene [1-6](?: \+ pack)?) picture mismatch$")
HD_PICTURE_CHANGE = re.compile(r"^(scene [1-6](?: \+ pack)?) HD picture mismatch$")


def card_number(value):
    if not re.fullmatch(r"#?[0-9]{1,80}", value) or not (number := value.lstrip("#0")):
        raise ValueError("expected a positive card number")
    return number


def _valid_hd_hash_list(hashes):
    return (
        isinstance(hashes, list)
        and len(hashes) == 5
        and all(isinstance(h, str) and re.fullmatch(r"[a-f0-9]{64}", h) is not None for h in hashes)
    )


def _valid_hd_hash_map(hd_hashes):
    return (
        isinstance(hd_hashes, dict)
        and bool(hd_hashes)
        and all(
            isinstance(name, str)
            and HD_PICTURE_CHANGE.fullmatch(name) is not None
            and _valid_hd_hash_list(hashes)
            for name, hashes in hd_hashes.items()
        )
    )


def _valid_sim_hash_entry(entry):
    return (
        isinstance(entry, dict)
        and set(entry) == {"picture_hashes", "hd_picture_hashes"}
        and _valid_hd_hash_list(entry["picture_hashes"])
        and _valid_hd_hash_list(entry["hd_picture_hashes"])
    )


def _valid_sim_hash_map(sim_hashes):
    return (
        isinstance(sim_hashes, dict)
        and bool(sim_hashes)
        and all(
            isinstance(scene, str)
            and SCENE_LABEL.fullmatch(scene) is not None
            and _valid_sim_hash_entry(entry)
            for scene, entry in sim_hashes.items()
        )
    )


def _grant_matches_hd(grant, hd_hashes):
    pinned = grant.get("hd_picture_hashes")
    if not isinstance(pinned, dict):
        return False
    overlap = pinned.keys() & hd_hashes.keys()
    return bool(overlap) and all(pinned[k] == hd_hashes[k] for k in overlap)


def _grant_matches_sim(grant, sim_hashes):
    pinned = grant.get("simulation_picture_hashes")
    if not isinstance(pinned, dict):
        return False
    overlap = pinned.keys() & sim_hashes.keys()
    return bool(overlap) and all(pinned[k] == sim_hashes[k] for k in overlap)


def _select_minimal_grants(active_grants, target_keys, hash_field, matcher, preferred_card=None):
    matching = [g for g in active_grants if matcher(g)]
    matching.sort(key=lambda g: (0 if g.get("card") == preferred_card else 1, -int(g["expires"]), str(g["card"])))
    selected, covered = [], set()
    for g in matching:
        contrib = (g[hash_field].keys() & target_keys) - covered
        if contrib:
            selected.append(g)
            covered |= contrib
    pruned = list(selected)
    i = 0
    while i < len(pruned):
        rest = pruned[:i] + pruned[i + 1:]
        rest_covered = set().union(*(g[hash_field].keys() & target_keys for g in rest)) if rest else set()
        if target_keys <= rest_covered:
            pruned.pop(i)
        else:
            i += 1
    return pruned


def _valid_grant_set(grants, active_grants, matcher, cover_fn):
    if not isinstance(grants, list) or not grants:
        return False
    seen_cards = set()
    for g in grants:
        if g not in active_grants or not matcher(g):
            return False
        card = g.get("card")
        if card in seen_cards:
            return False
        seen_cards.add(card)
    if not cover_fn(grants):
        return False
    for i in range(len(grants)):
        rest = grants[:i] + grants[i + 1:]
        if rest and cover_fn(rest):
            return False
    return True


class PolicyMismatch(ValueError):
    """Canonical panel or baseline changed between measurement and authorization."""


class FlagshipPolicy:
    """The train runs standalone. Keep the signing and admission rules together here."""

    def __init__(self, directory, cwd, key):
        self.path = directory / ".flagship.json"
        self.audit_path = directory / ".flagship-audit.jsonl"
        self.cwd = cwd
        self.key = key

    def sign(self, doc):
        return dict(doc, mac=Train.receipt_mac(self.key, doc))

    def authentic(self, doc):
        return hmac.compare_digest(str(doc.get("mac", "")), Train.receipt_mac(self.key, doc))

    def is_pinned(self):
        return self.path.exists() or self.path.with_suffix(".initialized").exists()

    def commit_on_origin_main(self, head):
        return (
            isinstance(head, str)
            and re.fullmatch(r"[a-f0-9]{40}", head) is not None
            and git("merge-base", "--is-ancestor", head, MAIN_REF, cwd=self.cwd, check=False).returncode == 0
        )

    def read(self):
        state = json.loads(self.path.read_bytes())
        if not self.authentic(state) or state["schema"] != "flagship-policy-v1":
            raise ValueError("invalid flagship policy")
        return state

    @contextlib.contextmanager
    def edit(self, initialize=False):
        # A separate lock survives atomic replacement. Concurrent issuers must see
        # the first issuance before deciding whether their card already exists.
        with self.path.with_suffix(".lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            created_init = False
            if initialize and not self.path.exists():
                if self.path.with_suffix(".initialized").exists():
                    raise FileExistsError(self.path.with_suffix(".initialized"))
                state = dict(schema="flagship-policy-v1", waivers={}, restacks=[])
                created_init = True
            else:
                state = self.read()
            yield state
            signed = self.sign(state)
            if signed != state:
                if created_init:
                    self.path.with_suffix(".initialized").touch(exist_ok=False)
                tmp = self.path.with_suffix(f".{os.getpid()}.tmp")
                tmp.write_text(json.dumps(signed))
                os.replace(tmp, self.path)

    def _append_audit(self, entry):
        signed = self.sign(entry)
        fd = os.open(self.audit_path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        with os.fdopen(fd, "a") as fh:
            fh.write(json.dumps(signed, sort_keys=True) + "\n")
            fh.flush()
            os.fsync(fh.fileno())

    def pin(self, panel, baseline, *, head=None, allow_bootstrap=False, reason=None, on_commit=None):
        audit_entry = None
        with self.edit(initialize=True) as state:
            was_pinned = "panel_sha256" in state and "baseline_sha256" in state
            prev_panel = state.get("panel_sha256")
            prev_baseline = state.get("baseline_sha256")
            prev_head = state.get("baseline_head")
            if was_pinned:
                if not self.commit_on_origin_main(head):
                    raise ValueError("re-pinning an existing baseline requires a commit reachable from origin/main")
                action = "advance"
            else:
                if head is not None and not allow_bootstrap and not self.commit_on_origin_main(head):
                    raise ValueError("initial baseline pin requires a commit reachable from origin/main (or --bootstrap when absent)")
                action = "bootstrap"
            if on_commit is not None:
                on_commit(dict(state), was_pinned)
            state.update(panel_sha256=panel, baseline_sha256=baseline)
            if head is not None:
                state["baseline_head"] = head
            audit_entry = {
                "schema": "flagship-policy-audit-v1",
                "at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                "action": action,
                "head": head,
                "previous_head": prev_head,
                "previous_panel_sha256": prev_panel,
                "panel_sha256": panel,
                "previous_baseline_sha256": prev_baseline,
                "baseline_sha256": baseline,
                "reason": reason,
            }
        self._append_audit(audit_entry)

    @staticmethod
    def matches(state, panel, baseline):
        return state["panel_sha256"] == panel and state["baseline_sha256"] == baseline

    def _active_grants(self, state, head, bucket, restack_key):
        now = time.time()
        for g in (state.get(bucket) or {}).values():
            if not (g["issued"] <= now < g["expires"] == g["issued"] + WEEK
                    and self.matches(state, g["panel_sha256"], g["baseline_sha256"])):
                continue
            roots = [g["head"]] + [tip for card, tip in (state.get(restack_key) or []) if card == g["card"]]
            if head in roots or any(git("merge-base", "--is-ancestor", root, head, cwd=self.cwd,
                                       check=False).returncode == 0 for root in roots):
                yield g

    def active(self, state, head):
        yield from self._active_grants(state, head, "waivers", "restacks")

    def active_hd_picture_changes(self, state, head):
        yield from self._active_grants(state, head, "hd_picture_changes", "hd_picture_restacks")

    def active_simulation_picture_changes(self, state, head):
        yield from self._active_grants(state, head, "simulation_picture_changes", "simulation_picture_restacks")

    def restack(self, source, tip):
        with self.edit() as state:
            for w in self.active(state, source):
                pair = [w["card"], tip]
                if pair not in state["restacks"]:
                    state["restacks"].append(pair)
            for g in self.active_hd_picture_changes(state, source):
                pair = [g["card"], tip]
                restacks = state.setdefault("hd_picture_restacks", [])
                if pair not in restacks:
                    restacks.append(pair)
            for g in self.active_simulation_picture_changes(state, source):
                pair = [g["card"], tip]
                restacks = state.setdefault("simulation_picture_restacks", [])
                if pair not in restacks:
                    restacks.append(pair)

    @staticmethod
    def covers(grants, limits):
        return bool(limits) and all(WAIVABLE.fullmatch(name) and type(delta) is int and delta > 0
                                    and any(w["limits"].get(name, 0) >= delta for w in grants)
                                    for name, delta in limits.items())

    @staticmethod
    def covers_hd_picture_changes(grants, hd_hashes):
        return _valid_hd_hash_map(hd_hashes) and all(
            any(
                isinstance(g.get("hd_picture_hashes"), dict)
                and g["hd_picture_hashes"].get(name) == hashes
                for g in grants
            )
            for name, hashes in hd_hashes.items()
        )

    @staticmethod
    def covers_simulation_picture_changes(grants, sim_hashes):
        return _valid_sim_hash_map(sim_hashes) and all(
            any(
                isinstance(g.get("simulation_picture_hashes"), dict)
                and g["simulation_picture_hashes"].get(scene) == entry
                for g in grants
            )
            for scene, entry in sim_hashes.items()
        )

    @staticmethod
    def check_request(request):
        number, reason = card_number(request[0]), request[1].strip()
        if not reason:
            raise ValueError("expected waiver reason")
        return number, reason

    def authorize(self, head, limits, request):
        return self.authorize_all(head, limits=limits, regression_request=request)[0]

    def authorize_hd_picture_change(self, head, hd_hashes, request):
        return self.authorize_all(head, hd_hashes=hd_hashes, hd_request=request)[1]

    def authorize_simulation_picture_change(self, head, sim_hashes, request):
        return self.authorize_all(head, sim_hashes=sim_hashes, sim_request=request)[2]

    def partition_hd_only_scenes(self, head, hd_only_by_scene, hd_hashes, scene_sim_hashes, sim_1x_scenes, *, sim_request=None):
        """Split HD-only picture mismatches between existing active HD grants and simulation
        grants using exact multi-scene conflict checks (never single-scene probes)."""
        if not hd_only_by_scene:
            return [], set(sim_1x_scenes)
        import itertools
        state = self.read()
        active_hd = list(self.active_hd_picture_changes(state, head))
        active_sim = list(self.active_simulation_picture_changes(state, head))
        new_sim_card = bool(sim_request) and card_number(sim_request[0]) not in (state.get("simulation_picture_changes") or {})
        scenes = sorted(hd_only_by_scene)
        for r in range(len(scenes), -1, -1):
            for hd_subset in itertools.combinations(scenes, r):
                hd_set = set(hd_subset)
                cand_hd = {hd_only_by_scene[s]: hd_hashes[hd_only_by_scene[s]] for s in hd_subset if hd_only_by_scene[s] in hd_hashes}
                if len(cand_hd) != len(hd_subset):
                    continue
                if cand_hd:
                    picked_hd = _select_minimal_grants(
                        active_hd,
                        set(cand_hd),
                        "hd_picture_hashes",
                        lambda g, ch=cand_hd: _grant_matches_hd(g, ch),
                    )
                    if not self.covers_hd_picture_changes(picked_hd, cand_hd):
                        continue
                sim_scenes = set(sim_1x_scenes) | (set(scenes) - hd_set)
                if not sim_scenes or new_sim_card:
                    return [hd_only_by_scene[s] for s in hd_subset], sim_scenes
                cand_sim = {s: scene_sim_hashes[s] for s in sorted(sim_scenes) if s in scene_sim_hashes}
                if len(cand_sim) != len(sim_scenes):
                    continue
                picked_sim = _select_minimal_grants(
                    active_sim,
                    set(cand_sim),
                    "simulation_picture_hashes",
                    lambda g, cs=cand_sim: _grant_matches_sim(g, cs),
                )
                if self.covers_simulation_picture_changes(picked_sim, cand_sim):
                    return [hd_only_by_scene[s] for s in hd_subset], sim_scenes
        return [], set(sim_1x_scenes) | set(scenes)

    def authorize_all(
        self,
        head,
        *,
        limits=None,
        regression_request=None,
        hd_hashes=None,
        hd_request=None,
        sim_hashes=None,
        sim_request=None,
        panel_sha256=None,
        baseline_sha256=None,
        on_commit=None,
    ):
        """Authorize all required grant classes atomically under one lock so a failing
        mixed run, concurrent baseline advance, or failed receipt write never persists
        a stray grant."""
        need_metrics = bool(limits)
        need_hd = bool(hd_hashes)
        need_sim = bool(sim_hashes)
        if need_metrics and not all(WAIVABLE.fullmatch(name) for name in limits):
            return [], [], []
        if need_hd and not _valid_hd_hash_map(hd_hashes):
            return [], [], []
        if need_sim and not _valid_sim_hash_map(sim_hashes):
            return [], [], []
        norm_hd = {name: list(hd_hashes[name]) for name in sorted(hd_hashes)} if need_hd else {}
        norm_sim = (
            {
                scene: {
                    "picture_hashes": list(sim_hashes[scene]["picture_hashes"]),
                    "hd_picture_hashes": list(sim_hashes[scene]["hd_picture_hashes"]),
                }
                for scene in sorted(sim_hashes)
            }
            if need_sim
            else {}
        )
        with self.edit() as state:
            # Close the measurement->authorization race: verify the panel and baseline digests
            # measured before scene execution still match the locked ledger state.
            if (panel_sha256 is not None or baseline_sha256 is not None) and not self.matches(
                state, panel_sha256, baseline_sha256
            ):
                raise PolicyMismatch("canonical panel or baseline changed")
            staged = json.loads(json.dumps(state))
            now = int(time.time())
            if need_metrics:
                if regression_request:
                    number, reason = self.check_request(regression_request)
                    w = staged["waivers"].setdefault(number, dict(
                        card=number, reason=reason, issued=now, expires=now + WEEK, head=head, limits=limits,
                        panel_sha256=staged["panel_sha256"], baseline_sha256=staged["baseline_sha256"]))
                    if w["reason"] != reason or w not in self.active(staged, head):
                        raise ValueError("expired or conflicting waiver")
                metric_grants = [w for w in self.active(staged, head) if w["limits"].keys() & limits.keys()]
                if not self.covers(metric_grants, limits):
                    return [], [], []
            else:
                metric_grants = []

            if need_hd:
                hd_card = None
                if hd_request:
                    hd_card, reason = self.check_request(hd_request)
                    bucket = staged.setdefault("hd_picture_changes", {})
                    g = bucket.setdefault(hd_card, dict(
                        card=hd_card, reason=reason, issued=now, expires=now + WEEK, head=head,
                        scenes=list(norm_hd), hd_picture_hashes=norm_hd, kind="hd_picture_change",
                        panel_sha256=staged["panel_sha256"], baseline_sha256=staged["baseline_sha256"]))
                    if g["reason"] != reason or g not in self.active_hd_picture_changes(staged, head):
                        raise ValueError("expired or conflicting HD picture change grant")
                hd_grants = _select_minimal_grants(
                    list(self.active_hd_picture_changes(staged, head)),
                    set(norm_hd),
                    "hd_picture_hashes",
                    lambda g: _grant_matches_hd(g, norm_hd),
                    preferred_card=hd_card,
                )
                if not self.covers_hd_picture_changes(hd_grants, norm_hd):
                    return [], [], []
            else:
                hd_grants = []

            if need_sim:
                sim_card = None
                if sim_request:
                    sim_card, reason = self.check_request(sim_request)
                    bucket = staged.setdefault("simulation_picture_changes", {})
                    g = bucket.setdefault(sim_card, dict(
                        card=sim_card, reason=reason, issued=now, expires=now + WEEK, head=head,
                        scenes=list(norm_sim), simulation_picture_hashes=norm_sim, kind="simulation_picture_change",
                        panel_sha256=staged["panel_sha256"], baseline_sha256=staged["baseline_sha256"]))
                    if g["reason"] != reason or g not in self.active_simulation_picture_changes(staged, head):
                        raise ValueError("expired or conflicting simulation picture change grant")
                sim_grants = _select_minimal_grants(
                    list(self.active_simulation_picture_changes(staged, head)),
                    set(norm_sim),
                    "simulation_picture_hashes",
                    lambda g: _grant_matches_sim(g, norm_sim),
                    preferred_card=sim_card,
                )
                if not self.covers_simulation_picture_changes(sim_grants, norm_sim):
                    return [], [], []
            else:
                sim_grants = []

            if on_commit is not None:
                on_commit(metric_grants, hd_grants, sim_grants)
            state.clear()
            state.update(staged)
            return metric_grants, hd_grants, sim_grants


def valid_flagship(card, head, run_id, policy=None):
    if (not policy or not isinstance(card, dict) or not policy.authentic(card)
            or card.get("engine_sha") != head or not run_id or card.get("run_id") != run_id
            or not re.fullmatch(r"[a-f0-9]{40}", head) or type(card.get("exit")) is not int or card["exit"] != 0
            or card.get("scenes") != 6 or card.get("packs") != 1
            or not isinstance(card.get("failures"), list)
            or not all(re.fullmatch(r"[a-f0-9]{64}", str(card.get(k, "")))
                       for k in ("panel_sha256", "baseline_sha256", "card_sha256"))):
        return False
    try:
        state = policy.read()
        if not policy.matches(state, card["panel_sha256"], card["baseline_sha256"]):
            return False
        failures = card["failures"]
        if not all(isinstance(f, str) for f in failures) or len(set(failures)) != len(failures):
            return False
        hd_grants = card.get("hd_picture_changes")
        hd_hashes = card.get("hd_picture_hashes")
        sim_grants = card.get("simulation_picture_changes")
        sim_hashes = card.get("simulation_picture_hashes")
        if hd_grants is not None and not isinstance(hd_grants, list):
            return False
        if hd_hashes is not None and not isinstance(hd_hashes, dict):
            return False
        if sim_grants is not None and not isinstance(sim_grants, list):
            return False
        if sim_hashes is not None and not isinstance(sim_hashes, dict):
            return False
        if not failures:
            return (
                not card.get("waivers") and not card.get("limits")
                and not hd_grants and not hd_hashes
                and not sim_grants and not sim_hashes
            )
        sim_1x_scenes = set()
        hd_4x_by_scene = {}
        metric_failures = []
        for f in failures:
            if m := SIM_PICTURE_CHANGE.fullmatch(f):
                sim_1x_scenes.add(m.group(1))
            elif m := HD_PICTURE_CHANGE.fullmatch(f):
                hd_4x_by_scene[m.group(1)] = f
            else:
                metric_failures.append(f)
        if metric_failures:
            grants = list(policy.active(state, head))
            if not (isinstance(card.get("waivers"), list) and isinstance(card.get("limits"), dict)
                    and all(w in grants for w in card["waivers"])
                    and set(card["limits"]) == set(metric_failures)
                    and policy.covers(card["waivers"], card["limits"])):
                return False
        elif card.get("waivers") or card.get("limits"):
            return False
        sim_covered_scenes = set(sim_hashes) if sim_hashes else set()
        hd_covered_failures = set(hd_hashes) if hd_hashes else set()
        if not (sim_1x_scenes <= sim_covered_scenes):
            return False
        if not (sim_covered_scenes <= (sim_1x_scenes | set(hd_4x_by_scene))):
            return False
        expected_hd_failures = {f for s, f in hd_4x_by_scene.items() if s not in sim_covered_scenes}
        if hd_covered_failures != expected_hd_failures:
            return False
        if sim_covered_scenes:
            active_sim = list(policy.active_simulation_picture_changes(state, head))
            if not (isinstance(sim_hashes, dict) and _valid_grant_set(
                sim_grants,
                active_sim,
                lambda g: _grant_matches_sim(g, sim_hashes),
                lambda gs: policy.covers_simulation_picture_changes(gs, sim_hashes),
            )):
                return False
        elif sim_grants or sim_hashes:
            return False
        if expected_hd_failures:
            active_hd = list(policy.active_hd_picture_changes(state, head))
            if not (isinstance(hd_hashes, dict) and _valid_grant_set(
                hd_grants,
                active_hd,
                lambda g: _grant_matches_hd(g, hd_hashes),
                lambda gs: policy.covers_hd_picture_changes(gs, hd_hashes),
            )):
                return False
        elif hd_grants or hd_hashes:
            return False
        return True
    except (OSError, ValueError, KeyError, TypeError):
        return False


class Train:
    # Eviction's view of the host and its one way to act on it; the self-test swaps in fakes.
    process_table = staticmethod(process_table)
    cwd_of = staticmethod(cwd_of)
    kill_pid = staticmethod(kill_pid)
    pid_alive = staticmethod(pid_alive)

    def __init__(self, cwd, gate=None):
        self.fixed_gate = gate  # only the self-test passes a command
        self.stop_grace_s = STOP_GRACE_S
        self.cwd = Path(cwd)
        common = (self.cwd / git("rev-parse", "--git-common-dir", cwd=cwd)).resolve()
        self.v2_until = RECEIPT_V2_ACCEPT_UNTIL
        self.receipts = common / "fn64-gate-receipts"
        self.train_receipts = common / "fn64-train-receipts"
        self.patch_receipts = self.receipts / "patch"
        self.root = common / "fn64-land-train"
        self.wt = self.root / "worktree"
        self.lockfile = self.root / "worktree.lock"
        self.inflight = self.root / "inflight.json"
        self.landed_log = self.root / "landed.jsonl"
        self.gate_record = self.root / "gate.json"
        self.pairs = {}
        self.push_err = ""
        self.gate_memo = {}
        self.queue, self.claimed, self.results = (self.root / d for d in ("queue", "claimed", "results"))
        for d in (self.queue, self.claimed, self.results, self.receipts, self.train_receipts, self.patch_receipts):
            d.mkdir(parents=True, exist_ok=True)
        self.resolved = set()
        self.stop = None  # (signum, monotonic time) once a stop signal arrives
        self.child = None  # the gate's Popen; it runs in its own session

    # -- stopping -------------------------------------------------------------------
    def on_signal(self, signum, _frame):
        if self.stop is None:
            self.stop = (signum, time.monotonic())
        if self.child is not None:  # never reaped while set, so its pgid is still ours
            with contextlib.suppress(ProcessLookupError, PermissionError):
                os.killpg(self.child.pid, signum)

    def install_handlers(self):
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(sig, self.on_signal)

    def checkpoint(self):
        if self.stop is not None:
            raise Stopped(self.stop[0])

    def run_gate(self):
        env = dict(os.environ, FN64_GATE_CLASS="train")
        env.pop("FN64_FLAGSHIP_PANEL", None)
        child = subprocess.Popen(["bash", "-c", self.gate], cwd=self.wt, start_new_session=True, pass_fds=_INHERIT,
                                 env=env)
        # The gate's process group, for the next train to sweep if this runner is killed
        # before its final killpg; removed once that killpg has run.
        self.write_json(self.gate_record, {"pgid": child.pid, "started": proc_start(child.pid)})
        self.child = child
        if self.stop is not None:  # the signal came before there was a child to forward it to
            with contextlib.suppress(ProcessLookupError, PermissionError):
                os.killpg(child.pid, self.stop[0])
        # WNOWAIT leaves the exited leader a zombie, so its pid, and the group id, cannot be
        # reused before the final killpg; only then is it reaped. Steps run under
        # gate-timings.py's subprocess.run, which does not pass the worktree lock on, so this
        # killpg, not the lock, is what stops a step that outlived its shell.
        try:
            while os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is None:
                time.sleep(0.1)
                if self.stop is not None and time.monotonic() - self.stop[1] > self.stop_grace_s:
                    with contextlib.suppress(ProcessLookupError, PermissionError):
                        os.killpg(child.pid, signal.SIGKILL)
        finally:
            with contextlib.suppress(ProcessLookupError, PermissionError):
                os.killpg(child.pid, signal.SIGKILL)  # leftovers of the gate's session
            self.child = None
            rc = child.wait()
            self.gate_record.unlink(missing_ok=True)
        return rc

    def lock_worktree(self, wait_s=WORKTREE_WAIT_S):
        global _INHERIT
        fd = os.open(self.lockfile, os.O_RDWR | os.O_CREAT, 0o600)
        deadline, told = time.monotonic() + wait_s, False
        while True:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.monotonic() > deadline:
                    os.close(fd)
                    raise RuntimeError(f"the train worktree is still in use by a process an earlier train left (see `lsof {self.lockfile}`)")
                if not told:
                    log("waiting for processes an earlier train left in the train worktree")
                    told = True
                self.checkpoint()
                time.sleep(0.5)
        os.set_inheritable(fd, True)
        _INHERIT = (fd,)
        return fd

    def unlock_worktree(self, fd):
        global _INHERIT
        _INHERIT = ()
        os.close(fd)  # the lock stays held while any child that inherited it lives

    # -- state ------------------------------------------------------------------
    @staticmethod
    def key_for(holder, sha, pid):
        safe = re.sub(r"[^A-Za-z0-9._-]", "_", holder)
        return f"{safe}-{hashlib.sha1(holder.encode()).hexdigest()[:8]}-{sha[:12]}-{pid}"

    def receipt_key(self):
        """The per-host HMAC key, created once (0600) by the first gate that records a receipt."""
        path = self.receipts / ".key"
        try:
            key = path.read_bytes()
            if key:
                return key
        except OSError:
            pass
        tmp = self.receipts / f".key.{os.getpid()}.tmp"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "wb") as handle:
            handle.write(secrets.token_bytes(32))
        try:
            os.link(tmp, path)  # the first writer wins; a loser reads the winner's key
        except FileExistsError:
            pass
        finally:
            tmp.unlink()
        return path.read_bytes()

    @staticmethod
    def receipt_mac(key, doc):
        body = json.dumps({k: v for k, v in doc.items() if k != "mac"}, sort_keys=True, separators=(",", ":"))
        return hmac.new(key, body.encode(), hashlib.sha256).hexdigest()

    def flagship_policy(self):
        return FlagshipPolicy(self.receipts, self.cwd, self.receipt_key())

    def watcher_alive(self):
        """The post-land full gate (scripts/main-watch.py) is the backstop for an affected-scope
        receipt: it re-gates main in full after every landing. Without a live watcher nothing
        covers the crates an affected-scope gate skipped. Asks origin/main's main-watch.py, as
        run-main runs origin/main's land-train.py: the runner file has no main-watch.py beside
        it, and a lane's checkout copy is the lane's to change. Fed on stdin to an isolated
        interpreter, so no file can be pruned under it and the lane's cwd adds no modules."""
        r = git("show", f"refs/remotes/origin/main:{WATCH_PATH}", cwd=self.cwd, check=False)
        if r.returncode != 0:
            return False
        return subprocess.run([sys.executable, "-I", "-", "alive"], input=r.stdout, text=True, cwd=self.cwd,
                              capture_output=True).returncode == 0

    def needs_flagship(self, tree, head):
        base = git("merge-base", MAIN_REF, head, cwd=self.cwd, check=False).stdout.strip() or MAIN_REF
        diff = git("diff", "--no-renames", "--name-only", "-z", base, tree, cwd=self.cwd, check=False)
        return diff.returncode != 0 or flagship_paths(diff.stdout.split("\0"))

    def flagship_ok(self, doc, tip):
        card = doc.get("flagship")
        if card is None:
            return not self.needs_flagship(doc["tree"], tip)
        return (tip == doc["head"] and valid_flagship(card, tip, doc["run_id"], self.flagship_policy())
                and git("rev-parse", "--verify", doc["head"] + "^{tree}", cwd=self.cwd,
                        check=False).stdout.strip() == doc["tree"])

    def train_receipt(self, tree, tip):
        path = self.train_receipts / tree
        if not path.is_file():
            return False
        if not self.needs_flagship(tree, tip):
            return True
        try:
            doc = json.loads(path.read_bytes())
            key = (self.receipts / ".key").read_bytes()
            return (doc["tree"] == tree and doc["head"] == tip and doc["mode"] == "train"
                    and hmac.compare_digest(doc["mac"], self.receipt_mac(key, doc))
                    and self.flagship_ok(doc, tip))
        except (OSError, KeyError, TypeError, ValueError):
            return False

    def full_receipt(self, tree, require_full_scope=False, require_exhaustive=False, *, tip=None):
        """A receipt counts only if the gate wrote it: it parses, names this tree, records a
        passing full run whose log exists, and carries a valid HMAC. A hand-typed file fails the
        MAC. The previous `full v2` format counts until RECEIPT_V2_ACCEPT_UNTIL; the empty
        files older scripts wrote (some from --fast passes) are not trusted. `scope` is "full" or
        "affected" (scripts/pipeline-affected.py); a receipt without one is full. A caller that
        wants the whole workspace gated passes require_full_scope. A diff-scoped `--full` run
        records `exhaustive: false` under the HMAC: `land.sh` and the train accept it, while
        `main-watch` passes require_exhaustive=True so a scoped receipt never suppresses the
        post-land exhaustive gate. An affected-scope receipt also needs a live main-watch
        (watcher_alive) and the toolchain it was gated with. `skipped_lanes` names feature lanes
        the gate skipped (`affected_gate: skip`); main-watch's full gate owes them, so only an
        affected-scope receipt may carry them."""
        path = self.receipts / tree
        try:
            text = path.read_text()
            if text.strip() == "full v2":
                return (not require_exhaustive) and time.time() < self.v2_until and not self.needs_flagship(tree, tip or tree)
            doc = json.loads(text)
            key = (self.receipts / ".key").read_bytes()
            scope = doc.get("scope", "full")
            raw_exhaustive = doc.get("exhaustive")
            raw_non_rust = doc.get("non_rust")
            if raw_exhaustive is not None and not isinstance(raw_exhaustive, bool):
                return False
            if raw_non_rust is not None and not isinstance(raw_non_rust, bool):
                return False
            if doc.get("skipped_lanes") and scope == "full":
                return False
            if scope != "full" and not (doc.get("rustc") == rustc_version() and self.watcher_alive()):
                return False
            if require_exhaustive and not (scope == "full" and raw_exhaustive is True and not raw_non_rust):
                return False
            return (
                doc.get("schema") == RECEIPT_SCHEMA
                and doc.get("tree") == tree
                and doc.get("mode") == "full"
                and doc.get("exit") == 0
                and (not require_full_scope or (doc.get("scope", "full") == "full" and not raw_non_rust))
                and isinstance(doc.get("log"), str)
                and Path(doc["log"]).is_file()
                and hmac.compare_digest(str(doc.get("mac", "")), self.receipt_mac(key, doc))
                and self.flagship_ok(doc, tip or doc["head"])
            )
        except (OSError, ValueError, TypeError, KeyError):
            return False

    def stage_receipt(self, tree, tag, meta):
        doc = {
            "schema": RECEIPT_SCHEMA, "tree": tree, "mode": "full", "exit": 0,
            "head": meta["head"], "steps": meta["steps"], "holder": meta["holder"],
            "run_id": meta["run_id"], "log": meta["log"], "recorded": int(time.time()),
        }
        if meta.get("train"):
            doc["mode"] = "train"
        if "flagship" in meta:
            doc["flagship"] = meta["flagship"]
        if not self.flagship_ok(doc, doc["head"]):
            raise SystemExit("land-train: required flagship evidence is missing, invalid or expired")
        if meta.get("scope", "full") != "full":
            doc["scope"] = meta["scope"]
            doc["crates"] = meta.get("crates", "")
            doc["rustc"] = rustc_version()
            if not doc["rustc"]:
                raise SystemExit("land-train: cannot read `rustc -V`, so an affected-scope receipt cannot name its toolchain")
        elif meta.get("scoped") or meta.get("non_rust"):
            doc["exhaustive"] = False
        else:
            doc["exhaustive"] = True
        if meta.get("non_rust"):
            doc["non_rust"] = True
        if meta.get("skipped_lanes"):
            if meta.get("scope", "full") == "full":
                raise SystemExit(f"land-train: a full-scope gate skipped lanes {meta['skipped_lanes']}; it is not full")
            doc["skipped_lanes"] = sorted(meta["skipped_lanes"])
            doc["watcher_owed"] = True
        if meta.get("allow_revert"):
            doc["allow_revert"] = meta["allow_revert"]
        doc["mac"] = self.receipt_mac(self.receipt_key(), doc)
        tmp = self.receipts / f".{tree}.{tag}.tmp"
        tmp.write_text(json.dumps(doc, indent=1) + "\n")
        return tmp

    def record_receipt(self, tree, meta, tag=None):
        # Two full gates on one tree (two worktrees at the same commit) both stage and then
        # rename; a shared temp name lets the first rename take the second writer's file, so
        # the second rename fails and a passing gate exits 1. The tag keeps them apart.
        dest = self.train_receipts if meta.get("train") else self.receipts
        os.replace(self.stage_receipt(tree, os.getpid() if tag is None else tag, meta), dest / tree)

    def linear_lane(self, sha):
        """SHA's merge base with main, if no merge commit lies between them, else None. A patch
        receipt covers only such a lane: a merge's own changes do not show in its parents' diffs."""
        base = git("merge-base", sha, MAIN_REF, cwd=self.cwd, check=False).stdout.strip()
        if not base or git("rev-list", "--merges", f"{base}..{sha}", cwd=self.cwd):
            return None
        return base

    def record_patch_receipt(self, tree, head, meta):
        """Beside a full-scope receipt for TREE: HEAD's change on its merge base with main passed
        the full gate. HEAD must be exactly the gated tree, or the receipt would vouch for a
        commit made after the gate. Only patch_receipt() reads it; the train never skips its
        own gate on one."""
        r = git("rev-parse", "--verify", "--quiet", f"{head}^{{commit}}", cwd=self.cwd, check=False)
        if r.returncode != 0:
            return None
        head = r.stdout.strip()
        if git("rev-parse", f"{head}^{{tree}}", cwd=self.cwd) != tree:
            log(f"{head[:12]} is not the gated tree {tree[:12]}; no patch receipt")
            return None
        base = self.linear_lane(head)
        key = patch_key(self.cwd, base, head) if base else None
        if key is None:
            return None
        doc = {"schema": PATCH_RECEIPT_SCHEMA, "patch": key, "base": base, "head": head, "tree": tree,
               "mode": "full", "exit": 0, "holder": meta["holder"], "run_id": meta["run_id"], "log": meta["log"],
               "recorded": int(time.time())}
        doc["mac"] = self.receipt_mac(self.receipt_key(), doc)
        tmp = self.patch_receipts / f".{key}.{os.getpid()}.tmp"
        tmp.write_text(json.dumps(doc, indent=1) + "\n")
        os.replace(tmp, self.patch_receipts / key)
        return key

    def patch_receipt(self, sha):
        """Why SHA may skip its own full gate though its tree never ran one, or None. The key only
        finds a candidate receipt; what counts is replay: the gated change (receipt base to
        receipt head), merged onto SHA's own merge base with main, must give exactly SHA's tree.
        The receipt's base must be behind that base and fresh enough for check-base-fresh.sh,
        and main-watch must be alive (docs/CI.md, "Patch receipts")."""
        if self.needs_flagship(git("rev-parse", f"{sha}^{{tree}}", cwd=self.cwd), sha):
            return None
        base = self.linear_lane(sha)
        key = patch_key(self.cwd, base, sha) if base else None
        if key is None:
            return None
        try:
            doc = json.loads((self.patch_receipts / key).read_text())
            mac = (self.receipts / ".key").read_bytes()
        except (OSError, ValueError):
            return None
        if not (isinstance(doc, dict) and doc.get("schema") == PATCH_RECEIPT_SCHEMA and doc.get("patch") == key
                and doc.get("mode") == "full" and doc.get("exit") == 0 and isinstance(doc.get("log"), str)
                and Path(doc["log"]).is_file()
                and all(isinstance(doc.get(f), str) and re.fullmatch(r"[0-9a-f]{40,64}", doc[f])
                        for f in ("base", "head", "tree"))
                and isinstance(doc.get("mac"), str) and re.fullmatch(r"[0-9a-f]{64}", doc["mac"])
                and hmac.compare_digest(doc["mac"], self.receipt_mac(mac, doc))):
            return None
        if git("merge-base", "--is-ancestor", doc["base"], base, cwd=self.cwd, check=False).returncode != 0:
            return None  # gated on a base that is not behind this one, or that is gone
        if git("rev-parse", "--verify", "--quiet", f"{doc['head']}^{{tree}}", cwd=self.cwd,
               check=False).stdout.strip() != doc["tree"]:
            return None  # the gated commit is gone
        replay = git("merge-tree", "--write-tree", f"--merge-base={doc['base']}", base, doc["head"],
                     cwd=self.cwd, check=False)
        if replay.returncode != 0 or replay.stdout.split("\n")[0] != git("rev-parse", f"{sha}^{{tree}}", cwd=self.cwd):
            return None  # not the gated change: a different edit with the same key, or a conflict
        # The train skips a commit that git cherry finds upstream, and an unrebased copy of the
        # gated lane would have had its copies skipped. So none of the gated commits may already be
        # in BASE: main may have landed the change and reverted it, and re-applying it (a manual
        # cherry-pick; sync-main.sh would drop it) would bring the reverted change back.
        if any(line.startswith("-") for line in
               git("cherry", base, doc["head"], doc["base"], cwd=self.cwd).splitlines()):
            return None
        behind = int(git("rev-list", "--count", f"{doc['base']}..{MAIN_REF}", cwd=self.cwd))
        age = int(git("log", "-1", "--format=%ct", MAIN_REF, cwd=self.cwd)) \
            - int(git("log", "-1", "--format=%ct", doc["base"], cwd=self.cwd))
        if behind > int(os.environ.get("FN64_LAND_MAX_BEHIND", "10")) \
                or age > int(os.environ.get("FN64_LAND_MAX_AGE_S", "7200")):
            return None  # as stale as check-base-fresh.sh refuses for an unrebased branch
        if not self.watcher_alive():
            log(f"{sha[:12]}: a patch receipt exists (full gate on {doc['base'][:12]}), but main-watch is not "
                f"alive, so it does not count; run the full gate")
            return None
        return f"patch receipt: the same change passed the full gate on {doc['base'][:12]} ({doc['log']})"

    def landable(self, sha, require_full_scope=False, require_exhaustive=False):
        """SHA's gate evidence for enqueue, land.sh and the train's claim: its own tree's receipt,
        or a patch receipt (always full exhaustive scope; patch receipts never satisfy require_exhaustive)."""
        if self.full_receipt(git("rev-parse", f"{sha}^{{tree}}", cwd=self.cwd), require_full_scope, require_exhaustive, tip=sha):
            return "receipt"
        if require_exhaustive:
            return None
        return self.patch_receipt(sha)

    def write_json(self, path, obj):
        tmp = path.with_name(f".{path.name}.{os.getpid()}.tmp")
        tmp.write_text(json.dumps(obj, indent=1) + "\n")
        os.replace(tmp, path)

    def enqueue(self, holder, sha, pid):
        sha = git("rev-parse", "--verify", f"{sha}^{{commit}}", cwd=self.cwd)
        tree = git("rev-parse", f"{sha}^{{tree}}", cwd=self.cwd)
        why = self.landable(sha)
        if why is None:
            raise SystemExit(f"land-train: no full-gate receipt for tree {tree} of {sha[:12]}; run the full gate first")
        log(f"{sha[:12]}: {why}")
        key = self.key_for(holder, sha, pid)
        (self.results / f"{key}.json").unlink(missing_ok=True)
        self.write_json(self.queue / f"{key}.json", {
            "key": key, "holder": holder, "sha": sha, "tree": tree,
            "pid": pid, "enqueued": time.time(), "worktree": str(self.cwd)
        })
        return key

    def withdraw(self, key):
        """True when KEY was still queued: no train can claim it after this returns."""
        try:
            (self.queue / f"{key}.json").unlink()
            return True
        except FileNotFoundError:
            return False

    def result(self, key):
        p = self.results / f"{key}.json"
        return json.loads(p.read_text()) if p.is_file() else None

    def resolve(self, entry, status, **extra):
        self.write_json(self.results / f"{entry['key']}.json", dict(extra, status=status, holder=entry["holder"], sha=entry["sha"], at=time.time(),
                                                                          enqueued=entry.get("enqueued")))
        self.resolved.add(entry["key"])
        (self.claimed / f"{entry['key']}.json").unlink(missing_ok=True)
        if status == "landed":
            log(f"{entry['holder']} {entry['sha'][:12]}: {self.describe(extra)}")
        else:
            log(f"{entry['holder']} {entry['sha'][:12]}: EJECTED: {extra['reason']}")

    @staticmethod
    def describe(done):
        if done.get("commit") is None:
            return f"nothing new to land ({done.get('note', '')}); main is {done['main'][:12]}"
        return f"landed as {done['commit'][:12]} (main {done['main'][:12]})"

    def recover(self, failed_own=None):
        for p in self.claimed.glob("*.json"):
            if (self.results / p.name).exists():
                p.unlink(missing_ok=True)
            elif p.stem == failed_own:
                log(f"dropping {p.stem}: its own train failed, and its land.sh reports that")
                p.unlink(missing_ok=True)
            else:
                log(f"re-queueing {p.stem}: claimed by a train that did not finish")
                os.replace(p, self.queue / p.name)
        now = time.time()
        for p in self.results.glob("*.json"):
            with contextlib.suppress(OSError, ValueError, KeyError):
                if now - json.loads(p.read_text())["at"] > RESULT_TTL_S:
                    p.unlink()

    def claim(self, own_key):
        entries = []
        for p in self.queue.glob("*.json"):
            try:
                e = json.loads(p.read_text())
            except (OSError, ValueError):
                log(f"skipping unreadable queue entry {p.name}")
                continue
            if not valid_entry(e) or e["key"] != p.stem:
                log(f"dropping malformed queue entry {p.name}")
                p.unlink(missing_ok=True)
                continue
            if e["key"] != own_key and not pid_alive(e["pid"]):
                log(f"dropping {e['key']}: its land.sh (pid {e['pid']}) is gone")
                p.unlink(missing_ok=True)
                continue
            entries.append(e)
        entries.sort(key=lambda e: e["enqueued"])
        own = [e for e in entries if e["key"] == own_key]
        picked = own + [e for e in entries if e["key"] != own_key][: MAX_TRAIN - len(own)]
        picked.sort(key=lambda e: e["enqueued"])
        claimed, ejected = [], []
        for e in picked:
            try:
                os.replace(self.queue / f"{e['key']}.json", self.claimed / f"{e['key']}.json")
            except FileNotFoundError:
                continue  # withdrawn between listing and claim
            r = git("rev-parse", "--verify", "-q", f"{e['sha']}^{{tree}}", cwd=self.cwd, check=False)
            if r.returncode != 0:
                self.resolve(e, "ejected", reason=f"commit {e['sha'][:12]} is not in this repository any more")
                continue
            if r.stdout.strip() != e["tree"] or self.landable(e["sha"]) is None:
                self.resolve(e, "ejected", reason=f"no full-gate receipt for tree {e['tree']} of {e['sha'][:12]}")
                ejected.append(e["sha"])
                continue
            claimed.append(e)
        # Ancestors first, whatever the queue order, so a descendant never lands an
        # ancestor's commits before the ancestor's own fate is known.
        def ancestors(e):
            return sum(git("merge-base", "--is-ancestor", o["sha"], e["sha"], cwd=self.cwd, check=False).returncode == 0
                       for o in claimed if o is not e and o["sha"] != e["sha"])
        # sorted(), not list.sort(): during an in-place sort CPython shows the list as
        # empty, so ancestors() would count nothing.
        claimed = sorted(claimed, key=lambda e: (ancestors(e), e["enqueued"]))
        return claimed, ejected

    # -- the train worktree ---------------------------------------------------------
    def prepare(self, base):
        if not (self.wt / ".git").is_file():
            # Only this script writes under fn64-land-train/, so a train worktree without its
            # .git file is a leftover of an interrupted add or a deleted registration.
            if self.wt.exists():
                shutil.rmtree(self.wt)
            # --force re-adds this one path if a deleted train worktree is still registered;
            # no repository-wide prune, which could drop other worktrees' registrations.
            git("worktree", "add", "-q", "--force", "--detach", str(self.wt), base, cwd=self.cwd)
        self.abort_rebase()
        self.checkout(base)

    def checkout(self, rev):
        """Detach the train worktree at rev with no tracked changes and no untracked files.
        Ignored files (the build cache) stay. A file a gate or a killed rebase left behind
        would otherwise ride into the next gate, or block a rebase that adds that path."""
        git("checkout", "-q", "--detach", "--force", rev, cwd=self.wt)
        git("reset", "-q", "--hard", rev, cwd=self.wt)
        git("clean", "-q", "-fd", cwd=self.wt)

    def abort_rebase(self):
        if Path(self.wt, git("rev-parse", "--git-path", "CHERRY_PICK_HEAD", cwd=self.wt)).exists() or \
                Path(self.wt, git("rev-parse", "--git-path", "sequencer", cwd=self.wt)).exists():
            if git("cherry-pick", "--abort", cwd=self.wt, check=False).returncode != 0:
                git("cherry-pick", "--quit", cwd=self.wt, check=False)
            shutil.rmtree(Path(self.wt, git("rev-parse", "--git-path", "sequencer", cwd=self.wt)), ignore_errors=True)
        for state in ("rebase-merge", "rebase-apply"):
            path = Path(self.wt, git("rev-parse", "--git-path", state, cwd=self.wt))
            if path.exists():
                # --abort resets the worktree and refuses when an untracked file is in the
                # way; --quit only drops the state, and checkout() then cleans up.
                if git("rebase", "--abort", cwd=self.wt, check=False).returncode != 0:
                    git("rebase", "--quit", cwd=self.wt, check=False)
                shutil.rmtree(path, ignore_errors=True)

    def gated(self, tip, receipts=True):
        tree = git("rev-parse", f"{tip}^{{tree}}", cwd=self.wt)
        if receipts and (self.full_receipt(tree, tip=tip) or self.train_receipt(tree, tip)):
            log(f"tip {tip[:12]}: tree {tree[:12]} already has a receipt; no gate")
            return True
        if tree in self.gate_memo:
            # One verdict per tree per run: under a flaky gate, bisect could otherwise pass
            # a prefix whose tree is identical to the failing tip and eject an entry whose
            # content it then pushes.
            return self.gate_memo[tree]
        self.checkpoint()
        self.checkout(tip)
        log(f"gating {tip[:12]} in {self.wt}: {self.gate}")
        ok = self.run_gate() == 0
        if ok and self.needs_flagship(tree, tip):
            ok = self.train_receipt(tree, tip)
        self.checkpoint()  # a gate stopped by our own signal did not fail
        self.gate_memo[tree] = ok
        if ok:
            (self.train_receipts / tree).touch()
        return ok

    def stack(self, entries, base, ejected_shas):
        """Put each entry on the running tip. Returns [(entry, tip)]; others are ejected.

        Only commits that never landed are replayed. landed.jsonl maps every original commit
        a train replayed to its copy (or "" when its change was already on main), and this
        pass adds its own picks, so a retry, a repeated or overlapping entry, or a lane that
        lands more work from its un-rebased branch never replays a landed commit. Patch-id
        matching alone misses a copy whose rebase dropped hunks main already had, and
        replaying the original would bring back what a later commit removed. Commits whose
        patch main already has (`git cherry`, as a plain rebase would skip, which keeps a
        landed-then-reverted change reverted) are skipped too."""
        tips, tip, self.pairs = [], base, {}
        copies = dict(self.landed_copies())
        for e in entries:
            self.checkpoint()  # never eject against a train that is being stopped
            sha = e["sha"]
            bad = [s for s in ejected_shas if git("merge-base", "--is-ancestor", s, sha, cwd=self.wt, check=False).returncode == 0
                   and git("merge-base", "--is-ancestor", s, base, cwd=self.wt, check=False).returncode != 0]
            if bad:
                self.resolve(e, "ejected", reason=f"contains {bad[0][:12]}, which this train ejected")
                ejected_shas.append(sha)
                continue
            merges = git("rev-list", "--merges", f"{tip}..{sha}", cwd=self.wt).split()
            if merges:
                self.resolve(e, "ejected", reason=f"merge commit {merges[0][:12]} in the train. Rebase linearly onto origin/main and land again")
                ejected_shas.append(sha)
                continue
            if git("merge-base", "--is-ancestor", tip, sha, cwd=self.wt, check=False).returncode == 0:
                # Record even fast-forwarded commits so main-watch can identify the lane.
                new, pairs = sha, [(c, c) for c in git("rev-list", "--reverse", f"{tip}..{sha}", cwd=self.wt).split()]
            else:
                commits = git("rev-list", "--reverse", f"{tip}..{sha}", cwd=self.wt).split()
                on_main = {line[2:] for line in git("cherry", tip, sha, cwd=self.wt).splitlines() if line.startswith("- ")}
                landed = lambda c: c in copies and (copies[c] == "" or git(
                    "merge-base", "--is-ancestor", copies[c], tip, cwd=self.wt, check=False).returncode == 0)
                self.checkout(tip)
                new, pairs, failed = tip, [(c, "") for c in commits if c in on_main and c not in copies], None
                for c in commits:
                    if c in on_main or landed(c):
                        continue
                    picked = self.pick(c)
                    if picked is None:
                        failed = c
                        break
                    pairs.append((c, "" if picked == new else picked))
                    new = picked
                if failed:
                    self.abort_rebase()
                    self.resolve(e, "ejected", reason=f"commit {failed[:12]} does not apply onto the train at {tip[:12]}; rebase it on origin/main and land again")
                    ejected_shas.append(sha)
                    continue
            # The exact step this train would push: a lane commit replayed onto main can undo what
            # main landed after the lane's copy was taken even when the lane's own diff does not
            # (a commit main already has is skipped, the next one restores the old text).
            why = self.undoes_main(tip, new, sha) if new != tip else None
            if why:
                self.abort_rebase()
                self.resolve(e, "ejected", reason=why)
                ejected_shas.append(sha)
                continue
            if new != sha and new != tip and self.needs_flagship(git("rev-parse", f"{sha}^{{tree}}", cwd=self.cwd), sha):
                self.flagship_policy().restack(sha, new)
            copies.update(pairs)
            self.pairs[e["key"]] = pairs
            # new == tip: nothing new (already on main or earlier in the train); it rides
            # with the prefix and is resolved only when that prefix lands.
            tip = new
            tips.append((e, tip))
        return tips

    def undoes_main(self, tip, new, sha):
        """The ejection reason when TIP -> NEW undoes recent main commits, else None. A check that
        cannot run ejects this entry alone and never stops the train."""
        try:
            found = revert_findings(self.wt, landing_commits(self.wt, tip, new), tip)
            return describe_reverts(self.wt, sha, found) if found else None
        except Stopped:
            raise
        except Exception as err:  # noqa: BLE001 -- one entry's odd history must not wedge every lane's landing
            return f"the revert check could not run on {sha[:12]}: {err}"

    def pick(self, commit):
        """Cherry-pick commit onto the train worktree's HEAD: the new HEAD, or None on a
        conflict. A pick that turns out empty (its change is already there) is dropped.
        Generated docs (GENERATED_DOCS) it touches are regenerated, conflicted or not: two
        clean edits to generated text can still merge into text no generator would write.
        A conflict in an append-only table (APPEND_TABLES) where both sides only added rows
        at its end keeps the tip's rows and appends the commit's after them."""
        hooks = ("-c", "core.hooksPath=/dev/null", "-c", "commit.gpgSign=false", "-c", "core.editor=true")
        before = git("rev-parse", "HEAD", cwd=self.wt)
        docs = self.generated_docs(before, f"{commit}^", commit)
        tables = {p: h for p, h in self.append_tables(before, f"{commit}^", commit).items() if p not in docs}
        r = git(*hooks, "cherry-pick", "--allow-empty-message", commit, cwd=self.wt, check=False)
        if r.returncode != 0:
            unmerged = git("diff", "--name-only", "--diff-filter=U", cwd=self.wt).splitlines()
            gen, tab = [p for p in unmerged if p in docs], [p for p in unmerged if p in tables]
            if len(gen) + len(tab) != len(unmerged) or (gen and not self.merge_generated(gen, docs)) \
                    or (tab and not self.merge_append_tables(commit, tab, tables)):
                return None
            nothing = git("diff", "--cached", "--quiet", cwd=self.wt, check=False).returncode == 0
            if not unmerged and not nothing:
                return None
            if nothing:
                git("cherry-pick", "--skip", cwd=self.wt, check=False)
            else:
                # GIT_EDITOR in the caller's environment (e.g. GIT_EDITOR=false in agent harnesses)
                # takes precedence over `-c core.editor=true`.
                git(*hooks, "cherry-pick", "--continue", cwd=self.wt, env=dict(os.environ, GIT_EDITOR="true"))
        picked = git("rev-parse", "HEAD", cwd=self.wt)
        if picked == before:
            return before  # dropped as empty: HEAD is not this pick's commit, so never amend it
        touched = [p for p in git("diff-tree", "--no-commit-id", "--name-only", "-r", commit, cwd=self.wt).splitlines()
                   if p in docs and git("ls-files", "--", p, cwd=self.wt)]  # a deleted doc stays deleted
        if touched:
            if not self.refresh_generated(commit, picked, touched, docs):
                git("reset", "-q", "--hard", picked, cwd=self.wt)
                return None
            if git("diff", "--cached", "--quiet", cwd=self.wt, check=False).returncode != 0:
                git(*hooks, "commit", "-q", "--amend", "--no-edit", "--allow-empty", "--allow-empty-message", cwd=self.wt)
            log(f"{commit[:12]}: regenerated {', '.join(touched)}")
        return git("rev-parse", "HEAD", cwd=self.wt)

    def generated_docs(self, *revs):
        """path -> (command, region) for docs GENERATED_DOCS lists identically at every rev
        (the train's tip, the commit's parent, the commit): a doc the commit or main
        started or stopped generating, or regenerates differently, is not ours to resolve."""
        maps = []
        for rev in revs:
            r = git("show", f"{rev}:{GENERATED_DOCS}", cwd=self.wt, check=False)
            if r.returncode != 0:
                return {}
            try:
                docs = {}
                for d in json.loads(r.stdout)["docs"]:
                    region = d["region"]
                    if not (region == "file" or (isinstance(region, dict) and set(region) == {"begin", "end"}
                                                 and all(isinstance(v, str) and v.strip() == v and v for v in region.values()))):
                        raise ValueError(f"bad region for {d['path']}")
                    if not (isinstance(d["command"], list) and d["command"] and all(isinstance(c, str) for c in d["command"])):
                        raise ValueError(f"bad command for {d['path']}")
                    docs[d["path"]] = (d["command"], region)
            except (ValueError, KeyError, TypeError) as err:
                raise RuntimeError(f"land-train: {GENERATED_DOCS} at {rev} is malformed ({err}); fix it on main") from err
            maps.append(docs)
        return {p: spec for p, spec in maps[0].items() if all(m.get(p) == spec for m in maps[1:])}

    @staticmethod
    def split_region(text, region):
        """(before, after): text outside the generated region, markers included; None when
        each marker is not a whole line exactly once, in order."""
        if region == "file":
            return "", ""
        lines = text.splitlines(keepends=True)
        at = lambda m: [i for i, line in enumerate(lines) if line.rstrip("\r\n") == m]
        b, e = at(region["begin"]), at(region["end"])
        if len(b) != 1 or len(e) != 1 or b[0] >= e[0]:
            return None
        return "".join(lines[:b[0] + 1]), "".join(lines[e[0]:])

    @classmethod
    def blank_region(cls, text, region):
        parts = cls.split_region(text, region)
        return None if parts is None else "".join(parts)

    def regular(self, path):
        """A tracked regular file (no symlink, no submodule) that resolves inside the worktree."""
        modes = {line.split()[0] for line in git("ls-files", "-s", "--", path, cwd=self.wt).splitlines()}
        inside = os.path.realpath(self.wt / path) == os.path.join(os.path.realpath(self.wt), path)
        return bool(modes) and modes <= {"100644", "100755"} and inside

    def merge_generated(self, unmerged, docs):
        """Merge conflicted generated docs with their generated regions emptied, so a hand
        edit outside the region is still merged, never dropped; pick() then regenerates them.
        False (the caller ejects) when any conflict is in another file, a side added or
        deleted the doc or moved its markers, or the text outside the region conflicts."""
        if any(p not in docs or not self.regular(p) for p in unmerged):
            return False
        with tempfile.TemporaryDirectory() as tmp:
            for p in unmerged:
                stages = []
                for n in (1, 2, 3):
                    # Bytes, not git()'s text mode: universal newlines would turn CRLF into LF.
                    r = subprocess.run(["git", "show", f":{n}:{p}"], cwd=self.wt, capture_output=True, pass_fds=_INHERIT)
                    if r.returncode < 0:
                        raise Stopped(-r.returncode)
                    text = self.blank_region(r.stdout.decode("utf-8", "surrogateescape"), docs[p][1]) if r.returncode == 0 else None
                    if text is None:
                        return False
                    stages.append(Path(tmp, str(n)))
                    stages[-1].write_bytes(text.encode("utf-8", "surrogateescape"))
                base, ours, theirs = stages
                merged = subprocess.run(["git", "merge-file", "-p", str(ours), str(base), str(theirs)],
                                        cwd=self.wt, capture_output=True, pass_fds=_INHERIT)
                if merged.returncode < 0:
                    raise Stopped(-merged.returncode)
                if merged.returncode != 0:
                    return False
                (self.wt / p).write_bytes(merged.stdout)
        git("add", "--", *unmerged, cwd=self.wt)
        return True

    def append_tables(self, *revs):
        """path -> heading for tables APPEND_TABLES lists identically at every rev, as
        generated_docs does for its map."""
        maps = []
        for rev in revs:
            r = git("show", f"{rev}:{APPEND_TABLES}", cwd=self.wt, check=False)
            if r.returncode != 0:
                return {}
            try:
                tables = {t["path"]: t["heading"] for t in json.loads(r.stdout)["tables"]}
                if not all(isinstance(h, str) and h.startswith("#") and h.strip() == h for h in tables.values()):
                    raise ValueError("a heading is not a markdown heading line")
            except (ValueError, KeyError, TypeError) as err:
                raise RuntimeError(f"land-train: {APPEND_TABLES} at {rev} is malformed ({err}); fix it on main") from err
            maps.append(tables)
        return {p: h for p, h in maps[0].items() if all(m.get(p) == h for m in maps[1:])}

    @staticmethod
    def split_table(text, heading):
        """(before, rows, after): the first markdown table under heading, which must be a whole
        line exactly once, with no other heading between it and the table. rows keep their
        line endings and include the header and separator. None when not found."""
        lines = text.splitlines(keepends=True)
        at = [i for i, line in enumerate(lines) if line.rstrip("\r\n") == heading]
        if len(at) != 1:
            return None
        s = at[0] + 1
        while s < len(lines) and not lines[s].startswith("|"):
            if lines[s].startswith("#"):
                return None
            s += 1
        e = s
        while e < len(lines) and lines[e].startswith("|"):
            e += 1
        if e - s < 2 or not lines[e - 1].endswith("\n"):
            return None
        return "".join(lines[:s]), lines[s:e], "".join(lines[e:])

    def merge_append_tables(self, commit, unmerged, tables):
        """Resolve conflicted append-only tables: when the tip's and the commit's tables both
        start with the merge base's rows unchanged, the result is the tip's rows, then the
        commit's added rows that the tip does not already hold, in the commit's order. Text
        outside the table merges as usual. False (the caller ejects) when a side edited,
        removed or reordered an existing row, a side added or deleted the file, the table is
        not found once, or the text outside it conflicts. No row of either side is dropped."""
        if not all(self.regular(p) for p in unmerged):
            return False
        hole = f"fn64-land-train append table {secrets.token_hex(8)}\n"
        with tempfile.TemporaryDirectory() as tmp:
            for p in unmerged:
                parts = []
                for n in (1, 2, 3):
                    r = subprocess.run(["git", "show", f":{n}:{p}"], cwd=self.wt, capture_output=True, pass_fds=_INHERIT)
                    if r.returncode < 0:
                        raise Stopped(-r.returncode)
                    split = self.split_table(r.stdout.decode("utf-8", "surrogateescape"), tables[p]) if r.returncode == 0 else None
                    if split is None:
                        return False
                    parts.append(split)
                (_, base, _), (_, ours, _), (_, theirs, _) = parts
                if ours[:len(base)] != base or theirs[:len(base)] != base:
                    return False
                added = [row for row in theirs[len(base):] if row not in ours]
                files = []
                for n, (before, _, after) in enumerate(parts):
                    files.append(Path(tmp, str(n)))
                    files[-1].write_bytes((before + hole + after).encode("utf-8", "surrogateescape"))
                merged = subprocess.run(["git", "merge-file", "-p", str(files[1]), str(files[0]), str(files[2])],
                                        cwd=self.wt, capture_output=True, pass_fds=_INHERIT)
                if merged.returncode < 0:
                    raise Stopped(-merged.returncode)
                text = merged.stdout.decode("utf-8", "surrogateescape")
                if merged.returncode != 0 or text.count(hole) != 1:
                    return False
                (self.wt / p).write_bytes(text.replace(hole, "".join(ours + added)).encode("utf-8", "surrogateescape"))
                log(f"{commit[:12]}: {p}: appended {len(added)} row(s) under {tables[p]!r} after the train's {len(ours) - len(base)}")
        git("add", "--", *unmerged, cwd=self.wt)
        return True

    def refresh_generated(self, commit, picked, paths, docs):
        """Rerun the generators for paths and stage what they write. False when one fails,
        moves HEAD or the index, writes anything but those paths, or changes a doc's text
        outside its generated region (byte for byte)."""
        if not all(self.regular(p) for p in paths):
            log(f"{commit[:12]}: a generated doc is not a regular file in the worktree")
            return False
        read = lambda p: (self.wt / p).read_bytes().decode("utf-8", "surrogateescape")
        outside = {p: self.split_region(read(p), docs[p][1]) for p in paths}
        if None in outside.values():
            return False
        for command in dict.fromkeys(tuple(docs[p][0]) for p in paths):
            r = subprocess.run(list(command), cwd=self.wt, capture_output=True, text=True, pass_fds=_INHERIT, timeout=600)
            if r.returncode < 0:
                raise Stopped(-r.returncode)
            if r.returncode != 0:
                log(f"{commit[:12]}: generator {' '.join(command)} failed: {r.stderr.strip()[-500:]}")
                return False
        if git("rev-parse", "HEAD", cwd=self.wt) != picked or git("diff", "--cached", "--quiet", cwd=self.wt, check=False).returncode != 0:
            log(f"{commit[:12]}: a generator moved HEAD or staged changes")
            return False
        touched = set(git("diff", "--name-only", cwd=self.wt).splitlines())
        stray = git("ls-files", "--others", "--exclude-standard", cwd=self.wt).splitlines()
        if stray or not touched <= set(paths):
            log(f"{commit[:12]}: generators wrote outside their docs: {sorted(touched - set(paths)) + stray}")
            return False
        if not all(self.regular(p) and self.split_region(read(p), docs[p][1]) == outside[p] for p in paths):
            log(f"{commit[:12]}: a generator changed text outside its generated region")
            return False
        git("add", "--", *paths, cwd=self.wt)
        return True

    def landed_copies(self):
        """original commit -> landed copy ("" = its change was already on main). Written only
        by this script, after a confirmed push, and never pruned."""
        copies = {}
        with contextlib.suppress(OSError):
            for line in self.landed_log.read_text().splitlines():
                with contextlib.suppress(ValueError, KeyError, TypeError):
                    r = json.loads(line)
                    if re.fullmatch(r"[0-9a-f]{40,64}", r["orig"]) and re.fullmatch(r"([0-9a-f]{40,64})?", r["copy"]):
                        copies[r["orig"]] = r["copy"]
        return copies

    def log_landed(self, entries):
        """ENTRIES: (entry, [(orig, copy)...]). holder and key let main-watch.py name the lane
        of a landed copy after its result has expired."""
        recs = [{"orig": o, "copy": c, "holder": e["holder"], "key": e["key"]} for e, pairs in entries for o, c in pairs]
        if recs:
            with open(self.landed_log, "a") as f:
                f.write("".join(json.dumps(r) + "\n" for r in recs))
                f.flush()
                os.fsync(f.fileno())

    def fetch_main(self):
        # Explicit refspec: a single-branch clone's default would not update origin/main.
        # No FETCH_HEAD: that file belongs to whichever checkout runs this.
        git("fetch", "-q", "--no-write-fetch-head", "origin", "+refs/heads/main:refs/remotes/origin/main", cwd=self.cwd,
            timeout=FETCH_TIMEOUT_S)
        return git("rev-parse", "refs/remotes/origin/main", cwd=self.cwd)

    def on_main(self, commit, main):
        return git("merge-base", "--is-ancestor", commit, main, cwd=self.cwd, check=False).returncode == 0

    def record_landed(self, pushed, base, tip):
        self.log_landed([(e, self.pairs.get(e["key"], [])) for e, _ in pushed])
        prev = base
        for e, landed in pushed:
            if landed == prev:
                self.resolve(e, "landed", main=tip, commit=None, note="every change in it was already on main or earlier in this train")
            else:
                self.resolve(e, "landed", main=tip, commit=landed)
            prev = landed
        self.inflight.unlink(missing_ok=True)

    def reconcile_inflight(self):
        """A train killed between its push and its results left inflight.json. If main took
        that push, record its entries as landed now, so no later train replays them."""
        try:
            rec = json.loads(self.inflight.read_text())
        except FileNotFoundError:
            return
        except (OSError, ValueError) as err:
            raise RuntimeError(f"land-train: cannot read {self.inflight} ({err}); check origin/main against it, then delete it")
        if not (isinstance(rec, dict) and isinstance(rec.get("tip"), str) and isinstance(rec.get("entries"), list)):
            raise RuntimeError(f"land-train: {self.inflight} is malformed; check origin/main against it, then delete it")
        if self.on_main(rec["tip"], self.fetch_main()):
            log(f"an earlier train pushed {rec['tip'][:12]} without recording it; recording its entries as landed")
            self.log_landed([(e, [tuple(pair) for pair in e.get("pairs", [])]) for e in rec["entries"]])
            prev = rec["base"]
            for e in rec["entries"]:
                if self.result(e["key"]) is None:
                    self.resolve(e, "landed", main=rec["tip"], commit=None if e["landed"] == prev else e["landed"],
                                 note="recorded after the train that pushed it was stopped")
                (self.queue / f"{e['key']}.json").unlink(missing_ok=True)
                prev = e["landed"]
        elif time.time() - rec.get("at", 0) < UNCONFIRMED_PUSH_S:
            raise RuntimeError(f"land-train: an earlier train's push of {rec['tip'][:12]} failed without a clear rejection and "
                               f"main does not show it yet; trains wait {UNCONFIRMED_PUSH_S}s for it to appear (or check "
                               f"origin/main and delete {self.inflight})")
        self.inflight.unlink(missing_ok=True)

    def evict_worktree(self):
        """Kill any process still working in the train worktree. The lock covers the gate and
        git; a step that closed the inherited descriptor (gate-timings.py runs steps with
        subprocess.run) and survived a runner killed outright is found by its cwd. Each kill
        first reads that process's cwd again, so a recycled pid or a process that has left
        is skipped. Scans repeat until one finds nothing, so a leftover that forks during a
        scan is caught by the next. The earlier gate's group members outside the worktree
        are reported, never killed."""
        if shutil.which("lsof") is None:
            raise RuntimeError("land-train: lsof is needed to clear the train worktree of an earlier train's processes")
        if self.wt.is_symlink() or self.root.is_symlink():
            raise RuntimeError(f"land-train: {self.wt} or its parent is a symlink; killing nothing in what it points to")
        if not self.wt.exists():
            self.gate_record.unlink(missing_ok=True)
            return
        root = self.evict_root()
        killed = set()
        for _ in range(EVICT_ROUNDS):
            pids = [p for p in self.squatters() if self.pid_alive(p)]
            if not pids:
                self.report_gate_leftovers()  # before gate.json goes, on this last snapshot
                self.gate_record.unlink(missing_ok=True)
                return
            if len(pids) > EVICT_MAX:
                raise RuntimeError(f"land-train: {len(pids)} processes matched as left in the train worktree, over "
                                   f"the cap of {EVICT_MAX}; killing none, since a match this wide is a bug. "
                                   f"First: {sorted(pids)[:12]}")
            sent, skipped, unread = [], [], []
            for pid in pids:
                # Nothing between this check and the kill: the window for the pid to leave the
                # worktree or be reused is as short as two calls (no pidfd to close it on macOS).
                now = self.cwd_of(pid)
                if not contained(now, root):
                    (unread if now is None else skipped).append(pid)
                    continue
                try:
                    self.kill_pid(pid)
                except ProcessLookupError:
                    continue
                except PermissionError:
                    raise RuntimeError(f"land-train: pid {pid} works in the train worktree and cannot be killed "
                                       f"(permission denied); stop it by hand") from None
                sent.append(pid)
            for pid in sent:
                if pid not in killed:
                    log(f"killed pid {pid}, left working in the train worktree by an earlier train")
                killed.add(pid)
            if skipped:
                log(f"not killing {skipped}: no longer working in the train worktree")
            if unread:
                log(f"not killing {unread}: their cwd could not be read again just before the kill")
            deadline = time.monotonic() + 5
            while any(self.pid_alive(p) for p in sent) and time.monotonic() < deadline:
                time.sleep(0.05)
        raise RuntimeError(f"land-train: processes keep appearing in the train worktree after {EVICT_ROUNDS} sweeps: {sorted(killed)}")

    def evict_root(self):
        """The kill boundary: the worktree path through its resolved grandparent (the git
        common dir) and its two literal names, never through what they may now link to."""
        return os.path.join(os.path.realpath(self.wt.parent.parent), self.wt.parent.name, self.wt.name)

    def squatters(self):
        """This user's processes working in the train worktree. Never pid 1, this process, its
        ancestors or its own process group."""
        table = self.process_table()
        by_pid = {p.pid: p for p in table}
        protected, pid = {1, os.getpid()}, os.getppid()
        while pid > 1 and pid not in protected:
            protected.add(pid)
            pid = by_pid[pid].ppid if pid in by_pid else 1
        own_group, uid, root = os.getpgrp(), os.getuid(), self.evict_root()
        return [p.pid for p in table
                if p.pid not in protected and p.pgid != own_group and p.uid == uid and inside(p.cwd, root)]

    def report_gate_leftovers(self):
        """A runner killed outright leaves gate.json naming its gate's group. Members working
        outside the worktree are left alone: that group id may since belong to anyone."""
        try:
            pgid = int(json.loads(self.gate_record.read_text())["pgid"])
        except (OSError, ValueError, KeyError, TypeError):
            return
        root = self.evict_root()
        members = [p for p in self.process_table() if p.pgid == pgid and not inside(p.cwd, root)]
        unknown = sorted(p.pid for p in members if p.cwd is None)
        outside = sorted(p.pid for p in members if p.cwd is not None)
        if outside:
            log(f"not killing {outside}: in the process group gate.json names, but not in the train "
                f"worktree; stop them by hand if they are an earlier gate's")
        if unknown:
            log(f"not killing {unknown}: in the process group gate.json names, cwd unreadable; stop them by "
                f"hand if they are an earlier gate's")

    def push(self, tip):
        r = git("push", "-q", "origin", f"{tip}:refs/heads/main", cwd=self.wt, check=False)
        self.push_err = r.stderr
        if r.returncode != 0:
            log(f"push of {tip[:12]} refused: {r.stderr.strip()}")
        return r.returncode == 0

    def land(self, entries, ejected_shas):
        failed_pushes = 0
        while entries:
            self.checkpoint()
            base = self.fetch_main()
            self.gate = self.fixed_gate or FAST_GATE
            self.prepare(base)
            tips = self.stack(entries, base, ejected_shas)
            if not tips:
                return
            log(f"train of {len(tips)} on main {base[:12]}: " + ", ".join(e["holder"] for e, _ in tips))
            if self.gated(tips[-1][1]):
                good, rest = len(tips), []
            else:
                lo, hi = -1, len(tips) - 1
                while hi - lo > 1:
                    mid = (lo + hi) // 2
                    if self.gated(tips[mid][1]):
                        lo = mid
                    else:
                        hi = mid
                if hi == 0 and not self.gated(base, receipts=False):
                    # Bisect only ever proved prefixes bad; an empty prefix is main itself. A
                    # receipt for main's tree proves a pass in another worktree, not in this one.
                    raise RuntimeError(f"main {base[:12]} itself fails `{self.gate}` in the train worktree; nothing was ejected. Fix main, then land again")
                culprit = tips[hi][0]
                above = f" on top of {', '.join(e['holder'] for e, _ in tips[:hi])}" if hi else ""
                self.resolve(culprit, "ejected", reason=f"`{self.gate}` failed with this commit{above} on main {base[:12]} (the prefix without it passed); the train runner's landing log has the gate output")
                ejected_shas.append(culprit["sha"])
                good, rest = lo + 1, [e for e, _ in tips[hi + 1:]]
            if good:
                tip = tips[good - 1][1]
                self.checkpoint()
                # runtime gate
                if self.fixed_gate is None:
                    self.checkout(base)
                    gate = runpy.run_path(str(self.wt / "scripts/runtime_main.py"))
                    good = gate["covered_prefix"](self, base, tips, good, rest, ejected_shas)
                    if not good:
                        entries = rest
                        continue
                    tip = tips[good - 1][1]
                # runtime gate
                tree = git("rev-parse", f"{tip}^{{tree}}", cwd=self.wt)
                if self.needs_flagship(tree, tip) and not (self.full_receipt(tree, tip=tip) or self.train_receipt(tree, tip)):
                    raise RuntimeError("missing or expired flagship evidence at push")
                self.write_json(self.inflight, {"tip": tip, "base": base, "at": time.time(), "entries": [
                    dict(e, landed=landed, pairs=self.pairs.get(e["key"], [])) for e, landed in tips[:good]]})
                self.push_err = ""
                pushed = self.push(tip)
                if not pushed and self.on_main(tip, self.fetch_main()):
                    log(f"push of {tip[:12]} reported a failure, but main has it")
                    pushed = True  # the remote took it and the acknowledgement was lost
                if not pushed and not any(m in self.push_err for m in REJECTED):
                    # Not a clear rejection: the remote may yet show it. inflight.json stays,
                    # and the next train records it or waits for it (reconcile_inflight).
                    raise RuntimeError(f"push of {tip[:12]} failed without a clear rejection: {self.push_err.strip()}")
                if not pushed:
                    self.inflight.unlink(missing_ok=True)
                    failed_pushes += 1
                    if failed_pushes > PUSH_RETRIES:
                        raise RuntimeError("main kept moving under the train; the other entries go back to the queue")
                    entries = [e for e, _ in tips if e["key"] not in self.resolved]  # tips holds `rest` too
                    continue
                self.record_landed(tips[:good], base, tip)
            entries = rest

    def progress(self):
        """Anything that moves while trains make progress: queue, claims, results, the
        current gate, and who holds ship-lock."""
        listing = lambda d: tuple(sorted(os.listdir(d)))
        try:
            gate = self.gate_record.stat().st_mtime_ns
        except OSError:
            gate = None
        return listing(self.queue), listing(self.claimed), listing(self.results), gate

    def lock_owner(self, node, ship_lock, repo):
        """ship-lock's current owner (holder, pid), or None when unknown or unlocked."""
        r = subprocess.run([node, ship_lock, "status", "--repo", repo], capture_output=True, text=True)
        try:
            owner = json.loads(r.stdout).get("owner") or {}
            return owner.get("holder"), owner.get("pid"), owner.get("ticket")
        except (ValueError, AttributeError):
            return None

    def lock_run(self, key, ship_lock, repo, holder, node="node", poll_s=LOCK_POLL_S, stall_s=STALL_S, signals=True):
        """Wait for ship-lock, then run the train (run-main). While waiting, stop as soon as
        another holder's train has resolved KEY (0; `finish` reports it), and give up only
        when nothing has moved for stall_s (124), not after a fixed wait: a deep queue of
        short trains is progress. Never stops the wait once this land.sh holds the lock, so
        a train it runs is never cut short by its own entry being resolved."""
        child = subprocess.Popen([node, ship_lock, "exec", "--repo", repo, "--holder", holder,
                                  "--wait-sec", str(LOCK_WAIT_CAP_S), "--ttl-sec", "1800", "--",
                                  sys.executable, os.path.abspath(__file__), "run-main", "--key", key])
        stopped = []

        def forward(signum, _frame):
            stopped.append(signum)
            with contextlib.suppress(ProcessLookupError):
                child.send_signal(signum)
        for sig in (signal.SIGINT, signal.SIGTERM) if signals else ():
            signal.signal(sig, forward)

        def give_up(rc, why):
            # Cancel only while holding the attempt lock: run-main takes it before anything
            # else and keeps it for the whole train, so holding it here proves no train of
            # this child's has started (a status read alone can be stale: the lock can pass
            # to this child between the read and the terminate). If run-main has it, keep
            # waiting; the train it runs reports for itself.
            fd = os.open(self.attempt_path(key), os.O_CREAT | os.O_RDWR, 0o600)
            try:
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    return None
                log(why)
                child.terminate()  # still waiting: ship-lock drops a dead waiter from its queue
                child.wait()
                return rc
            finally:
                os.close(fd)

        last, moved = None, time.monotonic()
        while True:
            try:
                rc = child.wait(timeout=poll_s)
                return 128 + stopped[0] if stopped else rc
            except subprocess.TimeoutExpired:
                pass
            if stopped:
                continue
            owner = self.lock_owner(node, ship_lock, repo)
            mine = owner is not None and owner[0] == holder and owner[1] == child.pid
            now = (self.progress(), owner)
            if now != last:
                last, moved = now, time.monotonic()
            if mine or owner is None:
                continue  # holding it (or cannot tell): never cut a running train short
            rc = None
            if self.result(key) is not None:
                rc = give_up(0, f"{key}: another holder's train resolved it; leaving the lock queue")
            elif time.monotonic() - moved > stall_s:
                rc = give_up(124, f"{key}: no train progress for {stall_s:.0f} s; giving up the lock wait")
            if rc is not None:
                return rc

    def attempt_path(self, key):
        d = self.root / "attempts"
        d.mkdir(exist_ok=True)
        return d / f"{key}.lock"

    def run_main(self, key):
        """Exec `run` with origin/main's land-train.py. This checkout's copy may be the
        holder's unlanded change, and the train judges every lane's queued entry, so only
        landed train code may run it. exec keeps this pid, so ship-lock's signals still
        reach the runner."""
        # The attempt lock, held through exec for the whole train: lock-run cancels a wait
        # only while it holds this, so it can never stop a train that has started.
        fd = os.open(self.attempt_path(key), os.O_CREAT | os.O_RDWR, 0o600)
        fcntl.flock(fd, fcntl.LOCK_EX)
        os.set_inheritable(fd, True)
        if self.result(key) is not None:
            log(f"{key} was resolved while this land.sh waited; no train to run")
            raise SystemExit(0)
        git("fetch", "-q", "--no-write-fetch-head", "origin", "+refs/heads/main:refs/remotes/origin/main", cwd=self.cwd,
            timeout=FETCH_TIMEOUT_S)
        # The full ref: a local branch named origin/main would win a bare `origin/main`.
        main = git("rev-parse", "--verify", "refs/remotes/origin/main^{commit}", cwd=self.cwd)
        r = git("show", f"{main}:{RUNNER_PATH}", cwd=self.cwd, check=False)
        if r.returncode != 0:
            raise SystemExit(f"land-train: origin/main {main[:12]} has no {RUNNER_PATH}: {r.stderr.strip()}")
        # Named by content and never rewritten, so another land.sh writing its runner can
        # never change the file this one is about to exec.
        runner = self.root / f"runner-{hashlib.sha256(r.stdout.encode()).hexdigest()[:20]}.py"
        if not runner.exists():
            tmp = self.root / f".runner.{os.getpid()}.tmp"
            tmp.write_text(r.stdout)
            os.replace(tmp, runner)
        os.utime(runner)
        for old in self.root.glob("runner-*.py"):
            with contextlib.suppress(OSError):
                if old != runner and time.time() - old.stat().st_mtime > 86400:
                    old.unlink()
        log(f"running the train with {RUNNER_PATH} from origin/main {main[:12]}")
        sys.stdout.flush()
        sys.stderr.flush()
        os.execv(sys.executable, [sys.executable, str(runner), "run", "--key", key])

    def run(self, key):
        if self.result(key) is not None:
            return 0
        fd = self.lock_worktree()
        try:
            self.reconcile_inflight()
            self.evict_worktree()
            self.recover()
            try:
                self.land(*self.claim(key))
            except BaseException:
                self.recover(failed_own=key)  # the others go back to the queue
                raise
            self.recover()
        finally:
            self.unlock_worktree(fd)
        self.checkpoint()  # a stop during the last push: the result stands, the exit says stopped
        if self.result(key) is None:
            raise SystemExit(f"land-train: this train did not resolve {key}; it is queued again")
        return 0

    def state(self, key):
        """(code, message): 0 landed, 1 ejected, 2 no result and not claimed, 3 claimed by a
        running train. A train writes the result before it drops the claim, so the result is
        read again after a missing claim."""
        done = self.result(key)
        if done is None:
            if (self.claimed / f"{key}.json").exists():
                return 3, f"land: {key} is in a train that is still running"
            done = self.result(key)
        if done is None:
            return 2, f"land: {key} has no merge-train result"
        if done["status"] == "landed":
            return 0, f"land: {done['sha'][:12]} {self.describe(done)}"
        return 1, f"land: {done['holder']} {done['sha'][:12]} was ejected from the merge train: {done['reason']}"

    def status(self, key):
        code, msg = self.state(key)
        print(msg, file=sys.stdout if code == 0 else sys.stderr)
        return code

    def finish(self, key, lock_rc, poll_s=5.0, limit_s=7200.0):
        """land.sh after its lock: report KEY's result. A train that claimed KEY (this
        land.sh lost its lock wait, say) may yet land it, so wait for that train. With no
        result and no claim, withdraw KEY so no later train can take it; if a train claimed
        it, or put it back in the queue, first, keep waiting. A train can still claim it
        in the instant between the last look and the return; that, like a stop mid-push,
        can only turn a landing into a reported failure, never the reverse (see the
        module docstring)."""
        started = time.monotonic()
        while True:
            code, msg = self.state(key)
            if code == 2:
                if not self.withdraw(key):
                    code, msg = self.state(key)
                    if code == 2 and (self.queue / f"{key}.json").exists():
                        continue  # a failed train put it back between the two looks
            if code == 3:
                if time.monotonic() - started > limit_s:
                    print(f"land: {key} is still claimed by a train after {limit_s:.0f}s; check origin/main before landing again", file=sys.stderr)
                    return 1
                time.sleep(poll_s)
                continue
            if code == 2:
                print(f"{msg}; ship-lock or the train failed (exit {lock_rc}) before it had one. A train "
                      "stopped mid-push may still have put it on main; landing again is safe", file=sys.stderr)
                return lock_rc or 1
            print(msg, file=sys.stdout if code == 0 else sys.stderr)
            return code


# -- self-test ------------------------------------------------------------------
@contextlib.contextmanager
def quiet():
    """Silence fd 1/2 for this process and its children."""
    sys.stdout.flush(); sys.stderr.flush()
    saved = (os.dup(1), os.dup(2))
    with open(os.devnull, "w") as null:
        os.dup2(null.fileno(), 1); os.dup2(null.fileno(), 2)
        try:
            yield
        finally:
            sys.stdout.flush(); sys.stderr.flush()
            os.dup2(saved[0], 1); os.dup2(saved[1], 2)
            os.close(saved[0]); os.close(saved[1])


def evict_guard_test():
    """Eviction's guards, on a fake process table and a kill that only records. Never the
    live table: a broken match there kills every process of the user. Killed: this user's
    processes in the worktree after realpath. Never: pid 1, this process, its ancestors, its
    own group, another user, a path that only shares a prefix."""
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        subprocess.run(["git", "init", "-q", str(tmp / "repo")], check=True)
        fw = tmp / "fake-root" / "worktree"
        (fw / "sub").mkdir(parents=True)
        (tmp / "fake-root" / "worktree2").mkdir()
        os.symlink(fw / "sub", tmp / "into-fake-wt")
        fk = Train(tmp / "repo")
        fk.root, fk.wt, fk.gate_record = fw.parent, fw, tmp / "fake-gate.json"
        me, parent, grp, uid, fr = os.getpid(), os.getppid(), os.getpgrp(), os.getuid(), str(fw)

        def fake(rows, moved=None):
            """MOVED: pid -> the cwd it has by the time it is about to be killed."""
            live, killed, moved = {r.pid: r for r in rows}, [], moved or {}

            def kill(pid):
                killed.append(pid)
                live.pop(pid, None)
            fk.process_table, fk.kill_pid, fk.pid_alive = (lambda: list(live.values())), kill, (lambda pid: pid in live)
            fk.cwd_of = lambda pid: moved.get(pid, live[pid].cwd if pid in live else None)
            return killed

        def refuses():
            try:
                with quiet():
                    fk.evict_worktree()
            except RuntimeError as err:
                return "killing none" in str(err)
            return False

        # Each protected row fails one guard only (pid 1 and this process given this user and
        # another group), so each guard is tested alone.
        killed = fake([Proc(1, 0, 1, uid, fr), Proc(me, parent, 7010, uid, fr), Proc(parent, 7001, 7001, uid, fr),
                       Proc(7001, 1, 7001, uid, fr), Proc(7002, 1, grp, uid, fr), Proc(7009, 1, 7009, uid + 1, fr),
                       Proc(7003, 1, 7003, uid, fr), Proc(7004, 1, 7004, uid, fr + "/sub"),
                       Proc(7005, 1, 7005, uid, str(tmp / "into-fake-wt")), Proc(7006, 1, 7006, uid, str(tmp / "fake-root" / "worktree2")),
                       Proc(7007, 1, 7007, uid, "/"), Proc(7008, 1, 7008, uid, None)])
        with quiet():
            fk.evict_worktree()
        assert sorted(killed) == [7003, 7004, 7005], killed
        # The cap: EVICT_MAX matches are killed; one more and none is.
        killed = fake([Proc(7100 + i, 1, 7100 + i, uid, fr) for i in range(EVICT_MAX)])
        with quiet():
            fk.evict_worktree()
        assert len(killed) == EVICT_MAX
        killed = fake([Proc(7100 + i, 1, 7100 + i, uid, fr) for i in range(EVICT_MAX + 1)])
        assert refuses() and killed == []
        # The inverted match (it once SIGKILLed every process of the user) refuses over the cap,
        # and under it the check before each kill stops it: nothing outside is killed.
        real_inside = inside
        globals()["inside"] = lambda path, root: not real_inside(path, root)
        try:
            killed = fake([Proc(7500 + i, 1, 7500 + i, uid, "/") for i in range(300)] + [Proc(7900, 1, 7900, uid, fr)])
            assert refuses() and killed == []
            killed = fake([Proc(7500 + i, 1, 7500 + i, uid, "/") for i in range(5)] + [Proc(7900, 1, 7900, uid, fr)])
            with quiet():
                try:
                    fk.evict_worktree()
                except RuntimeError:
                    pass  # the outsiders never leave, so the sweep gives up loudly
            assert killed == [], killed
        finally:
            globals()["inside"] = real_inside
        # A pid whose cwd has changed by the time of the kill (it left, or the pid was reused
        # by another process) is not killed.
        killed = fake([Proc(7300, 1, 7300, uid, fr), Proc(7301, 1, 7301, uid, fr)], moved={7300: "/"})
        with quiet():
            try:
                fk.evict_worktree()
            except RuntimeError:
                pass
        assert killed == [7301], killed
        # A train worktree, or its parent, replaced by a symlink (dangling too) is refused: its
        # target is not the train's.
        other = tmp / "elsewhere"
        (other / "worktree").mkdir(parents=True)
        os.symlink(other, tmp / "root-link")
        os.symlink(other / "worktree", tmp / "wt-link")
        os.symlink(tmp / "nowhere", tmp / "wt-dangling")
        saved_root = fk.root
        for wt, root in ((tmp / "wt-link", tmp), (tmp / "root-link" / "worktree", tmp / "root-link"), (tmp / "wt-dangling", tmp)):
            killed = fake([Proc(7400, 1, 7400, uid, str(other / "worktree"))])
            fk.wt, fk.root = wt, root
            try:
                with quiet():
                    fk.evict_worktree()
                raise AssertionError(f"evicted through symlinked {wt}")
            except RuntimeError as err:
                assert "symlink" in str(err), err
            assert killed == [], (wt, killed)
        fk.wt, fk.root = fw, saved_root
        # A worktree swapped for a symlink after the symlink check does not move the boundary:
        # a process in the link's target is not killed.
        swap_dir = tmp / "swap-root"
        (swap_dir / "worktree").mkdir(parents=True)
        (other / "x").mkdir()
        fk.root, fk.wt = swap_dir, swap_dir / "worktree"
        killed = fake([Proc(7800, 1, 7800, uid, str(other / "x"))])
        table = fk.process_table

        def swapped():
            if not (swap_dir / "worktree").is_symlink():
                (swap_dir / "worktree").rmdir()
                os.symlink(other, swap_dir / "worktree")
            return table()
        fk.process_table = swapped
        with quiet():
            fk.evict_worktree()
        assert killed == [], killed
        fk.wt, fk.root = fw, saved_root
        # A leftover that cannot be signalled fails the eviction at once, naming it.
        killed = fake([Proc(7700, 1, 7700, uid, fr)])

        def denied(pid):
            raise PermissionError(pid)
        fk.kill_pid = denied
        try:
            with quiet():
                fk.evict_worktree()
            raise AssertionError("an unkillable leftover was passed over")
        except RuntimeError as err:
            assert "permission denied" in str(err) and "7700" in str(err), err
        # Members of the group gate.json names are killed only by the cwd rule: outside the
        # worktree they are reported and left alone, since that group id may be anyone's now.
        killed = fake([Proc(7600, 1, 7650, uid, "/"), Proc(7601, 1, 7650, uid, fr)])
        fk.gate_record.write_text(json.dumps({"pgid": 7650, "started": "0"}))
        with quiet():
            fk.evict_worktree()
        assert killed == [7601], killed


def check_map():
    """GENERATED_DOCS and APPEND_TABLES match the tree: each listed doc, marker, generator and
    table exists. Cheap, and two lanes can break it together, so --fast runs it on the train's tip."""
    repo = Path(__file__).resolve().parent.parent
    for t in json.loads((repo / APPEND_TABLES).read_text())["tables"]:
        doc = repo / t["path"]
        assert doc.is_file(), f"{APPEND_TABLES}: {t['path']} does not exist"
        assert Train.split_table(doc.read_text(), t["heading"]) is not None, f"{APPEND_TABLES}: no table under {t['heading']!r} in {t['path']}"
    for d in json.loads((repo / GENERATED_DOCS).read_text())["docs"]:
        doc = repo / d["path"]
        assert doc.is_file(), f"{GENERATED_DOCS}: {d['path']} does not exist"
        assert Train.blank_region(doc.read_text(), d["region"]) is not None, f"{GENERATED_DOCS}: markers of {d['path']} not found once each"
        assert (repo / d["command"][1]).is_file(), f"{GENERATED_DOCS}: generator {d['command'][1]} does not exist"
    print(f"land-train: {GENERATED_DOCS} and {APPEND_TABLES} match the tree")
    return 0


def revert_guard_self_test(tmp):
    """revert_findings on a scratch repository. Found: a stale copy, a stale hunk, an exact
    restore across two edits of one line, a restored `-- ` line, a non-ASCII path. Not found: a
    rewrite, a deletion of added lines, a change main reverted itself, repeated context, an
    announced or Allow-Revert revert (and older commits with the same patch), binaries, gitlinks."""
    repo = Path(tmp) / "revert-guard"
    repo.mkdir()
    run = lambda *a: git(*a, cwd=repo)
    commit = lambda msg: (run("add", "-A"), run("commit", "-qm", msg), run("rev-parse", "HEAD"))[2]
    run("init", "-q", "-b", "main")
    f = repo / "f.txt"
    f.write_text("".join(f"line {i} of the shared file\n" for i in range(1, 21)))
    (repo / "g.txt").write_text("g\n")
    (repo / "blob.bin").write_bytes(bytes(range(256)))
    commit("a")
    old_f = f.read_text()
    f.write_text(old_f.replace("line 5 of the shared file", "line 5 rewritten by c\nc added this line"))
    c = commit("c")
    added = f.read_text()
    f.write_text(added + "d appended this\n")
    d = commit("d")
    at_d = f.read_text()
    c_hunk = "line 5 rewritten by c\nc added this line"

    def lane(name, content, msg=None, start=d, path=f):
        run("checkout", "-q", "-B", name, start)
        path.write_text(content)
        (repo / "g.txt").write_text(f"{name}\n")
        return commit(msg or name)

    lane_of = lambda sha: lane_revert_findings(repo, sha, main="main")
    stale = lane("stale", old_f)  # a squash that carried a pre-c copy of f.txt
    assert [(x[1], x[2]) for x in lane_of(stale)] == [(c, "f.txt")], lane_of(stale)
    hunk = lane("hunk", at_d.replace(c_hunk, "line 5 of the shared file").replace("line 15 of", "line fifteen of"))
    assert [(x[1], x[3]) for x in lane_of(hunk)] == [(c, "undoes")], lane_of(hunk)
    allowed = lane("allowed", at_d.replace(c_hunk, "line 5 of the shared file"),
                   msg=f"drop c's rewrite\n\nAllow-Revert: {c} the rewrite broke the parser")
    assert lane_of(allowed) == [], "an Allow-Revert trailer was ignored"
    assert allowed_reverts(repo, allowed, main="main") == [{"commit": c, "reason": "the rewrite broke the parser"}]
    announced = lane("announced", at_d.replace(c_hunk, "line 5 of the shared file"),
                     msg=f"Revert c\n\nThis reverts commit {c[:10]}.")
    assert lane_of(announced) == [], "a commit that says it reverts c was refused"
    assert lane_of(lane("rewrite", at_d.replace(c_hunk, "line 5 written a third way"))) == [], "a rewrite counted"
    assert lane_of(lane("trimmed", added)) == [], "deleting lines main added was taken for a revert"
    assert lane_of(lane("elsewhere", at_d.replace("line 1 of", "line one of"))) == [], "an unrelated edit counted"
    assert lane_of(d) == [], "a commit already on main has nothing to check"

    run("checkout", "-q", "main")
    f.write_text(at_d.replace("line 9 of", "line nine of"))
    e = commit("e")
    f.write_text(at_d)
    commit(f"Revert e\n\nThis reverts commit {e}.")
    on_main = lane("on-main", at_d.replace("line 1 of", "line one of"), start="main")
    assert lane_of(on_main) == [], "a lane that lacks a change main itself reverted was flagged"

    # Two edits of one line (A -> B -> D): neither patch alone matches a lane that restores A.
    run("checkout", "-q", "main")
    f.write_text(at_d.replace("line 12 of", "line twelve of"))
    b = commit("b")
    f.write_text(at_d.replace("line 12 of", "line XII of"))
    commit("d2")
    exact = lane("exact", at_d, start="main")
    assert b in {x[1] for x in lane_of(exact)}, ("an exact restore across two edits was missed", lane_of(exact))

    # Repeated context: main changes the first of two identical blocks; a lane edits the footer.
    run("checkout", "-q", "main")
    block = "".join(f"same {i}\n" for i in range(3))
    twin = repo / "twin.txt"
    twin.write_text("header\n" + block + "A\n" + block + "\n" + block + "A\n" + block + "footer\n")
    commit("twins")
    twin.write_text("header\n" + block + "B\n" + block + "\n" + block + "A\n" + block + "footer\n")
    commit("first block")
    footer = lane("footer", twin.read_text().replace("footer", "the footer"), start="main", path=twin)
    assert lane_of(footer) == [], "repeated context made an unrelated edit look like a revert"

    # A removed `-- ` line is content, not a diff header; a non-ASCII path is read, not quoted.
    run("checkout", "-q", "main")
    sql, odd = repo / "q.sql", repo / "é f.txt"
    sql.write_text("select 1;\n-- keep the index hint\nselect 2;\n")
    odd.write_text("one\ntwo\n")
    commit("sql")
    sql.write_text("select 1;\nselect 2;\n")
    dash = commit("drop the hint")
    odd.write_text("one\nTWO\n")
    upper = commit("upper")
    back = lane("back", "select 1;\n-- keep the index hint\nselect 2;\n", start="main", path=sql)
    odd.write_text("one\ntwo\n")
    back = commit("and the other file")
    assert {(x[1], x[2]) for x in lane_of(back)} == {(dash, "q.sql"), (upper, "é f.txt")}, lane_of(back)

    # main-watch reverting a re-landed change: the older commit with the same patch is that change.
    run("checkout", "-q", "main")
    f.write_text(f.read_text().replace("line 3 of", "line three of"))
    first = commit("three")
    run("revert", "--no-edit", first)
    run("cherry-pick", first)
    again = run("rev-parse", "HEAD")
    run("checkout", "-q", "-B", "watch-revert", "main")
    run("revert", "--no-edit", again)
    assert lane_of(run("rev-parse", "HEAD")) == [], "main-watch's revert was refused over an older equal patch"

    # A revert declared in one commit exempts that commit alone: a later commit of the same lane
    # that restores the old text is judged on its own (a skipped or earlier revert is no cover).
    run("checkout", "-q", "main")
    f.write_text(f.read_text().replace("line 4 of", "line four of"))
    x4 = commit("four")
    run("checkout", "-q", "-B", "cover", "main")
    run("revert", "--no-edit", x4)
    run("cherry-pick", x4)
    f.write_text(f.read_text().replace("line four of", "line 4 of"))
    (repo / "g.txt").write_text("cover\n")
    covered = commit("unrelated work")
    assert x4 in {x[1] for x in lane_of(covered) if x[0] == covered}, ("an earlier revert covered a stale copy", lane_of(covered))

    # Only main's history supplies candidates: a lane changing a line and changing it back is its own business.
    run("checkout", "-q", "-B", "churn", "main")
    f.write_text(f.read_text().replace("line 7 of", "line seven of"))
    commit("try seven")
    f.write_text(f.read_text().replace("line seven of", "line 7 of"))
    churn = commit("undo my own try")
    assert lane_of(churn) == [], ("a lane's own earlier commit was taken for main's", lane_of(churn))

    # A trailer on any landing commit covers the lane, also when the stale copy comes after it.
    run("checkout", "-q", "-B", "trailer-first", "main")
    (repo / "g.txt").write_text("trailer first\n")
    commit(f"declare\n\nAllow-Revert: {x4} line four reads better as a digit")
    f.write_text(f.read_text().replace("line four of", "line 4 of"))
    assert lane_of(commit("the revert itself")) == [], "an Allow-Revert trailer on an earlier lane commit was ignored"

    # A squash of `git revert X` with other work keeps "This reverts commit X." but is no pure revert:
    # only X is exempt, and a stale copy riding in it is found.
    run("checkout", "-q", "main")
    (repo / "g.txt").write_text("g changed on main\n")
    gx = commit("g on main")
    f.write_text(f.read_text().replace("line 8 of", "line eight of"))
    y8 = commit("eight")
    run("checkout", "-q", "-B", "squashed", "main")
    run("revert", "--no-edit", "--no-commit", gx)
    f.write_text(f.read_text().replace("line eight of", "line 8 of"))
    run("add", "-A")
    run("commit", "-qm", f"Revert g and more\n\nThis reverts commit {gx}.")
    squashed = lane_of(run("rev-parse", "HEAD"))
    assert {x[1] for x in squashed} == {y8}, ("a squashed revert carried a stale copy", squashed)

    # main reverted X, then changed the line again (Y); main-watch reverting Y restores X's
    # pre-image, and its "This reverts commit Y." covers the whole commit.
    run("checkout", "-q", "main")
    f.write_text(f.read_text().replace("line 6 of", "line six of"))
    x6 = commit("six")
    run("revert", "--no-edit", x6)
    f.write_text(f.read_text().replace("line 6 of", "line VI of"))
    y6 = commit("VI")
    run("checkout", "-q", "-B", "watch-revert-2", "main")
    run("revert", "--no-edit", y6)
    assert lane_of(run("rev-parse", "HEAD")) == [], "main-watch's revert of Y was refused over an earlier X"

    # Binaries never reach the text check; a gitlink is skipped, never read.
    run("checkout", "-q", "main")
    (repo / "blob.bin").write_bytes(bytes(range(255, -1, -1)))
    flip = commit("flip")
    run("checkout", "-q", "-B", "binary", flip)
    (repo / "blob.bin").write_bytes(bytes(range(256)))
    assert lane_of(commit("binary back")) == [], "a binary file reached the text check"
    run("checkout", "-q", "main")
    run("update-index", "--add", "--cacheinfo", f"160000,{'1' * 40},sub")
    run("commit", "-qm", "gitlink")
    run("update-index", "--cacheinfo", f"160000,{'3' * 40},sub")
    run("commit", "-qm", "move the gitlink on main")
    run("checkout", "-q", "-B", "gitlink", "main")
    run("update-index", "--cacheinfo", f"160000,{'2' * 40},sub")
    run("commit", "-qm", "move the gitlink")
    assert lane_of(run("rev-parse", "HEAD")) == [], "a gitlink to a missing commit broke the check"

SELF_TEST_PARTS = ("reverts", "stack", "queue", "signals", "replay", "docs", "runner", "patches")


def self_test():
    from concurrent.futures import ThreadPoolExecutor

    check_map()
    if not hasattr(os, "waitid"):
        raise SystemExit("land-train: the self-test needs Python 3.10+ (os.waitid)")

    def run_part(part):
        subprocess.run([sys.executable, os.path.abspath(__file__), "--self-test-part", part], check=True)

    # Each fixture owns process-wide signal handlers, fake tools, and its own bare remote.
    with ThreadPoolExecutor(max_workers=min(8, os.cpu_count() or 1)) as pool:
        list(pool.map(run_part, SELF_TEST_PARTS))
    print("land-train self-test ok")
    return 0


def self_test_part(part, tmp):
    import threading

    for k, v in dict(GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t",
                     GIT_COMMITTER_EMAIL="t@t", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1").items():
        os.environ[k] = v
    gate = ["test ! -e bad"]  # the gate fails on any tree with a file named `bad`
    # A fake toolchain: the light-step stream puts a failing `rustc` first on PATH, and the
    # receipt code compares `rustc -V` output, so the self-test names its own.
    fake_bin = tmp / "fake-bin"
    fake_bin.mkdir()
    fake_rustc_version = tmp / "fake-rustc-version"
    fake_rustc_version.write_text("rustc 0.0.0-selftest\n")
    (fake_bin / "rustc").write_text(f'#!/bin/sh\ncat "{fake_rustc_version}"\n')
    (fake_bin / "rustc").chmod(0o755)
    os.environ["PATH"] = f"{fake_bin}{os.pathsep}{os.environ['PATH']}"

    def sh(cmd, cwd):
        subprocess.run(cmd, cwd=cwd, shell=True, check=True, capture_output=True)

    sh("git init -q --bare -b main origin.git", tmp)
    sh(f"git clone -q {tmp/'origin.git'} main && cd main && echo 0 > base && git add . && git commit -qm base && git push -q origin main", tmp)
    main = tmp / "main"
    t = Train(main)

    gate_log = tmp / "gate.log"
    gate_log.write_text("== local gate PASS\n")

    def meta(tree="t"):
        return dict(head=tree, steps=55, holder="selftest", run_id="r", log=str(gate_log))

    def receipt(wt):
        tree = git("rev-parse", "HEAD^{tree}", cwd=wt)
        t.record_receipt(tree, meta(tree))

    def lane(name, content, fname=None, start="origin/main"):
        wt = tmp / name
        sh(f"git fetch -q origin && git worktree add -q -b {name} {wt} {start}", main)
        (wt / (fname or name)).write_text(content)
        sh(f"git add . && git commit -qm {name}", wt)
        receipt(wt)
        return wt

    def enqueue(wt, holder):
        return Train(wt).enqueue(holder, git("rev-parse", "HEAD", cwd=wt), os.getpid())

    def land(wt, key, expect):
        with quiet():
            assert Train(wt, gate[0]).run(key) == 0
            got = Train(wt).status(key)
        assert got == expect, (key, got, expect)

    def main_files():
        sh("git fetch -q origin", main)
        return sorted(git("ls-tree", "--name-only", "origin/main", cwd=main).split())

    def move_main(name):
        m = lane(name, "1")
        land(m, enqueue(m, name), 0)

    def glane(name, files, start="origin/main", regen=True, links=()):
        wt = tmp / name
        sh(f"git fetch -q origin && git worktree add -q -b {name} {wt} {start}", main)
        for f, c in files.items():
            (wt / f).parent.mkdir(parents=True, exist_ok=True)
            if c is None:
                (wt / f).unlink()
            else:
                (wt / f).write_bytes(c.encode())
        for f, target in links:
            (wt / f).unlink(missing_ok=True)
            os.symlink(target, wt / f)
        for g, doc in (("gen.py", "gen.md"), ("whole.py", "whole.md")):
            if regen and (wt / g).exists() and (wt / doc).exists():
                sh(f"python3 {g}", wt)
        sh(f"git add -A && git commit -qm {name}", wt)
        receipt(wt)
        return wt

    if part == "reverts":
        revert_guard_self_test(tmp)

    if part == "stack":
        # A lone entry on an unmoved main fast-forwards with no gate (its own receipt).
        z = lane("z", "1")
        gate[0] = "false"
        land(z, enqueue(z, "z"), 0)
        gate[0] = "test ! -e bad"
        assert git("rev-parse", "origin/main", cwd=main) == git("rev-parse", "HEAD", cwd=z)
        zr = [json.loads(x) for x in t.landed_log.read_text().splitlines()]
        assert {"orig": git("rev-parse", "HEAD", cwd=z), "copy": git("rev-parse", "HEAD", cwd=z), "holder": "z"} \
            .items() <= zr[-1].items(), zr  # a fast-forward still names its lane

        # Four lanes: the tip fails; bisect lands a+b, ejects `bad`, and d lands in the next train.
        a, b, c, d = lane("a", "1"), lane("b", "1"), lane("bad", "1"), lane("d", "1")
        ka, kb, kc, kd = enqueue(a, "a"), enqueue(b, "b"), enqueue(c, "c"), enqueue(d, "d")
        (b / "wip").write_text("lane keeps working")  # a lane's checkout is never touched
        land(b, kb, 0); land(a, ka, 0); land(c, kc, 1); land(d, kd, 0)
        assert main_files() == ["a", "b", "base", "d", "z"], main_files()
        assert (b / "wip").exists() and git("rev-parse", "--abbrev-ref", "HEAD", cwd=b) == "b"
        assert not list(t.queue.iterdir()) and not list(t.claimed.iterdir())
        with quiet():
            assert Train(a).status(ka) == 0  # results persist until the key is queued again

        # Conflict: e and f edit one file; f is ejected, e lands.
        e, f = lane("e", "x", "base"), lane("f", "y", "base")
        ke, kf = enqueue(e, "e"), enqueue(f, "f")
        land(f, kf, 1); land(e, ke, 0)
        assert git("show", "origin/main:base", cwd=main) == "x"

        # A lane carrying a stale copy of a file main changed since is ejected before any gate;
        # check-revert --reason adds an Allow-Revert trailer, and then it lands.
        sh("git pull -q --ff-only origin main", main)
        (main / "shared").write_text("one\ntwo\nthree\nfour\n")
        sh("git add . && git commit -qm shared && git push -q origin main", main)
        (main / "shared").write_text("one\nTWO\nthree\nfour\n")
        sh("git commit -qam upper && git push -q origin main", main)
        upper = git("rev-parse", "HEAD", cwd=main)
        st = lane("stale", "one\ntwo\nthree\nfour\n", "shared")
        with quiet():
            k = enqueue(st, "stale")
            assert Train(st, gate[0]).run(k) == 0
        got = t.result(k)
        assert got["status"] == "ejected" and upper[:12] in got["reason"] and '--allow-revert "<reason>"' in got["reason"], got
        assert git("show", "origin/main:shared", cwd=main) == "one\nTWO\nthree\nfour", "a stale copy reached main"
        check = lambda *a: subprocess.run([sys.executable, __file__, "check-revert", "--sha", "HEAD", *a], cwd=st,
                                          capture_output=True, text=True)
        refused = check()
        assert refused.returncode == 1 and upper[:12] in refused.stderr, refused
        head_before = git("rev-parse", "HEAD", cwd=st)
        assert check("--reason", "  ").returncode != 0, "an empty reason was accepted"
        assert git("rev-parse", "HEAD", cwd=st) == head_before, "an empty reason amended HEAD"
        allowed = check("--reason", "upper case broke the parser")
        assert allowed.returncode == 0, allowed
        assert f"Allow-Revert: {upper} upper case broke the parser" in git("log", "-1", "--format=%B", cwd=st)
        st_tree = git("rev-parse", "HEAD^{tree}", cwd=st)
        recorded = subprocess.run([sys.executable, __file__, "record-receipt", "--tree", st_tree,
                                   "--head", git("rev-parse", "HEAD", cwd=st), "--steps", "5", "--holder", "selftest",
                                   "--run-id", "r", "--log", str(gate_log)], cwd=st, capture_output=True, text=True)
        assert recorded.returncode == 0, recorded
        assert json.loads((t.receipts / st_tree).read_text()).get("allow_revert") == [
            {"commit": upper, "reason": "upper case broke the parser"}], "the receipt did not record the revert's reason"
        land(st, enqueue(st, "stale"), 0)
        assert git("show", "origin/main:shared", cwd=main) == "one\ntwo\nthree\nfour", "a declared revert did not land"

        # A lane whose first commit main already has (the replay skips it) and whose second
        # restores the old text: its net diff from the merge-base is clean, but each commit is
        # judged on its own change, so land.sh refuses it and the train ejects it.
        sh("git pull -q --ff-only origin main", main)
        (main / "shared").write_text("one\nTWO\nthree\nfour\n")
        sh("git commit -qam upper-again && git push -q origin main", main)
        twin_change = git("rev-parse", "HEAD", cwd=main)
        rp = tmp / "replay"
        sh(f"git fetch -q origin && git worktree add -q -b replay {rp} {twin_change}^", main)
        (rp / "shared").write_text("one\nTWO\nthree\nfour\n")
        sh("git commit -qam same-as-main", rp)
        (rp / "shared").write_text("one\ntwo\nthree\nfour\n")
        (rp / "replay").write_text("1")
        sh("git add . && git commit -qm restore-and-more", rp)
        receipt(rp)
        assert lane_revert_findings(rp, git("rev-parse", "HEAD", cwd=rp)), "each lane commit is judged, not the net diff"
        with quiet():
            k = enqueue(rp, "replay")
            assert Train(rp, gate[0]).run(k) == 0
        got = t.result(k)
        assert got["status"] == "ejected" and twin_change[:12] in got["reason"], ("the replayed step undid main", got)

        # Every replayed commit is judged, not only the entry's last one.
        sh("git pull -q --ff-only origin main", main)
        (main / "shared").write_text("one\nTHREE\nfour\n")
        sh("git commit -qam three && git push -q origin main", main)
        early = lane("early", "one\ntwo\nthree\nfour\n", "shared")
        stale_first = git("rev-parse", "HEAD", cwd=early)
        (early / "later").write_text("1")
        sh("git add . && git commit -qm later", early)
        receipt(early)
        with quiet():
            k = enqueue(early, "early")
            assert Train(early, gate[0]).run(k) == 0
        got = t.result(k)
        assert got["status"] == "ejected" and f"{stale_first[:12]}: shared" in got["reason"], ("a stale first commit rode under a clean last one", got)

        # A check that cannot run ejects its own entry and lets the rest of the train land.
        ok_lane, boom_lane = lane("calm", "1"), lane("boom", "1")
        real = globals()["revert_findings"]

        def flaky(cwd, commits, history):
            if any(git("ls-tree", "--name-only", c, "boom", cwd=cwd) for c in commits):
                raise RuntimeError("injected failure")
            return real(cwd, commits, history)
        globals()["revert_findings"] = flaky
        try:
            kb, kok = enqueue(boom_lane, "boom"), enqueue(ok_lane, "calm")
            with quiet():
                assert Train(ok_lane, gate[0]).run(kok) == 0
        finally:
            globals()["revert_findings"] = real
        assert t.result(kok)["status"] == "landed", t.result(kok)
        assert 0 < t.result(kok)["at"] - t.result(kok)["enqueued"] < 600, t.result(kok)  # gate_measure.py's enqueue-to-push
        assert t.result(kb)["status"] == "ejected" and "injected failure" in t.result(kb)["reason"], t.result(kb)

    if part == "queue":
        # A commit stacked on an ejected one is ejected too, not landed through it.
        # (main moves first, so the stacked trees are new and must be gated)
        g = lane("g", "1", "bad")
        h = lane("h", "1", start="g")
        w = lane("w", "1")
        land(w, enqueue(w, "w"), 0)
        kg, kh = enqueue(g, "g"), enqueue(h, "h")
        land(h, kh, 1); land(g, kg, 1)
        assert "bad" not in main_files() and "h" not in main_files()

        # A lane containing a merge is ejected.
        m = lane("m", "1")
        sh("git checkout -q -b side HEAD~1 && echo s > s && git add s && git commit -qm s && git checkout -q m && git merge -q --no-ff side -m merge && echo r > r && git add r && git commit -qm r", m)
        receipt(m)
        n = lane("n", "1")
        kn, km = enqueue(n, "n"), enqueue(m, "m")
        land(m, km, 1); land(n, kn, 0)

        # No receipt: enqueue refuses; a fast/train receipt is not a full one.
        p = lane("p", "1")
        tree = git("rev-parse", "HEAD^{tree}", cwd=p)
        (t.receipts / tree).unlink()
        (t.train_receipts / tree).touch()
        try:
            enqueue(p, "p")
            raise AssertionError("enqueue without a full receipt accepted")
        except SystemExit:
            pass

        # Dead holder: dropped, not landed. Withdraw removes a queued entry.
        q, r = lane("q", "1"), lane("r", "1")
        kq = Train(q).enqueue("q", "HEAD", 2 ** 22 + 12345)
        kr = enqueue(r, "r")
        Train(r).withdraw(kr)
        assert not (t.queue / f"{kr}.json").exists()
        kr = enqueue(r, "r")
        land(r, kr, 0)
        assert "r" in main_files() and "q" not in main_files() and not (t.queue / f"{kq}.json").exists()

        # Orphaned claim goes back to the queue; a claim with a result is just cleared.
        s = lane("s", "1")
        ks = enqueue(s, "s")
        os.replace(t.queue / f"{ks}.json", t.claimed / f"{ks}.json")
        land(s, ks, 0)
        (t.claimed / f"{ks}.json").write_text("{}")
        t.recover()
        assert not (t.claimed / f"{ks}.json").exists() and not (t.queue / f"{ks}.json").exists()

        # Keys: holders that sanitize alike stay distinct.
        assert Train.key_for("feat/a", "0" * 40, 1) != Train.key_for("feat_a", "0" * 40, 1)
        assert Train.key_for("a", "0" * 40, 1) != Train.key_for("a", "0" * 40, 2)

        # Identical patches from two lanes: the second has nothing new and says so.
        x1, x2 = lane("x1", "same", "same"), lane("x2", "same", "same")
        k1, k2 = enqueue(x1, "x1"), enqueue(x2, "x2")
        land(x2, k2, 0); land(x1, k1, 0)
        assert t.result(k1)["commit"] and t.result(k2)["commit"] is None, (t.result(k1), t.result(k2))
        # A host rebase.updateRefs=true never moves lane branches.
        y = lane("y", "1")
        y2 = lane("y2", "1", start="y")
        w2 = lane("w2", "1")
        land(w2, enqueue(w2, "w2"), 0)  # main moves, so y2 is rebased
        sh("git config rebase.updateRefs true && git branch yref y", main)  # a ref no worktree protects
        yb = git("rev-parse", "yref", cwd=main)
        k = enqueue(y2, "y2")
        land(y2, k, 0)
        assert git("rev-parse", "yref", cwd=main) == yb
        assert t.result(k)["commit"] != git("rev-parse", "y2", cwd=main)  # a rebased copy landed
        sh("git config --unset rebase.updateRefs", main)
        # A refused push (main moved meanwhile) retries the same entries once each: with
        # [aa, bad2, cc], bad2 ejected and the push of [aa] refused, the retry is [aa, cc].
        class Racing(Train):
            raced = False

            def push(self, tip):
                if not Racing.raced:
                    Racing.raced = True
                    other = tmp / "racer"
                    sh(f"git worktree add -q --detach {other} origin/main && cd {other} && echo r > racer && git add racer && git commit -qm racer && git push -q origin HEAD:main", main)
                    return super().push(tip)
                return super().push(tip)

        aa, bad2, cc = lane("aa", "1"), lane("bad2", "1", "bad"), lane("cc", "1")
        kaa, kb2, kcc = enqueue(aa, "aa"), enqueue(bad2, "bad2"), enqueue(cc, "cc")
        with quiet():
            assert Racing(cc, gate[0]).run(kcc) == 0
        got = {k: t.result(k)["status"] for k in (kaa, kb2, kcc)}
        assert got == {kaa: "landed", kb2: "ejected", kcc: "landed"}, got
        assert t.result(kcc)["commit"] is not None, t.result(kcc)  # cc was not stacked twice
        assert {"racer", "aa", "cc"} <= set(main_files()) and "bad" not in main_files()
        # Identical failing patches on a moved main: neither lands, neither reports landed.
        m1 = lane("mv1", "1")
        d1, d2 = lane("dup1", "x", "bad"), lane("dup2", "x", "bad")
        land(m1, enqueue(m1, "mv1"), 0)
        kd1, kd2 = enqueue(d1, "dup1"), enqueue(d2, "dup2")
        land(d2, kd2, 1); land(d1, kd1, 1)
        assert "bad" not in main_files()

        # A descendant queued before its failing ancestor is ejected with it.
        an = lane("anc", "1", "bad")
        de = lane("desc", "1", start="anc")
        m2 = lane("mv2", "1")
        land(m2, enqueue(m2, "mv2"), 0)
        kde, kan = enqueue(de, "desc"), enqueue(an, "anc")
        land(de, kde, 1); land(an, kan, 1)
        assert "desc" not in main_files() and "bad" not in main_files()

        # A landed commit reverted on main does not come back with a later child.
        ra = lane("ra", "1")
        m3 = lane("mv3", "1")
        land(m3, enqueue(m3, "mv3"), 0)
        land(ra, enqueue(ra, "ra"), 0)  # lands as a rebased copy
        assert "ra" in main_files()
        rv = tmp / "rv"
        sh(f"git worktree add -q --detach {rv} origin/main && cd {rv} && git rm -q ra && git commit -qm 'revert ra' && git push -q origin HEAD:main", main)
        (ra / "rb").write_text("1")
        sh("git add rb && git commit -qm rb", ra)
        receipt(ra)
        land(ra, enqueue(ra, "ra"), 0)
        assert "rb" in main_files() and "ra" not in main_files(), main_files()
        # The CLI: withdraw only removes the entry, it never runs a train.
        cw = lane("cw", "1")
        kcw = enqueue(cw, "cw")
        before = git("rev-parse", "origin/main", cwd=main)
        me = [sys.executable, os.path.abspath(__file__)]
        assert subprocess.run(me + ["withdraw", "--key", kcw], cwd=cw, capture_output=True).returncode == 0
        sh("git fetch -q origin", main)
        assert git("rev-parse", "origin/main", cwd=main) == before and not (t.queue / f"{kcw}.json").exists()
        assert subprocess.run(me + ["status", "--key", kcw], cwd=cw, capture_output=True).returncode == 2

        # A child queued before its parent still stacks after it: with a peer editing the
        # child's file, the peer and parent land and the child conflicts.
        par = lane("par", "1")
        chi = lane("chi", "c", "shared", start="par")
        peer = lane("peer", "p", "shared")
        m4 = lane("mv4", "1")
        land(m4, enqueue(m4, "mv4"), 0)
        kchi, kpar, kpeer = enqueue(chi, "chi"), enqueue(par, "par"), enqueue(peer, "peer")
        q = t.queue / f"{kpeer}.json"
        e = json.loads(q.read_text()); e["enqueued"] = json.loads((t.queue / f"{kchi}.json").read_text())["enqueued"] + 0.5
        q.write_text(json.dumps(e))
        q = t.queue / f"{kpar}.json"
        e = json.loads(q.read_text()); e["enqueued"] = e["enqueued"] + 1.0
        q.write_text(json.dumps(e))  # enqueue order: chi, peer, par
        land(par, kpar, 0); land(peer, kpeer, 0); land(chi, kchi, 1)
        assert git("show", "origin/main:shared", cwd=main) == "p"

        # Two receipt writers on one tree, forced to interleave stage A, stage B, rename A,
        # rename B: both renames succeed with distinct tags; a shared tag loses B's file.
        tree = git("rev-parse", "origin/main^{tree}", cwd=main)
        a, b = t.stage_receipt(tree, "a", meta(tree)), t.stage_receipt(tree, "b", meta(tree))
        os.replace(a, t.receipts / tree); os.replace(b, t.receipts / tree)
        assert t.full_receipt(tree)
        a, b = t.stage_receipt(tree, "same", meta(tree)), t.stage_receipt(tree, "same", meta(tree))
        os.replace(a, t.receipts / tree)
        try:
            os.replace(b, t.receipts / tree)
            raise AssertionError("a shared temp name should lose the second writer's file")
        except FileNotFoundError:
            pass
        (t.receipts / tree).unlink()
        cli = me + ["record-receipt", "--tree", tree, "--head", tree, "--steps", "55",
                    "--holder", "selftest", "--run-id", "r", "--log", str(gate_log)]
        assert subprocess.run(cli, cwd=main, capture_output=True).returncode == 0
        assert t.full_receipt(tree) and not list(t.receipts.glob(".*.tmp"))

        # A receipt counts only if the gate wrote it: hand-made files, edited fields, another
        # tree's receipt, a missing log, a missing key and a post-cutoff `full v2` all fail.
        good = (t.receipts / tree).read_text()
        for label, text in (
            ("empty", ""),
            ("no mac", json.dumps({k: v for k, v in json.loads(good).items() if k != "mac"})),
            ("edited step count", good.replace('"steps": 55', '"steps": 56')),
            ("exit not zero", good.replace('"exit": 0', '"exit": 1')),
            ("forged mac", good.replace(json.loads(good)["mac"], "0" * 64)),
            ("fast mode", good.replace('"mode": "full"', '"mode": "fast"')),
        ):
            (t.receipts / tree).write_text(text)
            assert not t.full_receipt(tree), f"{label} receipt accepted"
        (t.receipts / tree).write_text(good)
        assert t.full_receipt(tree)
        other = "e" * 40
        (t.receipts / other).write_text(good)
        assert not t.full_receipt(other), "another tree's receipt accepted"
        (t.receipts / other).unlink()
        gate_log.rename(gate_log.with_name("gone.log"))
        assert not t.full_receipt(tree), "receipt with a missing log accepted"
        gate_log.with_name("gone.log").rename(gate_log)
        assert t.full_receipt(tree)
        (t.receipts / tree).write_text("full v2\n")
        from unittest.mock import patch

        for offset, expected in ((-1, True), (0, False), (1, False)):
            with patch.object(time, "time", return_value=t.v2_until + offset):
                accepted = t.full_receipt(tree)
            assert accepted is expected, f"unexpected v2 receipt result at cutoff {offset:+d}s"
        (t.receipts / tree).write_text(good)
        assert t.full_receipt(tree, True), "a full-scope receipt failed the --full check"
        scoped = subprocess.run(me + ["record-receipt", "--tree", tree, "--head", tree, "--steps", "20", "--holder", "selftest",
                                      "--run-id", "r", "--log", str(gate_log), "--scope", "affected", "--crates", "a,b"],
                                cwd=main, capture_output=True)
        assert scoped.returncode == 0, scoped.stderr
        assert not t.full_receipt(tree), "an affected-scope receipt counted though no main-watch heartbeat exists in this repo"
        t.watcher_alive = lambda: True
        assert t.full_receipt(tree) and not t.full_receipt(tree, True), "an affected-scope receipt counted as a full-workspace one"
        t.watcher_alive = lambda: False
        assert not t.full_receipt(tree), "an affected-scope receipt counted with no live main-watch"
        t.watcher_alive = lambda: True
        scoped_doc = json.loads((t.receipts / tree).read_text())
        assert scoped_doc.get("rustc"), "an affected-scope receipt did not record the toolchain"
        fake_rustc_version.write_text("rustc 0.0.0-other\n")
        assert not t.full_receipt(tree), "an affected-scope receipt counted after the toolchain changed"
        fake_rustc_version.write_text("rustc 0.0.0-selftest\n")
        assert t.full_receipt(tree), "an affected-scope receipt rejected under its own toolchain"
        (t.receipts / tree).write_text((t.receipts / tree).read_text().replace('"affected"', '"full"'))
        assert not t.full_receipt(tree), "a receipt edited from affected to full was accepted"
        (t.receipts / tree).write_text(good)
        skipping = me + ["record-receipt", "--tree", tree, "--head", tree, "--steps", "20", "--holder", "selftest",
                         "--run-id", "r", "--log", str(gate_log), "--skipped-lanes", "feature-build"]
        refused = subprocess.run(skipping, cwd=main, capture_output=True, text=True)
        assert refused.returncode != 0 and "is not full" in refused.stderr, ("a full-scope receipt recorded skipped lanes", refused)
        assert (t.receipts / tree).read_text() == good, "a refused skipping receipt replaced the full one"
        skipped = subprocess.run(skipping + ["--scope", "affected", "--crates", "a"], cwd=main, capture_output=True)
        assert skipped.returncode == 0, skipped.stderr
        skipped_doc = json.loads((t.receipts / tree).read_text())
        assert (skipped_doc["skipped_lanes"], skipped_doc["watcher_owed"]) == (["feature-build"], True), skipped_doc
        assert t.full_receipt(tree) and not t.full_receipt(tree, True), "a receipt that skipped lanes counted as full"
        t.watcher_alive = lambda: False
        assert not t.full_receipt(tree), "a receipt that skipped lanes counted with no live main-watch"
        t.watcher_alive = lambda: True
        forged = dict(skipped_doc, scope="full")
        del forged["mac"]
        forged["mac"] = t.receipt_mac(t.receipt_key(), forged)
        (t.receipts / tree).write_text(json.dumps(forged))
        assert not t.full_receipt(tree), "a full-scope receipt listing skipped lanes was accepted"
        (t.receipts / tree).write_text(good)

        # FlagshipPolicy: audited baseline re-pinning requires origin/main reachability, and
        # --allow-hd-picture-change grants cover ONLY 4x HD picture mismatches (never 1x/native/tampered).
        fp_dir = tmp / "fp-policy"
        fp_dir.mkdir()
        fp = FlagshipPolicy(fp_dir, main, t.receipt_key())
        main_tip = git("rev-parse", MAIN_REF, cwd=main)
        unmerged = lane("fp-unmerged", "x\n")
        unmerged_sha = git("rev-parse", "HEAD", cwd=unmerged)
        p_sha, b1_sha, b2_sha, c_sha = "1" * 64, "2" * 64, "3" * 64, "4" * 64
        try:
            fp.pin(p_sha, b1_sha, head=unmerged_sha)
            raise AssertionError("initial pin off origin/main succeeded without bootstrap")
        except ValueError:
            pass
        fp.pin(p_sha, b1_sha, head=main_tip, reason="initial")
        try:
            fp.pin(p_sha, b2_sha, head=unmerged_sha, allow_bootstrap=True, reason="bad")
            raise AssertionError("re-pinning off origin/main succeeded")
        except ValueError:
            pass
        fp.pin(p_sha, b2_sha, head=main_tip, reason="advance")
        audit_rows = [json.loads(line) for line in fp.audit_path.read_text().splitlines() if line.strip()]
        assert [r["action"] for r in audit_rows] == ["bootstrap", "advance"], audit_rows
        assert all(fp.authentic(r) for r in audit_rows), "unsigned flagship policy audit row"

        hd_scene = ["scene 2 HD picture mismatch"]
        hd_approved = {"scene 2 HD picture mismatch": ["d" * 64] * 5}
        hd_changed = {"scene 2 HD picture mismatch": ["7" * 64] * 5}
        assert fp.authorize_hd_picture_change(unmerged_sha, {"scene 2 picture mismatch": ["d" * 64] * 5}, ["1478", "bad"]) == []
        hd_grants = fp.authorize_hd_picture_change(unmerged_sha, hd_approved, ["1478", "widescreen skybox"])
        assert len(hd_grants) == 1 and hd_grants[0]["kind"] == "hd_picture_change", hd_grants
        assert hd_grants[0]["hd_picture_hashes"] == hd_approved, hd_grants
        assert fp.authorize_hd_picture_change(unmerged_sha, hd_changed, None) == [], "changed HD hashes accepted"
        assert fp.authorize_hd_picture_change(unmerged_sha, hd_changed, ["1478", "widescreen skybox"]) == [], "changed HD hashes overwritten"
        hd_card = fp.sign(dict(
            engine_sha=unmerged_sha, panel_sha256=p_sha, card_sha256=c_sha, baseline_sha256=b2_sha,
            run_id="hd-run", failures=hd_scene, exit=0, scenes=6, packs=1, waivers=[], limits={},
            hd_picture_changes=hd_grants, hd_picture_hashes=hd_approved,
        ))
        assert valid_flagship(hd_card, unmerged_sha, "hd-run", fp), "valid HD picture change receipt rejected"
        wrong_hash_card = fp.sign(dict(hd_card, hd_picture_hashes=hd_changed))
        assert not valid_flagship(wrong_hash_card, unmerged_sha, "hd-run", fp), "unapproved HD hash accepted in receipt"
        bad_1x_card = fp.sign(dict(hd_card, failures=["scene 2 picture mismatch"]))
        assert not valid_flagship(bad_1x_card, unmerged_sha, "hd-run", fp), "1x picture mismatch accepted by HD grant"
        tampered_hd = dict(hd_card, mac="0" * 64)
        assert not valid_flagship(tampered_hd, unmerged_sha, "hd-run", fp), "tampered HD receipt accepted"
        with patch.object(time, "time", return_value=hd_grants[0]["expires"]):
            assert not valid_flagship(hd_card, unmerged_sha, "hd-run", fp), "expired HD receipt accepted"

        # --allow-simulation-picture-change grants pin exact 1x + 4x hashes per scene, restack cleanly,
        # reject mutated 1x/4x hashes or expiry, and retire when the baseline advances.
        sim_failures = ["scene 2 picture mismatch", "scene 2 HD picture mismatch"]
        sim_approved = {"scene 2": {"picture_hashes": ["c" * 64] * 5, "hd_picture_hashes": ["d" * 64] * 5}}
        sim_changed_1x = {"scene 2": {"picture_hashes": ["9" * 64] * 5, "hd_picture_hashes": ["d" * 64] * 5}}
        sim_changed_4x = {"scene 2": {"picture_hashes": ["c" * 64] * 5, "hd_picture_hashes": ["7" * 64] * 5}}
        assert fp.authorize_simulation_picture_change(
            unmerged_sha, {"scene 2": {"picture_hashes": ["c" * 64] * 5}}, ["1518", "bad"]
        ) == []
        sim_grants = fp.authorize_simulation_picture_change(unmerged_sha, sim_approved, ["1518", "AI IRQ timing"])
        assert len(sim_grants) == 1 and sim_grants[0]["kind"] == "simulation_picture_change", sim_grants
        assert sim_grants[0]["simulation_picture_hashes"] == sim_approved, sim_grants
        assert fp.authorize_simulation_picture_change(unmerged_sha, sim_changed_1x, None) == [], "changed 1x hashes accepted"
        assert fp.authorize_simulation_picture_change(unmerged_sha, sim_changed_4x, None) == [], "changed 4x hashes accepted"
        assert fp.authorize_simulation_picture_change(unmerged_sha, sim_changed_1x, ["1518", "AI IRQ timing"]) == []
        sim_card = fp.sign(dict(
            engine_sha=unmerged_sha, panel_sha256=p_sha, card_sha256=c_sha, baseline_sha256=b2_sha,
            run_id="sim-run", failures=sim_failures, exit=0, scenes=6, packs=1, waivers=[], limits={},
            simulation_picture_changes=sim_grants, simulation_picture_hashes=sim_approved,
        ))
        assert valid_flagship(sim_card, unmerged_sha, "sim-run", fp), "valid simulation picture change receipt rejected"
        # Overlapping grants on the same scene for different hash pairs must select ONLY the
        # matching grant (never mixing mismatched earlier grants or redundant duplicates).
        with patch.object(time, "time", return_value=int(time.time()) + 60):
            sim_grants_2 = fp.authorize_simulation_picture_change(unmerged_sha, sim_changed_1x, ["1519", "refined timing"])
        assert [g["card"] for g in sim_grants_2] == ["1519"], sim_grants_2
        assert [g["card"] for g in fp.authorize_simulation_picture_change(unmerged_sha, sim_approved, None)] == ["1518"]
        conflicting_card = fp.sign(dict(
            sim_card,
            simulation_picture_changes=[sim_grants[0], sim_grants_2[0]],
        ))
        assert not valid_flagship(conflicting_card, unmerged_sha, "sim-run", fp), "conflicting overlapping grants accepted"
        duplicate_card = fp.sign(dict(sim_card, simulation_picture_changes=[sim_grants[0], sim_grants[0]]))
        assert not valid_flagship(duplicate_card, unmerged_sha, "sim-run", fp), "duplicate grants accepted"
        assert not valid_flagship(fp.sign(dict(sim_card, simulation_picture_hashes=sim_changed_1x)), unmerged_sha, "sim-run", fp)
        assert not valid_flagship(fp.sign(dict(sim_card, simulation_picture_hashes=sim_changed_4x)), unmerged_sha, "sim-run", fp)
        assert not valid_flagship(dict(sim_card, mac="0" * 64), unmerged_sha, "sim-run", fp)
        with patch.object(time, "time", return_value=sim_grants[0]["expires"]):
            assert not valid_flagship(sim_card, unmerged_sha, "sim-run", fp), "expired simulation receipt accepted"
        restacked_sha = "f" * 40
        fp.restack(unmerged_sha, restacked_sha)
        sim_restacked = fp.sign(dict(sim_card, engine_sha=restacked_sha))
        assert valid_flagship(sim_restacked, restacked_sha, "sim-run", fp), "restacked simulation receipt rejected"
        b3_sha = "5" * 64
        fp.pin(p_sha, b3_sha, head=main_tip, reason="retire sim grant")
        assert not valid_flagship(sim_card, unmerged_sha, "sim-run", fp), "retired simulation receipt accepted"
        assert list(fp.active_simulation_picture_changes(fp.read(), unmerged_sha)) == []

    if part == "signals":
        # Leftovers in the train worktree: an untracked file that a later lane adds as a
        # tracked path, a stale rebase-merge dir, then a train worktree with no .git file.
        move_main("mv5")
        late = lane("late", "tracked", "stray", start="mv5~1")
        (t.wt / "stray").write_text("left by a gate")
        gate[0] = "test ! -e bad && test \"$(cat stray 2>/dev/null)\" != 'left by a gate'"
        land(late, enqueue(late, "late"), 0)
        assert git("show", "origin/main:stray", cwd=main) == "tracked"
        Path(t.wt, git("rev-parse", "--git-path", "rebase-merge", cwd=t.wt)).mkdir()
        move_main("mv6")
        late2 = lane("late2", "1", start="mv6~1")
        land(late2, enqueue(late2, "late2"), 0)
        (t.wt / ".git").unlink()
        move_main("mv7")
        late3 = lane("late3", "1", start="mv7~1")
        land(late3, enqueue(late3, "late3"), 0)
        gate[0] = "test ! -e bad"

        # Malformed or unresolvable queue entries are dropped or ejected, not crashed on.
        (t.queue / "bogus.json").write_text(json.dumps({"key": "bogus"}))
        good = {"holder": "g", "tree": "0" * 40, "enqueued": time.time()}
        (t.queue / "pid0.json").write_text(json.dumps(dict(good, key="pid0", sha="1" * 40, pid=0)))
        (t.queue / "gone.json").write_text(json.dumps(dict(good, key="gone", sha="2" * 40, pid=os.getpid())))
        ok = lane("ok", "1")
        land(ok, enqueue(ok, "ok"), 0)
        assert not (t.queue / "bogus.json").exists() and not (t.queue / "pid0.json").exists()
        assert t.result("gone")["status"] == "ejected"

        # A key another train has claimed reports 3 (land.sh waits for it), not 2.
        cl = lane("cl", "1")
        kcl = enqueue(cl, "cl")
        os.replace(t.queue / f"{kcl}.json", t.claimed / f"{kcl}.json")
        with quiet():
            assert Train(cl).status(kcl) == 3
        os.replace(t.claimed / f"{kcl}.json", t.queue / f"{kcl}.json")
        land(cl, kcl, 0)

        # A failing train drops its own entry (its land.sh reports the failure) and puts
        # the others back.
        class Broken(Train):
            def land(self, entries, ejected):
                raise RuntimeError("fetch failed")
        o1, o2 = lane("o1", "1"), lane("o2", "1")
        k1, k2 = enqueue(o1, "o1"), enqueue(o2, "o2")
        try:
            with quiet():
                Broken(o1, gate[0]).run(k1)
            raise AssertionError("Broken.run should raise")
        except RuntimeError:
            pass
        assert not (t.queue / f"{k1}.json").exists() and not (t.claimed / f"{k1}.json").exists()
        assert (t.queue / f"{k2}.json").exists()
        land(o2, k2, 0)

        # SIGTERM to the runner: it stops the gate's whole session (SIGKILL after the grace
        # when the gate ignores TERM) and exits 143 only once the gate is gone, so ship-lock
        # cannot hand the train worktree to the next holder while the gate still runs in it.
        move_main("mv8")
        sg = lane("sg", "1", start="mv8~1")
        ksg = enqueue(sg, "sg")
        pidfile = tmp / "gatepid"
        runner = tmp / "runner.py"
        runner.write_text(
            "import importlib.util, sys\n"
            f"spec = importlib.util.spec_from_file_location('lt', {os.path.abspath(__file__)!r})\n"
            "lt = importlib.util.module_from_spec(spec); spec.loader.exec_module(lt)\n"
            f"t = lt.Train({str(sg)!r}, gate=sys.argv[1]); t.stop_grace_s = float(sys.argv[3]); t.install_handlers()\n"
            "try:\n    t.run(sys.argv[2])\nexcept lt.Stopped as s:\n    sys.exit(128 + s.signum)\n")

        def stop_gate(key, gate_cmd, grace):
            pidfile.unlink(missing_ok=True)
            proc = subprocess.Popen([sys.executable, str(runner), gate_cmd, key, str(grace)], stderr=subprocess.DEVNULL)
            deadline = time.time() + 20
            while not pidfile.exists() or not pidfile.read_text().strip():
                assert time.time() < deadline and proc.poll() is None, "the gate never started"
                time.sleep(0.05)
            gate_pid = int(pidfile.read_text())
            sent = time.monotonic()
            proc.send_signal(signal.SIGTERM)
            assert proc.wait(timeout=20) == 128 + signal.SIGTERM
            assert not pid_alive(gate_pid), "the runner exited while its gate still ran"
            assert not (t.queue / f"{key}.json").exists() and not (t.claimed / f"{key}.json").exists()
            return time.monotonic() - sent

        # A gate that ignores TERM is killed after the grace.
        stop_gate(ksg, f"echo $$ > {pidfile}; trap '' TERM; sleep 30", 1)
        # A gate that honours TERM gets it forwarded and stops well inside a long grace.
        ksg = enqueue(sg, "sg")
        assert stop_gate(ksg, f"echo $$ > {pidfile}; sleep 30", 60) < 10
        assert git("rev-parse", "origin/main", cwd=main) == git("rev-parse", "refs/remotes/origin/main", cwd=main)

        # The runner killed outright (ship-lock's SIGKILL): its gate still holds the worktree
        # lock, so the next train waits for it, and fails loudly past the wait, rather
        # than sharing the worktree with it.
        ksg = enqueue(sg, "sg")
        pidfile.unlink(missing_ok=True)
        proc = subprocess.Popen([sys.executable, str(runner), f"echo $$ > {pidfile}; trap '' TERM; sleep 30", ksg, "60"],
                                stderr=subprocess.DEVNULL)
        deadline = time.time() + 20
        while not pidfile.exists() or not pidfile.read_text().strip():
            assert time.time() < deadline and proc.poll() is None, "the gate never started"
            time.sleep(0.05)
        gate_pid = int(pidfile.read_text())
        proc.kill(); proc.wait()
        assert pid_alive(gate_pid)
        nxt = Train(sg, gate[0])
        try:
            with quiet():
                nxt.lock_worktree(wait_s=1)
            raise AssertionError("the next train took the worktree while a gate still ran in it")
        except RuntimeError:
            pass
        os.killpg(gate_pid, signal.SIGKILL)
        deadline = time.time() + 5
        while pid_alive(gate_pid):
            assert time.time() < deadline
            time.sleep(0.05)
        nxt.unlock_worktree(nxt.lock_worktree(wait_s=5))
        t.recover()  # the killed runner left its claim
        t.withdraw(ksg)

        # A stop that arrives before the gate starts still reaches it.
        early = Train(sg, f"echo $$ > {pidfile}; sleep 30")
        early.stop, early.stop_grace_s, early.gate = (signal.SIGTERM, time.monotonic()), 60, f"sleep 30"
        early.wt = sg
        began = time.monotonic()
        early.run_gate()
        assert time.monotonic() - began < 10

        # A stop during the final push: the result stands and the run reports the stop.
        class StopAtPush(Train):
            def push(self, tip):
                self.stop = (signal.SIGTERM, time.monotonic())
                return super().push(tip)
        sp = lane("sp", "1")
        ksp = enqueue(sp, "sp")
        try:
            with quiet():
                StopAtPush(sp, gate[0]).run(ksp)
            raise AssertionError("a stop during the push should surface")
        except Stopped:
            pass
        assert t.result(ksp)["status"] == "landed"

        # An absurd pid in a queue entry is dropped, not a crash in os.kill.
        (t.queue / "huge.json").write_text(json.dumps(dict(good, key="huge", sha="3" * 40, pid=2**65)))
        hp = lane("hp", "1")
        land(hp, enqueue(hp, "hp"), 0)
        assert not (t.queue / "huge.json").exists()

        # status: a train publishes the result, then drops the claim. A reader that saw no
        # result and then no claim reads the result again instead of reporting none.
        rc_ = lane("rc", "1")
        krc = enqueue(rc_, "rc")
        os.replace(t.queue / f"{krc}.json", t.claimed / f"{krc}.json")
        entry = json.loads((t.claimed / f"{krc}.json").read_text())

        class Racy(Train):
            first = True
            def result(self, key):
                if self.first:
                    self.first = False
                    t.resolve(entry, "landed", main="0" * 40, commit="0" * 40)  # also drops the claim
                    return None
                return super().result(key)
        with quiet():
            assert Racy(rc_).state(krc)[0] == 0

        # finish: with no result and no claim it withdraws the entry and fails with the lock's
        # exit; with a claim it waits for the claiming train's result.
        fq = lane("fq", "1")
        kfq = enqueue(fq, "fq")
        with quiet():
            assert Train(fq).finish(kfq, 7, poll_s=0.05) == 7
        assert not (t.queue / f"{kfq}.json").exists()
        kfq = enqueue(fq, "fq")
        os.replace(t.queue / f"{kfq}.json", t.claimed / f"{kfq}.json")
        fentry = json.loads((t.claimed / f"{kfq}.json").read_text())
        timer = threading.Timer(0.3, lambda: t.resolve(fentry, "ejected", reason="test"))
        timer.start()
        with quiet():
            assert Train(fq).finish(kfq, 1, poll_s=0.05) == 1
        timer.join()
        kfq = enqueue(fq, "fq")
        os.replace(t.queue / f"{kfq}.json", t.claimed / f"{kfq}.json")
        fentry = json.loads((t.claimed / f"{kfq}.json").read_text())
        timer = threading.Timer(0.3, lambda: t.resolve(fentry, "landed", main="0" * 40, commit="0" * 40))
        timer.start()
        with quiet():
            assert Train(fq).finish(kfq, 1, poll_s=0.05) == 0
        timer.join()

        # A git command killed by a signal is a stop, never a conflict or "not an ancestor".
        try:
            git("-c", "alias.die=!kill -TERM $PPID", "die", cwd=main, check=False)
            raise AssertionError("a git killed by a signal should raise Stopped")
        except Stopped as st:
            assert st.signum == signal.SIGTERM

        # A TERM-ignoring gate under the default grace is gone before ship-lock's 5 s SIGKILL.
        ksg = enqueue(sg, "sg")
        assert stop_gate(ksg, f"echo $$ > {pidfile}; trap '' TERM; sleep 30", STOP_GRACE_S) < 5

        # finish: a train claims the entry between finish's first look and its withdraw,
        # fails, and puts it back in the queue. finish looks again and withdraws it before
        # it reports the failure (a claim in the instant after that last look can still
        # land it: the accepted false-failure case).
        rq = lane("rq", "1")
        krq = enqueue(rq, "rq")
        qf, cf = t.queue / f"{krq}.json", t.claimed / f"{krq}.json"

        class Requeue(Train):
            looks = 0
            def withdraw(self, key):
                os.replace(qf, cf)  # claimed just before the withdraw
                ok = super().withdraw(key)
                os.replace(cf, qf)  # the train failed and recovery put it back
                Requeue.withdraw = Train.withdraw
                return ok
        with quiet():
            assert Requeue(rq).finish(krq, 9, poll_s=0.05) == 9
        assert not qf.exists() and not cf.exists()

    if part == "replay":
        # A stop after the remote took the push but before the result was written: no result,
        # so finish reports a failure (conservative); landing again finds nothing new.
        class StopAfterPush(Train):
            def push(self, tip):
                assert super().push(tip)
                raise Stopped(signal.SIGTERM)
        ap = lane("ap", "1")
        kap = enqueue(ap, "ap")
        try:
            with quiet():
                StopAfterPush(ap, gate[0]).run(kap)
            raise AssertionError("expected a stop")
        except Stopped:
            pass
        with quiet():
            assert Train(ap).finish(kap, 143, poll_s=0.05) == 143
        assert git("show", "origin/main:ap", cwd=main) == "1"
        kap = enqueue(ap, "ap")
        land(ap, kap, 0)
        assert t.result(kap)["status"] == "landed" and not t.inflight.exists()

        # Main already has A; a lane adds A+B, then removes B and adds C. The train lands
        # A-less copies (B, then -B+C). Neither a lost push acknowledgement, nor a train
        # killed after its push, nor the lane landing more work on its un-rebased branch may
        # replay the originals and bring B back.
        class LostAck(Train):
            def push(self, tip):
                assert super().push(tip)
                return False  # the remote took it; the acknowledgement was lost
        r1 = lane("r1", "1")  # starts below main's A
        sh(f"git fetch -q origin && git worktree add -q --detach {tmp/'ma'} origin/main && cd {tmp/'ma'} && echo A > r1-a && git add . "
           "&& git commit -qm a && git push -q origin HEAD:main", main)
        sh(f"echo A > r1-a && echo B > r1-b && git add . && git commit -qm ab && git rm -q r1-b && echo C > r1-c && git add . && git commit -qm c", r1)
        receipt(r1)
        kr1 = enqueue(r1, "r1")
        with quiet():
            assert LostAck(r1, gate[0]).run(kr1) == 0
        assert main_files().count("r1-b") == 0 and "r1-c" in main_files(), main_files()
        assert t.result(kr1)["status"] == "landed"

        # The lane lands more work on its un-rebased branch: only the new commit is replayed.
        sh("echo D > r1-d && git add . && git commit -qm d", r1)
        receipt(r1)
        land(r1, enqueue(r1, "r1"), 0)
        assert "r1-b" not in main_files() and "r1-d" in main_files(), main_files()

        # A train killed after its push (inflight.json left behind): the next train records
        # the entry as landed and does not replay it.
        r2 = lane("r2", "1")  # starts below main's A
        sh(f"git fetch -q origin && git worktree add -q --detach {tmp/'mb'} origin/main && cd {tmp/'mb'} && echo A > r2-a && git add . "
           "&& git commit -qm a2 && git push -q origin HEAD:main", main)
        sh("echo A > r2-a && echo B > r2-b && git add . && git commit -qm ab2 && git rm -q r2-b && echo C > r2-c && git add . && git commit -qm c2", r2)
        receipt(r2)
        kr2 = enqueue(r2, "r2")
        try:
            with quiet():
                StopAfterPush(r2, gate[0]).run(kr2)
            raise AssertionError("expected a stop")
        except Stopped:
            pass
        assert t.inflight.exists()
        kr2 = enqueue(r2, "r2-again")
        land(r2, kr2, 0)
        assert "r2-b" not in main_files() and "r2-c" in main_files() and not t.inflight.exists()

        # A process left working in the train worktree is killed before the next train.
        # Its own session, as an earlier train's leftover is: eviction never touches this
        # process's own group.
        squatter = subprocess.Popen(["sleep", "30"], cwd=t.wt, start_new_session=True)
        reaper = threading.Thread(target=squatter.wait)  # an orphan in real use; launchd reaps it
        reaper.start()
        ev = lane("ev", "1")
        land(ev, enqueue(ev, "ev"), 0)
        reaper.join(timeout=5)
        assert squatter.returncode == -signal.SIGKILL

        evict_guard_test()

        # Replay safety, continued. Each lane starts below a commit main gets independently
        # (X), adds X+B, then removes B and adds C; main must never get B back.
        def xb_lane(name):
            wt = lane(name, "1")
            sh(f"git fetch -q origin && git worktree add -q --detach {tmp/(name + '-x')} origin/main && cd {tmp/(name + '-x')} "
               f"&& echo X > {name}-x && git add . && git commit -qm x && git push -q origin HEAD:main", main)
            sh(f"echo X > {name}-x && echo B > {name}-b && git add . && git commit -qm xb && git rm -q {name}-b "
               f"&& echo C > {name}-c && git add . && git commit -qm c", wt)
            receipt(wt)
            return wt

        # Two holders queue the same commit in one train: the second has nothing new.
        dup = xb_lane("dup")
        kd1, kd2 = enqueue(dup, "dup1"), enqueue(dup, "dup2")
        land(dup, kd2, 0); land(dup, kd1, 0)
        assert "dup-b" not in main_files() and "dup-c" in main_files(), main_files()

        # Results expire after RESULT_TTL_S; landed.jsonl does not, so later work from the
        # same un-rebased branch still replays only what is new.
        for r_ in t.results.glob("*.json"):
            r_.unlink()
        sh("echo D > dup-d && git add . && git commit -qm d", dup)
        receipt(dup)
        land(dup, enqueue(dup, "dup3"), 0)
        assert "dup-b" not in main_files() and "dup-d" in main_files(), main_files()
        # landed.jsonl names each copy's lane: main-watch.py reports a revert to it.
        recs = [json.loads(x) for x in t.landed_log.read_text().splitlines()]
        dup_d = [r_ for r_ in recs if r_["orig"] == git("rev-parse", "HEAD", cwd=dup)]
        assert len(dup_d) == 1 and dup_d[0]["holder"] == "dup3" and dup_d[0]["key"], dup_d

        # A landed change that main then reverted stays reverted when the intermediate
        # commit that carried it is queued on its own later.
        rv = lane("rvb", "1")
        sh("echo B > rvb-b && git add . && git commit -qm b && echo D > rvb-d && git add . && git commit -qm d", rv)
        receipt(rv)
        move_main("mvr")  # so B and D land as copies, not by fast-forward
        land(rv, enqueue(rv, "rvb"), 0)
        assert git("rev-parse", "HEAD", cwd=rv) not in git("rev-list", "origin/main", cwd=main).split()
        sh(f"git fetch -q origin && git worktree add -q --detach {tmp/'rvbr'} origin/main && cd {tmp/'rvbr'} && git rm -q rvb-b "
           "&& git commit -qm revert-b && git push -q origin HEAD:main", main)
        sh("git checkout -q HEAD~1", rv)  # the intermediate commit, never queued itself
        receipt(rv)
        land(rv, enqueue(rv, "rvb2"), 0)
        assert "rvb-b" not in main_files() and "rvb-d" in main_files(), main_files()

        # Another lane landed the identical change, and main then reverted it: like a plain
        # rebase, the train skips a commit whose patch main already has.
        p1, p2 = lane("p1", "P", "same-p"), lane("p2", "P", "same-p")
        land(p2, enqueue(p2, "p2"), 0)
        sh(f"git fetch -q origin && git worktree add -q --detach {tmp/'pr'} origin/main && cd {tmp/'pr'} && git rm -q same-p "
           "&& git commit -qm revert-p && git push -q origin HEAD:main", main)
        land(p1, enqueue(p1, "p1"), 0)
        assert "same-p" not in main_files(), main_files()

        # A push that fails without a clear rejection keeps inflight.json: the next train
        # waits while main does not show it, and records it once main does.
        class Ambiguous(Train):
            def push(self, tip):
                self.ambiguous_tip = tip
                self.push_err = "fatal: the remote end hung up unexpectedly"
                return False
        am = lane("am", "1")
        kam = enqueue(am, "am")
        amb = Ambiguous(am, gate[0])
        try:
            with quiet():
                amb.run(kam)
            raise AssertionError("an ambiguous push must stop the train")
        except RuntimeError:
            pass
        assert t.inflight.exists()
        kam = enqueue(am, "am")
        try:
            with quiet():
                Train(am, gate[0]).run(kam)
            raise AssertionError("an unconfirmed push must hold the next train")
        except RuntimeError:
            pass
        sh(f"git push -q origin {amb.ambiguous_tip}:refs/heads/main", main)  # the remote shows it now
        land(am, kam, 0)
        assert "am" in main_files() and not t.inflight.exists()

        # A killed runner's gate group member working elsewhere is not killed (only processes in
        # the train worktree are), nor is a process in another directory and group.
        stray = subprocess.Popen(["sleep", "30"], cwd=tmp, start_new_session=True)
        bystander = subprocess.Popen(["sleep", "30"], cwd=tmp, start_new_session=True)
        reap = [threading.Thread(target=x.wait) for x in (stray, bystander)]
        for th in reap:
            th.start()
        t.write_json(t.gate_record, {"pgid": stray.pid, "started": proc_start(stray.pid)})
        gl = lane("gl", "1")
        land(gl, enqueue(gl, "gl"), 0)
        assert stray.poll() is None and bystander.poll() is None
        for x, th in zip((stray, bystander), reap):
            x.kill()
            th.join(timeout=5)

        # A flaky gate (fails once, then passes) on two entries with the same commit: one
        # verdict per tree, so they share a fate; never one pushed and its twin ejected.
        move_main("mvf")
        fl = lane("fl", "1", start="mvf~1")
        kf1, kf2 = enqueue(fl, "fl1"), enqueue(fl, "fl2")
        flag = tmp / "flaky-once"
        flag.unlink(missing_ok=True)
        with quiet():
            Train(fl, f"if [ -e {flag} ]; then true; else touch {flag}; false; fi").run(kf1)
            Train(fl).finish(kf2, 1, poll_s=0.05)
        assert t.result(kf1)["status"] == t.result(kf2)["status"], (t.result(kf1), t.result(kf2))

        # A leftover that forks while the sweep runs is caught by the next scan.
        class Forky(Train):
            first = True
            def squatters(self):
                found = super().squatters()
                if Forky.first:
                    Forky.first = False
                    late = subprocess.Popen(["sleep", "30"], cwd=self.wt, start_new_session=True)  # after this scan
                    threading.Thread(target=late.wait).start()
                    Forky.late = late
                return found
        fk = lane("fk", "1")
        early = subprocess.Popen(["sleep", "30"], cwd=t.wt, start_new_session=True)
        threading.Thread(target=early.wait).start()
        with quiet():
            assert Forky(fk, gate[0]).run(enqueue(fk, "fk")) == 0
        deadline = time.time() + 5
        while (early.returncode is None or Forky.late.returncode is None) and time.time() < deadline:
            time.sleep(0.05)
        assert early.returncode == -signal.SIGKILL and Forky.late.returncode == -signal.SIGKILL

        # Main itself failing the gate is not the first entry's fault: nothing is ejected.
        move_main("mainbad")
        redm = lane("redm", "1", start="mainbad~1")
        kmb = enqueue(redm, "redm")
        with quiet():
            try:
                Train(redm, "test ! -e mainbad").run(kmb)
                raise AssertionError("a train on a red main reported success")
            except RuntimeError as err:
                assert "itself fails" in str(err), err
        assert (t.result(kmb) or {}).get("status") != "ejected", t.result(kmb)
        with quiet():
            Train(redm, gate[0]).finish(kmb, 1, poll_s=0.05)

    if part == "docs":
        # Generated docs (GENERATED_DOCS): conflicts only in generated text are regenerated,
        # a clean merge of generated text is refreshed, and anything else still ejects.
        def gland(wt, name):
            k = enqueue(wt, name)
            with quiet():
                Train(wt, gate[0]).run(k)
            return t.result(k)["status"]

        def pull():
            sh("git pull -q --ff-only origin main", main)

        gen_py = ("import pathlib\n"
                  "t = open('gen.md', newline='').read(); b, e = '<!-- B -->', '<!-- E -->'\n"
                  "srcs = sorted(p.name for p in pathlib.Path('src').glob('*.txt'))\n"
                  "i, j = t.index(b) + len(b), t.index(e)\n"
                  "open('gen.md', 'w', newline='').write(t[:i] + '\\n' + ''.join(s + '\\n' for s in srcs) + t[j:])\n")
        count = "len(list(pathlib.Path('src').glob('*.txt')))"
        gens = {
            "gen.py": gen_py,
            "whole.py": f"import pathlib\npathlib.Path('whole.md').write_text(f\"{{{count}}}\\n\")\n",
            "ret.py": f"import pathlib\npathlib.Path('ret.md').write_text(f\"gen {{{count}}}\\n\")\n",
            "bad.py": "import pathlib\npathlib.Path('badgen.md').write_text('x\\n'); pathlib.Path('strayfile').write_text('y')\n",
            "stage.py": "import pathlib, subprocess\npathlib.Path('stage.md').write_text('s\\n'); pathlib.Path('plain.txt').write_text('staged\\n')\n"
                        "subprocess.run(['git', 'add', 'plain.txt'], check=True)\n",
            "reset.py": "import pathlib, subprocess\npathlib.Path('reset.md').write_text('r\\n')\n"
                        "subprocess.run(['git', 'reset', '-q', '--soft', 'HEAD^'], check=True)\n",
            "trim.py": "t = open('trim.md').read()\nopen('trim.md', 'w').write(''.join(l.rstrip() + '\\n' for l in t.splitlines()))\n",
        }
        block = lambda b, e: {"begin": b, "end": e}
        gdocs = [
            {"path": "gen.md", "command": ["python3", "gen.py"], "region": block("<!-- B -->", "<!-- E -->")},
            {"path": "whole.md", "command": ["python3", "whole.py"], "region": "file"},
            {"path": "ret.md", "command": ["python3", "ret.py"], "region": "file"},
            {"path": "badgen.md", "command": ["python3", "bad.py"], "region": "file"},
            {"path": "stage.md", "command": ["python3", "stage.py"], "region": "file"},
            {"path": "reset.md", "command": ["python3", "reset.py"], "region": "file"},
            {"path": "trim.md", "command": ["python3", "trim.py"], "region": block("<!-- B2 -->", "<!-- E2 -->")}]
        gs = glane("gsetup", {GENERATED_DOCS: json.dumps({"docs": gdocs}), **gens,
                              "gen.md": "top\n<!-- B -->\n<!-- E -->\nbottom\n", "whole.md": "0\n", "ret.md": "gen 0\n",
                              "badgen.md": "x\n", "stage.md": "s\n", "reset.md": "r\n",
                              "trim.md": "hand\n<!-- B2 -->\n<!-- E2 -->\n", "plain.txt": "p\n"})
        land(gs, enqueue(gs, "gsetup"), 0)
        assert Train.split_region("x <!-- B --> y\n<!-- E -->\n", block("<!-- B -->", "<!-- E -->")) is None  # markers are whole lines
        ga = glane("ga", {"src/a.txt": "a", "gen.md": "top A\n<!-- B -->\n<!-- E -->\nbottom\n", "plain.txt": "pa\n"}, start="gsetup")
        gb = glane("gb", {"src/b.txt": "b", "gen.md": "top\n<!-- B -->\n<!-- E -->\nbottom B\n"}, start="gsetup")
        bad = {  # each ejects: a hand-text conflict, a conflict in an unlisted file, then generators that
                 # write a stray file, stage another file, move HEAD, or change text outside their region
            "gc": {"src/c.txt": "c", "gen.md": "top C\n<!-- B -->\n<!-- E -->\nbottom\n"},
            "gd": {"src/d.txt": "d", "plain.txt": "pd\n"},
            "ge": {"badgen.md": "hand\n"}, "gs": {"stage.md": "hand\n"}, "gr": {"reset.md": "hand\n"},
            "gt": {"trim.md": "hand  \n<!-- B2 -->\n<!-- E2 -->\n"}}
        lanes = {"ga": ga, "gb": gb, **{n: glane(n, f, start="gsetup") for n, f in bad.items()}}
        keys = {n: enqueue(w, n) for n, w in lanes.items()}
        with quiet():
            assert Train(ga, gate[0]).run(keys["ga"]) == 0
        got = {n: t.result(k)["status"] for n, k in keys.items()}
        assert got == {"ga": "landed", "gb": "landed", **{n: "ejected" for n in bad}}, got
        pull()
        assert (main / "gen.md").read_text() == "top A\n<!-- B -->\na.txt\nb.txt\n<!-- E -->\nbottom B\n", (main / "gen.md").read_text()
        assert (main / "whole.md").read_text() == "2\n", (main / "whole.md").read_text()  # both lanes wrote 1
        assert not (main / "strayfile").exists() and (main / "plain.txt").read_text() == "pa\n"
        assert git("status", "--porcelain", cwd=t.wt) == "", "the train worktree was left dirty"

        # A pick that turns out empty leaves HEAD on the previous commit (here main's tip,
        # whose gen.md is stale because gstale fast-forwarded without regenerating): never
        # regenerate into it, which would amend main's own commit.
        gstale = glane("gstale", {"src/z.txt": "z"}, regen=False)
        land(gstale, enqueue(gstale, "gstale"), 0)
        stale_tip = git("rev-parse", "origin/main", cwd=gstale)
        gg = glane("gg", {"gen.md": (ga / "gen.md").read_text()}, start="gsetup")  # main already has this change
        assert gland(gg, "gg") == "landed"
        sh("git fetch -q origin", main)
        assert git("rev-parse", "origin/main", cwd=main) == stale_tip, "the train rewrote main's own commit"

        # A deleted generated doc stays deleted (main moved, so this is a real pick).
        gf = glane("gf", {"whole.md": None})
        move_main("gmv")
        assert gland(gf, "gf") == "landed"
        pull()
        assert not (main / "whole.md").exists()

        # Retiring: a lane that drops a doc from the map and hand-writes it, against a main
        # that regenerated it, must not have its text emptied: the doc is no longer listed
        # identically at the tip, the lane's base and the lane, so the conflict ejects.
        retired = json.dumps({"docs": [d for d in gdocs if d["path"] != "ret.md"]})
        gq = glane("gq", {GENERATED_DOCS: retired, "ret.md": "hand guidance\n"}, regen=False)
        gm = glane("gm", {"ret.md": "gen 9\n"}, regen=False)
        land(gm, enqueue(gm, "gm"), 0)
        assert gland(gq, "gq") == "ejected"
        pull()
        assert (main / "ret.md").read_text() == "gen 9\n"

        # A symlinked doc is never regenerated (the generator would write through it).
        outside = tmp / "outside.md"
        outside.write_text("top\n<!-- B -->\n<!-- E -->\n")
        gsym = glane("gsym", {}, regen=False, links=[("gen.md", str(outside))])
        move_main("gmv2")
        assert gland(gsym, "gsym") == "ejected"
        assert outside.read_text() == "top\n<!-- B -->\n<!-- E -->\n"

        # A CRLF line in the hand-written text keeps its bytes through a merge of the block.
        gh1 = glane("gh1", {"gen.md": (main / "gen.md").read_text().replace("top A\n", "top A\r\n").replace("b.txt\n", "hand.txt\n")}, regen=False)
        gh2 = glane("gh2", {"src/h.txt": "h"})
        land(gh1, enqueue(gh1, "gh1"), 0)
        assert gland(gh2, "gh2") == "landed"
        pull()
        assert (main / "gen.md").read_bytes().startswith(b"top A\r\n<!-- B -->\na.txt\nb.txt\nh.txt\nz.txt\n"), (main / "gen.md").read_bytes()

        # Append-only tables (APPEND_TABLES): two lanes that each append a row land in train
        # order, main's rows first, and a hand edit around the table still merges; a lane that
        # edits an existing row, or also conflicts in another file, is still ejected.
        led = "intro\n## Changes\n\n| from | what |\n|---|---|\n| a1 | first |\n\nafter\n## Next\n\n| x |\n|---|\n"
        ts = glane("tsetup", {APPEND_TABLES: json.dumps({"tables": [{"path": "led.md", "heading": "## Changes"}]}),
                              "led.md": led}, regen=False)
        land(ts, enqueue(ts, "tsetup"), 0)
        row = lambda r: led.replace("| a1 | first |\n", f"| a1 | first |\n{r}")
        ta = glane("ta", {"led.md": row("| b2 | second |\n").replace("intro\n", "intro A\n"), "plain.txt": "pta\n"}, start="tsetup", regen=False)
        tb = glane("tb", {"led.md": row("| c3 | third |\n| d4 | fourth |\n").replace("after\n", "after B\n")}, start="tsetup", regen=False)
        tc = glane("tc", {"led.md": led.replace("| a1 | first |", "| a1 | edited |") .replace("|---|\n\n", "|---|\n| e5 | x |\n\n", 1)},
                   start="tsetup", regen=False)
        td = glane("td", {"led.md": row("| f6 | sixth |\n"), "plain.txt": "ptd\n"}, start="tsetup", regen=False)
        tkeys = {n: enqueue(w, n) for n, w in (("ta", ta), ("tb", tb), ("tc", tc), ("td", td))}
        with quiet():
            assert Train(ta, gate[0]).run(tkeys["ta"]) == 0
        got = {n: t.result(k)["status"] for n, k in tkeys.items()}
        assert got == {"ta": "landed", "tb": "landed", "tc": "ejected", "td": "ejected"}, got
        pull()
        want = row("| b2 | second |\n| c3 | third |\n| d4 | fourth |\n").replace("intro\n", "intro A\n").replace("after\n", "after B\n")
        assert (main / "led.md").read_text() == want, (main / "led.md").read_text()
        # A replay of a row main already holds adds nothing; the second table is never touched.
        te = glane("te", {"led.md": row("| b2 | second |\n| g7 | seventh |\n")}, start="tsetup", regen=False)
        assert gland(te, "te") == "landed"
        pull()
        assert (main / "led.md").read_text() == want.replace("| d4 | fourth |\n", "| d4 | fourth |\n| g7 | seventh |\n"), (main / "led.md").read_text()
        assert Train.split_table("## Changes\n## Other\n| a |\n|---|\n", "## Changes") is None  # never a later section's table
        assert git("status", "--porcelain", cwd=t.wt) == "", "the train worktree was left dirty"

    if part == "runner":
        # run-main runs origin/main's land-train.py, never the holder's checkout copy: here
        # the holder's copy refuses every train, and the landing still goes through.
        rms = glane("rmsetup", {RUNNER_PATH: Path(__file__).read_text(),
                                "scripts/runtime_main.py": "def covered_prefix(t, b, tips, good, *args): return good\n",
                                WATCH_PATH: Path(__file__).with_name("main-watch.py").read_text()}, regen=False)
        land(rms, enqueue(rms, "rmsetup"), 0)
        rmh = lane("rmh", "1")
        (rmh / "scripts").mkdir(exist_ok=True)
        sabotaged = Path(__file__).read_text().replace("    def run(self, key):\n", "    def run(self, key):\n        raise SystemExit(77)\n", 1)
        assert sabotaged != Path(__file__).read_text()
        (rmh / RUNNER_PATH).write_text(sabotaged)
        krm = enqueue(rmh, "rmh")
        r = subprocess.run([sys.executable, str(rmh / RUNNER_PATH), "run-main", "--key", krm], cwd=rmh, capture_output=True, text=True)
        assert r.returncode == 0 and "from origin/main" in r.stderr, (r.returncode, r.stderr[-800:])
        # A local branch named origin/main (here at the sabotaged copy's commit) must not be
        # what runs: run-main reads the fetched remote-tracking ref.
        rmh2 = lane("rmh2", "1")
        krm2 = enqueue(rmh2, "rmh2")
        sh("git checkout -q -b decoy && git add -A && git commit -qm decoy && git branch -f origin/main decoy && git checkout -q -", rmh)
        r = subprocess.run([sys.executable, str(rmh / RUNNER_PATH), "run-main", "--key", krm2], cwd=rmh, capture_output=True, text=True)
        assert r.returncode == 0, (r.returncode, r.stderr[-800:])
        assert t.result(krm2)["status"] == "landed", t.result(krm2)
        assert len(list(t.root.glob("runner-*.py"))) == 1, "the same main wrote a second runner file"
        sh("git branch -D origin/main decoy", rmh)
        # A waiter whose entry was resolved while it queued exits before any fetch: with
        # the remote unreachable, run-main still returns 0 at once.
        url = git("remote", "get-url", "origin", cwd=rmh)
        sh(f"git remote set-url origin {tmp / 'nowhere.git'}", rmh)
        try:
            r = subprocess.run([sys.executable, str(rmh / RUNNER_PATH), "run-main", "--key", krm2], cwd=rmh, capture_output=True, text=True, timeout=60)
        finally:
            sh(f"git remote set-url origin {url}", rmh)
        assert r.returncode == 0 and "no train to run" in r.stderr, (r.returncode, r.stderr[-500:])
        assert t.result(krm)["status"] == "landed", t.result(krm)

        # An affected-scope receipt counts at the train's claim under run-main, whose runner file
        # has no main-watch.py beside it: `alive` comes from origin/main's main-watch.py, here
        # against a heartbeat for this live process. With the heartbeat gone, the claim ejects.
        hb = t.root.parent / "fn64-main-watch"
        hb.mkdir(exist_ok=True)
        lstart = subprocess.run(["ps", "-o", "lstart=", "-p", str(os.getpid())], capture_output=True, text=True,
                                env=dict(os.environ, TZ="UTC", LC_ALL="C")).stdout.strip()

        def heartbeat(on):
            if on:
                (hb / "alive.json").write_text(json.dumps({"pid": os.getpid(), "started": lstart, "at": time.time()}))
                (hb / "state.json").write_text(json.dumps({"last_pass_at": time.time(), "last_green_at": time.time()}))
            else:
                (hb / "alive.json").unlink(missing_ok=True)

        def affected_run_main(name, before_claim=lambda: None):
            wt = lane(name, "1")
            Train(wt).record_receipt(git("rev-parse", "HEAD^{tree}", cwd=wt), dict(meta(), scope="affected", crates="c"))
            (wt / WATCH_PATH).write_text("raise SystemExit(1)\n")  # the lane's copy says dead; origin/main's decides
            key = enqueue(wt, name)
            before_claim()
            r = subprocess.run([sys.executable, str(wt / RUNNER_PATH), "run-main", "--key", key], cwd=wt,
                               capture_output=True, text=True)
            return t.result(key), r.stderr[-800:]
        heartbeat(True)
        got, err = affected_run_main("rma")
        assert got["status"] == "landed", ("an affected-scope receipt was rejected at claim with a live watcher", got, err)
        with quiet():
            got, err = affected_run_main("rmb", before_claim=lambda: heartbeat(False))
        assert got["status"] == "ejected" and "receipt" in got["reason"], ("claim ignored a dead watcher", got, err)

        # lock-run against a fake ship-lock: leave the queue once another train resolves
        # the entry, never stop a lock it holds, and give up only on a stall.
        fake = tmp / "fake-ship-lock.py"
        fake.write_text(
            "import json, os, signal, sys, time\n"
            "from pathlib import Path\n"
            "d = Path(os.environ['FAKE_LOCK']); cmd = sys.argv[1]\n"
            "if cmd == 'status':\n"
            "    o = d / 'owner.json'\n"
            "    print(json.dumps({'owner': json.loads(o.read_text()) if o.exists() else None})); sys.exit(0)\n"
            "holder = sys.argv[sys.argv.index('--holder') + 1]\n"
            "if os.environ.get('FAKE_ATTEMPT'):  # behave as a run-main that has started\n"
            "    import fcntl; fa = os.open(os.environ['FAKE_ATTEMPT'], os.O_CREAT | os.O_RDWR); fcntl.flock(fa, fcntl.LOCK_EX)\n"
            "    (d / 'started').touch()\n"
            "signal.signal(signal.SIGTERM, lambda *_: ((d / 'terminated').touch(), sys.exit(143)))\n"
            "while not os.environ.get('FAKE_ATTEMPT') and not (d / 'grant').exists():\n"
            "    time.sleep(0.02)\n"
            "if not os.environ.get('FAKE_ATTEMPT'):  # else the status stays stale: another holder\n"
            "    (d / 'owner.json').write_text(json.dumps({'holder': holder, 'pid': os.getpid()}))\n"
            "while not (d / 'done').exists():\n"
            "    time.sleep(0.02)\n"
            "(d / 'owner.json').unlink(missing_ok=True); sys.exit(0)\n")

        def lockrun(name, act, stall_s=60):
            d = tmp / f"lock-{name}"
            d.mkdir()
            os.environ["FAKE_LOCK"] = str(d)
            wt = lane(f"lr{name}", "1")
            k = enqueue(wt, f"lr{name}")
            (d / "owner.json").write_text(json.dumps({"holder": "someone-else", "pid": 1}))
            box = {}
            th = threading.Thread(target=lambda: box.update(rc=Train(wt).lock_run(
                k, str(fake), str(main), f"lr{name}", node=sys.executable, poll_s=0.05, stall_s=stall_s, signals=False)))
            with quiet():
                th.start()
                act(d, wt, k)
                th.join(timeout=30)
            assert not th.is_alive(), f"lock-run {name} did not return"
            Train(main).withdraw(k)  # out of the queue, so no later train here claims it
            return box["rc"], d, k

        def resolved_elsewhere(d, wt, k):
            time.sleep(0.3)
            Train(wt).resolve(json.loads((t.queue / f"{k}.json").read_text()), "landed", main="0" * 40, commit=None, note="test")
        rc, d, _ = lockrun("a", resolved_elsewhere)
        assert rc == 0 and (d / "terminated").exists(), rc

        def held_then_resolved(d, wt, k):
            (d / "owner.json").unlink()
            (d / "grant").touch()
            while not (d / "owner.json").exists():
                time.sleep(0.02)
            Train(wt).resolve(json.loads((t.queue / f"{k}.json").read_text()), "landed", main="0" * 40, commit=None, note="test")
            time.sleep(0.5)  # several polls with the entry resolved while this lane holds the lock
            (d / "done").touch()
        rc, d, _ = lockrun("b", held_then_resolved)
        assert rc == 0 and not (d / "terminated").exists(), "lock-run stopped a lock it held"

        def moving_then_still(d, wt, k):
            for i in range(10):  # progress (a new result) every 0.15 s outlives stall_s=0.5
                (t.results / f"zz-progress-{i}.json").write_text("{}")
                time.sleep(0.15)
            assert not (d / "terminated").exists(), "gave up while trains were moving"
        rc, d, k = lockrun("c", moving_then_still, stall_s=0.5)
        assert rc == 124 and (d / "terminated").exists(), rc

        # The lock passed to this child after a status read said another holder had it:
        # run-main holds the attempt lock, so a resolved entry or a stall must not stop it.
        def started_under_stale_status(d, wt, k):
            while not (d / "started").exists():
                time.sleep(0.02)
            Train(wt).resolve(json.loads((t.queue / f"{k}.json").read_text()), "landed", main="0" * 40, commit=None, note="test")
            time.sleep(1.0)  # many polls, past stall_s, with a stale owner and a resolved entry
            (d / "done").touch()
        os.environ["FAKE_ATTEMPT"] = str(Train(main).attempt_path("sg-lrd"))
        orig_attempt = Train.attempt_path
        Train.attempt_path = lambda self, key: Path(os.environ["FAKE_ATTEMPT"])
        try:
            rc, d, _ = lockrun("d", started_under_stale_status, stall_s=0.3)
        finally:
            Train.attempt_path = orig_attempt
            del os.environ["FAKE_ATTEMPT"]
        assert rc == 0 and not (d / "terminated").exists(), "lock-run stopped a child whose train had started"
        for f in t.results.glob("zz-progress-*.json"):
            f.unlink()

        good = {"holder": "g", "tree": "0" * 40, "enqueued": time.time()}
        # A queue entry whose tree is not a hex id is dropped, not read as a path.
        (t.queue / "nul.json").write_text(json.dumps(dict(good, key="nul", sha=git("rev-parse", "origin/main", cwd=main), pid=os.getpid(), tree="a\u0000b")))
        nl = lane("nl", "1")
        land(nl, enqueue(nl, "nl"), 0)
        assert not (t.queue / "nul.json").exists()

    if part == "patches":
        # Patch receipts (docs/CI.md, "Patch receipts"): a change that passed the full gate on
        # one base needs no new full gate on a newer base while main-watch is alive, and the
        # train still gates the merged tip, which catches a semantic conflict with what main
        # gained meanwhile.
        alive = [True]
        real_alive = Train.watcher_alive
        Train.watcher_alive = lambda self: alive[0]

        def patch(wt, sha=None):
            sha = sha or git("rev-parse", "HEAD", cwd=wt)
            return Train(wt).record_patch_receipt(git("rev-parse", f"{sha}^{{tree}}", cwd=wt), sha, meta())
        try:
            move_main_file = lane("pr-api0", "v1\n", "pr_api")
            land(move_main_file, enqueue(move_main_file, "pr-api0"), 0)
            api = lane("pr-api", "v2\n", "pr_api")  # replaces v1
            assert patch(api)
            caller = lane("pr-caller", "needs pr_api v1\n", "pr_caller")  # textually clear of pr_api
            land(caller, enqueue(caller, "pr-caller"), 0)
            sh("git fetch -q origin && git rebase -q origin/main", api)  # what sync-main.sh does
            ta, sha = Train(api), git("rev-parse", "HEAD", cwd=api)
            assert not ta.full_receipt(git("rev-parse", "HEAD^{tree}", cwd=api))
            assert (ta.landable(sha) or "").startswith("patch receipt"), ta.landable(sha)
            alive[0] = False
            with quiet():
                assert ta.landable(sha) is None, "a patch receipt counted with no live watcher"
            alive[0] = True
            os.environ["FN64_LAND_MAX_BEHIND"] = "0"
            try:
                assert ta.landable(sha) is None, "a patch receipt older than land.sh's stale-base limit counted"
            finally:
                del os.environ["FN64_LAND_MAX_BEHIND"]
            os.environ["FN64_LAND_MAX_AGE_S"] = "-1"
            try:
                assert ta.landable(sha) is None, "a patch receipt older than land.sh's stale-age limit counted"
            finally:
                del os.environ["FN64_LAND_MAX_AGE_S"]
            saw = tmp / "gate-saw-conflict"
            gate[0] = (f"if test -e pr_caller && grep -q v2 pr_api; then touch {saw}; exit 1; fi; "
                       "test ! -e bad")  # the caller breaks on v2
            k_api = enqueue(api, "pr-api")
            land(api, k_api, 1)
            gate[0] = "test ! -e bad"
            assert saw.exists(), "the train's gate never ran on the conflicting tip"
            assert "failed with this commit" in Train(api).result(k_api)["reason"], Train(api).result(k_api)
            sh("git fetch -q origin", main)
            assert git("show", "origin/main:pr_api", cwd=main) == "v1", "the ejected change reached main"
            # The same receipt does not reach back: recorded on the newer base, it does not
            # count for the change on an older one.
            ok = lane("pr-ok", "1\n", "pr_ok")
            before = git("rev-parse", "HEAD", cwd=ok)
            move_main("pr-mv")
            sh("git fetch -q origin && git rebase -q origin/main", ok)
            after = git("rev-parse", "HEAD", cwd=ok)
            assert patch(ok, after)
            assert Train(ok).patch_receipt(before) is None, "a newer base's patch receipt counted for an older base"
            # A clean change with only a patch receipt lands through the train's own gate.
            move_main("pr-mv2")
            sh("git fetch -q origin && git rebase -q origin/main", ok)
            # The watcher dies between enqueue and claim: the claim refuses the receipt.
            k_ok = enqueue(ok, "pr-ok")
            alive[0] = False
            land(ok, k_ok, 1)
            alive[0] = True
            assert "no full-gate receipt" in Train(ok).result(k_ok)["reason"], Train(ok).result(k_ok)
            land(ok, enqueue(ok, "pr-ok"), 0)
            assert "pr_ok" in main_files()
            # An edited change, or an edited receipt, has none.
            ed = lane("pr-ed", "1\n", "pr_ed")
            k = patch(ed)
            move_main("pr-mv3")
            sh("git fetch -q origin && git rebase -q origin/main", ed)
            assert Train(ed).landable(git("rev-parse", "HEAD", cwd=ed))
            sh("echo 2 > pr_ed && git commit -qam edit", ed)
            assert Train(ed).landable(git("rev-parse", "HEAD", cwd=ed)) is None, "an edited change kept the receipt"
            sh("git reset -q --hard HEAD~1", ed)
            doc = json.loads((t.patch_receipts / k).read_text())
            (t.patch_receipts / k).write_text(json.dumps(dict(doc, holder="someone-else")))  # only the MAC covers this
            assert Train(ed).landable(git("rev-parse", "HEAD", cwd=ed)) is None, "an edited receipt counted"
            (t.patch_receipts / k).write_text(json.dumps(dict(doc, mac="\u00e9" * 64)))  # not hex: no crash, no receipt
            assert Train(ed).landable(git("rev-parse", "HEAD", cwd=ed)) is None, "a malformed MAC counted"
            # Two different edits with one key: the replay, not the key, decides. A block repeated
            # under one function heading normalizes to the same diff wherever it changes.
            block = "".join(f"        x{i} = {i}\n" for i in range(3))
            body = f"def f():\n    if admin:\n{block}        allow = False\n{block}    if guest:\n{block}        allow = False\n{block}"
            col0 = lane("pr-col0", body, "pr_col.py")
            land(col0, enqueue(col0, "pr-col0"), 0)
            adm = lane("pr-adm", body.replace("allow = False", "allow = True", 1), "pr_col.py")
            gst = lane("pr-gst", body[::-1].replace("False"[::-1], "True"[::-1], 1)[::-1], "pr_col.py")
            assert patch_key(adm, "origin/main", "HEAD") == patch_key(gst, "origin/main", "HEAD"), "no key collision to test"
            assert patch(adm)
            assert Train(gst).patch_receipt(git("rev-parse", "HEAD", cwd=gst)) is None, \
                "another edit with the same key counted"
            # Main landed the same change and then reverted it. The gated commit, re-applied onto
            # that main, replays cleanly, but the train would skip an unrebased copy (git cherry):
            # no receipt, or the change the revert removed would come back.
            rv = lane("pr-rv", "1\n", "pr_rv")
            assert patch(rv)
            rv_sha = git("rev-parse", "HEAD", cwd=rv)
            same = lane("pr-rv-same", "1\n", "pr_rv")
            land(same, enqueue(same, "pr-rv-same"), 0)
            back = lane("pr-rv-back", "1\n", "pr_rv_back")
            sh("git rm -q pr_rv && git commit -q --amend -m revert", back)
            receipt(back)
            land(back, enqueue(back, "pr-rv-back"), 0)
            sh(f"git fetch -q origin && git reset -q --hard origin/main && git cherry-pick {rv_sha}", rv)
            rsha = git("rev-parse", "HEAD", cwd=rv)
            assert git("merge-tree", "--write-tree", f"--merge-base={rv_sha}~1", "origin/main", rv_sha,
                       cwd=rv).split("\n")[0] == git("rev-parse", "HEAD^{tree}", cwd=rv), "no clean replay to test"
            assert Train(rv).patch_receipt(rsha) is None, "a change main landed and reverted came back on a patch receipt"
            # The receipt is issued only for the commit whose tree was gated, and only for a lane
            # with no merge commit.
            assert patch(adm) and Train(adm).record_patch_receipt(
                git("rev-parse", "HEAD^{tree}", cwd=gst), git("rev-parse", "HEAD", cwd=adm), meta()) is None, \
                "a patch receipt was issued for a commit that is not the gated tree"
            mg = lane("pr-mg", "1\n", "pr_mg")
            sh("git checkout -q -b pr-mg-side HEAD~1 && echo 1 > pr_side && git add . && git commit -qm side"
               " && git checkout -q pr-mg && git merge -q --no-edit pr-mg-side", mg)
            assert patch(mg) is None, "a patch receipt was issued for a lane with a merge commit"
            # A base that changed within the patch's context lines gives another key.
            ctx = tmp / "ctx"
            sh(f"git init -q -b main {ctx} && cd {ctx} && seq 0 9 > f && git add . && git commit -qm base"
               " && sed -i.bak 's/^2$/two/' f && git commit -qam patch"
               " && git checkout -q -b near main~1 && sed -i.bak 's/^5$/five/' f && git commit -qam near"
               " && git cherry-pick main", tmp)
            assert patch_key(ctx, "near~1", "near") != patch_key(ctx, "main~1", "main"), \
                "a base that changed within the patch's context kept its key"
            # Whitespace is part of the change: Python indentation is code.
            ws = tmp / "ws"
            sh(f"git init -q -b main {ws} && cd {ws} && printf 'if x:\\n    a()\\n' > f.py && git add . && git commit -qm a", tmp)
            sh("printf 'if x:\\n    a()\\nb()\\n' > f.py && git commit -qam out", ws)
            sh("git checkout -q -b in HEAD~1 && printf 'if x:\\n    a()\\n    b()\\n' > f.py && git commit -qam in", ws)
            assert patch_key(ws, "HEAD~1", "HEAD") != patch_key(ws, "main~1", "main"), "an indentation change kept its key"
        finally:
            Train.watcher_alive = real_alive
    return 0


def main(argv):
    if argv == ["--self-test"]:
        return self_test()
    if len(argv) == 2 and argv[0] == "--self-test-part" and argv[1] in SELF_TEST_PARTS:
        with tempfile.TemporaryDirectory() as tmp:
            return self_test_part(argv[1], Path(tmp))
    if argv == ["--self-test-evict"]:
        evict_guard_test()
        print("land-train eviction guards ok")
        return 0
    if argv == ["--check-map"]:
        return check_map()
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    en = sub.add_parser("enqueue")
    en.add_argument("--holder", required=True)
    en.add_argument("--sha", required=True)
    en.add_argument("--pid", type=int, default=os.getppid())
    cr = sub.add_parser("check-revert", help="refuse a commit that undoes recent main commits")
    cr.add_argument("--sha", required=True)
    cr.add_argument("--reason", help="the revert is intended: add an Allow-Revert trailer with this reason to HEAD")
    cc = sub.add_parser("check-ci", help="fail closed when the latest completed authoritative main CI workflow is red")
    cc.add_argument("--repo", default=os.environ.get("FN64_CI_REPO") or CI_DEFAULT_REPO)
    cc.add_argument("--branch", default=CI_DEFAULT_BRANCH)
    cc.add_argument("--workflow", action="append", dest="workflows",
                    help="workflow file/name/id to check (repeatable; defaults to scheduled-main.yml, ci.yml, portable-tests.yml)")
    cc.add_argument("--main-head", default=None,
                    help="optional 40-hex origin/main HEAD SHA (defaults to refs/remotes/origin/main when in a git checkout)")
    cc.add_argument("--allow-red-ci", action="store_true",
                    help="allow landing despite red main CI (strictly for CI-recovery commits; always logged)")
    hr = sub.add_parser("has-receipt")
    hr.add_argument("--sha", required=True)
    hr.add_argument("--full", action="store_true", help="only a receipt whose gate covered the whole workspace")
    hr.add_argument("--exhaustive", action="store_true", help="only an exhaustive full receipt (for main-watch)")
    rr = sub.add_parser("record-receipt")
    rr.add_argument("--flagship", type=Path)
    rr.add_argument("--train", action="store_true")
    rr.add_argument("--tree", required=True)
    rr.add_argument("--head", required=True)
    rr.add_argument("--steps", type=int, required=True)
    rr.add_argument("--holder", required=True)
    rr.add_argument("--run-id", required=True)
    rr.add_argument("--log", required=True)
    rr.add_argument("--scope", choices=["full", "affected"], default="full")
    rr.add_argument("--scoped", action="store_true", help="mark a full-scope receipt as diff-scoped (not exhaustive)")
    rr.add_argument("--non-rust", action="store_true", help="mark a receipt as strictly non-Rust (never satisfies --full or --exhaustive)")
    rr.add_argument("--crates", default="")
    rr.add_argument("--skipped-lanes", default="", help="comma-separated lanes the gate skipped (affected scope only)")
    for name in ("run", "run-main", "withdraw", "status"):
        sub.add_parser(name).add_argument("--key", required=True)
    lr = sub.add_parser("lock-run")
    for flag in ("--key", "--ship-lock", "--repo", "--holder"):
        lr.add_argument(flag, required=True)
    fin = sub.add_parser("finish")
    fin.add_argument("--key", required=True)
    fin.add_argument("--lock-rc", type=int, required=True)
    ns = ap.parse_args(argv)
    if ns.cmd == "check-ci":
        try:
            env_allow = allow_red_ci_from_env()
        except ValueError as err:
            print(str(err), file=sys.stderr)
            return 2
        if ns.workflows:
            workflows = tuple(ns.workflows)
        elif os.environ.get("FN64_CI_WORKFLOWS", "").strip():
            workflows = tuple(w.strip() for w in os.environ["FN64_CI_WORKFLOWS"].split(",") if w.strip())
        else:
            workflows = CI_DEFAULT_WORKFLOWS
        main_head = ns.main_head
        if main_head is None:
            r_head = git("rev-parse", "--verify", "-q", f"{MAIN_REF}^{{commit}}", cwd=os.getcwd(), check=False)
            if r_head.returncode == 0 and re.fullmatch(r"[0-9a-f]{40}", r_head.stdout.strip()):
                main_head = r_head.stdout.strip()
        rc, msg = evaluate_main_ci(
            repo=ns.repo,
            workflows=workflows,
            branch=ns.branch,
            allow_red_ci=bool(ns.allow_red_ci or env_allow),
            main_head=main_head,
            repo_cwd=os.getcwd(),
        )
        print(msg, file=sys.stderr)
        return rc
    t = Train(os.getcwd())
    if ns.cmd == "enqueue":
        print(t.enqueue(ns.holder, ns.sha, ns.pid))
        return 0
    if ns.cmd == "check-revert":
        sha = git("rev-parse", "--verify", f"{ns.sha}^{{commit}}", cwd=t.cwd)
        found = lane_revert_findings(t.cwd, sha)
        if found and ns.reason is not None:
            reason = " ".join(ns.reason.split())
            if not reason:
                raise SystemExit("land-train: --reason needs words: why main should lose these commits")
            if sha != git("rev-parse", "HEAD", cwd=t.cwd) or git("status", "--porcelain", "--untracked-files=no", cwd=t.cwd):
                raise SystemExit("land-train: --reason amends HEAD, so --sha must be HEAD and the tracked tree clean")
            trailers = [x for c in sorted({c for _, c, _, _ in found}) for x in ("--trailer", f"Allow-Revert: {c} {reason}")]
            git("commit", "-q", "--amend", "--no-edit", *trailers, cwd=t.cwd)
            sha = git("rev-parse", "HEAD", cwd=t.cwd)
            print(f"land-train: HEAD is now {sha[:12]}, with an Allow-Revert trailer for "
                  f"{', '.join(sorted({c[:12] for _, c, _, _ in found}))}", file=sys.stderr)
            found = lane_revert_findings(t.cwd, sha)
        if found:
            print(describe_reverts(t.cwd, sha, found), file=sys.stderr)
            return 1
        return 0
    if ns.cmd == "has-receipt":
        return 0 if t.landable(ns.sha, ns.full or ns.exhaustive, ns.exhaustive) else 1
    if ns.cmd == "record-receipt":
        if not re.fullmatch(r"[0-9a-f]{40,64}", ns.tree):
            raise SystemExit(f"land-train: not a tree id: {ns.tree!r}")
        if not Path(ns.log).is_file():
            raise SystemExit(f"land-train: gate log not found: {ns.log}")
        meta = dict(head=ns.head, steps=ns.steps, holder=ns.holder, run_id=ns.run_id, log=str(Path(ns.log).resolve()),
                    scope=ns.scope, scoped=ns.scoped, non_rust=ns.non_rust, crates=ns.crates,
                    skipped_lanes=[x for x in ns.skipped_lanes.split(",") if x],
                    allow_revert=allowed_reverts(t.cwd, ns.head) if re.fullmatch(r"[0-9a-f]{40,64}", ns.head) else [])
        if ns.flagship:
            meta["flagship"] = json.loads(ns.flagship.read_bytes())
        meta["train"] = ns.train
        t.record_receipt(ns.tree, meta)
        if not ns.train and ns.scope == "full" and not ns.scoped and not ns.non_rust:
            t.record_patch_receipt(ns.tree, ns.head, meta)
        return 0
    if ns.cmd == "withdraw":
        t.withdraw(ns.key)
        return 0
    if ns.cmd == "status":
        return t.status(ns.key)
    if ns.cmd == "finish":
        return t.finish(ns.key, ns.lock_rc)
    if ns.cmd == "lock-run":
        return t.lock_run(ns.key, ns.ship_lock, ns.repo, ns.holder)
    if ns.cmd == "run-main":
        t.run_main(ns.key)  # does not return
    if ns.cmd == "run":
        if not hasattr(os, "waitid"):
            raise SystemExit("land-train: `run` needs Python 3.10+ (os.waitid) to stop a gate's leftovers")
        t.install_handlers()
        try:
            return t.run(ns.key)
        except Stopped as stop:
            log(f"stopped by signal {stop.signum}; the gate and git have finished")
            return 128 + stop.signum
        except Exception:
            if t.stop is None:
                raise
            log(f"stopped by signal {t.stop[0]} (a git command it interrupted failed)")
            return 128 + t.stop[0]
    raise SystemExit(f"land-train: no handler for {ns.cmd!r}")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
