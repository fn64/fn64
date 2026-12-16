import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import grid  # noqa: E402
import library  # noqa: E402
import titletrace as tt  # noqa: E402

BLACK = tt.BLACK_HASH


def hashes(*segments):
    """(hash, fields) segments, concatenated."""
    out = []
    for h, n in segments:
        out += [h] * n
    return out


def tap(kind, at_s):
    return tt.Press(kind, round(at_s * 60), round(at_s * 60) + 12)


class ScheduleTests(unittest.TestCase):
    def test_the_schedule_idles_then_taps_start_up_and_a_every_three_seconds_to_the_end(self):
        presses = tt.read_script(tt.schedule_toml())
        self.assertEqual([(p.kind, p.from_field) for p in presses[:4]], [("START", 600), ("stick_up", 660), ("A", 720), ("START", 780)])
        self.assertTrue(all(p.from_field >= 600 and p.to_field <= 120 * 60 for p in presses))
        self.assertEqual(len([p for p in presses if p.kind == "START"]), 37)
        self.assertFalse(any(p.hold for p in presses))

    def test_a_script_of_another_schema_is_refused(self):
        with self.assertRaises(tt.TraceError):
            tt.read_script('schema = "other"\n')

    def test_a_hold_with_buttons_and_a_stick_is_one_press_each(self):
        text = f'schema = "{tt.SCRIPT_SCHEMA}"\n[[hold]]\nfrom_s = 1.0\nto_s = 3.0\nbuttons = ["A", "B"]\nstick = [-70, 10]\n'
        got = tt.read_script(text)
        self.assertEqual(sorted(p.kind for p in got), ["A", "B", "stick_left"])
        self.assertTrue(all(p.hold for p in got))


class AnswerTests(unittest.TestCase):
    def test_a_press_on_a_still_screen_that_changes_it_is_answered_with_its_delay(self):
        h = hashes(("a", 100), ("b", 100))
        a = tt.answer_to(h, tt.Press("START", 100, 112))
        self.assertEqual((a.answered, a.delay_fields), ("yes", 0))
        self.assertEqual(tt.answer_to(h, tt.Press("A", 101, 113)).answered, "unknown", "the screen changed 1 field ago, so it was not still")

    def test_a_press_that_changes_nothing_is_no(self):
        h = hashes(("a", 400))
        self.assertEqual(tt.answer_to(h, tt.Press("START", 100, 112)).answered, "no")

    def test_a_screen_that_was_already_moving_cannot_show_an_answer(self):
        h = [str(i % 7) for i in range(400)]
        self.assertEqual(tt.answer_to(h, tt.Press("START", 200, 212)).answered, "unknown")

    def test_a_change_after_the_answer_window_is_not_an_answer(self):
        h = hashes(("a", 300), ("b", 100))
        self.assertEqual(tt.answer_to(h, tt.Press("START", 100, 112)).answered, "no")


class SegmentTests(unittest.TestCase):
    def test_black_and_brief_pictures_are_never_candidates_and_each_picture_counts_once(self):
        h = hashes((BLACK, 200), ("logo", 90), ("blink", 20), ("title", 150), ("logo", 80), ("menu", 61))
        self.assertEqual([(f, n, x) for f, n, x in tt.stable_segments(h)], [(200, 90, "logo"), (310, 150, "title"), (460, 80, "logo"), (540, 61, "menu")])
        picks = tt.candidate_fields(h)
        self.assertEqual(picks, [245, 385, 570])

    def test_the_longest_pictures_win_when_there_are_too_many(self):
        h = [x for i in range(20) for x in hashes((f"p{i}", 60 + i))]
        got = tt.candidate_fields(h, limit=3)
        self.assertEqual(len(got), 3)
        starts = [sum(60 + j for j in range(i)) for i in (17, 18, 19)]
        self.assertTrue(all(a <= f < a + 80 for f, a in zip(got, starts)))


