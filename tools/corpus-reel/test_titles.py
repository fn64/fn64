import json
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import analysis  # noqa: E402
import library  # noqa: E402
import pins  # noqa: E402
import titles  # noqa: E402

A = "a" * 12


def fields(**over):
    return {"rom_sha12": A, "result": "confirmed", "frame": "r-0010", "rank": 1, "confidence": "high", "score": 0.9,
            "candidates": ["r-0010", "r-0020"], "approval_id": "appr-00000000", **over}


class TitleStoreTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "r" / "titles.jsonl"
        self.store = titles.TitleStore(self.path)

    def test_the_latest_label_per_rom_wins_and_every_event_stays_in_the_file(self):
        self.store.label(fields())
        second = self.store.label(fields(result="picked", frame="r-0020", rank=2))
        self.assertEqual(self.store.current(), {A: second})
        self.assertEqual(len(self.path.read_text().splitlines()), 2)

    def test_clear_withdraws_the_label_and_a_second_clear_is_refused(self):
        self.store.label(fields())
        self.store.clear(A)
        self.assertEqual(self.store.current(), {})
        with self.assertRaises(titles.TitleError):
            self.store.clear(A)
        self.assertEqual(len(self.path.read_text().splitlines()), 2)

    def test_none_has_no_frame_and_the_others_must_have_one(self):
        self.store.label(fields(result="none", frame=None, rank=None, approval_id=None))
        for bad in (fields(frame=None), fields(result="none"), fields(result="maybe"), fields(rank=4), fields(rank=True),
                    fields(confidence="great"), fields(rom_sha12="xyz"), fields(candidates="r-0010"), {**fields(), "extra": 1}):
            with self.assertRaises(titles.TitleError, msg=str(bad)):
                self.store.label(bad)
        self.assertEqual(len(self.path.read_text().splitlines()), 1)

    def test_the_log_and_its_directory_are_private(self):
        self.store.label(fields())
        self.assertEqual(stat.S_IMODE(self.path.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(self.path.parent.stat().st_mode), 0o700)

    def test_a_log_event_with_another_schema_or_op_is_refused(self):
        self.store.label(fields())
        self.path.write_text(self.path.read_text().replace(titles.TITLE_SCHEMA, "other"))
        with self.assertRaisesRegex(titles.TitleError, "schema"):
            self.store.current()


def entry(rom, confidence, frames):
    return library.LibraryEntry(rom * 6, rom * 6, "T", {}, None, None, "frame", None, None, [],
                                title_confidence=confidence, title_candidates=[{"frame": f, "score": 0.5, "text": 0.5, "stable": 0, "rich": 0} for f in frames])


def note(rom, frame, text="title screen"):
    return pins.Pin("pin-1", rom * 6, "s", frame, -1, 0.5, 0.5, "note", pins.NotePayload(text=text), "t", "open")


def label(rom, result, frame):
    return SimpleNamespace(rom_sha12=rom * 6, result=result, frame=frame)


class TitleFrameReportTests(unittest.TestCase):
    def test_top_one_top_three_and_the_confidence_buckets_count_against_pins_and_labels(self):
        entries = [entry("a", "high", ["f1", "f2", "f3"]), entry("b", "low", ["g1", "g2", "g3"]), entry("c", "low", ["h1", "h2"]), entry("d", "high", ["k1"])]
        report = analysis.title_frame_report(entries, [note("a", "f1"), note("b", "g3", "the title")],
                                             [label("c", "none", None), label("d", "picked", "zz")])
        self.assertEqual(report["by_confidence"]["high"], {"labelled": 2, "top1": 1, "top3": 1, "no_title_among_candidates": 0})
        self.assertEqual(report["by_confidence"]["low"], {"labelled": 2, "top1": 0, "top3": 1, "no_title_among_candidates": 1})
        self.assertEqual(report["labelled"], {"labelled": 4, "top1": 1, "top3": 2, "no_title_among_candidates": 1})
        self.assertEqual(report["labels"], {"confirmed": 0, "picked": 1, "none": 1})

    def test_a_label_overrides_a_pin_on_the_same_rom(self):
        entries = [entry("a", "high", ["f1", "f2"])]
        report = analysis.title_frame_report(entries, [note("a", "f1")], [label("a", "picked", "f2")])
        self.assertEqual(report["by_confidence"]["high"]["top1"], 0)
        self.assertEqual(report["by_confidence"]["high"]["top3"], 1)

    def test_a_pin_that_does_not_say_title_is_not_a_label(self):
        report = analysis.title_frame_report([entry("a", "high", ["f1"])], [note("a", "f1", "bottom half missing")], [])
        self.assertEqual(report["labelled"]["labelled"], 0)


if __name__ == "__main__":
    unittest.main()
