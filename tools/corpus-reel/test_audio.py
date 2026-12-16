import json
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import audio  # noqa: E402
import library  # noqa: E402

CLASSES = audio.load_classes()
LOUD, QUIET = -20.0, -120.0


def window(t, *top):
    return {"t": t, "top": [list(x) for x in top]}


def raw(rms, windows, seconds=None):
    return {"rms": rms, "windows": windows, "seconds": seconds if seconds is not None else len(rms) * audio.SLOT_SECONDS}


class WindowClassTests(unittest.TestCase):
    def test_a_loud_window_is_music_speech_or_sfx_by_its_best_scoring_group(self):
        rms = [LOUD] * 4
        self.assertEqual(audio.window_class(window(0, ("music", 0.9)), rms, CLASSES), "music")
        self.assertEqual(audio.window_class(window(0, ("speech", 0.8), ("music", 0.5)), rms, CLASSES), "speech")
        self.assertEqual(audio.window_class(window(0, ("gunshot_gunfire", 0.9), ("music", 0.1)), rms, CLASSES), "sfx")

    def test_a_group_label_under_the_minimum_confidence_does_not_count(self):
        self.assertEqual(audio.window_class(window(0, ("music", CLASSES.min_confidence - 0.01)), [LOUD] * 4, CLASSES), "sfx")

    def test_a_window_whose_slots_are_all_quiet_is_silence_whatever_the_classifier_says(self):
        rms = [QUIET, QUIET, QUIET, LOUD]
        self.assertEqual(audio.window_class(window(0, ("music", 0.99)), rms, CLASSES), "silence")
        self.assertEqual(audio.window_class(window(0.75, ("music", 0.99)), rms, CLASSES), "music")

    def test_a_loud_slot_just_past_the_window_does_not_count(self):
        self.assertEqual(audio.window_class(window(0, ("music", 0.99)), [QUIET] * 3 + [LOUD], CLASSES), "silence")

    def test_the_loudness_threshold_sits_between_minus_56_and_minus_54_dbfs(self):
        self.assertEqual(audio.window_class(window(0, ("music", 0.9)), [audio.ACTIVE_DB - 1] * 4, CLASSES), "silence")
        self.assertEqual(audio.window_class(window(0, ("music", 0.9)), [audio.ACTIVE_DB + 1] * 4, CLASSES), "music")
        self.assertEqual(audio.ACTIVE_DB, -55.0)

    def test_no_label_belongs_to_two_groups(self):
        self.assertFalse(CLASSES.groups["music"] & CLASSES.groups["speech"])


class SummarizeTests(unittest.TestCase):
    def test_a_capture_with_enough_audible_time_is_alive_and_takes_its_commonest_class(self):
        r = audio.summarize(raw([LOUD] * 8, [window(0, ("music", 0.9)), window(0.75, ("music", 0.9)), window(1.5, ("speech", 0.9)), window(2.25, ("music", 0.9))]), CLASSES)
        self.assertEqual((r.alive, r.audio_class), (True, "music"))
        self.assertEqual(r.detail["mix"]["music"], 0.75)
        self.assertEqual(r.detail["audible_seconds"], 4.0)

    def test_a_short_blip_then_silence_is_not_alive_but_the_detail_keeps_it(self):
        r = audio.summarize(raw([LOUD, LOUD] + [QUIET] * 20, [window(0, ("music", 0.9))] + [window(0.75 * i, ("music", 0.9)) for i in range(1, 12)]), CLASSES)
        self.assertEqual((r.alive, r.audio_class), (False, "silence"))
        self.assertEqual(r.detail["audible_seconds"], 1.0)

    def test_digital_silence_is_silent(self):
        r = audio.summarize(raw([QUIET] * 20, [window(0.75 * i, ("silence", 0.9)) for i in range(8)]), CLASSES)
        self.assertEqual((r.alive, r.audio_class, r.detail["mix"]["silence"]), (False, "silence", 1.0))

    def test_the_audible_threshold_is_two_seconds(self):
        slots = int(audio.ALIVE_SECONDS / audio.SLOT_SECONDS)
        wins = [window(0.75 * i, ("music", 0.9)) for i in range(6)]
        self.assertFalse(audio.summarize(raw([LOUD] * (slots - 1) + [QUIET] * 6, wins), CLASSES).alive)
        self.assertTrue(audio.summarize(raw([LOUD] * slots + [QUIET] * 6, wins), CLASSES).alive)


FAKE_FFMPEG = """#!/usr/bin/env python3
import pathlib, sys
a = sys.argv[1:]
src = pathlib.Path(a[a.index("-i") + 1])
if src.read_bytes() == b"no-track":
    sys.stderr.write("Output file does not contain any stream\\n")
    sys.exit(1)
pathlib.Path(a[-1]).write_bytes(src.read_bytes())
"""

FAKE_AUDIO = """#!/usr/bin/env python3
import json, pathlib, sys
paths = [l.strip() for l in sys.stdin if l.strip()]
with pathlib.Path(sys.argv[0] + ".calls").open("a") as f:
    f.write(str(len(paths)) + "\\n")
for p in paths:
    loud = pathlib.Path(p).read_bytes() == b"loud"
    print(json.dumps({"path": p, "seconds": 6.0, "rms": [-20.0 if loud else -120.0] * 12,
                      "windows": [{"t": 0.75 * i, "top": [["music", 0.9]]} for i in range(7)]}))
"""


