#!/usr/bin/env python3
"""Tests for scripts/pipeline-build-root.sh: which CARGO_TARGET_DIR a worktree gets."""
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "pipeline-build-root.sh"
EXTERNAL = next((path for path in (Path(os.environ.get("FN64_EXTERNAL_VOLUME") or "/Volumes/External"), Path("/dev/shm"))
                 if path.is_dir() and os.access(path, os.W_OK)
                 and path.stat().st_dev != os.stat(tempfile.gettempdir()).st_dev), None)


def key(path: Path) -> str:
    return subprocess.run(["bash", "-c", f'source "{SCRIPT}"; fn64_build_root_key "$1"', "_", str(path)],
                          capture_output=True, text=True, check=True).stdout


def exported(cwd: Path, root: Path, **env) -> tuple[str, str]:
    full = {k: v for k, v in os.environ.items() if k not in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR")}
    full.update(FN64_BUILD_ROOT=str(root), **env)
    out = subprocess.run(
        ["bash", "-c", f'source "{SCRIPT}"; fn64_build_root_setup; printf %s "${{CARGO_TARGET_DIR:-}}"'],
        cwd=cwd, env=full, capture_output=True, text=True, check=True,
    )
    return out.stdout, out.stderr


def exported_rc(cwd: Path, root: Path, **env) -> tuple[str, str, int]:
    full = {k: v for k, v in os.environ.items() if k not in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR")}
    full.update(FN64_BUILD_ROOT=str(root), **env)
    out = subprocess.run(
        ["bash", "-c", f'source "{SCRIPT}"; fn64_build_root_setup; rc=$?; printf %s "${{CARGO_TARGET_DIR:-}}"; exit $rc'],
        cwd=cwd, env=full, capture_output=True, text=True,
    )
    return out.stdout, out.stderr, out.returncode


class BuildRoot(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp()).resolve()
        self.addCleanup(lambda: subprocess.run(["rm", "-rf", str(self.tmp)]))
        self.root = self.tmp / "builds"
        self.root.mkdir()
        self.wt = self.tmp / "wt"
        self.wt.mkdir()
        subprocess.run(["git", "init", "-q", str(self.wt)], check=True)

    def test_new_worktree_gets_the_external_dir(self):
        got, _ = exported(self.wt, self.root)
        self.assertEqual(got, str(self.root / "targets" / key(self.wt) / "target"))

    def test_same_folder_name_in_two_places_gets_two_target_dirs(self):
        other = self.tmp / "elsewhere" / "wt"
        other.mkdir(parents=True)
        subprocess.run(["git", "init", "-q", str(other)], check=True)
        a, _ = exported(self.wt, self.root)
        b, _ = exported(other, self.root)
        self.assertNotEqual(a, b, "two worktrees named alike must not share a cargo target dir")
        self.assertTrue(Path(a).parent.name.startswith("wt-") and Path(b).parent.name.startswith("wt-"))
        self.assertEqual(key(self.wt), key(self.wt), "the key is stable")

    def test_fix_shared_links_repoints_all_but_the_first_and_deletes_nothing(self):
        repo = self.tmp / "repo"
        env = {**os.environ, "FN64_BUILD_ROOT": str(self.root), "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t",
               "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t"}
        def git(*a, cwd=repo):
            return subprocess.run(["git", *a], cwd=cwd, env=env, capture_output=True, text=True, check=True)
        repo.mkdir()
        git("init", "-q"); git("commit", "-q", "--allow-empty", "-m", "x")
        first, second = self.tmp / "a" / "worktree", self.tmp / "b" / "worktree"
        git("worktree", "add", "-q", "-b", "one", str(first)); git("worktree", "add", "-q", "-b", "two", str(second))
        shared = self.root / "targets" / "worktree" / "target"
        shared.mkdir(parents=True)
        (shared / "warm").write_text("kept")
        for wt in (first, second):
            (wt / "target").symlink_to(shared)
        migrate = ["bash", str(SCRIPT.parent / "pipeline-migrate-targets.sh"), "--fix-shared-links"]
        dry = subprocess.run(migrate + ["--dry-run"], cwd=repo, env=env, capture_output=True, text=True)
        self.assertEqual(dry.returncode, 0, dry.stderr)
        self.assertEqual(os.path.realpath(second / "target"), str(shared), "--dry-run changes nothing")
        for _ in range(2):  # the second run is a no-op
            done = subprocess.run(migrate, cwd=repo, env=env, capture_output=True, text=True)
            self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(os.path.realpath(first / "target"), str(shared))
        moved = os.path.realpath(second / "target")
        self.assertNotEqual(moved, str(shared))
        self.assertEqual(moved, str(self.root / "targets" / key(second) / "target"))
        self.assertEqual((shared / "warm").read_text(), "kept")
        self.assertIn("re-pointed 0", done.stdout)

    def test_new_worktree_target_is_a_symlink_to_it(self):
        got, _ = exported(self.wt, self.root)
        self.assertTrue((self.wt / "target").is_symlink())
        self.assertEqual(os.path.realpath(self.wt / "target"), got)

    def test_empty_target_dir_is_replaced_by_the_symlink(self):
        (self.wt / "target").mkdir()
        got, _ = exported(self.wt, self.root)
        self.assertTrue((self.wt / "target").is_symlink())
        self.assertEqual(os.path.realpath(self.wt / "target"), got)

    def test_migrated_worktree_exports_the_resolved_physical_path(self):
        phys = self.root / "targets" / key(self.wt) / "target"
        phys.mkdir(parents=True)
        (self.wt / "target").symlink_to(phys)
        got, _ = exported(self.wt, self.root)
        self.assertEqual(got, str(phys))
        self.assertFalse(Path(got).is_symlink())
        self.assertEqual(os.path.realpath(got), got)

    def test_chained_symlinks_resolve_fully(self):
        phys = self.root / "targets" / key(self.wt) / "target"
        phys.mkdir(parents=True)
        hop = self.tmp / "hop"
        hop.symlink_to(phys)
        (self.wt / "target").symlink_to(hop)
        got, _ = exported(self.wt, self.root)
        self.assertEqual(got, str(phys))

    def test_dangling_symlink_warns_and_exports_nothing(self):
        (self.wt / "target").symlink_to(self.tmp / "gone")
        got, err = exported(self.wt, self.root)
        self.assertEqual(got, "")
        self.assertIn("dangling symlink", err)

    def migrate_dry_run(self, **env):
        return subprocess.run(
            ["bash", str(SCRIPT.parent / "pipeline-migrate-targets.sh"), "--dry-run", "--worktree", str(self.wt)],
            cwd=self.wt, env={**os.environ, "FN64_BUILD_ROOT": str(self.root), **env},
            capture_output=True, text=True,
        )

    def test_real_nonempty_target_on_the_same_volume_is_left_alone(self):
        (self.wt / "target").mkdir()
        (self.wt / "target" / "x").write_text("warm")
        got, err, rc = exported_rc(self.wt, self.root)
        self.assertEqual((got, rc), ("", 0), err)
        self.assertNotIn("refusing", err)
        migrate = self.migrate_dry_run()
        self.assertEqual(migrate.returncode, 0, migrate.stderr)
        self.assertIn("already on the same volume", migrate.stdout)
        self.assertEqual((self.wt / "target" / "x").read_text(), "warm")

    def test_unknown_device_stops_setup_and_migration(self):
        (self.wt / "target").mkdir()
        (self.wt / "target" / "x").write_text("warm")
        stat = self.tmp / "stat"
        stat.write_text("#!/bin/sh\necho 123\nexit 1\n")
        stat.chmod(0o755)
        path = f"{self.tmp}{os.pathsep}{os.environ['PATH']}"
        got, err, rc = exported_rc(self.wt, self.root, PATH=path)
        self.assertEqual((got, rc), ("", 1))
        self.assertIn("cannot determine device ID", err)
        migrate = self.migrate_dry_run(PATH=path)
        self.assertEqual(migrate.returncode, 1)
        self.assertIn("cannot determine device ID", migrate.stderr)

    @unittest.skipUnless(EXTERNAL, "needs a writable second volume")
    def test_real_nonempty_target_on_the_system_volume_is_refused(self):
        ext = Path(tempfile.mkdtemp(dir=EXTERNAL))
        self.addCleanup(lambda: subprocess.run(["rm", "-rf", str(ext)]))
        (self.wt / "target").mkdir()
        (self.wt / "target" / "x").write_text("warm")
        got, err, rc = exported_rc(self.wt, ext)
        self.assertEqual((got, rc), ("", 1))
        self.assertIn("refusing", err)
        self.assertIn("pipeline-migrate-targets.sh --idle-min 0 --worktree", err)
        self.assertEqual((self.wt / "target" / "x").read_text(), "warm")
        got, err, rc = exported_rc(self.wt, ext, FN64_TARGET_ON_DATA="allow")
        self.assertEqual((got, rc), ("", 0))
        self.assertNotIn("refusing", err)

    def test_post_checkout_hook_links_a_new_worktree(self):
        repo = self.tmp / "repo"
        (repo / "scripts").mkdir(parents=True)
        for name in ("pipeline-build-root.sh", "pipeline-post-checkout.sh", "pipeline-install-hooks.sh"):
            shutil.copy(SCRIPT.parent / name, repo / "scripts" / name)
        env = {**os.environ, "FN64_BUILD_ROOT": str(self.root), "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t",
               "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t"}
        def git(*a, cwd=repo):
            return subprocess.run(["git", *a], cwd=cwd, env=env, capture_output=True, text=True, check=True)
        git("init", "-q"); git("add", "-A"); git("commit", "-qm", "x")
        install = ["bash", str(repo / "scripts" / "pipeline-install-hooks.sh")]
        subprocess.run(install, cwd=repo, env=env, check=True, capture_output=True)
        subprocess.run(install, cwd=repo, env=env, check=True, capture_output=True)  # idempotent
        git("worktree", "add", "-q", "-b", "lane", str(self.tmp / "newwt"))
        link = self.tmp / "newwt" / "target"
        self.assertTrue(link.is_symlink())
        self.assertEqual(os.path.realpath(link), str(self.root / "targets" / key(self.tmp / "newwt") / "target"))
        git("checkout", "-q", "-b", "other", cwd=self.tmp / "newwt")  # a later checkout keeps it
        self.assertTrue(link.is_symlink())

    def test_install_hooks_leaves_a_foreign_hook_alone(self):
        repo = self.tmp / "repo2"
        (repo / "scripts").mkdir(parents=True)
        shutil.copy(SCRIPT.parent / "pipeline-install-hooks.sh", repo / "scripts")
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        hook = repo / ".git" / "hooks" / "post-checkout"
        hook.parent.mkdir(exist_ok=True)
        hook.write_text("#!/bin/sh\n# someone else\n")
        out = subprocess.run(["bash", str(repo / "scripts" / "pipeline-install-hooks.sh")], cwd=repo, capture_output=True, text=True)
        self.assertEqual(out.returncode, 1)
        self.assertEqual(hook.read_text(), "#!/bin/sh\n# someone else\n")

    def test_callers_choice_wins(self):
        got, _ = exported(self.wt, self.root, CARGO_BUILD_TARGET_DIR="/somewhere")
        self.assertEqual(got, "")

    def test_unmounted_root_warns(self):
        got, err = exported(self.wt, self.tmp / "absent")
        self.assertEqual(got, "")
        self.assertIn("not mounted", err)


if __name__ == "__main__":
    sys.exit(unittest.main(verbosity=1) or 0)
