#!/usr/bin/env python3
"""Tests for scripts/sync-main.sh: rebase onto origin/main, or leave the branch untouched."""
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "sync-main.sh"
HERE = Path(__file__).resolve().parent
FRESH = HERE / "check-base-fresh.sh"
ENV = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t", "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t"}


def sh(cwd, *cmd, check=True):
    r = subprocess.run(cmd, cwd=cwd, env=ENV, capture_output=True, text=True)
    if check and r.returncode != 0:
        raise AssertionError(f"{cmd}: {r.stderr}")
    return r


class Repos(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.origin, self.work, self.other = root / "origin.git", root / "work", root / "other"
        sh(root, "git", "init", "-q", "--bare", "-b", "main", str(self.origin))
        sh(root, "git", "clone", "-q", str(self.origin), str(self.work))
        sh(self.work, "git", "checkout", "-q", "-b", "main")
        self.commit(self.work, "base.txt", "base\n", "base")
        sh(self.work, "git", "push", "-q", "origin", "main")
        sh(root, "git", "clone", "-q", str(self.origin), str(self.other))
        sh(self.work, "git", "switch", "-q", "-c", "lane")

    def tearDown(self):
        self.tmp.cleanup()

    def commit(self, wt, name, text, msg):
        (wt / name).write_text(text)
        sh(wt, "git", "add", name)
        sh(wt, "git", "commit", "-q", "-m", msg)

    def land_on_main(self, name, text, date=None):
        (self.other / name).write_text(text)
        sh(self.other, "git", "add", name)
        env = {**ENV, "GIT_COMMITTER_DATE": date} if date else ENV
        subprocess.run(["git", "commit", "-q", "-m", f"main: {name}"], cwd=self.other, env=env, check=True, capture_output=True)
        sh(self.other, "git", "push", "-q", "origin", "HEAD:main")
        return sh(self.other, "git", "rev-parse", "HEAD").stdout.strip()

    def run_sync(self):
        return subprocess.run([str(SCRIPT)], cwd=self.work, env=ENV, capture_output=True, text=True)

    def head(self):
        return sh(self.work, "git", "rev-parse", "HEAD").stdout.strip()


class SyncMain(Repos):
    def test_up_to_date_changes_nothing(self):
        self.commit(self.work, "lane.txt", "l\n", "lane")
        before = self.head()
        r = self.run_sync()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(self.head(), before)
        main = sh(self.work, "git", "rev-parse", "origin/main").stdout.strip()
        self.assertEqual(r.stdout.strip().splitlines()[-1], f"fn64_sha={main}")

    def test_clean_rebase_moves_the_branch_onto_main(self):
        self.commit(self.work, "lane.txt", "l\n", "lane")
        main = self.land_on_main("other.txt", "o\n")
        r = self.run_sync()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(sh(self.work, "git", "merge-base", "HEAD", main).stdout.strip(), main)
        self.assertIn("gate it again", r.stdout)
        self.assertEqual(r.stdout.strip().splitlines()[-1], f"fn64_sha={main}")
        self.assertTrue((self.work / "other.txt").exists() and (self.work / "lane.txt").exists())

    def test_conflict_aborts_and_lists_files_and_leaves_the_branch_alone(self):
        self.commit(self.work, "base.txt", "lane edit\n", "lane edits base")
        before = self.head()
        self.land_on_main("base.txt", "main edit\n")
        r = self.run_sync()
        self.assertEqual(r.returncode, 1)
        self.assertIn("base.txt", r.stderr)
        self.assertEqual(self.head(), before)
        self.assertEqual(sh(self.work, "git", "status", "--porcelain").stdout, "")
        self.assertNotIn("rebase in progress", sh(self.work, "git", "status").stdout)

    def test_dirty_tracked_tree_refuses(self):
        self.commit(self.work, "lane.txt", "l\n", "lane")
        (self.work / "lane.txt").write_text("edited\n")
        before = self.head()
        self.land_on_main("other.txt", "o\n")
        r = self.run_sync()
        self.assertEqual(r.returncode, 1)
        self.assertIn("tracked changes", r.stderr)
        self.assertEqual(self.head(), before)

    def test_untracked_files_do_not_block(self):
        self.commit(self.work, "lane.txt", "l\n", "lane")
        (self.work / "scratch.txt").write_text("x\n")
        self.land_on_main("other.txt", "o\n")
        self.assertEqual(self.run_sync().returncode, 0)

    def test_detached_head_refuses(self):
        sh(self.work, "git", "checkout", "-q", "--detach")
        r = self.run_sync()
        self.assertEqual(r.returncode, 2)

    def test_merge_commits_refuse_without_touching_the_branch(self):
        sh(self.work, "git", "switch", "-q", "-c", "side")
        self.commit(self.work, "side.txt", "s\n", "side")
        sh(self.work, "git", "switch", "-q", "lane")
        self.commit(self.work, "lane.txt", "l\n", "lane")
        sh(self.work, "git", "merge", "-q", "--no-ff", "-m", "merge side", "side")
        before = self.head()
        self.land_on_main("other.txt", "o\n")
        r = self.run_sync()
        self.assertEqual(r.returncode, 3)
        self.assertEqual(self.head(), before)


class BaseFresh(Repos):
    """check-base-fresh.sh: the refusal land.sh applies to a branch on a stale base."""

    def fresh(self, **env):
        sh(self.work, "git", "fetch", "-q", "origin")
        return subprocess.run([str(FRESH)], cwd=self.work, env={**ENV, **env}, capture_output=True, text=True)

    def test_a_branch_on_current_main_passes(self):
        self.commit(self.work, "lane.txt", "l\n", "lane")
        self.assertEqual(self.fresh().returncode, 0)

    def test_more_than_the_commit_limit_behind_is_refused(self):
        self.commit(self.work, "lane.txt", "l\n", "lane")
        for n in range(3):
            self.land_on_main(f"m{n}.txt", "x\n")
        self.assertEqual(self.fresh(FN64_LAND_MAX_BEHIND="3").returncode, 0)
        r = self.fresh(FN64_LAND_MAX_BEHIND="2")
        self.assertEqual(r.returncode, 1)
        self.assertIn("3 commits", r.stderr)

    def test_more_than_the_age_limit_behind_is_refused(self):
        self.commit(self.work, "lane.txt", "l\n", "lane")
        self.land_on_main("m.txt", "x\n", date="2099-01-01T00:00:00")
        self.assertEqual(self.fresh(FN64_LAND_MAX_AGE_S="7200").returncode, 1)
        self.assertEqual(self.fresh(FN64_LAND_MAX_AGE_S="99999999999").returncode, 0)

    def test_synced_branch_passes_again(self):
        self.commit(self.work, "lane.txt", "l\n", "lane")
        for n in range(3):
            self.land_on_main(f"m{n}.txt", "x\n")
        self.assertEqual(self.fresh(FN64_LAND_MAX_BEHIND="2").returncode, 1)
        self.assertEqual(self.run_sync().returncode, 0)
        self.assertEqual(self.fresh(FN64_LAND_MAX_BEHIND="2").returncode, 0)

    def test_the_default_limit_admits_ten_commits_behind_and_refuses_eleven(self):
        self.commit(self.work, "lane.txt", "l\n", "lane")
        for n in range(10):
            self.land_on_main(f"m{n}.txt", "x\n")
        self.assertEqual(self.fresh().returncode, 0)
        self.land_on_main("m10.txt", "x\n")
        r = self.fresh()
        self.assertEqual(r.returncode, 1)
        self.assertIn("11 commits", r.stderr)


class GatePreflight(Repos):
    """gate-fresh-preflight.sh and its two calls in local-gate.sh (before and after the slot wait)."""

    def setUp(self):
        super().setUp()
        scripts = self.work / "scripts"
        scripts.mkdir()
        for name in ("local-gate.sh", "gate-fresh-preflight.sh", "check-base-fresh.sh"):
            (scripts / name).write_text((HERE / name).read_text())
            (scripts / name).chmod(0o755)
        (self.work / ".git" / "info" / "exclude").write_text("scripts/\n")
        self.commit(self.work, "lane.txt", "l\n", "lane")

    def preflight(self):
        return subprocess.run([str(self.work / "scripts" / "gate-fresh-preflight.sh"), "now"], cwd=self.work,
                              env=ENV, capture_output=True, text=True)

    def gate(self, *args, **env):
        clean = {k: v for k, v in ENV.items() if not k.startswith("FN64_")}
        return subprocess.run([str(self.work / "scripts" / "local-gate.sh"), *args], cwd=self.work,
                              env={**clean, **env}, capture_output=True, text=True, timeout=60)

    def stale(self):
        for n in range(11):
            self.land_on_main(f"m{n}.txt", "x\n")

    def test_a_fresh_branch_passes(self):
        self.assertEqual(self.preflight().returncode, 0)

    def test_it_fetches_so_commits_landed_since_the_last_fetch_count(self):
        self.assertEqual(self.preflight().returncode, 0)
        self.stale()  # pushed from another clone; this clone has not fetched them
        r = self.preflight()
        self.assertEqual(r.returncode, 1)
        self.assertIn("refused now", r.stderr)
        self.assertIn("scripts/land.sh", r.stderr)

    def test_a_head_already_on_main_is_never_refused(self):
        sh(self.work, "git", "checkout", "-q", "--detach", "origin/main")
        self.stale()
        self.assertEqual(self.preflight().returncode, 0)

    def test_local_gate_refuses_before_and_after_the_slot_wait(self):
        self.stale()
        before = self.gate()
        self.assertEqual(before.returncode, 1, before.stderr)
        self.assertIn("refused before the slot wait", before.stderr)
        after = self.gate(FN64_GATE_RUN="1", FN64_BUILD_SLOT_HELD="1")
        self.assertEqual(after.returncode, 1, after.stderr)
        self.assertIn("refused after the slot wait", after.stderr)
        self.assertNotIn("before the slot wait", after.stderr, "a nested gate (land.sh's) is checked only once")

    def test_stale_ok_and_fast_gates_are_not_checked(self):
        self.stale()
        for args in (["--stale-ok"], ["--fast"]):
            # Past the check, the gate goes on to its process-group wrapper, absent in this fixture.
            r = self.gate(*args)
            self.assertNotIn("refused", r.stderr, args)
            self.assertIn("pipeline-gate-run.py", r.stderr, args)


if __name__ == "__main__":
    unittest.main(verbosity=1)
