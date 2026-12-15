#!/usr/bin/env python3
"""scripts/pipeline-install-util-log.sh writes a valid LaunchAgent plist and installs the sampler."""
import os
import plistlib
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "pipeline-install-util-log.sh"


class InstallUtilLog(unittest.TestCase):
    def test_no_load_writes_a_one_minute_agent_pointing_at_the_installed_copy(self):
        tmp = Path(tempfile.mkdtemp(prefix="util-log-"))
        env = {**os.environ, "HOME": str(tmp / "home"), "FN64_LAUNCH_AGENTS_DIR": str(tmp / "agents"),
               "FN64_UTIL_LOG_HOME": str(tmp / "cfg")}
        (tmp / "home").mkdir()
        for _ in range(2):  # idempotent
            r = subprocess.run(["bash", str(SCRIPT), "--no-load"], env=env, capture_output=True, text=True)
            self.assertEqual(r.returncode, 0, r.stderr)
        plist = plistlib.loads((tmp / "agents/dev.fn64.pipeline-util-log.plist").read_bytes())
        self.assertEqual(plist["StartInterval"], 60)
        self.assertEqual(plist["ProgramArguments"][1], str(tmp / "cfg/pipeline-util-log.py"))
        self.assertTrue(os.access(tmp / "cfg/pipeline-util-log.py", os.X_OK))
        self.assertEqual(sorted(p.name for p in (tmp / "agents").iterdir()), ["dev.fn64.pipeline-util-log.plist"])


if __name__ == "__main__":
    unittest.main()