class TraceTests(unittest.TestCase):
    PRESSES = [tap("START", 5), tap("stick_up", 6), tap("A", 7), tap("START", 8), tap("stick_up", 9), tap("A", 10)]

    def test_the_first_answered_press_and_the_count_are_recorded(self):
        h = hashes((BLACK, 30), ("logo", 270), ("menu", 400))
        t = tt.trace(h, self.PRESSES)
        self.assertEqual(t.first_non_black_field, 30)
        self.assertEqual(t.first_response["kind"], "START")
        self.assertEqual(t.first_response["nth_press"], 1)
        self.assertEqual((t.answered, t.unanswered), (1, 5))

    def test_stall_rules_in_order(self):
        still = tt.trace(hashes(("a", 3000)), self.PRESSES)
        self.assertEqual(tt.stall_of(still), "static_no_response")
        self.assertEqual(tt.stall_of(tt.trace(hashes(("a", 3000)), self.PRESSES, crash="panic")), "crash")
        self.assertEqual(tt.stall_of(tt.trace(hashes((BLACK, 3000)), self.PRESSES)), "never_rendered")
        moving = tt.trace([str(i % 40) for i in range(3000)], self.PRESSES)
        self.assertEqual(tt.stall_of(moving), "animating_no_response")
        quiet = tt.trace(hashes(("a", 3000)), [])
        self.assertEqual(tt.stall_of(quiet), "no_title_found")

    def test_answered_presses_that_only_cycle_through_known_pictures_are_cycling_but_new_pictures_are_not(self):
        press = [tt.Press("START", 100 + 100 * i, 112 + 100 * i) for i in range(30)]
        cycle = []
        for i in range(60):
            cycle += [("a" if i % 2 == 0 else "b")] * 100
        self.assertEqual(tt.stall_of(tt.trace(cycle, press)), "cycling")
        progressing = []
        for i in range(60):
            progressing += [f"new{i}"] * 100
        t = tt.trace(progressing, press)
        self.assertGreater(t.new_pictures_last_minute, 0)
        self.assertNotEqual(tt.stall_of(t), "cycling")

    def test_answered_presses_then_one_still_picture_for_the_last_ten_seconds_is_settled(self):
        press = [tt.Press("START", 100 + 100 * i, 112 + 100 * i) for i in range(3)]
        frames = ["a"] * 100 + ["b"] * 100 + ["c"] * 100 + ["d"] * 100 + ["e"] * 4000
        self.assertEqual(tt.stall_of(tt.trace(frames, press)), "settled")


class ReachTests(unittest.TestCase):
    def test_input_needed_by_the_title(self):
        presses = tt.read_script(tt.schedule_toml())
        self.assertEqual(tt.reach_of(presses, None), "not_reached")
        self.assertEqual(tt.reach_of(presses, 300), "no_input")
        self.assertEqual(tt.reach_of(presses, 610), "start_only")
        self.assertEqual(tt.reach_of(presses, 700), "generic_schedule")

    def test_clusters_count_reach_first_input_and_flag_stalls_shared_by_three_roms(self):
        def item(reach, stall, kind=None, screen=None):
            return {"trace": {"first_response": {"kind": kind} if kind else None}, "reach": reach, "stall": stall, "screen": screen}
        items = {f"{i:012x}": item("not_reached", "cycling", "START", "pak_error") for i in range(3)}
        items["a" * 12] = item("not_reached", "static_no_response")
        items["b" * 12] = item("start_only", "no_title_found", "START")
        items["c" * 12] = item("no_input", "no_title_found")
        out = tt.cluster(items)
        self.assertEqual(out["roms"], 6)
        self.assertEqual(out["reach"], {"no_input": 1, "start_only": 1, "generic_schedule": 0, "not_reached": 4})
        self.assertEqual(out["first_input_that_changed_the_screen"], {"START": 4, "none": 2})
        self.assertEqual([(s["stall"], s["roms"], s["policy_step_candidate"]) for s in out["stalls"]],
                         [("cycling:pak_error", 3, True), ("static_no_response", 1, False)])


