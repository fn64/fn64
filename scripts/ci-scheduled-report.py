#!/usr/bin/env python3
"""File or update one issue when the scheduled main CI has a real failure.

Run by the `report` job of .github/workflows/scheduled-main.yml. It reads this run's jobs
(the called ci.yml and portable-tests.yml jobs plus direct jobs such as `sanitizers` appear
in the caller's run) and treats a job as a real failure when it failed and its name does not
contain `known-failing`: those lanes are expected red and each is tied to its own issue
(docs/CI.md). A real failure opens the issue "Scheduled CI failed on main", or comments on
the open one; a clean run changes nothing and never closes an issue (a person closes it once
the cause is fixed).

    ci-scheduled-report.py [--self-test]

Environment: GH_TOKEN, GITHUB_REPOSITORY, GITHUB_RUN_ID, GITHUB_SERVER_URL, GITHUB_SHA.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys

TITLE = "Scheduled CI failed on main"
TRACKED = "known-failing"
BAD = {"failure", "timed_out", "startup_failure"}


def real_failures(jobs: list[dict]) -> list[dict]:
    return [j for j in jobs if j.get("conclusion") in BAD and TRACKED not in j.get("name", "")]


def body(run_url: str, sha: str, failed: list[dict]) -> str:
    lines = [f"Scheduled full CI on main @ `{sha[:12]}` has failures outside the known-failing (tracked) lanes.", "", f"Run: {run_url}", ""]
    lines += [f"- {j['name']}: {j.get('html_url', '')}" for j in failed]
    lines += ["", "Opened by scripts/ci-scheduled-report.py. Close it once main is green again; a clean scheduled run does not close it."]
    return "\n".join(lines)


def gh(*args: str) -> str:
    return subprocess.run(["gh", *args], check=True, capture_output=True, text=True).stdout


def run() -> int:
    repo, run_id = os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_RUN_ID"]
    sha = os.environ.get("GITHUB_SHA", "")
    run_url = f"{os.environ.get('GITHUB_SERVER_URL', 'https://github.com')}/{repo}/actions/runs/{run_id}"
    pages = json.loads(gh("api", "--paginate", "--slurp", f"repos/{repo}/actions/runs/{run_id}/jobs?per_page=100"))
    jobs = [j for page in pages for j in page.get("jobs", [])]
    failed = real_failures(jobs)
    if not failed:
        print(f"scheduled CI: no failures outside the {TRACKED} lanes ({len(jobs)} jobs)")
        return 0
    text = body(run_url, sha, failed)
    open_issues = json.loads(gh("issue", "list", "--repo", repo, "--state", "open", "--search", f'"{TITLE}" in:title',
                                "--json", "number,title"))
    existing = [i for i in open_issues if i["title"] == TITLE]
    if existing:
        number = str(existing[0]["number"])
        gh("issue", "comment", number, "--repo", repo, "--body", text)
        print(f"scheduled CI: {len(failed)} failing job(s); commented on #{number}")
    else:
        url = gh("issue", "create", "--repo", repo, "--title", TITLE, "--body", text).strip()
        print(f"scheduled CI: {len(failed)} failing job(s); opened {url}")
    for j in failed:
        print(f"FAILED {j['name']}")
    return 0


def self_test() -> int:
    jobs = [
        {"name": "ci / cargo nextest (workspace)", "conclusion": "success"},
        {"name": "portable / known-failing (tracked) abi 1/1 (ubuntu-latest)", "conclusion": "failure"},
        {"name": "ci / clippy (workspace, -D warnings)", "conclusion": "failure"},
        {"name": "ci / desktop build & test (macos-latest)", "conclusion": "cancelled"},
        {"name": "portable / portable abi 1/1 (ubuntu-latest)", "conclusion": "timed_out"},
        {"name": "sanitizers (Miri / TSan / ASan)", "conclusion": "failure"},
        {"name": "ci / doc-drift lint", "conclusion": None},
    ]
    names = [j["name"] for j in real_failures(jobs)]
    assert names == [
        "ci / clippy (workspace, -D warnings)",
        "portable / portable abi 1/1 (ubuntu-latest)",
        "sanitizers (Miri / TSan / ASan)",
    ], names
    assert real_failures([jobs[0], jobs[1], {"name": "sanitizers (Miri / TSan / ASan)", "conclusion": "success"}]) == []
    text = body("https://example.invalid/run", "a" * 40, real_failures(jobs))
    assert "clippy" in text and "sanitizers (Miri / TSan / ASan)" in text and "known-failing" not in text.split("Run:")[1]
    print("self-test: ok")
    return 0


if __name__ == "__main__":
    sys.exit(self_test() if sys.argv[1:] == ["--self-test"] else run())
