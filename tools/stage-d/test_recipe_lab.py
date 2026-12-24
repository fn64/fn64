"""The recipe lab against a pretend reader and a pretend probe: python3 -m unittest tools/stage-d/test_recipe_lab.py"""

import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import recipe_lab  # noqa: E402
import test_recipe  # noqa: E402

# "Reads" a picture that is a text file. BREAK ends it, HANG leaves the question open.
READER = """#!{python}
import json, sys, time
for path in sys.stdin:
    open(sys.argv[0] + ".asked", "a").write(path)
    text = open(path.strip()).read()
    if "BREAK" in text: sys.exit(3)
    if "HANG" in text: time.sleep(60)
    print(json.dumps({{"path": path.strip(), "lines": [{{"text": t, "conf": 1}} for t in text.splitlines()]}}), flush=True)
"""
# Shows page 1 until B, then page 2, for 600 fields.
PROBE = """#!{python}
import json, pathlib, socket, sys
given = dict(zip(sys.argv[1::2], sys.argv[2::2]))
out = pathlib.Path(given["--out-dir"]); out.mkdir()
(out / "given.json").write_text(json.dumps(given))
pages = json.loads(pathlib.Path(given["--rom"]).read_text())
if not pages: sys.exit(8)
wire = socket.socket(socket.AF_UNIX); wire.connect(given["--pad-from"]); answers = wire.makefile("r")
field, page, run = 60, 0, {{"schema": "fn64.stage-d.recipe-run.v1", "crash": None}}
while field < 600:
    picture = out / f"look-{{page}}.png"; picture.write_text(pages[page])
    wire.sendall(json.dumps({{"rom": "{rom}", "field": field, "picture": str(picture), "changes": 0, "reads": 9, "sound": False}}).encode() + b"\\n")
    if pages[page] == "DIE AT ONCE": wire.shutdown(2); sys.exit(4)
    said = json.loads(answers.readline())
    if "stop" in said: run["stopped_by_reader"] = field; break
    if "play" in said: break
    if pages[page] == "DIE": sys.exit(4)
    page = min(page + (said["pad"]["pad"][0] == 0x4000), len(pages) - 1)
    field += said["pad"]["look"]
(out / "run.json").write_text(json.dumps(run | {{"vi_fields": field}}))
"""


