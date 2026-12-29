"""The grid's filters in a real browser: approving a tile must take it out of "unapproved" at once and keep it out after a reload.

Needs Chrome and node (no installs; the browser is driven over its debugging protocol by browser_check.mjs). Without
either the test is skipped and says so: that is "not verified", not a pass.
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import grid  # noqa: E402
import library  # noqa: E402
from test_grid import FAKE_FFMPEG  # noqa: E402

CHROME = next((p for p in ("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", shutil.which("google-chrome") or "", shutil.which("chromium") or "") if p and os.access(p, os.X_OK)), None)
NODE = shutil.which("node")
K = ["1" * 64, "2" * 64, "3" * 64]  # a family of two, then a ROM on its own


class BrowserCase(unittest.TestCase):
    def setUp(self):
        if not CHROME or not NODE:
            self.skipTest("NOT VERIFIED: needs Chrome and node to drive the grid")
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        tmp = Path(self.tmp.name)
        root = tmp / "reel"
        entries = []
        for n, key in enumerate(K):
            (root / "thumbs" / key[:12]).mkdir(parents=True)
            (root / "thumbs" / key[:12] / "d-0030.jpg").write_bytes(b"\xff\xd8jpeg" + bytes([n]))
            ref = library.FrameRef("d-0030", "stage D 30 s", f"thumbs/{key[:12]}/d-0030.jpg", "s")
            entries.append(library.LibraryEntry(key, key[:12], f"SUPER GAME {n}", {"A": True, "B": True, "C": True, "NU": True}, "D1", None, "frame", None, "d-0030", [ref],
                                                game_code="FAM" if n < 2 else "ONE", header_name=f"GAME {n} NAME",
                                                variant_role="primary" if n != 1 else "region", variant_of=None if n != 1 else K[0]))
        library.write_library(root, entries)
        self.app = grid.App(root)
        fake = tmp / "ffmpeg"
        fake.write_text(FAKE_FFMPEG)
        fake.chmod(0o755)
        self.app.ffmpeg = str(fake)
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), grid.make_handler(self.app))
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)

    def drive(self, script="browser_check.mjs", *args):
        base = f"http://127.0.0.1:{self.server.server_port}"
        done = subprocess.run([NODE, str(HERE / script), CHROME, base, self.app.token, str(Path(self.tmp.name) / "chrome"), *(args or (K[0], K[2]))],
                              capture_output=True, text=True, timeout=120)
        self.assertEqual(done.returncode, 0, done.stderr)
        return json.loads(done.stdout.strip().splitlines()[-1])


class FilterInBrowserTests(BrowserCase):
    def test_approving_hides_a_tile_under_unapproved_at_once_and_after_a_reload(self):
        out = self.drive()
        self.assertEqual(out["errors"], [])
        self.assertCountEqual(out["before"], [K[0], K[2]], "one tile per family: the family's head, and the ROM on its own")
        self.assertNotIn(K[0], out["afterFamilyApproved"], "approved, but still listed under unapproved until a reload")
        self.assertIn(K[1], out["afterFamilyApproved"], "its unapproved variant stands in for the family")
        self.assertCountEqual(out["afterLonerApproved"], [K[1]])
        self.assertIn("1 of 3 ROMs", out["count"])
        self.assertIn("2 approved", out["count"])
        self.assertCountEqual(out["reloadedUnapproved"], [K[1]], "approved ROMs came back after a reload")
        self.assertCountEqual(out["reloadedApproved"], [K[0], K[2]])

    def test_an_expanded_family_row_lists_only_variants_that_pass_the_filters(self):
        out = self.drive()
        self.assertIn(K[0], out["expandedAll"], "no filter: the row lists the approved variant too")
        self.assertNotIn(K[0], out["expandedUnapproved"], "the unapproved filter still listed an approved variant in the family row")
        self.assertEqual(out["expandedUnapproved"], [K[1]], "the shown variant was listed again in its own family row")
        self.assertCountEqual(out["allVariantsUnapproved"], [K[1]])

    def test_pinning_and_flagging_take_a_tile_out_of_the_no_pins_and_unflagged_filters_at_once(self):
        out = self.drive()
        self.assertEqual(out["errors"], [])
        self.assertIn(K[2], out["noPinsBefore"])
        self.assertNotIn(K[2], out["noPinsAfter"], "pinned, but still listed under no pins until a reload")
        self.assertNotIn(K[2], out["noPinsReloaded"])
        self.assertIn(K[2], out["pinnedReloaded"])
        self.assertIn(K[0], out["unflaggedBefore"])
        self.assertNotIn(K[0], out["unflaggedAfter"], "flagged, but still listed under unflagged until a reload")
        self.assertNotIn(K[0], out["unflaggedReloaded"])
        self.assertIn(K[0], out["flaggedReloaded"])

    def test_the_modal_navigates_over_the_list_it_was_opened_from(self):
        self.assertCountEqual(self.drive()["modalNeighbours"], K)


class CohortInBrowserTests(BrowserCase):
    def setUp(self):
        super().setUp()
        d = self.app.cohort_dir
        d.mkdir(parents=True)
        (d / "cohort-1.json").write_text(json.dumps({"schema": "fn64.corpus-cohort.v1", "name": "cohort-1", "generated_at": "2026-12-16T00:00:00Z", "roms": [
            {"rom": K[0], "checks": {"boots": True, "in_game": True, "play_10min": False}, "vi_rate_pct": 104.2,
             "evidence": {"play_10min": "hung at minute 4"}, "signatures": ["stall:vi-wait", {"signature": "panic | crates/x.rs:1", "impact_rank": 7, "roms_unblocked": 3}, "stall:unlisted"]},
            {"rom": K[2][:12], "checks": {"boots": False}, "signatures": ["stall:vi-wait"]}]}))
        (d / "cohort-broken.json").write_text("{not json")
        (d / "impact-queue.json").write_text(json.dumps({"schema": "fn64.corpus-impact-queue.v1", "queue": [{"rank": 1, "signature": "stall:vi-wait", "roms": 14}]}))

    def test_the_cohort_filter_checklist_signatures_and_manual_verification(self):
        out = self.drive("browser_cohort.mjs", K[0], K[2], K[1])
        self.assertEqual(out["errors"], [])
        self.assertIn("cohort-broken.json", out["problems"])
        self.assertEqual(out["options"], ["any", "in a cohort (2)", "not in a cohort (1)", "cohort-1 (2)"])
        self.assertCountEqual(out["inCohort"], [K[0], K[2]])
        self.assertCountEqual(out["outOfCohort"], [K[1]])
        self.assertEqual(out["noFilterChips"], out["chipsA"])
        self.assertEqual(out["chipsA"], ["boots:pass", "game:pass", "10 min:fail", "speed:pass", "audio:unknown", "saves:unknown", "Manual:unknown"])
        self.assertEqual(out["chipsB"], ["boots:fail", "game:unknown", "10 min:unknown", "speed:unknown", "audio:unknown", "saves:unknown", "Manual:unknown"])
        self.assertIn("derived from a VI rate of 104.2%", " ".join(out["listA"]))
        self.assertIn("hung at minute 4", " ".join(out["listA"]))
        self.assertEqual(out["sigsA"], ["#1 stall:vi-wait", "#7 panic | crates/x.rs:1", "unranked stall:unlisted"])
        self.assertEqual(out["outsiderBox"], "")
        self.assertIn("stall:vi-wait", out["sigShared"]["chip"])
        self.assertCountEqual(out["sigShared"]["keys"], [K[0], K[2]])
        self.assertCountEqual(out["sigOnlyA"], [K[0]])
        self.assertIn(K[0], out["unverifiedBefore"])
        self.assertIn("Manually verified", out["buttonAfter"])
        self.assertNotIn(K[0], out["unverifiedAfter"], "verified, but still listed as not verified until a reload")
        self.assertCountEqual(out["verifiedReloaded"], [K[0]])
        self.assertEqual(out["chipReloaded"][-1], "Manual ✓:manual")
        self.assertCountEqual(out["failing"], [K[0], K[2]])
        self.assertEqual(out["verifiedAfterUndo"], [])


if __name__ == "__main__":
    unittest.main()
