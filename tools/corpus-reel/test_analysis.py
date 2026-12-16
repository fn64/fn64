import base64
import json
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import analysis  # noqa: E402
import library  # noqa: E402
import pins  # noqa: E402

W, H = analysis.W, analysis.H
BLACK = bytes(W * H)
WHITE = bytes([255]) * (W * H)


def checker(rows: int, level: int = 255) -> bytes:
    """A picture of `rows` rows of black and `level` squares, then black."""
    top = bytes(level if (x // 4 + y // 4) % 2 else 0 for y in range(rows) for x in range(W))
    return top + bytes(W * (H - rows))


def noise(seed: int) -> bytes:
    return bytes((x * (seed + 3) + y * (seed + 7) + (x * y) % (seed + 5)) % 256 for y in range(H) for x in range(W))


def line(text: str, h: float = 0.1) -> dict:
    return {"text": text, "h": h}


class FrameStatTests(unittest.TestCase):
    def test_black_white_and_flat_grey_are_uniform_and_a_picture_is_not(self):
        self.assertTrue(all(map(analysis.is_uniform, (BLACK, WHITE, bytes([90]) * (W * H)))))
        self.assertFalse(analysis.is_uniform(noise(1)))

    def test_a_logo_on_black_is_not_uniform(self):
        logo = bytearray(BLACK)
        for y in range(20, 28):
            logo[y * W + 20:y * W + 44] = bytes([255]) * 24
        self.assertFalse(analysis.is_uniform(bytes(logo)))

    def test_no_candidate_is_a_uniform_frame_while_any_frame_is_not(self):
        names = ["r-first", "r-0005", "r-last"]
        ranked = analysis.rank_candidates(names, {"r-first": BLACK, "r-0005": noise(2), "r-last": WHITE}, {})
        self.assertEqual([c.frame for c in ranked], ["r-0005"])

    def test_all_uniform_has_no_candidate(self):
        self.assertEqual(analysis.rank_candidates(["a", "b"], {"a": BLACK, "b": WHITE}, {}), [])

    def test_recognized_text_outranks_a_busier_frame(self):
        names = ["a", "b"]
        grays = {"a": flat_logo(), "b": noise(2)}
        self.assertEqual(analysis.rank_candidates(names, grays, {"a": 0.9})[0].frame, "a")
        self.assertEqual(analysis.rank_candidates(names, grays, {})[0].frame, "b")

    def test_without_text_a_rich_later_frame_beats_a_bare_logo(self):
        names = ["logo", "mid", "late"]
        grays = {"logo": flat_logo(), "mid": noise(1), "late": noise(5)}
        self.assertNotEqual(analysis.rank_candidates(names, grays, {})[0].frame, "logo")

    def test_a_screen_that_repeats_is_one_candidate_and_its_later_copy_stands_for_it(self):
        names = ["a", "b", "c"]
        ranked = analysis.rank_candidates(names, {"a": noise(2), "b": noise(2), "c": noise(7)}, {"a": 0.9, "b": 0.9})
        self.assertEqual([c.frame for c in ranked], ["b", "c"])

    def test_a_frame_that_holds_still_scores_stable_and_one_that_changes_does_not(self):
        names = ["a", "b", "c"]
        ranked = {c.frame: c for c in analysis.rank_candidates(names, {"a": noise(1), "b": noise(1), "c": noise(9)}, {})}
        self.assertEqual(ranked["b"].stable, 1.0)
        self.assertLess(ranked["c"].stable, 0.5)

    def test_a_bare_logo_is_less_rich_than_a_busy_frame(self):
        names = ["a", "b"]
        ranked = {c.frame: c for c in analysis.rank_candidates(names, {"a": flat_logo(), "b": noise(2)}, {})}
        self.assertLess(ranked["a"].rich, ranked["b"].rich)


class ConfidenceTests(unittest.TestCase):
    def cand(self, text, stable=0.0, rich=1.0):
        return analysis.Candidate("f", 0.5, text, stable, rich)

    def test_no_candidate_has_no_confidence(self):
        self.assertIsNone(analysis.confidence(None, analysis.TITLE_THRESHOLD))

    def test_strong_text_on_a_rich_frame_is_high_even_if_the_picture_moves(self):
        self.assertEqual(analysis.confidence(self.cand(1.0), analysis.TITLE_THRESHOLD), "high")

    def test_a_title_read_on_a_bare_frame_is_only_medium(self):
        self.assertEqual(analysis.confidence(self.cand(1.0, rich=0.1), analysis.TITLE_THRESHOLD), "medium")

    def test_text_just_over_the_line_needs_a_frame_that_holds_still_to_be_high(self):
        self.assertEqual(analysis.confidence(self.cand(0.7), analysis.TITLE_THRESHOLD), "medium")
        self.assertEqual(analysis.confidence(self.cand(0.7, stable=0.9), analysis.TITLE_THRESHOLD), "high")

    def test_weak_text_with_a_title_like_look_is_medium_and_no_text_is_low(self):
        self.assertEqual(analysis.confidence(self.cand(0.4, stable=1.0), analysis.TITLE_THRESHOLD), "medium")
        self.assertEqual(analysis.confidence(self.cand(0.0, stable=1.0), analysis.TITLE_THRESHOLD), "low")
        self.assertEqual(analysis.confidence(self.cand(0.4, stable=0.0, rich=0.2), analysis.TITLE_THRESHOLD), "low")


def flat_logo() -> bytes:
    logo = bytearray(BLACK)
    for y in range(20, 28):
        logo[y * W + 12:y * W + 52] = bytes([200]) * 40
    return bytes(logo)


class BottomHalfBlankTests(unittest.TestCase):
    def test_a_picture_that_ends_at_the_middle_over_a_flat_bottom_is_the_cut(self):
        self.assertTrue(analysis.bottom_half_blank_frame(checker(24)))
        self.assertTrue(analysis.bottom_half_blank_frame(checker(27)))

    def test_full_frames_and_pictures_that_end_elsewhere_are_not(self):
        for gray in (noise(1), checker(40), checker(10), BLACK, flat_logo()[: W * 30] + bytes(W * 18)):
            self.assertFalse(analysis.bottom_half_blank_frame(gray))

    def test_the_strip_counts_when_enough_of_it_shows_the_cut(self):
        self.assertEqual(analysis.bottom_half_blank([checker(24), checker(26), noise(1)]), [0, 1])
        self.assertEqual(analysis.bottom_half_blank([checker(24), noise(1), noise(2), noise(3)]), [])
        self.assertEqual(analysis.bottom_half_blank([noise(1), noise(2)]), [])
        self.assertEqual(analysis.bottom_half_blank([]), [])

    def test_a_single_frame_strip_can_carry_the_flag(self):
        self.assertEqual(analysis.bottom_half_blank([checker(24)]), [0])


class StaticTests(unittest.TestCase):
    def test_identical_frames_are_static_and_moving_ones_are_not(self):
        self.assertEqual(analysis.static_strip([noise(1)] * 4), 0.0)
        self.assertGreater(analysis.static_strip([noise(1), noise(2), noise(3)]), analysis.STATIC_MAX_DIFF)

    def test_too_short_a_strip_cannot_say(self):
        self.assertIsNone(analysis.static_strip([noise(1)] * 2))

    def test_only_the_later_half_counts(self):
        self.assertEqual(analysis.static_strip([noise(9), noise(1), noise(1), noise(1), noise(1), noise(1)]), 0.0)


class TitleScoreTests(unittest.TestCase):
    phrases = analysis.load_phrases()

    def score(self, lines, name=""):
        return analysis.title_score([line(t, h) if isinstance(t, str) else t for t, h in lines], name, self.phrases)

    def test_press_start_alone_reads_as_a_title(self):
        s = self.score([("PRESS START", 0.05)])
        self.assertGreaterEqual(s.score, analysis.TITLE_THRESHOLD)
        self.assertIn("press start", s.phrases)

    def test_ocr_slips_still_match(self):
        self.assertGreaterEqual(self.score([("PRESS STAFT", 0.05)]).score, analysis.TITLE_THRESHOLD)
        self.assertGreaterEqual(self.score([("PUSHISTARTZ", 0.05)]).score, analysis.TITLE_THRESHOLD)

    def test_the_game_name_in_big_letters_counts_but_in_fine_print_does_not(self):
        self.assertGreaterEqual(self.score([("PLAIN TEST NAME", 0.2)], "PLAIN TEST NAME").score, analysis.TITLE_THRESHOLD)
        self.assertEqual(self.score([("PLAIN TEST NAME", 0.02)], "PLAIN TEST NAME").score, 0.0)

    def test_legal_text_alone_is_not_a_title(self):
        s = self.score([("LICENSED BY NINTENDO", 0.03), ("ALL RIGHTS RESERVED", 0.03)])
        self.assertLess(s.score, analysis.TITLE_THRESHOLD)

    def test_a_menu_phrase_must_stand_on_its_own_line(self):
        self.assertLess(self.score([("PLEASE PRESS START TO CONTINUE WITH THE NEXT LEVEL", 0.03)]).score, analysis.TITLE_THRESHOLD)
        self.assertGreaterEqual(self.score([("NEW GAME", 0.05), ("OPTIONS", 0.05)]).score, analysis.TITLE_THRESHOLD)

    def test_a_dialog_about_the_controller_pak_is_capped_below_the_threshold(self):
        s = self.score([("PRESS START", 0.05), ("CONTROLLER PAK", 0.05)])
        self.assertLessEqual(s.score, analysis.NEGATIVE_CAP)

    def test_a_wall_of_text_is_never_a_title(self):
        wall = [(f"LINE NUMBER {i} PRESS START", 0.03) for i in range(analysis.WALL_LINES)]
        self.assertEqual(self.score(wall).score, 0.0)

    def test_a_wall_of_short_lines_is_never_a_title_either(self):
        wall = [("PRESS START", 0.05)] + [("AB", 0.03)] * analysis.WALL_LINES
        self.assertEqual(self.score(wall).score, 0.0)

    def test_legal_text_lifts_a_menu_word_over_the_line_but_not_from_nothing(self):
        self.assertLess(self.score([("CONTINUE", 0.05)]).score, analysis.TITLE_THRESHOLD)
        self.assertGreaterEqual(self.score([("CONTINUE", 0.05), ("LICENSED BY NINTENDO", 0.03)]).score, analysis.TITLE_THRESHOLD)

    def test_no_text_scores_zero(self):
        self.assertEqual(self.score([], "SOME NAME").score, 0.0)


class PhraseFileTests(unittest.TestCase):
    def write(self, doc):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        path = Path(tmp.name) / "p.json"
        path.write_text(json.dumps(doc))
        return path

    def test_the_shipped_file_loads_and_has_every_group(self):
        groups = {p.group for p in analysis.load_phrases()}
        self.assertEqual(groups, set(analysis.GROUP_CAPS))

    def test_a_wrong_schema_or_unknown_group_is_refused(self):
        with self.assertRaisesRegex(ValueError, "schema"):
            analysis.load_phrases(self.write({"schema": "x", "phrases": []}))
        with self.assertRaisesRegex(ValueError, "group"):
            analysis.load_phrases(self.write({"schema": "fn64.corpus-reel.title-phrases.v1", "phrases": [{"text": "a b", "weight": 1, "group": "mystery"}]}))

    def test_the_shipped_phrases_are_short_generic_ones(self):
        for p in analysis.load_phrases():
            self.assertLessEqual(len(p.text), 24, p.text)
            self.assertGreater(p.weight, 0, p.text)


class AnalyzeRomTests(unittest.TestCase):
    phrases = analysis.load_phrases()

    def test_a_title_frame_is_found_and_chosen(self):
        frames = [("r-first", BLACK), ("r-0005", flat_logo()), ("r-last", noise(2))]
        ocr = {"r-0005": [line("PRESS START", 0.05)], "r-last": []}
        r = analysis.analyze_rom(frames, "", ocr, self.phrases)
        self.assertEqual((r.title_detected, r.title_frame, r.rep_frame, r.rep_reason), (True, "r-0005", "r-0005", "title screen"))
        self.assertIn("press start", r.title_why)
        self.assertEqual(r.title_candidates[0]["frame"], "r-0005")
        self.assertLessEqual(len(r.title_candidates), analysis.CANDIDATES)
        self.assertIn(r.title_confidence, ("high", "medium"))

    def test_no_text_means_a_low_confidence_guess_that_is_still_not_uniform(self):
        r = analysis.analyze_rom([("a", BLACK), ("b", noise(2))], "", {"b": []}, self.phrases)
        self.assertEqual((r.rep_frame, r.rep_reason, r.title_confidence, r.title_detected), ("b", "best guess", "low", False))

    def test_without_ocr_the_title_is_unknown_not_false(self):
        r = analysis.analyze_rom([("a", noise(1))], "", None, self.phrases)
        self.assertIsNone(r.title_detected)

    def test_no_title_text_is_false(self):
        r = analysis.analyze_rom([("a", noise(1))], "", {"a": []}, self.phrases)
        self.assertEqual((r.title_detected, r.title_frame, r.title_why), (False, None, ""))

    def test_no_frames_has_nothing_to_say(self):
        r = analysis.analyze_rom([], "X", {}, self.phrases)
        self.assertEqual((r.rep_frame, r.rep_reason, r.title_detected, r.auto_flags, r.title_confidence, r.title_candidates), (None, "no frame", None, [], None, []))

    def test_flags_come_with_a_frame_and_a_note(self):
        frames = [("a", checker(24)), ("b", checker(25)), ("c", checker(24))]
        r = analysis.analyze_rom(frames, "", {}, self.phrases)
        self.assertEqual([f.flag for f in r.auto_flags], ["bottom_half_blank"])
        self.assertEqual(r.auto_flags[0].frame, "c")
        frames = [("a", noise(1))] * 4
        self.assertEqual([f.flag for f in analysis.analyze_rom(frames, "", {}, self.phrases).auto_flags], ["static"])


FAKE_FFMPEG = """#!/usr/bin/env python3
import pathlib, sys
a = sys.argv[1:]
data = pathlib.Path(a[a.index("-i") + 1]).read_bytes()
sys.stdout.buffer.write((data * 3072)[:3072])
"""

FAKE_OCR = """#!/usr/bin/env python3
import json, pathlib, sys
log = pathlib.Path(sys.argv[0] + ".calls")
paths = [l.strip() for l in sys.stdin if l.strip()]
with log.open("a") as f:
    f.write(str(len(paths)) + "\\n")
for p in paths:
    first = pathlib.Path(p).read_bytes()[:1]
    lines = [{"text": "PRESS START", "conf": 1, "x": 0, "y": 0, "w": 1, "h": 0.1}] if first == b"T" else []
    print(json.dumps({"path": p, "lines": lines}))
"""


class AnalyzeLibraryTests(unittest.TestCase):
    def setUp(self):
        patch = mock.patch.object(library, "wait_for_load")  # the real one sleeps while the machine is busy
        patch.start()
        self.addCleanup(patch.stop)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.root = self.tmp / "reel"
        self.ffmpeg = self.make("ffmpeg", FAKE_FFMPEG)
        self.ocr = self.make("ocr", FAKE_OCR)
        key = "c" * 64
        refs = []
        for name, content in (("r-first", bytes(256)), ("r-0005", b"T" + bytes(range(1, 256))), ("r-last", b"\x80" + bytes(range(1, 256)))):
            path = self.root / "thumbs" / key[:12] / f"{name}.jpg"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
            refs.append(library.FrameRef(name, name, f"thumbs/{key[:12]}/{name}.jpg", "s"))
        self.entry = library.LibraryEntry(key, key[:12], "T", {}, None, None, "frame", None, None, refs)

    def make(self, name, body):
        path = self.tmp / name
        path.write_text(body)
        path.chmod(0o755)
        return path

    def run_all(self, log=lambda _: None, ocr=True):
        return analysis.analyze_library([self.entry], self.root, str(self.ffmpeg), {self.entry.key: "THE NAME"}, log, self.ocr if ocr else None)

    def test_a_pass_finds_the_title_and_a_second_pass_reads_nothing_again(self):
        first = self.run_all()[self.entry.key]
        self.assertEqual((first.title_detected, first.title_frame), (True, "r-0005"))
        calls = Path(str(self.ocr) + ".calls").read_text().split()
        self.assertEqual(calls, ["2"])
        lines = []
        self.run_all(lines.append)
        self.assertEqual(Path(str(self.ocr) + ".calls").read_text().split(), ["2"])
        self.assertIn("0 new", lines[0])

    def test_the_caches_are_private_and_a_changed_frame_is_read_again(self):
        self.run_all()
        for name in ("frames.json", "ocr.json"):
            path = self.root / "analysis" / name
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(path.parent.stat().st_mode), 0o700)
        path = self.root / entry_path(self.entry, "r-last")
        path.write_bytes(b"T" + bytes(range(2, 256)) + b"!")
        self.run_all()
        self.assertEqual(Path(str(self.ocr) + ".calls").read_text().split(), ["2", "1"])

    def test_without_the_ocr_binary_the_title_stays_unknown(self):
        self.assertIsNone(self.run_all(ocr=False)[self.entry.key].title_detected)

    def test_apply_writes_the_fields_and_leaves_frameless_roms_alone(self):
        other = library.LibraryEntry("d" * 64, "d" * 12, "U", {}, None, None, "none", None, None, [])
        results = self.run_all()
        out = analysis.apply_analysis([self.entry, other], results)
        self.assertEqual((out[0].title_detected, out[0].rep_frame), (True, "r-0005"))
        self.assertEqual(out[1], other)


def entry_path(entry, name):
    return next(r.path for r in entry.frames if r.name == name)


def pin(rom, kind, **payload):
    cls = {"note": pins.NotePayload, "visual_bug": pins.VisualBugPayload}[kind]
    return pins.Pin(f"pin-{rom}", rom, "s", "f", -1, 0.5, 0.5, kind, cls(**payload), "t", "open")


class CalibrationTests(unittest.TestCase):
    def entries(self):
        def e(i, flags=(), title=False, title_frame=None):
            return library.LibraryEntry(i * 64, i * 12, i, {}, None, None, "frame", None, None, [],
                                        title_detected=title, title_frame=title_frame, auto_flags=[{"flag": f, "frame": "f", "score": 1, "note": ""} for f in flags])
        return [e("a", ["bottom_half_blank"]), e("b", ["bottom_half_blank"]), e("c"), e("d", title=True, title_frame="f"), e("e", title=True, title_frame="g")]

    def test_recall_precision_and_new_hits_are_counted_against_the_labels(self):
        labels = [pin("a" * 12, "note", text="bottom half missing"), pin("c" * 12, "note", text="bottom half is gone"),
                  pin("d" * 12, "note", text="title screen"), pin("e" * 12, "note", text="the title"), pin("x" * 12, "note", text="title")]
        report = analysis.calibrate(self.entries(), labels, {"c" * 12, "b" * 12})
        bh = report["bottom_half_blank"]
        self.assertEqual((bh["truth"], bh["true_positive"], bh["recall"], bh["missed"]), (2, 1, 0.5, ["c" * 12]))
        self.assertEqual(bh["precision_on_labelled"], 0.5)
        self.assertEqual(report["approved_flagged_bottom_half"], ["b" * 12])
        title = report["title_detected"]
        self.assertEqual((title["truth"], title["true_positive"], title["missed"]), (3, 2, ["x" * 12]))
        self.assertEqual(report["title_frame_matches_label"], ["d" * 12])



if __name__ == "__main__":
    unittest.main()
