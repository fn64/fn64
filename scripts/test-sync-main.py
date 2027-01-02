#!/usr/bin/env python3
"""Tests for scripts/sync-main.sh (rebase onto origin/main, or leave the branch untouched), the
standalone gate's freshness preflight, and land.sh's stale-copy refusal."""
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "sync-main.sh"
HERE = Path(__file__).resolve().parent
FRESH = HERE / "check-base-fresh.sh"
IDENTITY = {"GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t", "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t"}


def fixture_env(environ):
    """No FN64_* (FN64_LANE names the gate's holder, the FN64_LAND_/GATE/BUILD ones change what
    it checks) and no GIT_* (a GIT_DIR from a hook would point git at the real repository) reach a
    fixture: cases set their own."""
    return {**{k: v for k, v in environ.items() if not k.startswith(("FN64_", "GIT_"))}, **IDENTITY}


ENV = fixture_env(os.environ)


def sh(cwd, *cmd, check=True):
    r = subprocess.run(cmd, cwd=cwd, env=ENV, capture_output=True, text=True)
    if check and r.returncode != 0:
        raise AssertionError(f"{cmd}: {r.stderr}")
    return r


class FixtureEnv(unittest.TestCase):
    def test_caller_lane_gate_and_git_variables_never_reach_a_fixture(self):
        env = fixture_env({"FN64_LANE": "lane3", "FN64_LAND_BASE_LIMIT": "1", "FN64_GATE_RUN": "x",
                           "FN64_BUILD_SLOT": "off", "GIT_DIR": "/real/.git", "PATH": "/bin", "HOME": "/h"})
        self.assertEqual(env, {"PATH": "/bin", "HOME": "/h", **IDENTITY})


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
    """gate-fresh-preflight.sh and its two calls in local-gate.sh, through stand-ins for the
    process-group and slot wrappers that record what they were given and re-exec as the real ones do."""

    GATE_RUN = """#!/usr/bin/env python3
import json, os, sys
open(os.environ["FIXTURE_LOG"], "a").write("gate-run " + " ".join(sys.argv[1:]) + "\\n")
if os.environ.get("FIXTURE_ARGV_LOG"):
    open(os.environ["FIXTURE_ARGV_LOG"], "a").write(json.dumps(["gate-run", *sys.argv[1:]]) + "\\n")
cmd = sys.argv[sys.argv.index("--") + 1:]
os.execve(cmd[0], cmd, dict(os.environ, FN64_GATE_RUN="1"))
"""
    SLOT = """#!/usr/bin/env bash
echo "slot $*" >> "$FIXTURE_LOG"
if [[ -n "${FIXTURE_ARGV_LOG:-}" ]]; then
  python3 -c 'import json, sys; open(sys.argv[1], "a").write(json.dumps(["slot", *sys.argv[2:]]) + "\\n")' "$FIXTURE_ARGV_LOG" "$@"
fi
[[ -n "${FIXTURE_DURING_WAIT:-}" ]] && "$FIXTURE_DURING_WAIT"
shift
FN64_BUILD_SLOT_HELD=1 exec "$@"
"""

    def setUp(self):
        super().setUp()
        scripts = self.work / "scripts"
        scripts.mkdir()
        for name in ("local-gate.sh", "gate-fresh-preflight.sh", "check-base-fresh.sh", "land-train.py"):
            (scripts / name).write_text((HERE / name).read_text())
        (scripts / "pipeline-gate-run.py").write_text(self.GATE_RUN)
        (scripts / "pipeline-slot.sh").write_text(self.SLOT)
        for f in scripts.iterdir():
            f.chmod(0o755)
        (self.work / ".git" / "info" / "exclude").write_text("scripts/\n")
        self.wrapper_log = Path(self.tmp.name) / "wrappers.log"
        self.commit(self.work, "lane.txt", "l\n", "lane")

    def preflight(self, **env):
        return subprocess.run([str(self.work / "scripts" / "gate-fresh-preflight.sh"), "now"], cwd=self.work,
                              env={**ENV, **env}, capture_output=True, text=True)

    def gate(self, *args, **env):
        return subprocess.run([str(self.work / "scripts" / "local-gate.sh"), *args], cwd=self.work,
                              env={**ENV, "FIXTURE_LOG": str(self.wrapper_log), **env},
                              capture_output=True, text=True, timeout=60)

    def stale(self):
        for n in range(11):
            self.land_on_main(f"m{n}.txt", "x\n")

    def test_a_fresh_branch_passes(self):
        self.assertEqual(self.preflight().returncode, 0)

    def test_it_fetches_so_commits_landed_since_the_last_fetch_count(self):
        sh(self.work, "git", "fetch", "-q", "origin", "main")
        fetch_head = (self.work / ".git" / "FETCH_HEAD").read_text()
        self.assertEqual(self.preflight().returncode, 0)
        self.stale()  # pushed from another clone; this clone has not fetched them
        r = self.preflight()
        self.assertEqual(r.returncode, 1)
        self.assertIn("refused now", r.stderr)
        self.assertIn("scripts/land.sh", r.stderr)
        self.assertEqual((self.work / ".git" / "FETCH_HEAD").read_text(), fetch_head, "FETCH_HEAD is the caller's")

    def test_a_head_already_on_main_is_never_refused_and_never_fetches(self):
        sh(self.work, "git", "checkout", "-q", "--detach", "origin/main")
        self.stale()
        sh(self.work, "git", "remote", "set-url", "origin", str(Path(self.tmp.name) / "gone.git"))
        r = self.preflight()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("could not fetch", r.stderr)

    def test_a_standalone_gate_is_refused_before_the_slot_wait(self):
        self.stale()
        r = self.gate()
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertIn("refused before the slot wait", r.stderr)
        self.assertFalse(self.wrapper_log.exists(), "a refused gate never queued")

    def test_main_moving_during_the_slot_wait_refuses_after_it(self):
        hook = Path(self.tmp.name) / "advance.sh"
        lines = [f"cd {self.other}"] + [f"echo {n} > w{n}.txt && git add w{n}.txt && git commit -qm w{n}" for n in range(11)]
        hook.write_text("#!/bin/sh\nset -e\n" + "\n".join(lines) + "\ngit push -q origin HEAD:main\n")
        hook.chmod(0o755)
        r = self.gate(FIXTURE_DURING_WAIT=str(hook))
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertNotIn("refused before", r.stderr)
        self.assertIn("refused after the slot wait", r.stderr)
        self.assertIn("slot -- ", self.wrapper_log.read_text())

    def test_a_stale_copy_is_refused_before_the_slot_wait(self):
        self.land_on_main("shared.txt", "one\ntwo\n")
        changed = self.land_on_main("shared.txt", "one\nTWO\n")
        sh(self.work, "git", "pull", "-q", "--rebase", "origin", "main")
        (self.work / "shared.txt").write_text("one\ntwo\n")
        sh(self.work, "git", "commit", "-qam", "stale copy")
        r = self.gate()
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertIn(changed[:12], r.stderr)
        self.assertIn("refused before the slot wait", r.stderr)
        self.assertFalse(self.wrapper_log.exists(), "a refused gate never queued")

    def test_a_gate_nested_in_land_sh_is_not_checked(self):
        self.stale()
        r = self.gate(FN64_GATE_RUN="1")  # land.sh's gate: land.sh already checked, the train re-stacks
        self.assertNotIn("refused", r.stderr)
        self.assertIn("slot -- ", self.wrapper_log.read_text(), "it went on through the slot wrapper")

    def test_the_gate_holder_is_fn64_lane_when_set(self):
        r = self.gate("--fast", FN64_LANE="lane-7")
        self.assertNotIn("refused", r.stderr)
        self.assertIn(f"gate-run --holder lane-7 -- {self.work.resolve()}/scripts/local-gate.sh --fast",
                      self.wrapper_log.read_text())

    def test_stale_ok_and_fast_pass_through_both_wrappers_unchecked(self):
        self.stale()
        for args in (["--stale-ok"], ["--fast"]):
            if self.wrapper_log.exists():
                self.wrapper_log.unlink()
            r = self.gate(*args)
            self.assertNotIn("refused", r.stderr, args)
            log = self.wrapper_log.read_text()
            gate = f"{self.work.resolve()}/scripts/local-gate.sh {args[0]}"
            self.assertIn(f"gate-run --holder lane -- {gate}", log)
            self.assertIn(f"slot -- {gate}", log)

    def test_allow_simulation_picture_change_arg_plumbing(self):
        # Missing CARD or REASON fails loudly with exit 2 before queuing.
        for bad in (["--allow-simulation-picture-change"], ["--allow-simulation-picture-change", "1518"]):
            r = self.gate(*bad)
            self.assertEqual(r.returncode, 2, (bad, r.stderr))
            self.assertIn("expected --allow-simulation-picture-change CARD REASON", r.stderr)
            self.assertFalse(self.wrapper_log.exists())
        # Valid CARD + multiword REASON preserves exact argv boundaries across BOTH gate-run and slot wrappers.
        argv_log = Path(self.tmp.name) / "wrapper-argv.jsonl"
        self.gate(
            "--stale-ok", "--allow-simulation-picture-change", "1518", "AI IRQ timing",
            FIXTURE_ARGV_LOG=str(argv_log),
        )
        import json
        records = [json.loads(line) for line in argv_log.read_text().splitlines() if line.strip()]
        gate_script = f"{self.work.resolve()}/scripts/local-gate.sh"
        expected_tail = [gate_script, "--stale-ok", "--allow-simulation-picture-change", "1518", "AI IRQ timing"]
        self.assertEqual(records[0], ["gate-run", "--holder", "lane", "--", *expected_tail])
        self.assertEqual(records[1], ["slot", "--", *expected_tail])


