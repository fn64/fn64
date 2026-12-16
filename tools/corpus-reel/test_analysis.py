import array
import base64
from dataclasses import replace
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


def attention(top: float = 0.5, left: float = 0.5) -> tuple[float, ...]:
    """A SAL by SAL grid with `top` of the mass in the upper half and `left` of it in the left half."""
    half = analysis.SAL // 2
    cells = [0.0] * (analysis.SAL * analysis.SAL)
    for row, col, share in ((0, 0, top * left), (0, half, top * (1 - left)), (half, 0, (1 - top) * left), (half, half, (1 - top) * (1 - left))):
        cells[row * analysis.SAL + col] = share
    return tuple(cells)


def look(fp=(0.0, 0.0), top=0.5, left=0.5, aesthetics=0.0, utility=False) -> analysis.Look:
    return analysis.Look(array.array("f", fp), attention(top, left), aesthetics, utility)


class LookTests(unittest.TestCase):
    def test_the_record_round_trips_and_the_distance_is_euclidean(self):
        raw = array.array("f", [3.0, 0.0])
        record = {"fp": base64.b64encode(raw.tobytes()).decode(), "attention": list(attention()), "aesthetics": 0.25, "utility": True}
        got = analysis.Look.from_record(record)
        self.assertEqual((list(got.fp), got.aesthetics, got.utility), ([3.0, 0.0], 0.25, True))
        self.assertAlmostEqual(analysis.fp_distance(got, look(fp=(0.0, 4.0))), 5.0)

    def test_the_bottom_share_and_the_lopsided_side_come_from_the_attention_grid(self):
        self.assertAlmostEqual(look(top=0.9).bottom_share, 0.1)
        self.assertEqual(look(top=0.9).lopsided_side(), "top")
        self.assertEqual(look(top=0.5, left=0.95).lopsided_side(), "left")
        self.assertEqual(look(top=0.1, left=0.5).lopsided_side(), "bottom")
        self.assertIsNone(look(top=0.6, left=0.6).lopsided_side())


class VisionRuleTests(unittest.TestCase):
    def test_attention_with_nothing_below_flags_a_frame_the_pixel_rule_misses(self):
        busy = noise(1)
        self.assertEqual(analysis.bottom_half_blank([busy, busy]), [])
        looks = [look(top=0.97), look(top=0.98)]
        self.assertEqual(analysis.bottom_half_blank([busy, busy], looks), [0, 1])

    def test_a_uniform_frame_is_never_a_hit_even_with_no_attention_below(self):
        self.assertEqual(analysis.bottom_half_blank([BLACK, BLACK], [look(top=1.0), look(top=1.0)]), [])

    def test_attention_spread_over_the_frame_is_no_hit(self):
        self.assertEqual(analysis.bottom_half_blank([noise(1), noise(2)], [look(top=0.6), look(top=0.5)]), [])

    def test_static_prints_use_the_later_half_and_need_three_frames(self):
        still = [look(fp=(0.0, 0.0)), look(fp=(0.1, 0.0)), look(fp=(0.1, 0.1))]
        self.assertLessEqual(analysis.static_prints(still), 0.11)
        self.assertGreater(analysis.static_prints([look(), look(fp=(2.0, 0.0)), look(fp=(5.0, 0.0))]), analysis.FP_STATIC_MAX)
        self.assertIsNone(analysis.static_prints(still[:2]))
        self.assertLessEqual(analysis.static_prints([look(fp=(9.0, 0.0))] + [look()] * 4), 0.0)

    def test_lopsided_needs_most_content_frames_on_one_side(self):
        names, grays = ["a", "b", "c"], {"a": noise(1), "b": noise(2), "c": noise(3)}
        top = {n: look(top=0.95) for n in names}
        self.assertEqual(analysis.lopsided(names, grays, top), ("top", ["a", "b", "c"]))
        mixed = {"a": look(top=0.95), "b": look(), "c": look()}
        self.assertIsNone(analysis.lopsided(names, grays, mixed))
        self.assertIsNone(analysis.lopsided(["a"], {"a": noise(1)}, {"a": look(top=0.95)}))

    def test_a_flat_frame_does_not_count_toward_lopsided(self):
        names, grays = ["a", "b", "c"], {"a": noise(1), "b": noise(2), "c": BLACK}
        self.assertEqual(analysis.lopsided(names, grays, {n: look(top=0.95) for n in names}), ("top", ["a", "b"]))

    def test_a_screen_that_repeats_is_found_by_its_feature_print(self):
        names, grays = ["a", "b"], {"a": noise(1), "b": noise(9)}
        looks = {"a": look(fp=(0.0, 0.0)), "b": look(fp=(0.1, 0.0))}
        self.assertEqual([c.frame for c in analysis.rank_candidates(names, grays, {}, looks)], ["b"])
        looks["b"] = look(fp=(2.0, 0.0))
        self.assertEqual(len(analysis.rank_candidates(names, grays, {}, looks)), 2)

    def test_aesthetics_break_a_tie_and_a_utility_frame_goes_last(self):
        names, grays = ["a", "b", "c"], {"a": noise(1), "b": noise(1), "c": noise(1)}
        looks = {n: look(fp=(i * 5.0, 0.0), aesthetics=a, utility=u) for i, (n, a, u) in enumerate((("a", 0.2, False), ("b", 0.9, True), ("c", 0.5, False)))}
        with mock.patch.object(analysis, "TIE_EPS", 10.0):
            self.assertEqual([c.frame for c in analysis.rank_candidates(names, grays, {}, looks)], ["c", "a", "b"])

    def test_a_better_score_beats_a_better_rating_outside_the_tie_band(self):
        names, grays = ["a", "b"], {"a": noise(1), "b": noise(1)}
        looks = {"a": look(fp=(0.0, 0.0), aesthetics=-1.0), "b": look(fp=(5.0, 0.0), aesthetics=1.0)}
        ranked = analysis.rank_candidates(names, grays, {"a": 0.9}, looks)
        self.assertEqual(ranked[0].frame, "a")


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
    lines = [{"text": "PRESS START", "conf": 1, "x": 0, "y": 0, "w": 1, "h": 0.1}] if first == b"T" else \\
        [{"text": "NINTENDO", "conf": 1, "x": 0, "y": 0, "w": 1, "h": 0.1}] if first == b"N" else \\
        [{"text": "THE NAME", "conf": 1, "x": 0, "y": 0, "w": 1, "h": 0.1}] if first == b"M" else []
    print(json.dumps({"path": p, "lines": lines}))
