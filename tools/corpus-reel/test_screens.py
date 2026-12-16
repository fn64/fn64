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
import screens  # noqa: E402


def look(top=0.5):
    n = analysis.SAL * analysis.SAL
    attention = tuple([top * 2 / n] * (n // 2) + [(1 - top) * 2 / n] * (n // 2))
    import array
    return analysis.Look(array.array("f", [0.0, 0.0]), attention, 0.25, False)


class DescribeTests(unittest.TestCase):
    lines = [{"text": "small print", "h": 0.02}, {"text": "BIG NAME", "h": 0.09}, {"text": "PRESS START", "h": 0.04}]

    def test_the_prompt_names_the_game_the_position_and_the_text_largest_first(self):
        text = screens.describe("SUPER GAME", 2, 5, 12.4, self.lines, None, 0)
        self.assertIn("Game internal name: SUPER GAME", text)
        self.assertIn("frame 3 of 5", text)
        self.assertIn("12 seconds in", text)
        order = [text.index(w) for w in ("BIG NAME", "PRESS START", "small print")]
        self.assertEqual(order, sorted(order))
        self.assertIn('"BIG NAME" (large)', text)
        self.assertIn('"PRESS START" (medium)', text)
        self.assertIn('"small print" (small)', text)

    def test_a_frame_without_text_says_so_and_a_long_line_is_cut(self):
        self.assertIn("No text was read", screens.describe("", 0, 1, 0.0, [], None, 0))
        self.assertIn("not known", screens.describe("", 0, 1, 0.0, [], None, 0))
        text = screens.describe("X", 0, 1, 0.0, [{"text": "w" * 500, "h": 0.1}], None, 0)
        self.assertNotIn("w" * (screens.MAX_TEXT + 1), text)

    def test_only_the_largest_lines_are_sent(self):
        many = [{"text": f"line{i:02d}", "h": 0.01 + i / 1000} for i in range(40)]
        text = screens.describe("X", 0, 1, 0.0, many, None, 0)
        self.assertEqual(text.count('"line'), screens.MAX_LINES)
        self.assertIn("line39", text)
        self.assertNotIn("line00", text)

    def test_vision_and_the_held_count_reach_the_prompt(self):
        text = screens.describe("X", 0, 1, 0.0, [], look(top=0.97), 3)
        self.assertIn("all in the top of the frame", text)
        self.assertIn("3 other frames of this capture look the same", text)
        self.assertIn("spread over the frame", screens.describe("X", 0, 1, 0.0, [], look(), 0))
        self.assertIn("No other frame", screens.describe("X", 0, 1, 0.0, [], look(), 0))

    def test_the_prompt_is_a_pure_function_of_its_inputs(self):
        a = screens.describe("X", 1, 3, 5.0, self.lines, look(), 1)
        self.assertEqual(a, screens.describe("X", 1, 3, 5.0, list(reversed(self.lines)), look(), 1))


FAKE_SCREENS = """#!/usr/bin/env python3
import json, pathlib, sys
reqs = [json.loads(l) for l in sys.stdin if l.strip()]
if reqs and reqs[0].get("probe"):
    if pathlib.Path(sys.argv[0] + ".off").exists():
        sys.stderr.write("the on-device language model is not available: appleIntelligenceNotEnabled\\n")
        sys.exit(2)
    print(json.dumps({"key": reqs[0]["key"], "ok": True}))
    sys.exit(0)
with pathlib.Path(sys.argv[0] + ".calls").open("a") as f:
    f.write(str(len(reqs)) + "\\n")
for r in reqs:
    p = r["prompt"]
    if "REFUSE" in p:
        print(json.dumps({"key": r["key"], "error": "guardrailViolation"}))
    else:
        label = "pak_error" if "Controller Pak" in p else "title" if "PRESS START" in p else "gameplay"
        print(json.dumps({"key": r["key"], "label": label, "confidence": 90}))
"""


class LabelLibraryTests(unittest.TestCase):
    def setUp(self):
        patch = mock.patch.object(library, "wait_for_load")
        patch.start()
        self.addCleanup(patch.stop)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.root = self.tmp / "reel"
        self.binary = self.tmp / "screens"
        self.binary.write_text(FAKE_SCREENS)
        self.binary.chmod(0o755)
        key = "d" * 64
        refs = []
        for name in ("r-first", "r-0005", "r-0010", "r-last"):
            path = self.root / "thumbs" / key[:12] / f"{name}.jpg"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(name.encode())
            refs.append(library.FrameRef(name, name, f"thumbs/{key[:12]}/{name}.jpg", "s", field=60 * (1 + len(refs))))
        self.entry = library.LibraryEntry(key, key[:12], "T", {}, None, None, "frame", None, None, refs, header_name="THE GAME", rep_frame="r-0005")
        self.ocr = analysis.Cache(self.root / "analysis" / "ocr.json")
        for ref, text in zip(refs, ("PRESS START", "Please insert a Controller Pak", "REFUSE", "")):
            self.ocr.put(ref.path, analysis.signature(self.root / ref.path), lines=[{"text": text, "h": 0.1}] if text else [])
        self.ocr.save()

    def label(self, entry=None):
        return screens.label_library([entry or self.entry], self.root, self.binary, lambda _: None)[(entry or self.entry).key]

    def calls(self):
        return Path(str(self.binary) + ".calls").read_text().split()

    def test_each_frame_gets_the_label_its_prompt_earned_and_a_refusal_is_unknown_with_the_error(self):
        got = self.label()
        self.assertEqual({n: (r.label, r.confidence) for n, r in got.items()},
                         {"r-first": ("title", 90), "r-0005": ("pak_error", 90), "r-0010": ("unknown", 0), "r-last": ("gameplay", 90)})
        self.assertEqual(got["r-0010"].error, "guardrailViolation")

    def test_a_second_pass_asks_nothing_and_a_changed_prompt_is_asked_again(self):
        self.label()
        self.label()
        self.assertEqual(self.calls(), ["4"])
        self.ocr.put(self.entry.frames[3].path, analysis.signature(self.root / self.entry.frames[3].path), lines=[{"text": "PRESS START", "h": 0.1}])
        self.ocr.save()
        self.assertEqual(self.label()["r-last"].label, "title")
        self.assertEqual(self.calls(), ["4", "1"])

    def test_a_changed_labeller_source_asks_again(self):
        self.label()
        with mock.patch.object(screens, "source_hash", return_value="other"):
            self.label()
        self.assertEqual(self.calls(), ["4", "4"])

    def test_a_frame_with_no_ocr_record_is_not_labelled(self):
        data = json.loads((self.root / "analysis" / "ocr.json").read_text())
        del data[self.entry.frames[0].path]
        (self.root / "analysis" / "ocr.json").write_text(json.dumps(data))
        self.assertNotIn("r-first", self.label())

    def test_the_cache_is_private(self):
        self.label()
        self.assertEqual(stat.S_IMODE((self.root / "analysis" / "screens.json").stat().st_mode), 0o600)

    def test_batches_are_saved_as_they_finish(self):
        with mock.patch.object(screens, "BATCH", 1):
            self.label()
        self.assertEqual(self.calls(), ["1", "1", "1", "1"])
        self.assertEqual(len(json.loads((self.root / "analysis" / "screens.json").read_text())), 4)

    def test_apply_screens_gives_the_tile_frames_label_and_every_frames_label(self):
        out = screens.apply_screens([self.entry], {self.entry.key: self.label()})[0]
        self.assertEqual((out.screen_label, out.screen_confidence), ("pak_error", 90))
        self.assertEqual(out.screen_labels["r-last"], ["gameplay", 90])
        self.assertEqual(len(out.screen_labels), 4)

    def test_a_rom_with_nothing_labelled_is_left_alone(self):
        self.assertEqual(screens.apply_screens([self.entry], {self.entry.key: {}})[0], self.entry)


class ReportTests(unittest.TestCase):
    def entry(self, n, rep, labels):
        key = str(n) * 64
        return library.LibraryEntry(key, key[:12], "T", {}, None, None, "frame", None, None, [], rep_frame=rep, screen_label=labels[rep][0],
                                    screen_confidence=labels[rep][1], screen_labels=labels)

    def test_the_report_compares_the_labels_with_what_people_said_and_counts_the_rest(self):
        from types import SimpleNamespace as NS
        a = self.entry(1, "r-a", {"r-a": ["title", 90], "r-b": ["gameplay", 80]})
        b = self.entry(2, "r-a", {"r-a": ["menu", 90], "r-b": ["pak_error", 30]})
        pins = [NS(kind="note", rom_sha12=a.id, frame="r-a", payload=NS(text="this is the title screen")),
                NS(kind="note", rom_sha12=b.id, frame="r-a", payload=NS(text="title")),
                NS(kind="visual_bug", rom_sha12=b.id, frame="r-b", payload=NS(category="other"))]
        with mock.patch.object(analysis, "vars_of", side_effect=lambda p: vars(p.payload)):
            out = screens.report([a, b], pins, [])
        self.assertEqual(out["human_title_frames"], {"labelled": 2, "model_says": {"title": 1, "menu": 1}, "agree": 1})
        self.assertEqual(out["human_bug_frames"], {"labelled": 1, "model_says": {"unknown": 1}})
        self.assertEqual(out["tile_frames"], {"title": 1, "menu": 1})
        self.assertEqual(out["all_frames"], {"title": 1, "gameplay": 1, "menu": 1, "unknown": 1})


class RunAndAvailabilityTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)

    def tool(self, body):
        path = self.tmp / "tool"
        path.write_text(body)
        path.chmod(0o755)
        return path

    def test_a_label_outside_the_enum_is_a_loud_error(self):
        tool = self.tool("#!/usr/bin/env python3\nimport json,sys\nfor l in sys.stdin:\n    print(json.dumps({'key': json.loads(l)['key'], 'label': 'splash', 'confidence': 80}))\n")
        with self.assertRaisesRegex(RuntimeError, "splash"):
            screens.run_screens(tool, {"a": "x"})

    def test_a_frame_the_tool_skipped_is_a_loud_error(self):
        tool = self.tool("#!/usr/bin/env python3\nimport sys\nsys.stdin.read()\n")
        with self.assertRaisesRegex(RuntimeError, "skipped 1"):
            screens.run_screens(tool, {"a": "x"})

    def test_a_model_that_is_not_available_stops_the_compile_step_with_the_reason(self):
        tool = self.tool(FAKE_SCREENS)
        Path(str(tool) + ".off").write_text("")
        with mock.patch.object(analysis, "compile_tool", return_value=tool), self.assertRaisesRegex(screens.ScreensUnavailable, "appleIntelligenceNotEnabled"):
            screens.compile_screens(self.tmp)

    def test_a_missing_toolchain_is_unavailable_too(self):
        with mock.patch("shutil.which", return_value=None), self.assertRaises(screens.ScreensUnavailable):
            screens.compile_screens(self.tmp)

    def test_labels_in_the_source_enum_match_the_python_list(self):
        source = screens.SCREENS_SOURCE.read_text()
        case_line = next(line for line in source.splitlines() if line.strip().startswith("case title"))
        self.assertEqual(tuple(x.strip() for x in case_line.strip()[5:].split(",")), screens.LABELS)

    def test_the_queue_uses_a_label_only_when_the_model_was_sure(self):
        self.assertEqual(screens.effective("pak_error", 90), "pak_error")
        self.assertEqual(screens.effective("pak_error", screens.SCREEN_MIN_CONFIDENCE - 1), "unknown")
        self.assertEqual(screens.effective(None, None), "unknown")


if __name__ == "__main__":
    unittest.main()