@unittest.skipIf(os.name == "nt", "needs Unix sockets")
class Lab(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.ocr = self.program("ocr", READER.format(python=sys.executable))
        self.recipe = self.file("game.toml", test_recipe.HEAD + test_recipe.table() + test_recipe.WATCH)

    def file(self, name, text):
        path = self.tmp / name
        path.write_text(text)
        return path

    def program(self, name, text):
        path = self.file(name, text)
        path.chmod(0o700)
        return path

    def main(self, *argv):
        said = io.StringIO()
        with contextlib.redirect_stdout(said):
            recipe_lab.main([str(a) for a in argv])
        return said.getvalue()

    def play(self, pages, *extra, rom=test_recipe.ROM, out="out"):
        probe = self.program("probe", PROBE.format(python=sys.executable, rom=rom))
        with mock.patch.object(recipe_lab.stage_d, "run_slot_prefix", return_value=[]):
            self.main("run", "--recipe", self.recipe, "--start", "start.json", "--rom", self.file("rom", json.dumps(pages)),
                      "--out", self.tmp / out, "--seconds", 10, "--probe", probe, "--ocr", self.ocr, "--ffmpeg", "ffmpeg", *extra)
        result = json.loads((self.tmp / out / "result.json").read_text())
        return result, [json.loads(line) for line in (self.tmp / out / "looks.jsonl").read_text().splitlines()]

    def asked(self):
        return len(Path(f"{self.ocr}.asked").read_text().splitlines())

    LAMP, HALL = "\n".join(test_recipe.LAMP), "Hall of clocks"

    def test_a_run_that_finishes_its_recipe(self):
        result, looks = self.play([self.LAMP, self.HALL], "--clock-shift", 101)
        self.assertEqual((result["outcome"], result["presses"], result["exit"]), ("finished", 1, 0))
        self.assertEqual(result["recipe_sha256"], recipe_lab.sha256(self.recipe))
        self.assertEqual(set(result["reader"]), {"sha256", "system"})
        self.assertEqual([look["field"] for look in looks[:3]], [60, 90, 126])
        self.assertEqual((looks[0]["matches"], looks[0]["recognised"]), ({"lamp": [0, 1]}, []))
        self.assertEqual((looks[1]["recognised"], looks[1]["reply"]["pad"]["pad"]), (["lamp"], [0x4000, 0, 0]))
        self.assertEqual([line["text"] for line in looks[2]["lines"]], [self.HALL])
        self.assertEqual(self.asked(), 2)
        given = json.loads((self.tmp / "out/run/given.json").read_text())
        self.assertEqual((given["--start"], given["--diag-clock-shift"], given["--seconds"]), ("start.json", "101", "10"))
        self.assertEqual((self.tmp / "out").stat().st_mode & 0o777, 0o700)
        with self.assertRaisesRegex(SystemExit, "already exists"):
            self.play([self.LAMP])

    def test_a_run_that_stops_says_where_and_why(self):
        for name, pages, rom, outcome, presses in (
                ("still", [self.LAMP], test_recipe.ROM, "press had no effect", 1),
                ("danger", [self.LAMP + "\nDelete"], test_recipe.ROM, "dangerous words", 0),
                ("other", [self.LAMP], "cd" * 32, "another game", 0),
                ("broken", ["BREAK"], test_recipe.ROM, "reader failed", 0),
                ("late", [self.LAMP, "HANG"], test_recipe.ROM, "reader failed", 1),
                ("died", ["DIE"], test_recipe.ROM, "run ended first", 0),
                ("died-at-once", ["DIE AT ONCE"], test_recipe.ROM, "run ended first", 0),
                ("nobody", [], test_recipe.ROM, "the probe never asked", None)):
            with self.subTest(name=name), mock.patch.object(recipe_lab, "READ_SECS", 1):
                result, looks = self.play(pages, rom=rom, out=name)
                self.assertEqual((result["outcome"], result.get("presses")), (outcome, presses))
                if "DIE" in "".join(pages):
                    self.assertEqual((len(looks), result["exit"], result["run"]["schema"]), (1, 4, None))
                elif pages:
                    self.assertEqual(looks[-1]["reply"], {"stop": {}})
                else:
                    self.assertEqual((looks, result["exit"], result["run"]["schema"]), ([], 8, None))

    def test_a_run_too_short_for_its_recipe_did_not_finish(self):
        self.recipe.write_text(self.recipe.read_text().replace("wait = 600", "wait = 6000"))
        self.assertEqual(self.play([self.HALL])[0]["outcome"], "run ended first")

    def test_the_recipe_and_the_player_must_agree(self):
        self.recipe.write_text(test_recipe.HEAD + test_recipe.table() + '[last]\npolicy = "wander"\n')
        with self.assertRaisesRegex(SystemExit, "plays on with wander"):
            self.play([self.LAMP])
        self.assertFalse((self.tmp / "out").exists())

    def test_saved_pictures_are_read_once_and_checked(self):
        pictures = []
        for key, field, text in ((test_recipe.ROM[:12], 1800, self.LAMP), (test_recipe.ROM[:12], 3600, self.HALL),
                                 (test_recipe.ROM[:12], 5400, self.LAMP), ("cd" * 6, 1800, self.LAMP)):
            (self.tmp / key / "driven").mkdir(parents=True, exist_ok=True)
            pictures.append(self.file(f"{key}/driven/snap-{field:05}.png", text))
        rows = self.tmp / "rows.jsonl"
        self.assertEqual(self.main("read", "--ocr", self.ocr, "--out", rows, *pictures), "4 pictures, 2 different\n")
        self.assertEqual(self.asked(), 2)
        self.assertEqual(rows.stat().st_mode & 0o777, 0o600)
        intended = self.file("intended.json", json.dumps({"lamp": [1800, 3600]}))
        self.assertEqual(json.loads(self.main("check", "--recipe", self.recipe, "--intended", intended, rows)), {"lamp": {
            "found": [1800], "missed": [3600], "not intended": [5400], "other games": [["cd" * 6, 1800]]}})
        intended.write_text('{"door": []}')
        with self.assertRaisesRegex(SystemExit, "a screen the recipe does not have"):
            self.main("check", "--recipe", self.recipe, "--intended", intended, rows)


if __name__ == "__main__":
    unittest.main()