"""


FAKE_VISION = """#!/usr/bin/env python3
import base64, json, math, pathlib, struct, sys
mode = sys.argv[1]
calls = pathlib.Path(sys.argv[0] + ".calls")


def fp_of(data):
    return struct.pack("4f", *[b / 255 for b in data[:4]])


def dist(a, b):
    return math.dist(struct.unpack("4f", a), struct.unpack("4f", b))


if mode == "features":
    paths = [l.strip() for l in sys.stdin if l.strip()]
    with calls.open("a") as f:
        f.write(str(len(paths)) + "\\n")
    for p in paths:
        data = pathlib.Path(p).read_bytes()
        top_heavy = data[:1] == b"T"
        att = [1 / 128] * 128 + [0.0] * 128 if top_heavy else [1 / 256] * 256
        if data[:1] in (b"C", b"N", b"M"):
            att = [(1 / 64 if 4 <= i // 16 < 12 and 4 <= i % 16 < 12 else 0.0) for i in range(256)]
        print(json.dumps({"path": p, "fp": base64.b64encode(fp_of(data)).decode(), "attention": att, "aesthetics": 0.5, "utility": False}))
elif mode == "neighbours":
    k, maxd = int(sys.argv[2]), float(sys.argv[3])
    items = [json.loads(l) for l in sys.stdin if l.strip()]
    for a in items:
        near = sorted(((dist(base64.b64decode(a["fp"]), base64.b64decode(b["fp"])), b["id"]) for b in items if b["group"] != a["group"]))
        print(json.dumps({"id": a["id"], "near": [[i, round(d, 4)] for d, i in near if d <= maxd][:k]}))
elif mode == "distance":
    print(dist(fp_of(pathlib.Path(sys.argv[2]).read_bytes()), fp_of(pathlib.Path(sys.argv[3]).read_bytes())))
"""


class AnalyzeRomLookTests(unittest.TestCase):
    phrases = analysis.load_phrases()

    def run_rom(self, grays, looks):
        names = [f"f{i}" for i in range(len(grays))]
        return analysis.analyze_rom(list(zip(names, grays)), "", {n: [] for n in names}, self.phrases, looks=dict(zip(names, looks)))

    def flags(self, r):
        return {f.flag: f for f in r.auto_flags}

    def test_a_moving_picture_with_one_frame_repeated_is_not_static_but_a_held_picture_is(self):
        grays = [noise(1), noise(2), noise(3), noise(4)]
        held = self.run_rom(grays, [look(fp=(0.0, 0.0)), look(fp=(0.0, 0.0)), look(fp=(0.0, 0.1)), look(fp=(0.1, 0.1))])
        self.assertIn("static", self.flags(held))
        moving = self.run_rom(grays, [look(fp=(0.0, 0.0)), look(fp=(2.0, 0.0)), look(fp=(4.0, 0.0)), look(fp=(6.0, 0.0))])
        self.assertNotIn("static", self.flags(moving))

    def test_the_marker_for_a_bottom_blank_flag_sits_in_the_empty_half(self):
        r = self.run_rom([noise(1), noise(2)], [look(top=0.97), look(top=0.98)])
        flag = self.flags(r)["bottom_half_blank"]
        self.assertEqual(flag.at, (0.5, 0.75))
        self.assertNotIn("lopsided", self.flags(r))

    def test_content_hugging_the_left_is_lopsided_with_its_marker_on_the_right(self):
        r = self.run_rom([noise(1), noise(2), noise(3)], [look(left=0.95)] * 3)
        flag = self.flags(r)["lopsided"]
        self.assertEqual(flag.at, (0.75, 0.5))
        self.assertEqual(flag.to_dict()["at"], [0.75, 0.5])

    def test_near_duplicate_pairs_are_listed_with_their_distance(self):
        r = self.run_rom([noise(1), noise(2), noise(3)], [look(fp=(0.0, 0.0)), look(fp=(0.1, 0.0)), look(fp=(3.0, 0.0))])
        self.assertEqual(r.near_duplicates, [["f0", "f1", 0.1]])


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
        self.vision = self.make("vision", FAKE_VISION)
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

    def run_all(self, log=lambda _: None, ocr=True, vision=False):
        return analysis.analyze_library([self.entry], self.root, str(self.ffmpeg), {self.entry.key: "THE NAME"}, log, self.ocr if ocr else None,
                                        self.vision if vision else None)

    def vision_calls(self):
        return Path(str(self.vision) + ".calls").read_text().split()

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

    def test_vision_results_feed_the_analysis_and_are_read_once(self):
        first = self.run_all(vision=True)[self.entry.key]
        self.assertEqual(self.vision_calls(), ["3"])
        self.assertEqual([(a, b) for a, b, _ in first.near_duplicates], [("r-0005", "r-last")])
        self.assertAlmostEqual(first.near_duplicates[0][2], 44 / 255, places=3)
        lines = []
        self.run_all(lines.append, vision=True)
        self.assertEqual(self.vision_calls(), ["3"])
        path = self.root / entry_path(self.entry, "r-last")
        path.write_bytes(b"\x90" + bytes(range(1, 256)))
        self.run_all(vision=True)
        self.assertEqual(self.vision_calls(), ["3", "1"])
        self.assertTrue((self.root / "analysis" / "vision.json").is_file())
        self.assertEqual(stat.S_IMODE((self.root / "analysis" / "vision.json").stat().st_mode), 0o600)

    def test_without_the_vision_binary_there_are_no_looks_and_the_pixel_rules_stand_in(self):
        r = self.run_all()[self.entry.key]
        self.assertEqual(r.near_duplicates, [])
        self.assertFalse((self.root / "analysis" / "vision.json").exists())

    def test_look_alikes_in_other_games_are_found_and_the_same_game_is_not(self):
        self.run_all(vision=True)
        twin = library.LibraryEntry("d" * 64, "d" * 12, "U", {}, None, None, "frame", None, None,
                                    [library.FrameRef("r-0005", "r-0005", f"thumbs/{'d' * 12}/r-0005.jpg", "s")])
        (self.root / "thumbs" / ("d" * 12)).mkdir(parents=True)
        (self.root / "thumbs" / ("d" * 12) / "r-0005.jpg").write_bytes((self.root / entry_path(self.entry, "r-0005")).read_bytes())
        analysis.analyze_library([self.entry, twin], self.root, str(self.ffmpeg), {}, lambda _: None, None, self.vision)
        similar = analysis.similar_frames([self.entry, twin], self.root, self.vision)
        key = f"{self.entry.id}/r-0005"
        self.assertEqual(similar[key][0], [f"{'d' * 12}/r-0005", 0.0])
        self.assertNotIn(f"{self.entry.id}/r-last", [o for o, _ in similar[key]])
        self.assertNotIn(f"{self.entry.id}/r-first", similar)

    def test_apply_writes_the_fields_and_leaves_frameless_roms_alone(self):
        other = library.LibraryEntry("d" * 64, "d" * 12, "U", {}, None, None, "none", None, None, [])
        results = self.run_all()
        out = analysis.apply_analysis([self.entry, other], results)
        self.assertEqual((out[0].title_detected, out[0].rep_frame), (True, "r-0005"))
        self.assertEqual(out[1], other)


class BugGroupTests(unittest.TestCase):
    def test_frames_that_look_alike_across_games_form_a_group_and_a_lone_frame_does_not(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        binary = Path(tmp.name) / "vision"
        binary.write_text(FAKE_VISION)
        binary.chmod(0o755)

        def item(i, group, first):
            return {"id": i, "group": group, "fp": base64.b64encode(array.array("f", [first, 0, 0, 0]).tobytes()).decode(), "source": "pin visual_bug"}
        items = [item("a/f", "ga", 0.0), item("b/f", "gb", 0.2), item("c/f", "gc", 0.4), item("d/f", "gd", 5.0), item("e/f", "ga", 0.1)]
        groups = analysis.bug_groups(items, binary, 0.25)
        self.assertEqual([sorted(f["frame"] for f in g["frames"]) for g in groups], [["a/f", "b/f", "c/f", "e/f"]])
        self.assertEqual(groups[0]["families"], 3)
        self.assertEqual(analysis.bug_groups(items, binary, 0.05), [])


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


def logo_picture(bg: int, block: int, x0=26, x1=38, y0=18, y1=30) -> bytes:
    """A plain frame with one compact object in the middle: the logo layout."""
    return bytes(block if x0 <= x < x1 and y0 <= y < y1 else bg for y in range(H) for x in range(W))


class CentredObjectTests(unittest.TestCase):
    def test_a_small_object_in_the_middle_of_a_plain_frame_is_the_logo_layout(self):
        self.assertTrue(analysis.centred_object(logo_picture(67, 200), None))
        self.assertTrue(analysis.centred_object(logo_picture(240, 20), None))

    def test_a_blank_frame_a_scene_a_frame_and_an_off_centre_object_are_not(self):
        self.assertFalse(analysis.centred_object(bytes([60]) * (W * H), None), "nothing in it")
        self.assertFalse(analysis.centred_object(noise(2), None), "a scene fills the frame")
        border = bytes(200 if x in (0, W - 1) or y in (0, H - 1) else 30 for y in range(H) for x in range(W))
        self.assertFalse(analysis.centred_object(border, None), "a border spans the whole frame")
        self.assertFalse(analysis.centred_object(logo_picture(67, 200, 0, 12, 0, 12), None), "in the corner")
        self.assertFalse(analysis.centred_object(logo_picture(67, 200, 8, 60, 6, 42), None), "a big object")

    def test_attention_outside_the_middle_rules_it_out(self):
        self.assertFalse(analysis.centred_object(logo_picture(67, 200), look(top=0.97)))
        centred = analysis.Look(array.array("f", [0.0]), tuple(1 / 64 if 4 <= i // 16 < 12 and 4 <= i % 16 < 12 else 0.0 for i in range(256)), 0.0, False)
        self.assertTrue(analysis.centred_object(logo_picture(67, 200), centred))


class LogoTextTests(unittest.TestCase):
    phrases = analysis.load_phrases()
    words = analysis.load_logo_phrases()

    def text(self, *lines, name="", aliases=()):
        return analysis.logo_text([{"text": t, "h": h} for t, h in lines], [name, *aliases], self.words, self.phrases)

    def test_logo_words_or_a_lone_short_name_support_a_logo(self):
        self.assertIn("nintendo", self.text(("NINTENDO", 0.1)))
        self.assertIn("licensedby", self.text(("Under License By", 0.05), ("Licensed by Someone", 0.05)))
        self.assertEqual(self.text(("ACMESOFT", 0.1)), "a lone name")

    def test_a_title_phrase_or_the_games_own_name_never_supports_a_logo(self):
        self.assertIsNone(self.text(("PRESS START", 0.1), ("NINTENDO", 0.05)))
        self.assertIsNone(self.text(("SUPER GAME", 0.2), name="SUPER GAME"))

    def test_most_of_the_games_own_name_in_big_letters_is_not_a_logo_even_below_the_title_line(self):
        self.assertIsNone(self.text(("ABCDEFG", 0.2), name="ABCDEFGHIJ"))
        self.assertIsNotNone(self.text(("XYZ", 0.2), name="ABCDEFGHIJ"))

    def test_an_alias_of_the_games_name_counts_like_the_name(self):
        self.assertIsNone(self.text(("ABCDEFG", 0.2), name="HEADER NAME", aliases=["ABCDEFGHIJ"]))

    def test_a_pak_dialog_and_a_wall_of_text_do_not(self):
        self.assertIsNone(self.text(("No Controller Pak found", 0.05), ("presents", 0.03)))
        many = [(f"line number {i}", 0.03) for i in range(analysis.LOGO_WORDS_MAX_LINES + 1)] + [("all rights reserved", 0.03)]
        self.assertIsNone(self.text(*many))
        self.assertIsNone(self.text())

    def test_three_lines_of_plain_text_are_not_a_lone_name(self):
        self.assertIsNone(self.text(("one", 0.1), ("two", 0.1), ("three", 0.1)))


class LogoExclusionTests(unittest.TestCase):
    phrases = analysis.load_phrases()

    def test_a_logo_frame_with_title_text_is_still_not_the_title(self):
        names = ["f0", "f1"]
        grays = {"f0": noise(1), "f1": noise(2)}
        ocr = {"f0": [{"text": "PRESS START", "h": 0.1}], "f1": []}
        logo = analysis.LogoFrame("f0", 3, "in 3 games")
        plain = analysis.analyze_rom(list(zip(names, grays.values())), "", ocr, self.phrases)
        self.assertEqual((plain.title_detected, plain.title_frame), (True, "f0"))
        r = analysis.analyze_rom(list(zip(names, grays.values())), "", ocr, self.phrases, logos={"f0": logo})
        self.assertEqual((r.title_detected, r.title_frame, r.rep_frame, [c["frame"] for c in r.title_candidates]), (False, None, "f1", ["f1"]))
        self.assertEqual([lf["frame"] for lf in r.logo_frames], ["f0"])


class LogoVerdictTests(unittest.TestCase):
    def test_recurrence_needs_one_supporting_signal_and_the_text_and_layout_can_agree_without_it(self):
        v = analysis.logo_verdict
        self.assertIsNone(v(analysis.LOGO_MIN_FAMILIES, None, False), "a blank frame that recurs is not a logo")
        self.assertIn("in 3 games", v(3, "a lone name", False))
        self.assertIn("centred", v(3, None, True))
        self.assertIsNone(v(2, None, True))
        self.assertIsNone(v(1, "a lone name", False))
        self.assertIn("centred", v(1, "a lone name", True))


class LogoFramesLibraryTests(unittest.TestCase):
    """Three games showing the same logo, through the fake ffmpeg, OCR and Vision."""

    def setUp(self):
        patch = mock.patch.object(library, "wait_for_load")
        patch.start()
        self.addCleanup(patch.stop)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.root = self.tmp / "reel"
        self.ffmpeg = self.make("ffmpeg", FAKE_FFMPEG)
        self.ocr = self.make("ocr", FAKE_OCR)
        self.vision = self.make("vision", FAKE_VISION)

    def make(self, name, body):
        path = self.tmp / name
        path.write_text(body)
        path.chmod(0o755)
        return path

    def entry(self, n: int, frames: dict[str, bytes], code: str | None = None) -> library.LibraryEntry:
        key = f"{n:x}" * 64
        refs = []
        for name, content in frames.items():
            path = self.root / "thumbs" / key[:12] / f"{name}.jpg"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
            refs.append(library.FrameRef(name, name, f"thumbs/{key[:12]}/{name}.jpg", "s", field=60 * (len(refs) + 1)))
        return library.LibraryEntry(key, key[:12], "T", {}, None, None, "frame", None, None, refs, game_code=code or f"G{n}", header_name=f"GAME {n} NAME")

    def analyze(self, entries):
        return analysis.analyze_library(entries, self.root, str(self.ffmpeg), {e.key: e.header_name for e in entries}, lambda _: None, self.ocr, self.vision)

    LOGO = logo_picture(67, 200)
    SCENE = noise(7)

    def test_a_picture_three_games_share_is_a_logo_and_never_the_tile_or_a_title_candidate(self):
        entries = [self.entry(n, {"r-0005": self.LOGO, "r-0010": noise(n)}) for n in (1, 2, 3)]
        results = self.analyze(entries)
        for e in entries:
            r = results[e.key]
            self.assertEqual([(lf["frame"], lf["games"]) for lf in r.logo_frames], [("r-0005", 3)])
            self.assertIn("in 3 games", r.logo_frames[0]["why"])
            self.assertEqual(r.rep_frame, "r-0010")
            self.assertEqual([c["frame"] for c in r.title_candidates], ["r-0010"])
        self.assertEqual({lf["cluster"] for r in results.values() for lf in r.logo_frames}, {0})

    def test_a_rom_with_only_the_logo_shows_it_as_logo_only_with_no_candidates(self):
        entries = [self.entry(n, {"r-0005": self.LOGO}) for n in (1, 2, 3)]
        r = self.analyze(entries)[entries[0].key]
        self.assertEqual((r.rep_frame, r.rep_reason, r.title_candidates, r.title_confidence, r.title_detected), ("r-0005", "logo only", [], None, False))

    def test_the_same_picture_in_two_games_is_not_enough(self):
        entries = [self.entry(n, {"r-0005": self.LOGO, "r-0010": noise(n)}) for n in (1, 2)]
        self.assertEqual([r.logo_frames for r in self.analyze(entries).values()], [[], []])

    def test_variants_of_one_game_count_once_even_when_their_header_codes_differ_but_their_names_agree(self):
        def variant(n, code, title):
            e = self.entry(n, {"r-0005": self.LOGO, "r-0010": noise(n)}, code)
            return replace(e, title=title)
        entries = [variant(1, "AAA", "Some Game (USA)"), variant(2, "BBB", "Some Game (Europe) (En,Fr)"), variant(3, "CCC", "Other Thing")]
        group, _ = analysis.game_names(entries)
        self.assertEqual(group[entries[0].id], group[entries[1].id])
        self.assertNotEqual(group[entries[0].id], group[entries[2].id])
        self.assertEqual([r.logo_frames for r in self.analyze(entries).values()], [[], [], []], "two games show it, not three")

    def test_a_picture_shared_only_by_the_variants_of_one_game_is_never_a_logo_even_with_logo_text_and_layout(self):
        words = b"N" + self.LOGO[1:]
        entries = [self.entry(n, {"r-0005": words, "r-0010": noise(n)}, "SAME") for n in (1, 2, 3)]
        self.assertEqual([r.logo_frames for r in self.analyze(entries).values()], [[], [], []])
        alone = self.entry(4, {"r-0005": words, "r-0010": noise(4)})
        self.assertEqual([lf["frame"] for lf in self.analyze([alone])[alone.key].logo_frames], ["r-0005"], "the same frame in one ROM only is judged on its own")

    def test_the_games_own_name_in_big_letters_makes_the_frame_a_title_candidate_whatever_it_looks_like(self):
        named = b"M" + self.LOGO[1:]
        entries = [self.entry(1, {"r-0005": named, "r-0010": noise(1)}), self.entry(2, {"r-0005": self.LOGO, "r-0010": noise(2)}),
                   self.entry(3, {"r-0005": self.LOGO, "r-0010": noise(3)})]
        entries[0] = replace(entries[0], header_name="THE NAME")
        out = self.analyze(entries)
        first, others = out[entries[0].key], [out[e.key] for e in entries[1:]]
        self.assertEqual(first.logo_frames, [], "its own name in big letters")
        self.assertEqual((first.title_detected, first.title_frame), (True, "r-0005"))
        self.assertTrue(all(r.logo_frames for r in others), "to the other games the same picture is still a logo")

    def test_an_alias_of_the_name_counts_too(self):
        named = b"M" + self.LOGO[1:]
        entries = [self.entry(n, {"r-0005": named if n == 1 else self.LOGO, "r-0010": noise(n)}) for n in (1, 2, 3)]
        no_name = replace(entries[0], header_name="", title="Different Header (USA)")
        self.assertFalse(self.analyze([no_name])[no_name.key].title_detected)
        aliased = replace(entries[0], header_name="", title="The Name (USA)")
        r = self.analyze([aliased])[aliased.key]
        self.assertEqual((r.title_detected, r.title_frame, r.logo_frames), (True, "r-0005", []))

    def test_two_roms_of_one_family_count_once(self):
        entries = [self.entry(1, {"r-0005": self.LOGO, "r-0010": noise(1)}, "SAME"), self.entry(2, {"r-0005": self.LOGO, "r-0010": noise(2)}, "SAME"),
                   self.entry(3, {"r-0005": self.LOGO, "r-0010": noise(3)})]
        self.assertEqual([r.logo_frames for r in self.analyze(entries).values()], [[], [], []])

    def test_logo_words_and_the_layout_agree_without_any_recurrence(self):
        words = b"N" + self.LOGO[1:]
        e = self.entry(1, {"r-0005": words, "r-0010": noise(1)})
        r = self.analyze([e])[e.key]
        self.assertEqual([(lf["frame"], lf["cluster"]) for lf in r.logo_frames], [("r-0005", None)])
        self.assertIn("logo words", r.logo_frames[0]["why"])

    def test_a_lone_object_without_text_or_recurrence_is_not_a_logo(self):
        e = self.entry(1, {"r-0005": self.LOGO, "r-0010": noise(1)})
        self.assertEqual(self.analyze([e])[e.key].logo_frames, [])

    def test_a_recurring_scene_with_no_support_is_not_a_logo(self):
        entries = [self.entry(n, {"r-0005": self.SCENE, "r-0010": noise(n)}) for n in (1, 2, 3)]
        self.assertEqual([r.logo_frames for r in self.analyze(entries).values()], [[], [], []])

    def test_the_clusters_of_a_built_library_list_roms_and_games(self):
        entries = [self.entry(n, {"r-0005": self.LOGO, "r-0010": noise(n)}) for n in (1, 2, 3)]
        built = analysis.apply_analysis(entries, self.analyze(entries))
        clusters = analysis.logo_clusters(built)
        self.assertEqual([(c["games"], len(c["frames"]), c["roms"]) for c in clusters], [(3, 3, sorted(e.id for e in entries))])

    def test_without_vision_only_the_text_and_layout_rule_can_fire(self):
        entries = [self.entry(n, {"r-0005": self.LOGO, "r-0010": noise(n)}) for n in (1, 2, 3)]
        out = analysis.analyze_library(entries, self.root, str(self.ffmpeg), {e.key: "X" for e in entries}, lambda _: None, self.ocr, None)
        self.assertEqual([r.logo_frames for r in out.values()], [[], [], []])


class LogoReportTests(unittest.TestCase):
    def test_the_report_checks_human_logo_pins_title_labels_and_the_model(self):
        from types import SimpleNamespace as NS
        a = library.LibraryEntry("a" * 64, "a" * 12, "T", {}, None, None, "frame", None, None, [], game_code="A",
                                 logo_frames=[{"frame": "r-1", "games": 3, "why": "w", "cluster": 0}, {"frame": "r-2", "games": 1, "why": "w", "cluster": None}])
        b = library.LibraryEntry("b" * 64, "b" * 12, "U", {}, None, None, "frame", None, None, [], game_code="B",
                                 logo_frames=[{"frame": "r-1", "games": 3, "why": "w", "cluster": 0}])
        pins = [NS(kind="note", rom_sha12=a.id, frame="r-1", payload=NS(text="that is a studio logo")),
                NS(kind="note", rom_sha12=b.id, frame="r-9", payload=NS(text="logo")),
                NS(kind="note", rom_sha12=a.id, frame="r-2", payload=NS(text="this is the title screen"))]
        with mock.patch.object(analysis, "vars_of", side_effect=lambda p: vars(p.payload)):
            out = analysis.logo_report([a, b], pins, [], {(a.id, "r-1"), (a.id, "r-5")})
        self.assertEqual(out["logo_frames"], 3)
        self.assertEqual(out["clusters"], [{"frames": 2, "roms": 2, "games": 2}])
        self.assertEqual(out["human_logo_frames"], {"labelled": 2, "found": 1, "missed": [f"{b.id}/r-9"]})
        self.assertEqual(out["human_title_frames_flagged_as_logo"], [f"{a.id}/r-2"])
        self.assertEqual((out["both"], out["detector_only"], out["model_only"]), (1, 2, 1))
