#!/usr/bin/env python3
"""Tests for scripts/pipeline-build-root.sh: which CARGO_TARGET_DIR a worktree gets."""
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "pipeline-build-root.sh"


def exported(cwd: Path, root: Path, **env) -> tuple[str, str]:
    full = {k: v for k, v in os.environ.items() if k not in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR")}
    full.update(FN64_BUILD_ROOT=str(root), **env)
    out = subprocess.run(
        ["bash", "-c", f'source "{SCRIPT}"; fn64_build_root_setup; printf %s "${{CARGO_TARGET_DIR:-}}"'],
        cwd=cwd, env=full, capture_output=True, text=True, check=True,
    )
    return out.stdout, out.stderr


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
        self.assertEqual(got, str(self.root / "targets" / "wt" / "target"))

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
        phys = self.root / "targets" / "wt" / "target"
        phys.mkdir(parents=True)
        (self.wt / "target").symlink_to(phys)
        got, _ = exported(self.wt, self.root)
        self.assertEqual(got, str(phys))
        self.assertFalse(Path(got).is_symlink())
        self.assertEqual(os.path.realpath(got), got)

    def test_chained_symlinks_resolve_fully(self):
        phys = self.root / "targets" / "wt" / "target"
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

    def test_real_nonempty_target_is_left_alone(self):
        (self.wt / "target").mkdir()
        (self.wt / "target" / "x").write_text("warm")
        got, err = exported(self.wt, self.root)
        self.assertEqual(got, "")
        self.assertIn("pipeline-migrate-targets", err)

    def test_callers_choice_wins(self):
        got, _ = exported(self.wt, self.root, CARGO_BUILD_TARGET_DIR="/somewhere")
        self.assertEqual(got, "")

    def test_unmounted_root_warns(self):
        got, err = exported(self.wt, self.tmp / "absent")
        self.assertEqual(got, "")
        self.assertIn("not mounted", err)


if __name__ == "__main__":
    sys.exit(unittest.main(verbosity=1) or 0)
