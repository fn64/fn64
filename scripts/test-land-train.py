#!/usr/bin/env python3
"""Unit and CLI integration tests for the main CI status gate in land-train.py and land.sh."""
from __future__ import annotations

import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LAND_TRAIN = ROOT / "scripts" / "land-train.py"
LAND_SH = ROOT / "scripts" / "land.sh"

GATE_ENV_KEYS = (
    "FN64_GATE_TIMINGS",
    "FN64_GATE_RUN_ID",
    "FN64_GATE_MODE",
    "FN64_GATE_EVENTS",
    "FN64_GATE_KEY",
    "FN64_ALLOW_RED_CI",
    "FN64_CI_REPO",
    "FN64_CI_WORKFLOWS",
)


def load_land_train():
    spec = importlib.util.spec_from_file_location("land_train_ci_mod", LAND_TRAIN)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


lt = load_land_train()


class FlagshipRevert(unittest.TestCase):
    def test_reverting_engine_cannot_reuse_old_docs_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def git(*args):
                return subprocess.check_output(["git", "-c", "user.name=Test", "-c", "user.email=t@example.invalid",
                                                "-c", "commit.gpgsign=false", *args], cwd=root, text=True).strip()

            git("init", "-q")
            git("commit", "--allow-empty", "-qm", "base")
            git("update-ref", lt.MAIN_REF, "HEAD")
            log = root / "docs.md"
            log.touch()
            git("add", "docs.md")
            git("commit", "-qm", "docs")
            train = lt.Train(root)
            docs, tree = git("rev-parse", "HEAD"), git("rev-parse", "HEAD^{tree}")
            meta = dict(head=docs, steps=1, run_id="docs", log=str(log), holder="test")
            train.record_receipt(tree, meta)
            self.assertTrue(train.landable(docs))
            git("update-ref", lt.MAIN_REF, docs)
            code = root / "crates/fn64-runtime/src/lib.rs"
            code.parent.mkdir(parents=True)
            code.touch()
            git("add", "crates")
            git("commit", "-qm", "engine")
            git("update-ref", lt.MAIN_REF, "HEAD")
            git("revert", "--no-edit", "HEAD")
            tip = git("rev-parse", "HEAD")
            self.assertEqual(tree, git("rev-parse", "HEAD^{tree}"))
            self.assertTrue(train.needs_flagship(tree, tip))
            self.assertIsNone(train.landable(tip))
            self.assertFalse(train.full_receipt(tree, tip=tip))
            self.assertFalse(train.train_receipt(tree, tip))


def make_run(
    run_id: int,
    workflow_name: str,
    *,
    status: str = "completed",
    conclusion: str = "success",
    head_sha: str = "8a86d36c0fd7af944e477bf7c12ee3b17d2947b6",
    created_at: str = "2027-01-01T12:00:00Z",
    url: str | None = None,
    event: str | None = None,
) -> dict:
    resolved_event = (
        ("schedule" if "scheduled" in workflow_name.lower() else "push")
        if event is None
        else event
    )
    rec = {
        "databaseId": run_id,
        "workflowName": workflow_name,
        "headSha": head_sha,
        "status": status,
        "conclusion": conclusion,
        "createdAt": created_at,
        "url": url or f"https://github.com/fn64/fn64/actions/runs/{run_id}",
    }
    if resolved_event is not None:
        rec["event"] = resolved_event
    return rec


def make_job(name: str, conclusion: str = "success", url: str | None = None) -> dict:
    return {
        "name": name,
        "status": "completed",
        "conclusion": conclusion,
        "url": url or f"https://github.com/fn64/fn64/actions/runs/1/job/{abs(hash(name)) % 100000}",
    }


def fake_runner_from_fixtures(
    runs_by_workflow: dict[str, list[dict] | Exception | tuple[int, str]],
    jobs_by_run_id: dict[int, list[dict] | Exception | tuple[int, str]] | None = None,
    status_runs_by_workflow: dict[tuple[str, str], list[dict] | Exception | tuple[int, str]] | None = None,
    *,
    filter_by_event_flag: bool = True,
):
    """Build a mock subprocess.run callable for run_gh_json / evaluate_main_ci."""
    jobs_by_run_id = jobs_by_run_id or {}
    status_runs_by_workflow = status_runs_by_workflow or {}
    calls: list[list[str]] = []

    def runner(cmd, *, capture_output=True, text=True, timeout=None):
        calls.append(list(cmd))
        assert cmd[0] == "gh", cmd
        if cmd[1:3] == ["run", "list"]:
            wf = cmd[cmd.index("--workflow") + 1]
            ev_filter = cmd[cmd.index("--event") + 1] if "--event" in cmd else None
            if "--status" in cmd:
                st = cmd[cmd.index("--status") + 1]
                outcome = status_runs_by_workflow.get((wf, st), [])
            else:
                outcome = runs_by_workflow[wf]
            if isinstance(outcome, Exception):
                raise outcome
            if isinstance(outcome, tuple):
                rc, stderr = outcome
                return subprocess.CompletedProcess(cmd, rc, stdout="", stderr=stderr)
            if filter_by_event_flag and ev_filter is not None:
                outcome = [r for r in outcome if (r.get("event") or "").lower() == ev_filter.lower()]
            return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(outcome), stderr="")
        if cmd[1:3] == ["run", "view"]:
            run_id = int(cmd[3])
            outcome = jobs_by_run_id[run_id]
            if isinstance(outcome, Exception):
                raise outcome
            if isinstance(outcome, tuple):
                rc, stderr = outcome
                return subprocess.CompletedProcess(cmd, rc, stdout="", stderr=stderr)
            return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps({"jobs": outcome}), stderr="")
        raise AssertionError(f"unexpected gh invocation: {cmd}")

    return runner, calls