class LandRevertGuard(Repos):
    """land.sh refuses, before any gate, a branch that brings back what a recent main commit
    removed (a stale copy of a file); --allow-revert lets an intended revert through."""
    GATE = """#!/usr/bin/env bash
echo gate >> "$FIXTURE_LOG"
exit 1
"""

    def setUp(self):
        super().setUp()
        scripts = self.work / "scripts"
        scripts.mkdir()
        for name in ("land.sh", "land-train.py", "check-base-fresh.sh"):
            (scripts / name).write_text((HERE / name).read_text())
        (self.other / "scripts").mkdir()
        self.land_on_main("scripts/runtime_main.py", "raise SystemExit(0)\n")
        (scripts / "local-gate.sh").write_text(self.GATE)
        for f in scripts.iterdir():
            f.chmod(0o755)
        self.fake_bin = Path(self.tmp.name) / "fake-bin"
        self.fake_bin.mkdir()
        fake_gh = self.fake_bin / "gh"
        fake_gh.write_text(
            "#!/usr/bin/env python3\n"
            "import json, sys\n"
            "event = 'schedule' if 'scheduled-main.yml' in sys.argv else 'push'\n"
            "print(json.dumps([{'databaseId': 1, 'workflowName': 'CI', 'headSha': '0' * 40, "
            "'status': 'completed', 'conclusion': 'success', 'event': event, "
            "'createdAt': '2027-01-01T00:00:00Z', "
            "'url': 'https://example.invalid/runs/1'}]))\n"
        )
        fake_gh.chmod(0o755)
        (self.work / ".git" / "info" / "exclude").write_text("scripts/\n")
        self.gate_log = Path(self.tmp.name) / "gate.log"
        self.land_on_main("shared.txt", "one\ntwo\nthree\n")
        self.changed = self.land_on_main("shared.txt", "one\nTWO\nthree\n")
        sh(self.work, "git", "fetch", "-q", "origin")
        sh(self.work, "git", "reset", "-q", "--hard", "origin/main")
        (self.work / "shared.txt").write_text("one\ntwo\nthree\n")  # the stale copy
        sh(self.work, "git", "add", "shared.txt")
        self.commit(self.work, "lane.txt", "l\n", "lane")

    def land(self, *args):
        path = f"{self.fake_bin}{os.pathsep}{ENV.get('PATH', '')}"
        return subprocess.run([str(self.work / "scripts" / "land.sh"), *args], cwd=self.work,
                              env={**ENV, "PATH": path, "FN64_GATE_RUN": "1", "FIXTURE_LOG": str(self.gate_log)},
                              capture_output=True, text=True, timeout=120)

    def test_a_stale_copy_is_refused_before_the_gate(self):
        r = self.land()
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertIn(self.changed[:12], r.stderr)
        self.assertIn('scripts/land.sh --allow-revert "<reason>"', r.stderr)
        self.assertFalse(self.gate_log.exists(), "a refused landing spent a gate")

    def test_an_allowed_revert_goes_on_to_the_gate(self):
        r = self.land("--allow-revert", "the upper case broke the parser")
        self.assertNotIn("undoes commits main landed", r.stderr)
        self.assertEqual(self.gate_log.read_text(), "gate\n", r.stderr)
        msg = sh(self.work, "git", "log", "-1", "--format=%B").stdout
        self.assertIn(f"Allow-Revert: {self.changed} the upper case broke the parser", msg)

    def test_a_branch_without_the_stale_copy_goes_on_to_the_gate(self):
        sh(self.work, "git", "checkout", "-q", "HEAD~1", "--", "shared.txt")
        sh(self.work, "git", "commit", "-q", "--amend", "--no-edit")
        r = self.land()
        self.assertNotIn("undoes commits main landed", r.stderr)
        self.assertEqual(self.gate_log.read_text(), "gate\n", r.stderr)

    def test_land_forwards_allow_simulation_picture_change_to_local_gate(self):
        sh(self.work, "git", "checkout", "-q", "HEAD~1", "--", "shared.txt")
        sh(self.work, "git", "commit", "-q", "--amend", "--no-edit")
        (self.work / "scripts" / "local-gate.sh").write_text(
            '#!/usr/bin/env bash\nprintf "%s\\n" "$@" > "$FIXTURE_LOG"\nexit 1\n'
        )
        (self.work / "scripts" / "local-gate.sh").chmod(0o755)
        for bad in (["--allow-simulation-picture-change"], ["--allow-simulation-picture-change", "1518"]):
            r = self.land(*bad)
            self.assertEqual(r.returncode, 2, (bad, r.stderr))
            self.assertIn("expected --allow-simulation-picture-change CARD REASON", r.stderr)
            self.assertFalse(self.gate_log.exists())
        r = self.land("--allow-simulation-picture-change", "1518", "AI IRQ timing")
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertEqual(
            self.gate_log.read_text().splitlines(),
            ["--allow-simulation-picture-change", "1518", "AI IRQ timing"],
        )


if __name__ == "__main__":
    unittest.main(verbosity=1)