class AnalyzeAudioTests(unittest.TestCase):
    def setUp(self):
        patch = mock.patch.object(library, "wait_for_load")
        patch.start()
        self.addCleanup(patch.stop)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.root = self.tmp / "reel"
        self.ffmpeg = self.make("ffmpeg", FAKE_FFMPEG)
        self.binary = self.make("audio", FAKE_AUDIO)

    def make(self, name, body):
        path = self.tmp / name
        path.write_text(body)
        path.chmod(0o755)
        return path

    def run_of(self, name, content):
        video = self.tmp / "roms" / name / "play" / "video.mp4"
        video.parent.mkdir(parents=True, exist_ok=True)
        video.write_bytes(content)
        return library.ReelRun("full-x", video, 0, 100, 1.0)

    def analyze(self, reel):
        return audio.analyze_audio(reel, self.root, str(self.ffmpeg), self.binary, lambda _: None)

    def calls(self):
        return Path(str(self.binary) + ".calls").read_text().split()

    def test_each_capture_gets_a_verdict_and_a_capture_without_a_track_gets_none(self):
        reel = {"a" * 12: self.run_of("a", b"loud"), "b" * 12: self.run_of("b", b"quiet"), "c" * 12: self.run_of("c", b"no-track")}
        out = self.analyze(reel)
        self.assertEqual((out["a" * 12].alive, out["a" * 12].audio_class), (True, "music"))
        self.assertEqual((out["b" * 12].alive, out["b" * 12].audio_class), (False, "silence"))
        self.assertEqual(out["c" * 12], audio.NO_AUDIO)
        self.assertEqual(self.calls(), ["2"])

    def test_a_second_pass_classifies_nothing_again_and_a_changed_video_is_read_again(self):
        reel = {"a" * 12: self.run_of("a", b"loud")}
        self.analyze(reel)
        self.analyze(reel)
        self.assertEqual(self.calls(), ["1"])
        reel = {"a" * 12: self.run_of("a", b"quiet!")}
        self.assertFalse(self.analyze(reel)["a" * 12].alive)
        self.assertEqual(self.calls(), ["1", "1"])

    def test_the_cache_is_private_and_no_decoded_audio_is_left_behind(self):
        self.analyze({"a" * 12: self.run_of("a", b"loud")})
        cache = self.root / "analysis" / "audio.json"
        self.assertEqual(stat.S_IMODE(cache.stat().st_mode), 0o600)
        self.assertEqual(sorted(p.name for p in (self.root / "analysis").iterdir()), ["audio.json"])

    def test_the_cache_keeps_the_raw_classifier_output_so_the_thresholds_can_change_without_a_rerun(self):
        self.analyze({"a" * 12: self.run_of("a", b"loud")})
        item = next(iter(json.loads((self.root / "analysis" / "audio.json").read_text()).values()))
        self.assertEqual(len(item["rms"]), 12)
        self.assertEqual(item["windows"][0]["top"][0][0], "music")

    def test_a_classifier_error_stops_the_pass_loudly(self):
        binary = self.make("bad", "#!/usr/bin/env python3\nimport json,sys\nfor l in sys.stdin:\n    print(json.dumps({'path': l.strip(), 'error': 'boom'}))\n")
        with self.assertRaisesRegex(RuntimeError, "boom"):
            audio.analyze_audio({"a" * 12: self.run_of("a", b"loud")}, self.root, str(self.ffmpeg), binary, lambda _: None)

    def test_apply_audio_fills_the_fields_and_leaves_a_rom_without_a_capture_alone(self):
        with_cap = library.LibraryEntry("a" * 64, "a" * 12, "T", {}, None, None, "frame", None, None, [])
        without = library.LibraryEntry("b" * 64, "b" * 12, "U", {}, None, None, "none", None, None, [])
        out = audio.apply_audio([with_cap, without], {"a" * 12: audio.AudioResult(True, "music", {"seconds": 6.0})})
        self.assertEqual((out[0].audio_alive, out[0].audio_class, out[0].audio_detail), (True, "music", {"seconds": 6.0}))
        self.assertEqual((out[1].audio_alive, out[1].audio_class), (None, None))

    def test_the_report_counts_classes_and_the_silent_captures_that_made_a_blip(self):
        def entry(n, alive, cls, audible=0.0):
            return library.LibraryEntry(str(n) * 64, str(n) * 12, "T", {}, None, None, "frame", None, None, [], audio_alive=alive, audio_class=cls,
                                        audio_detail={"audible_seconds": audible})
        out = audio.report([entry(1, True, "music", 9.0), entry(2, True, "music", 9.0), entry(3, False, "silence", 1.0), entry(4, False, "silence"), entry(5, None, None)])
        self.assertEqual(out, {"classes": {"music": 2, "silence": 2, "no audio capture": 1}, "silent_with_a_short_blip": 1})

    def test_the_audio_source_compiles_only_where_swiftc_exists(self):
        with mock.patch("shutil.which", return_value=None), self.assertRaisesRegex(RuntimeError, "no swiftc"):
            audio.compile_audio(self.root)


if __name__ == "__main__":
    unittest.main()