class MainCIGateUnitTests(unittest.TestCase):
    def setUp(self):
        for k in GATE_ENV_KEYS:
            os.environ.pop(k, None)

    def test_green_latest_completed_runs_pass(self):
        runner, calls = fake_runner_from_fixtures({
            "scheduled-main.yml": [make_run(101, "Scheduled main CI", conclusion="success")],
            "ci.yml": [make_run(102, "CI", conclusion="success")],
            "portable-tests.yml": [make_run(103, "Portable tests", conclusion="success")],
        })
        rc, msg = lt.evaluate_main_ci(runner=runner, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_OK, msg)
        self.assertIn("main CI ok", msg)
        self.assertIn("scheduled-main.yml: success @ 8a86d36c", msg)
        # Fast path: zero `gh run view` calls when all latest runs are green.
        self.assertEqual(len(calls), 3)

    def test_in_progress_and_cancelled_with_prior_green_pass(self):
        runner, calls = fake_runner_from_fixtures({
            "scheduled-main.yml": [
                make_run(202, "Scheduled main CI", status="in_progress", conclusion="", created_at="2027-01-01T15:17:00Z"),
                make_run(201, "Scheduled main CI", status="completed", conclusion="success", created_at="2027-01-01T12:17:00Z"),
            ],
            "ci.yml": [
                make_run(303, "CI", status="queued", conclusion="", created_at="2027-01-01T15:30:00Z"),
                make_run(302, "CI", status="completed", conclusion="cancelled", created_at="2027-01-01T15:00:00Z"),
                make_run(301, "CI", status="completed", conclusion="success", created_at="2027-01-01T14:00:00Z"),
            ],
            "portable-tests.yml": [
                make_run(402, "Portable tests", status="in_progress", conclusion="", created_at="2027-01-01T15:30:00Z"),
                make_run(401, "Portable tests", status="completed", conclusion="success", created_at="2027-01-01T14:00:00Z"),
            ],
        })
        rc, msg = lt.evaluate_main_ci(runner=runner, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_OK, msg)
        self.assertIn("[1 in progress]", msg)
        self.assertEqual(len(calls), 3)

    def test_red_run_refused_with_run_url_and_failing_jobs(self):
        fail_url = "https://github.com/fn64/fn64/actions/runs/53121302124"
        job_url = "https://github.com/fn64/fn64/actions/runs/53121302124/job/164497022405"
        runner, _calls = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [make_run(500, "Scheduled main CI", conclusion="success",
                                                created_at="2027-01-01T09:17:00Z")],
                "ci.yml": [make_run(501, "CI", conclusion="success", created_at="2027-01-01T09:46:42Z")],
                "portable-tests.yml": [
                    make_run(53121302124, "Portable tests", conclusion="failure", url=fail_url,
                             head_sha="3ff6cc41ad821a505cc8f5d58fe3a69f76554470",
                             created_at="2027-01-01T09:46:42Z"),
                ],
            },
            {
                53121302124: [
                    make_job("portable harness 1/1 (ubuntu-latest)", "success"),
                    make_job("known-failing (tracked) abi 1/1 (ubuntu-latest)", "failure"),
                    make_job("portable shell-ui 1/1 (ubuntu-latest)", "failure", url=job_url),
                ],
            },
        )
        rc, msg = lt.evaluate_main_ci(runner=runner, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_RED)
        self.assertIn("refusing to land because main CI is RED", msg)
        self.assertIn(fail_url, msg)
        self.assertIn("portable shell-ui 1/1 (ubuntu-latest)", msg)
        self.assertIn(job_url, msg)
        self.assertNotIn("known-failing (tracked) abi", msg)
        self.assertIn("--allow-red-ci", msg)
        self.assertIn("FN64_ALLOW_RED_CI=1", msg)

    def test_red_run_allowed_with_explicit_override_and_logged_loudly(self):
        fail_url = "https://github.com/fn64/fn64/actions/runs/9001"
        runner, _calls = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [make_run(9001, "Scheduled main CI", conclusion="failure", url=fail_url)],
                "ci.yml": [make_run(9002, "CI", conclusion="success")],
                "portable-tests.yml": [make_run(9003, "Portable tests", conclusion="success")],
            },
            {
                9001: [make_job("ci / cargo nextest (workspace)", "failure")],
            },
        )
        rc, msg = lt.evaluate_main_ci(allow_red_ci=True, runner=runner, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_OK)
        self.assertIn("WARNING: allowing landing despite RED main CI", msg)
        self.assertIn(fail_url, msg)
        self.assertIn("ci / cargo nextest (workspace)", msg)

    def test_tracked_only_known_failing_run_passes(self):
        runner, _calls = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [],
                "ci.yml": [make_run(601, "CI", conclusion="success")],
                "portable-tests.yml": [make_run(602, "Portable tests", conclusion="failure")],
            },
            {
                602: [
                    make_job("portable shell-ui 1/1 (ubuntu-latest)", "success"),
                    make_job("portable tests (all)", "success"),
                    make_job("known-failing (tracked) abi 1/1 (ubuntu-latest)", "failure"),
                ],
            },
        )
        rc, msg = lt.evaluate_main_ci(runner=runner, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_OK, msg)
        self.assertIn("tracked-only failure", msg)

    def test_startup_failure_with_zero_jobs_fails_closed(self):
        runner, _calls = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [make_run(701, "Scheduled main CI", conclusion="startup_failure")],
                "ci.yml": [make_run(702, "CI", conclusion="success")],
                "portable-tests.yml": [make_run(703, "Portable tests", conclusion="success")],
            },
            {701: []},
        )
        rc, msg = lt.evaluate_main_ci(runner=runner, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_RED)
        self.assertIn("startup_failure", msg)

    def test_red_run_still_refused_if_job_view_errors(self):
        runner, _calls = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [make_run(711, "Scheduled main CI", conclusion="failure")],
                "ci.yml": [make_run(712, "CI", conclusion="success")],
                "portable-tests.yml": [make_run(713, "Portable tests", conclusion="success")],
            },
            {711: (1, "HTTP 502: Bad Gateway")},
        )
        rc, msg = lt.evaluate_main_ci(runner=runner, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_RED)
        self.assertIn("could not fetch job list", msg)

    def test_transient_gh_network_error_retries_and_recovers(self):
        attempts = {"ci.yml": 0}

        def flaky_runner(cmd, *, capture_output=True, text=True, timeout=None):
            wf = cmd[cmd.index("--workflow") + 1]
            if wf == "ci.yml":
                attempts["ci.yml"] += 1
                if attempts["ci.yml"] == 1:
                    return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="HTTP 503: Service Unavailable")
            return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps([make_run(800, wf)]), stderr="")

        rc, msg = lt.evaluate_main_ci(runner=flaky_runner, retries=1, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_OK, msg)
        self.assertEqual(attempts["ci.yml"], 2)

    def test_auth_error_fails_closed_without_retry_and_distinct_from_red(self):
        runner, calls = fake_runner_from_fixtures({
            "scheduled-main.yml": (1, "To get started with GitHub CLI, please run:  gh auth login"),
            "ci.yml": [make_run(801, "CI")],
            "portable-tests.yml": [make_run(802, "Portable tests")],
        })
        rc, msg = lt.evaluate_main_ci(runner=runner, retries=2, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_ERROR)
        self.assertIn("could not verify main CI via gh", msg)
        self.assertIn("not a confirmed red CI run", msg)
        # Auth errors must not burn retries.
        self.assertEqual(sum(1 for c in calls if "scheduled-main.yml" in c), 1)

    def test_missing_gh_timeout_and_invalid_json_fail_closed(self):
        for err_outcome, expected_kind in (
            (FileNotFoundError("gh"), "missing_gh"),
            (subprocess.TimeoutExpired(["gh"], 20), "timeout"),
        ):
            with self.subTest(expected_kind=expected_kind):
                runner, _calls = fake_runner_from_fixtures({
                    "scheduled-main.yml": err_outcome,
                    "ci.yml": [make_run(811, "CI")],
                    "portable-tests.yml": [make_run(812, "Portable tests")],
                })
                rc, msg = lt.evaluate_main_ci(runner=runner, retries=0, retry_delay=0)
                self.assertEqual(rc, lt.CI_EXIT_ERROR)
                self.assertIn("could not verify main CI via gh", msg)

        def bad_json_runner(cmd, **_kw):
            return subprocess.CompletedProcess(cmd, 0, stdout="{not json", stderr="")

        rc, msg = lt.evaluate_main_ci(runner=bad_json_runner, retries=0, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_ERROR)
        self.assertIn("invalid JSON", msg)

    def test_all_workflows_empty_fails_closed_unless_overridden(self):
        runner, _calls = fake_runner_from_fixtures({
            "scheduled-main.yml": [],
            "ci.yml": [make_run(821, "CI", conclusion="cancelled")],
            "portable-tests.yml": [make_run(822, "Portable tests", status="in_progress", conclusion="")],
        })
        rc, msg = lt.evaluate_main_ci(runner=runner, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_ERROR)
        self.assertIn("no completed non-cancelled main CI run", msg)

        rc_override, msg_override = lt.evaluate_main_ci(allow_red_ci=True, runner=runner, retry_delay=0)
        self.assertEqual(rc_override, lt.CI_EXIT_OK)
        self.assertIn("WARNING: no completed non-cancelled main CI run", msg_override)

    def test_buried_conclusive_run_found_behind_cancelled_window(self):
        """When the initial 30-run window has only cancelled runs, fallback status queries find
        the newest conclusive run (and refuse if a buried failure is newer than buried success)."""
        cancelled_window = [
            make_run(1000 + i, "CI", conclusion="cancelled", created_at=f"2027-01-01T10:{i:02d}:00Z")
            for i in range(5)
        ]
        fail_url = "https://github.com/fn64/fn64/actions/runs/51908914854"
        runner, calls = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [],
                "ci.yml": cancelled_window,
                "portable-tests.yml": [make_run(1200, "Portable tests", conclusion="success")],
            },
            {
                51908914854: [make_job("doc-drift lint", "failure")],
            },
            status_runs_by_workflow={
                ("ci.yml", "success"): [make_run(49488992771, "CI", conclusion="success",
                                                 created_at="2026-12-15T07:33:08Z")],
                ("ci.yml", "failure"): [make_run(51908914854, "CI", conclusion="failure",
                                                 created_at="2026-12-26T06:24:56Z", url=fail_url)],
            },
        )
        rc, msg = lt.evaluate_main_ci(runner=runner, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_RED, msg)
        self.assertIn(fail_url, msg)
        self.assertIn("doc-drift lint", msg)
        # Fallback queried all 4 conclusive statuses for ci.yml with --event push,
        # and skipped fallback for empty scheduled-main.yml.
        ci_status_calls = [c[c.index("--status") + 1] for c in calls if "ci.yml" in c and "--status" in c]
        self.assertEqual(ci_status_calls, list(lt.CI_CONCLUSIVE_STATUSES))
        for c in calls:
            if "ci.yml" in c or "portable-tests.yml" in c:
                self.assertIn("--event", c)
                self.assertEqual(c[c.index("--event") + 1], "push")
            elif "scheduled-main.yml" in c:
                self.assertNotIn("--event", c)
        self.assertEqual([c for c in calls if "scheduled-main.yml" in c and "--status" in c], [])

    def test_push_workflows_filter_event_push_and_non_push_cannot_shadow(self):
        """Push workflows pass `--event push` and strictly require `event == 'push'`, so
        manual `workflow_dispatch`, `pull_request`, `workflow_call`, or event-less runs can
        never shadow push runs or falsely supersede a scheduled failure, while
        `scheduled-main.yml` schedule runs still evaluate normally."""
        red_push_url = "https://github.com/fn64/fn64/actions/runs/4100"
        old_sha = "aaaaaaaa" * 5
        new_sha = "bbbbbbbb" * 5

        # 1. Newer green `workflow_dispatch` / `pull_request` on push workflow MUST NOT
        # shadow an older red `push` run (tested BOTH with gh-side --event filtering AND
        # with gh-side filtering disabled to prove Python defense-in-depth!).
        for enforce_gh_flag in (True, False):
            with self.subTest(case="green_dispatch_cannot_shadow_red_push", enforce_gh_flag=enforce_gh_flag):
                runner, calls = fake_runner_from_fixtures(
                    {
                        "scheduled-main.yml": [
                            make_run(4000, "Scheduled main CI", conclusion="success",
                                     head_sha=old_sha, created_at="2027-01-01T09:17:00Z", event="schedule"),
                        ],
                        "ci.yml": [
                            make_run(4102, "CI", conclusion="success", head_sha=new_sha,
                                     created_at="2027-01-01T11:30:00Z", event="workflow_dispatch"),
                            make_run(4101, "CI", conclusion="success", head_sha=new_sha,
                                     created_at="2027-01-01T11:15:00Z", event="pull_request"),
                            make_run(4100, "CI", conclusion="failure", head_sha=new_sha,
                                     created_at="2027-01-01T11:00:00Z", url=red_push_url, event="push"),
                        ],
                        "portable-tests.yml": [
                            make_run(4200, "Portable tests", conclusion="success",
                                     head_sha=new_sha, created_at="2027-01-01T11:00:00Z", event="push"),
                        ],
                    },
                    {4100: [make_job("cargo nextest (workspace)", "failure")]},
                    filter_by_event_flag=enforce_gh_flag,
                )
                rc, msg = lt.evaluate_main_ci(runner=runner, retry_delay=0)
                self.assertEqual(rc, lt.CI_EXIT_RED, msg)
                self.assertIn(red_push_url, msg)
                self.assertIn("cargo nextest (workspace)", msg)
                list_calls = {c[c.index("--workflow") + 1]: c for c in calls if c[1:3] == ["run", "list"]}
                self.assertEqual(list_calls["ci.yml"][list_calls["ci.yml"].index("--event") + 1], "push")
                self.assertEqual(
                    list_calls["portable-tests.yml"][list_calls["portable-tests.yml"].index("--event") + 1],
                    "push",
                )
                self.assertNotIn("--event", list_calls["scheduled-main.yml"])

        # 2. Converse: newer RED `workflow_dispatch` / `pull_request` on push workflow MUST NOT
        # shadow a GREEN `push` run.
        for enforce_gh_flag in (True, False):
            with self.subTest(case="red_dispatch_cannot_shadow_green_push", enforce_gh_flag=enforce_gh_flag):
                runner, _ = fake_runner_from_fixtures(
                    {
                        "scheduled-main.yml": [
                            make_run(4300, "Scheduled main CI", conclusion="success",
                                     head_sha=old_sha, created_at="2027-01-01T09:17:00Z", event="schedule"),
                        ],
                        "ci.yml": [
                            make_run(4302, "CI", conclusion="failure", head_sha=new_sha,
                                     created_at="2027-01-01T11:30:00Z", event="workflow_dispatch"),
                            make_run(4301, "CI", conclusion="success", head_sha=new_sha,
                                     created_at="2027-01-01T11:00:00Z", event="push"),
                        ],
                        "portable-tests.yml": [
                            make_run(4312, "Portable tests", conclusion="failure", head_sha=new_sha,
                                     created_at="2027-01-01T11:30:00Z", event="pull_request"),
                            make_run(4311, "Portable tests", conclusion="success", head_sha=new_sha,
                                     created_at="2027-01-01T11:00:00Z", event="push"),
                        ],
                    },
                    filter_by_event_flag=enforce_gh_flag,
                )
                rc, msg = lt.evaluate_main_ci(runner=runner, retry_delay=0)
                self.assertEqual(rc, lt.CI_EXIT_OK, msg)
                self.assertIn("ci.yml: success @ bbbbbbbb", msg)
                self.assertIn("portable-tests.yml: success @ bbbbbbbb", msg)

        # 3. Non-push green runs on push workflows MUST NOT supersede an older-SHA red
        # `scheduled-main.yml` run.
        for bad_event in ("workflow_dispatch", "pull_request", "workflow_call", ""):
            with self.subTest(case="non_push_cannot_supersede_scheduled", event=bad_event):
                runner, _ = fake_runner_from_fixtures(
                    {
                        "scheduled-main.yml": [
                            make_run(4400, "Scheduled main CI", conclusion="failure",
                                     head_sha=old_sha, created_at="2027-01-01T09:17:00Z", event="schedule"),
                        ],
                        "ci.yml": [
                            make_run(4410, "CI", conclusion="success",
                                     head_sha=new_sha, created_at="2027-01-01T10:30:00Z", event=bad_event),
                        ],
                        "portable-tests.yml": [
                            make_run(4411, "Portable tests", conclusion="success",
                                     head_sha=new_sha, created_at="2027-01-01T10:30:00Z", event="push"),
                        ],
                    },
                    {
                        4400: [
                            make_job("portable / portable render-wgpu 4/5 (ubuntu-latest)", "failure"),
                            make_job("sanitizers (Miri / TSan / ASan)", "success"),
                            make_job("report failures", "success"),
                        ],
                    },
                    filter_by_event_flag=False,
                )
                rc, msg = lt.evaluate_main_ci(main_head=new_sha, runner=runner, retry_delay=0)
                self.assertEqual(rc, lt.CI_EXIT_RED, msg)

        # 4. Scheduled runs (`event == "schedule"` and manual `workflow_dispatch`) on
        # `scheduled-main.yml` still evaluate properly (both red and green).
        for sched_event in ("schedule", "workflow_dispatch"):
            with self.subTest(case="scheduled_main_evaluates", event=sched_event):
                runner_red, _ = fake_runner_from_fixtures(
                    {
                        "scheduled-main.yml": [
                            make_run(4500, "Scheduled main CI", conclusion="failure",
                                     head_sha=new_sha, created_at="2027-01-01T12:17:00Z", event=sched_event),
                        ],
                        "ci.yml": [
                            make_run(4501, "CI", conclusion="success",
                                     head_sha=new_sha, created_at="2027-01-01T12:00:00Z", event="push"),
                        ],
                        "portable-tests.yml": [
                            make_run(4502, "Portable tests", conclusion="success",
                                     head_sha=new_sha, created_at="2027-01-01T12:00:00Z", event="push"),
                        ],
                    },
                    {4500: [make_job("sanitizers (Miri / TSan / ASan)", "failure")]},
                )
                rc_red, msg_red = lt.evaluate_main_ci(main_head=new_sha, runner=runner_red, retry_delay=0)
                self.assertEqual(rc_red, lt.CI_EXIT_RED, msg_red)
                self.assertIn("sanitizers (Miri / TSan / ASan)", msg_red)

                runner_ok, _ = fake_runner_from_fixtures(
                    {
                        "scheduled-main.yml": [
                            make_run(4503, "Scheduled main CI", conclusion="success",
                                     head_sha=new_sha, created_at="2027-01-01T12:17:00Z", event=sched_event),
                        ],
                        "ci.yml": [
                            make_run(4504, "CI", conclusion="failure",
                                     head_sha=old_sha, created_at="2027-01-01T11:00:00Z", event="push"),
                        ],
                        "portable-tests.yml": [
                            make_run(4505, "Portable tests", conclusion="failure",
                                     head_sha=old_sha, created_at="2027-01-01T11:00:00Z", event="push"),
                        ],
                    },
                )
                rc_ok, msg_ok = lt.evaluate_main_ci(main_head=new_sha, runner=runner_ok, retry_delay=0)
                self.assertEqual(rc_ok, lt.CI_EXIT_OK, msg_ok)
                self.assertIn("scheduled-main.yml: success @ bbbbbbbb", msg_ok)

    def test_newer_green_scheduled_main_supersedes_older_red_push_runs(self):
        """A newer green scheduled-main.yml run supersedes older push ci.yml/portable-tests.yml runs
        (even red or buried ones), while a newer red push run still refuses."""
        runner_superseded, calls_sup = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [
                    make_run(2000, "Scheduled main CI", conclusion="success",
                             head_sha="bbbbbbbb" * 5, created_at="2027-01-01T15:17:00Z"),
                ],
                "ci.yml": [
                    make_run(1900, "CI", conclusion="failure",
                             head_sha="aaaaaaaa" * 5, created_at="2027-01-01T12:00:00Z"),
                ],
                "portable-tests.yml": [
                    make_run(1901, "Portable tests", conclusion="failure",
                             head_sha="aaaaaaaa" * 5, created_at="2027-01-01T12:00:00Z"),
                ],
            },
        )
        rc, msg = lt.evaluate_main_ci(runner=runner_superseded, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_OK, msg)
        self.assertIn("ci.yml: superseded by scheduled-main.yml @ bbbbbbbb", msg)
        self.assertIn("portable-tests.yml: superseded by scheduled-main.yml @ bbbbbbbb", msg)
        # No wasted gh run view calls for superseded older push failures.
        self.assertEqual([c for c in calls_sup if c[1:3] == ["run", "view"]], [])

        # Converse: a NEWER red push run after a green scheduled-main.yml MUST still refuse.
        newer_fail_url = "https://github.com/fn64/fn64/actions/runs/2100"
        runner_newer_red, _calls_red = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [
                    make_run(2000, "Scheduled main CI", conclusion="success",
                             head_sha="bbbbbbbb" * 5, created_at="2027-01-01T15:17:00Z"),
                ],
                "ci.yml": [
                    make_run(2100, "CI", conclusion="failure",
                             head_sha="cccccccc" * 5, created_at="2027-01-01T16:00:00Z", url=newer_fail_url),
                ],
                "portable-tests.yml": [
                    make_run(2101, "Portable tests", conclusion="success",
                             head_sha="cccccccc" * 5, created_at="2027-01-01T16:00:00Z"),
                ],
            },
            {2100: [make_job("cargo nextest (workspace)", "failure")]},
        )
        rc2, msg2 = lt.evaluate_main_ci(runner=runner_newer_red, retry_delay=0)
        self.assertEqual(rc2, lt.CI_EXIT_RED, msg2)
        self.assertIn(newer_fail_url, msg2)
        self.assertIn("cargo nextest (workspace)", msg2)

    def test_older_sha_scheduled_push_only_failure_superseded_by_newer_green_push_ci(self):
        """An older-SHA scheduled-main.yml failure whose `sanitizers` job passed and whose
        failed jobs were strictly `conclusion == 'failure'` in push-covered `ci / ...` or
        `portable / ...` jobs is superseded once push ci.yml + portable-tests.yml are GREEN
        on a strictly newer descendant commit, without weakening current-HEAD, sanitizer,
        timeout, startup-failure, or ancestry blocks."""
        old_sha = "aaaaaaaa" * 5
        new_sha = "bbbbbbbb" * 5

        # 1. Older-SHA scheduled failure in `portable / ...` with GREEN `sanitizers` + newer
        # green push CI + Portable -> PASS (expected skipped macOS job in `ci /` is tolerated).
        runner_ok, _ = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [
                    make_run(3000, "Scheduled main CI", conclusion="failure",
                             head_sha=old_sha, created_at="2027-01-01T09:17:00Z"),
                ],
                "ci.yml": [
                    make_run(3010, "CI", conclusion="success",
                             head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                ],
                "portable-tests.yml": [
                    make_run(3011, "Portable tests", conclusion="success",
                             head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                ],
            },
            {
                3000: [
                    make_job("ci / desktop build & test (macos-latest)", "skipped"),
                    make_job("ci / cargo nextest (workspace)", "success"),
                    make_job("portable / portable render-wgpu 4/5 (ubuntu-latest)", "failure"),
                    make_job("portable / portable tests (all)", "failure"),
                    make_job("portable / known-failing (tracked) abi 1/1 (ubuntu-latest)", "failure"),
                    make_job("sanitizers (Miri / TSan / ASan)", "success"),
                    make_job("report failures", "success"),
                ],
            },
        )
        rc, msg = lt.evaluate_main_ci(main_head=new_sha, runner=runner_ok, retry_delay=0)
        self.assertEqual(rc, lt.CI_EXIT_OK, msg)
        self.assertIn("older failure @ aaaaaaaa superseded by newer green push CI", msg)

        # 2. Scheduled failure ON current origin/main HEAD MUST STILL REFUSE even with newer green push runs.
        rc_head, msg_head = lt.evaluate_main_ci(main_head=old_sha, runner=runner_ok, retry_delay=0)
        self.assertEqual(rc_head, lt.CI_EXIT_RED, msg_head)
        self.assertIn("refusing to land because main CI is RED", msg_head)

        # 3. `sanitizers` = failure / cancelled / skipped / None / absent MUST ALL STAY RED!
        for label, san_jobs in (
            ("failure", [make_job("sanitizers (Miri / TSan / ASan)", "failure")]),
            ("cancelled", [make_job("sanitizers (Miri / TSan / ASan)", "cancelled")]),
            ("skipped", [make_job("sanitizers (Miri / TSan / ASan)", "skipped")]),
            ("none", [{"name": "sanitizers (Miri / TSan / ASan)", "status": "completed", "conclusion": None, "url": "https://example.invalid/j"}]),
            ("absent", []),
        ):
            with self.subTest(sanitizers=label):
                runner_san, _ = fake_runner_from_fixtures(
                    {
                        "scheduled-main.yml": [
                            make_run(3001, "Scheduled main CI", conclusion="failure",
                                     head_sha=old_sha, created_at="2027-01-01T09:17:00Z"),
                        ],
                        "ci.yml": [
                            make_run(3010, "CI", conclusion="success",
                                     head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                        ],
                        "portable-tests.yml": [
                            make_run(3011, "Portable tests", conclusion="success",
                                     head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                        ],
                    },
                    {
                        3001: [
                            make_job("portable / portable render-wgpu 4/5 (ubuntu-latest)", "failure"),
                            *san_jobs,
                            make_job("report failures", "success"),
                        ],
                    },
                )
                rc_san, msg_san = lt.evaluate_main_ci(main_head=new_sha, runner=runner_san, retry_delay=0)
                self.assertEqual(rc_san, lt.CI_EXIT_RED, f"sanitizers={label}: {msg_san}")

        # 4. Push-covered job with `timed_out`, `startup_failure`, or `cancelled` MUST STAY RED
        # even when run conclusion == 'failure' and `sanitizers` == 'success'!
        for bad_job_conclusion in ("timed_out", "startup_failure", "cancelled"):
            with self.subTest(job_conclusion=bad_job_conclusion):
                runner_bad_job, _ = fake_runner_from_fixtures(
                    {
                        "scheduled-main.yml": [
                            make_run(3005, "Scheduled main CI", conclusion="failure",
                                     head_sha=old_sha, created_at="2027-01-01T09:17:00Z"),
                        ],
                        "ci.yml": [
                            make_run(3010, "CI", conclusion="success",
                                     head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                        ],
                        "portable-tests.yml": [
                            make_run(3011, "Portable tests", conclusion="success",
                                     head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                        ],
                    },
                    {
                        3005: [
                            make_job("ci / cargo nextest (workspace)", bad_job_conclusion),
                            make_job("sanitizers (Miri / TSan / ASan)", "success"),
                            make_job("report failures", "success"),
                        ],
                    },
                )
                rc_bj, msg_bj = lt.evaluate_main_ci(main_head=new_sha, runner=runner_bad_job, retry_delay=0)
                self.assertEqual(rc_bj, lt.CI_EXIT_RED, f"job_conclusion={bad_job_conclusion}: {msg_bj}")

        # 5. Older-SHA scheduled failure with a RED push workflow MUST STILL REFUSE.
        runner_red_push, _ = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [
                    make_run(3002, "Scheduled main CI", conclusion="failure",
                             head_sha=old_sha, created_at="2027-01-01T09:17:00Z"),
                ],
                "ci.yml": [
                    make_run(3010, "CI", conclusion="success",
                             head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                ],
                "portable-tests.yml": [
                    make_run(3012, "Portable tests", conclusion="failure",
                             head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                ],
            },
            {
                3002: [
                    make_job("portable / portable render-wgpu 4/5 (ubuntu-latest)", "failure"),
                    make_job("sanitizers (Miri / TSan / ASan)", "success"),
                ],
                3012: [make_job("portable shell-ui 1/2 (ubuntu-latest)", "failure")],
            },
        )
        rc_rp, msg_rp = lt.evaluate_main_ci(main_head=new_sha, runner=runner_red_push, retry_delay=0)
        self.assertEqual(rc_rp, lt.CI_EXIT_RED, msg_rp)
        self.assertIn("portable shell-ui 1/2", msg_rp)

        # 6. Older-SHA scheduled failure with `timed_out` run or `report failures` MUST REFUSE.
        runner_timeout, _ = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [
                    make_run(3003, "Scheduled main CI", conclusion="timed_out",
                             head_sha=old_sha, created_at="2027-01-01T09:17:00Z"),
                ],
                "ci.yml": [
                    make_run(3010, "CI", conclusion="success",
                             head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                ],
                "portable-tests.yml": [
                    make_run(3011, "Portable tests", conclusion="success",
                             head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                ],
            },
            {
                3003: [
                    make_job("ci / cargo nextest (workspace)", "timed_out"),
                    make_job("sanitizers (Miri / TSan / ASan)", "success"),
                ],
            },
        )
        rc_to, _ = lt.evaluate_main_ci(main_head=new_sha, runner=runner_timeout, retry_delay=0)
        self.assertEqual(rc_to, lt.CI_EXIT_RED)

        runner_report, _ = fake_runner_from_fixtures(
            {
                "scheduled-main.yml": [
                    make_run(3004, "Scheduled main CI", conclusion="failure",
                             head_sha=old_sha, created_at="2027-01-01T09:17:00Z"),
                ],
                "ci.yml": [
                    make_run(3010, "CI", conclusion="success",
                             head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                ],
                "portable-tests.yml": [
                    make_run(3011, "Portable tests", conclusion="success",
                             head_sha=new_sha, created_at="2027-01-01T10:30:00Z"),
                ],
            },
            {
                3004: [
                    make_job("portable / portable render-wgpu 4/5 (ubuntu-latest)", "failure"),
                    make_job("sanitizers (Miri / TSan / ASan)", "success"),
                    make_job("report failures", "failure"),
                ],
            },
        )
        rc_rep, _ = lt.evaluate_main_ci(main_head=new_sha, runner=runner_report, retry_delay=0)
        self.assertEqual(rc_rep, lt.CI_EXIT_RED)

        # 7. Git ancestry check: when SHAs are locally present, an out-of-order ancestor or
        # unrelated branch push run with a newer timestamp CANNOT supersede a scheduled failure.
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            def git(*args):
                return subprocess.check_output(
                    ["git", "-c", "user.name=Test", "-c", "user.email=t@example.invalid",
                     "-c", "commit.gpgsign=false", *args],
                    cwd=repo,
                    text=True,
                ).strip()
            git("init", "-q", "-b", "main")
            git("commit", "--allow-empty", "-qm", "c1")
            c1 = git("rev-parse", "HEAD")
            git("commit", "--allow-empty", "-qm", "c2")
            c2 = git("rev-parse", "HEAD")
            git("commit", "--allow-empty", "-qm", "c3")
            c3 = git("rev-parse", "HEAD")
            git("checkout", "-qb", "side", c1)
            git("commit", "--allow-empty", "-qm", "unrelated")
            side = git("rev-parse", "HEAD")

            def run_with_shas(sched_sha, push_sha, head_sha):
                runner_anc, _ = fake_runner_from_fixtures(
                    {
                        "scheduled-main.yml": [
                            make_run(3100, "Scheduled main CI", conclusion="failure",
                                     head_sha=sched_sha, created_at="2027-01-01T09:17:00Z"),
                        ],
                        "ci.yml": [
                            make_run(3110, "CI", conclusion="success",
                                     head_sha=push_sha, created_at="2027-01-01T10:30:00Z"),
                        ],
                        "portable-tests.yml": [
                            make_run(3111, "Portable tests", conclusion="success",
                                     head_sha=push_sha, created_at="2027-01-01T10:30:00Z"),
                        ],
                    },
                    {
                        3100: [
                            make_job("portable / portable render-wgpu 4/5 (ubuntu-latest)", "failure"),
                            make_job("sanitizers (Miri / TSan / ASan)", "success"),
                            make_job("report failures", "success"),
                        ],
                    },
                )
                return lt.evaluate_main_ci(main_head=head_sha, repo_cwd=repo, runner=runner_anc, retry_delay=0)

            # Descendant push (c2 -> c3) supersedes cleanly.
            rc_desc, msg_desc = run_with_shas(c2, c3, c3)
            self.assertEqual(rc_desc, lt.CI_EXIT_OK, msg_desc)
            # Out-of-order re-run of ancestor c1 with newer createdAt CANNOT supersede c2.
            rc_old, msg_old = run_with_shas(c2, c1, c3)
            self.assertEqual(rc_old, lt.CI_EXIT_RED, msg_old)
            # Unrelated divergent commit CANNOT supersede c2.
            rc_side, msg_side = run_with_shas(c2, side, c3)
            self.assertEqual(rc_side, lt.CI_EXIT_RED, msg_side)

    def test_env_override_validation(self):
        for val in ("", "0", "false", "FALSE", "no", "off"):
            self.assertFalse(lt.allow_red_ci_from_env({"FN64_ALLOW_RED_CI": val}))
        for val in ("1", "true", "TRUE", "yes", "on"):
            self.assertTrue(lt.allow_red_ci_from_env({"FN64_ALLOW_RED_CI": val}))
        with self.assertRaises(ValueError):
            lt.allow_red_ci_from_env({"FN64_ALLOW_RED_CI": "maybe"})


class MainCIGateCLIIntegrationTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="fn64-ci-gate-"))
        self.fake_bin = self.tmp / "bin"
        self.fake_bin.mkdir()
        self.gh = self.fake_bin / "gh"
        self.gh.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "mode = os.environ['FAKE_GH_MODE']\n"
            "args = sys.argv[1:]\n"
            "if mode == 'auth_err':\n"
            "    sys.stderr.write('error: not logged into any GitHub hosts. Run gh auth login\\n')\n"
            "    sys.exit(1)\n"
            "if args[:2] == ['run', 'list']:\n"
            "    wf = args[args.index('--workflow') + 1]\n"
            "    ev_flag = args[args.index('--event') + 1] if '--event' in args else None\n"
            "    if wf in ('ci.yml', 'portable-tests.yml'):\n"
            "        assert ev_flag == 'push', f'expected --event push for {wf}, got {args}'\n"
            "    elif wf == 'scheduled-main.yml':\n"
            "        assert ev_flag is None, f'unexpected --event for {wf}: {args}'\n"
            "    if mode == 'red' and wf == 'scheduled-main.yml':\n"
            "        print(json.dumps([{'databaseId': 9901, 'workflowName': 'Scheduled main CI', "
            "'headSha': 'deadbeef' * 5, 'status': 'completed', 'conclusion': 'failure', "
            "'createdAt': '2027-01-01T12:17:00Z', 'event': 'schedule', "
            "'url': 'https://github.com/fn64/fn64/actions/runs/9901'}]))\n"
            "    elif mode == 'in_progress_prior_green' and wf == 'scheduled-main.yml':\n"
            "        print(json.dumps([\n"
            "            {'databaseId': 9903, 'workflowName': 'Scheduled main CI', 'headSha': 'bbbbbbbb' * 5, "
            "'status': 'in_progress', 'conclusion': '', 'createdAt': '2027-01-01T15:17:00Z', 'event': 'schedule', "
            "'url': 'https://github.com/fn64/fn64/actions/runs/9903'},\n"
            "            {'databaseId': 9902, 'workflowName': 'Scheduled main CI', 'headSha': 'aaaaaaaa' * 5, "
            "'status': 'completed', 'conclusion': 'success', 'createdAt': '2027-01-01T12:17:00Z', 'event': 'schedule', "
            "'url': 'https://github.com/fn64/fn64/actions/runs/9902'},\n"
            "        ]))\n"
            "    else:\n"
            "        ev = 'schedule' if wf == 'scheduled-main.yml' else 'push'\n"
            "        print(json.dumps([{'databaseId': 9900, 'workflowName': wf, 'headSha': '8a86d36c' * 5, "
            "'status': 'completed', 'conclusion': 'success', 'createdAt': '2027-01-01T12:00:00Z', 'event': ev, "
            "'url': 'https://github.com/fn64/fn64/actions/runs/9900'}]))\n"
            "    sys.exit(0)\n"
            "if args[:2] == ['run', 'view']:\n"
            "    print(json.dumps({'jobs': [{'name': 'ci / doc-drift lint', 'status': 'completed', "
            "'conclusion': 'failure', 'url': 'https://github.com/fn64/fn64/actions/runs/9901/job/1'}]}))\n"
            "    sys.exit(0)\n"
            "sys.exit(2)\n"
        )
        self.gh.chmod(0o755)

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def run_check_ci(self, mode: str, extra_args: list[str] | None = None, extra_env: dict[str, str] | None = None):
        env = {k: v for k, v in os.environ.items() if k not in GATE_ENV_KEYS}
        env["PATH"] = f"{self.fake_bin}{os.pathsep}{env.get('PATH', '')}"
        env["FAKE_GH_MODE"] = mode
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [sys.executable, str(LAND_TRAIN), "check-ci", *(extra_args or [])],
            cwd=ROOT,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_cli_green_in_progress_red_override_and_auth_error(self):
        r_green = self.run_check_ci("green")
        self.assertEqual(r_green.returncode, 0, r_green.stderr)
        self.assertIn("main CI ok", r_green.stderr)

        r_prog = self.run_check_ci("in_progress_prior_green")
        self.assertEqual(r_prog.returncode, 0, r_prog.stderr)
        self.assertIn("[1 in progress]", r_prog.stderr)

        r_red = self.run_check_ci("red")
        self.assertEqual(r_red.returncode, lt.CI_EXIT_RED, r_red.stderr)
        self.assertIn("https://github.com/fn64/fn64/actions/runs/9901", r_red.stderr)
        self.assertIn("ci / doc-drift lint", r_red.stderr)

        r_flag = self.run_check_ci("red", extra_args=["--allow-red-ci"])
        self.assertEqual(r_flag.returncode, 0, r_flag.stderr)
        self.assertIn("WARNING: allowing landing despite RED main CI", r_flag.stderr)

        r_env = self.run_check_ci("red", extra_env={"FN64_ALLOW_RED_CI": "1"})
        self.assertEqual(r_env.returncode, 0, r_env.stderr)
        self.assertIn("WARNING: allowing landing despite RED main CI", r_env.stderr)

        r_bad_env = self.run_check_ci("green", extra_env={"FN64_ALLOW_RED_CI": "bogus"})
        self.assertEqual(r_bad_env.returncode, 2, r_bad_env.stderr)

        r_auth = self.run_check_ci("auth_err")
        self.assertEqual(r_auth.returncode, lt.CI_EXIT_ERROR, r_auth.stderr)
        self.assertIn("not a confirmed red CI run", r_auth.stderr)

    def test_land_sh_refuses_red_ci_before_gate_and_honors_allow_red_ci(self):
        """Drive real scripts/land.sh in a synthetic local repo up to the receipt check."""
        repo = self.tmp / "repo"
        repo.mkdir()
        git_env = {
            **{k: v for k, v in os.environ.items() if k not in GATE_ENV_KEYS},
            "PATH": f"{self.fake_bin}{os.pathsep}{os.environ.get('PATH', '')}",
            "FN64_GATE_RUN": "1",
            "GIT_AUTHOR_NAME": "t",
            "GIT_AUTHOR_EMAIL": "t@t",
            "GIT_COMMITTER_NAME": "t",
            "GIT_COMMITTER_EMAIL": "t@t",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
        }

        def git(*args: str):
            subprocess.run(["git", *args], cwd=repo, env=git_env, check=True, capture_output=True, text=True)

        git("init", "-q", "-b", "main")
        git("remote", "add", "origin", ".")
        scripts = repo / "scripts"
        scripts.mkdir()
        shutil.copy2(LAND_SH, scripts / "land.sh")
        shutil.copy2(LAND_TRAIN, scripts / "land-train.py")
        (scripts / "main-watch.py").write_text("#!/usr/bin/env python3\n")
        (scripts / "runtime_main.py").write_text("#!/usr/bin/env python3\n")
        (repo / "README.md").write_text("hi\n")
        git("add", ".")
        git("commit", "-qm", "base")
        git("fetch", "-q", "origin", "+refs/heads/main:refs/remotes/origin/main")
        git("switch", "-qc", "lane")
        (repo / "README.md").write_text("updated\n")
        git("commit", "-qam", "change")

        # 1. Red CI refuses BEFORE has-receipt / local-gate.sh.
        env_red = dict(git_env, FAKE_GH_MODE="red")
        r_refused = subprocess.run(
            ["bash", "scripts/land.sh", "--skip-full-gate", "--stale-ok"],
            cwd=repo,
            env=env_red,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(r_refused.returncode, 1, r_refused.stderr)
        self.assertIn("refusing to land because main CI is RED", r_refused.stderr)
        self.assertNotIn("no full-gate receipt", r_refused.stderr)

        # 2. --allow-red-ci logs warning and proceeds past check-ci to the receipt check.
        r_allowed = subprocess.run(
            ["bash", "scripts/land.sh", "--skip-full-gate", "--stale-ok", "--allow-red-ci"],
            cwd=repo,
            env=env_red,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(r_allowed.returncode, 1, r_allowed.stderr)
        self.assertIn("WARNING: allowing landing despite RED main CI", r_allowed.stderr)
        self.assertIn("no full-gate receipt", r_allowed.stderr)

    def test_non_rust_receipt_passes_plain_but_fails_full_and_exhaustive(self):
        bare = self.tmp / "nr-origin.git"
        repo = self.tmp / "nr-work"
        env = {
            **os.environ,
            "GIT_AUTHOR_NAME": "t",
            "GIT_AUTHOR_EMAIL": "t@t",
            "GIT_COMMITTER_NAME": "t",
            "GIT_COMMITTER_EMAIL": "t@t",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
        }
        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(bare)], env=env, check=True)
        subprocess.run(["git", "clone", "-q", str(bare), str(repo)], env=env, check=True)
        (repo / "scripts").mkdir()
        shutil.copy2(LAND_TRAIN, repo / "scripts" / "land-train.py")
        (repo / "README.md").write_text("base\n")
        subprocess.run(["git", "add", "."], cwd=repo, env=env, check=True)
        subprocess.run(["git", "commit", "-qm", "base"], cwd=repo, env=env, check=True)
        subprocess.run(["git", "push", "-q", "origin", "main"], cwd=repo, env=env, check=True)
        (repo / "README.md").write_text("docs tweak\n")
        subprocess.run(["git", "commit", "-qam", "docs tweak"], cwd=repo, env=env, check=True)
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, env=env, text=True).strip()
        tree = subprocess.check_output(["git", "rev-parse", "HEAD^{tree}"], cwd=repo, env=env, text=True).strip()
        log_file = self.tmp / "nr-gate.log"
        log_file.write_text("== local gate PASS\n")

        rec = subprocess.run(
            [
                sys.executable,
                str(repo / "scripts" / "land-train.py"),
                "record-receipt",
                "--tree", tree,
                "--head", head,
                "--steps", "48",
                "--holder", "nr-holder",
                "--run-id", "20270101T000000-2",
                "--log", str(log_file),
                "--scope", "full",
                "--scoped",
                "--non-rust",
                "--crates", "",
                "--skipped-lanes=",
            ],
            cwd=repo,
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(rec.returncode, 0, rec.stderr)

        plain = subprocess.run(
            [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--sha", head],
            cwd=repo,
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(plain.returncode, 0, plain.stderr)

        full = subprocess.run(
            [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--full", "--sha", head],
            cwd=repo,
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(full.returncode, 0, "non-rust receipt must NOT satisfy has-receipt --full")

        exhaustive = subprocess.run(
            [sys.executable, str(repo / "scripts" / "land-train.py"), "has-receipt", "--exhaustive", "--sha", head],
            cwd=repo,
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(exhaustive.returncode, 0, "non-rust receipt must NOT satisfy has-receipt --exhaustive")


if __name__ == "__main__":
    unittest.main(verbosity=1)
