#!/usr/bin/env python3
"""scripts/pipeline-install-runner-slot.sh: the cargo shim queues as CI, and is replaced atomically."""
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "pipeline-install-runner-slot.sh"


class InstallRunnerSlot(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="runner-slot-"))
        self.home = self.tmp / "home"
        (self.home / ".config/pm/bin").mkdir(parents=True)
        (self.home / ".config/pm/bin/build-slot.mjs").write_text("")
        self.runner = self.tmp / "runner"
        self.runner.mkdir()
        (self.runner / ".path").write_text("/usr/bin")
        (self.runner / ".env").write_text("CARGO_BUILD_JOBS=8\n")

    def install(self):
        r = subprocess.run(["bash", str(SCRIPT), str(self.runner)], env={**os.environ, "HOME": str(self.home)},
                           capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr)

    def test_shim_takes_a_ci_class_slot_and_is_executable(self):
        self.install()
        shim = self.runner / "_slotshim/cargo"
        text = shim.read_text()
        self.assertIn("exec --pool build --class ci --holder", text)
        self.assertTrue(os.access(shim, os.X_OK))
        self.assertEqual(sorted(p.name for p in (self.runner / "_slotshim").iterdir()), ["cargo"], "no temp file left behind")

    def test_reinstall_replaces_the_shim_file_instead_of_rewriting_it(self):
        self.install()
        shim = self.runner / "_slotshim/cargo"
        first = shim.stat().st_ino
        held = open(shim)  # a running job's bash keeps the old file open
        old_text = held.read()
        self.install()
        self.assertNotEqual(shim.stat().st_ino, first, "an in-place rewrite would corrupt a running shim")
        held.seek(0)
        self.assertEqual(held.read(), old_text)
        held.close()

    def test_reinstall_only_updates_existing_build_jobs(self):
        env = self.runner / ".env"
        env.write_text("OTHER_CARGO_BUILD_JOBS=8\nCARGO_BUILD_JOBS=12\nKEEP=yes\n")
        env.chmod(0o640)
        for _ in range(2):
            self.install()
            self.assertEqual(env.stat().st_mode & 0o777, 0o640)
            self.assertEqual(env.read_text(), "OTHER_CARGO_BUILD_JOBS=8\nCARGO_BUILD_JOBS=6\nKEEP=yes\n")


if __name__ == "__main__":
    unittest.main()