class LibraryTests(unittest.TestCase):
    def hunt_dir(self, root, rom_id, fields=(300, 700), commit="c" * 40):
        d = root / "roms" / rom_id / "hunt"
        d.mkdir(parents=True)
        (d / "video.mp4").write_bytes(b"x")
        t = tt.trace(hashes(("a", 3000)), [])
        t.stall = "no_title_found"
        t.candidate_fields = list(fields)
        (d / library.TRACE_FILE).write_text(json.dumps({"schema": tt.TRACE_SCHEMA, "fn64_commit": commit, "script_sha256": "s", "trace": t.to_dict()}))
        return d

    def test_a_hunt_adds_one_h_shot_per_stable_picture_and_the_trace_summary_to_the_entry(self):
        with tempfile.TemporaryDirectory() as tmp:
            self.hunt_dir(Path(tmp), "a" * 12)
            hunts = library.scan_hunts(Path(tmp), {"a" * 12: "a" * 12, "b" * 12: "b" * 12})
        self.assertEqual(set(hunts), {"a" * 12})
        shots, first, steady = library.shots_for(None, None, hunts["a" * 12])
        self.assertEqual([(s.name, s.second, s.video) for s in shots], [("h-0005", 5.0, True), ("h-0012", 11.666666666666666, True)])
        self.assertEqual(hunts["a" * 12].summary["stall"], "no_title_found")
        self.assertEqual(hunts["a" * 12].summary["fn64_commit"], "c" * 40)
        self.assertNotIn("answers", hunts["a" * 12].summary)

    def test_a_trace_of_another_schema_is_loud(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = self.hunt_dir(Path(tmp), "a" * 12)
            (d / library.TRACE_FILE).write_text(json.dumps({"schema": "x", "trace": {}}))
            with self.assertRaises(SystemExit):
                library.scan_hunts(Path(tmp), {"a" * 12: "a" * 12})

    def test_a_later_hunt_does_not_keep_the_earlier_ones_pictures(self):
        with tempfile.TemporaryDirectory() as tmp:
            rom_dir = Path(tmp)
            (rom_dir / "h-0005.jpg").write_bytes(b"old")
            (rom_dir / "d-0030.jpg").write_bytes(b"stage d")
            first = library.HuntRun("hunt-111", Path("v"), (300,), None, {})
            library.retire_stale_hunt_frames(rom_dir, first)
            self.assertFalse((rom_dir / "h-0005.jpg").exists())
            (rom_dir / "h-0005.jpg").write_bytes(b"new")
            library.retire_stale_hunt_frames(rom_dir, first)
            self.assertTrue((rom_dir / "h-0005.jpg").exists(), "same hunt: kept")
            library.retire_stale_hunt_frames(rom_dir, library.HuntRun("hunt-222", Path("v"), (300,), None, {}))
            self.assertFalse((rom_dir / "h-0005.jpg").exists())
            self.assertTrue((rom_dir / "d-0030.jpg").exists(), "other frames untouched")


class ReportTests(unittest.TestCase):
    def entry(self, n, hunt, title_frame=None, title_field=0, screen=None):
        key = f"{n:x}" * 64
        refs = [library.FrameRef(title_frame, "l", "p", "s", field=title_field)] if title_frame else []
        return library.LibraryEntry(key, key[:12], "T", {}, None, None, "frame", None, None, refs, hunt=hunt, title_detected=bool(title_frame),
                                    title_frame=title_frame, screen_label=screen)

    def test_the_report_counts_reach_stalls_and_layers_from_the_library(self):
        summary = {"first_response": {"kind": "START"}, "stall": "cycling"}
        entries = [self.entry(1, {**summary}, "h-0005", 300), self.entry(2, {**summary}, "h-0012", 700),
                   self.entry(3, {**summary}, None, screen="pak_error"), self.entry(4, {**summary}, "r-0005", 300), self.entry(5, {}, None)]
        out = grid.title_hunt_report(entries)
        self.assertEqual(out["roms"], 4)
        self.assertEqual(out["reach"], {"no_input": 1, "start_only": 0, "generic_schedule": 1, "not_reached": 2},
                         "a title found on a frame of another capture does not count for the hunt")
        self.assertEqual(out["layers"], {"L1_generic_schedule": 2, "L2_recipes": 0, "L3_unresolved": 2})
        self.assertEqual([(s["stall"], s["roms"]) for s in out["stalls"]], [("cycling", 1), ("cycling:pak_error", 1)])


if __name__ == "__main__":
    unittest.main()
