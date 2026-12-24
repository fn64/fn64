"""The recipe lab against a pretend reader and a pretend probe: python3 -m unittest tools/stage-d/test_recipe_lab.py"""

import contextlib
import io
import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import recipe_lab  # noqa: E402
import test_recipe  # noqa: E402

ROM_KEY = test_recipe.ROM[:12]
# "Reads" a picture that is a text file. BREAK ends it, HANG leaves the question open, DRIP answers a byte at
# a time without an end, and SAY sends the rest of the text as it is.
READER = """#!{python}
import json, sys, time
for path in sys.stdin:
    open(sys.argv[0] + ".asked", "a").write(path)
    print("cannot say", path, file=sys.stderr, flush=True)
    text = open(path.strip()).read()
    if "BREAK" in text: sys.exit(3)
    if "HANG" in text: time.sleep(60)
    while "DRIP" in text: sys.stdout.write(" "); sys.stdout.flush(); time.sleep(.05)
    lines = [{{"text": t, "conf": 1, "x": 0, "y": 0, "w": .5, "h": .1}} for t in text.splitlines()]
    answer = json.dumps({{"path": path.strip(), "lines": lines}}) + "\\n"
    if "SAY" in text: answer = eval(text.split("SAY", 1)[1])
    sys.stdout.write(answer); sys.stdout.flush()
"""
# Shows page 1 until B, then page 2, for 600 fields. `do` can change its look, its record or how it ends.
PROBE = """#!{python}
import json, os, pathlib, socket, subprocess, sys, time
given = dict(zip(sys.argv[1::2], sys.argv[2::2]))
out = pathlib.Path(given["--out-dir"]); out.mkdir()
(out / "given.json").write_text(json.dumps(given))
pages = json.loads(pathlib.Path(given["--rom"]).read_text())
if not pages: sys.exit(8)
wire = socket.socket(socket.AF_UNIX); wire.connect(given["--pad-from"]); answers = wire.makefile("r")
field, page, code, holds = 60, 0, 0, []
run = {{"schema": "fn64.stage-d.recipe-run.v1", "rom_sha256": "{rom}", "crash": None, "timed_out": False,
       "stopped_at_divergence": None, "target_fields": 600}}
while field < 600:
    picture = out / f"look-{{page}}.png"; picture.write_text(pages[page])
    look = {{"rom": "{rom}", "field": field, "picture": str(picture), "changes": 0, "reads": 9, "sound": False}}
    sent = json.dumps(look) + "\\n"
    {look}
    wire.sendall(sent.encode())
    if pages[page] == "DIE AT ONCE": wire.shutdown(2); sys.exit(4)
    said = json.loads(answers.readline())
    if pages[page] == "DIE": sys.exit(4)
    [(kind, said)] = said.items()
    assert said["field"] == field
    if kind == "stop": run["stopped_by_reader"] = field; break
    if kind == "pad" and said["hold"]:
        holds.append({{"from": field, "to": field + said["hold"], "buttons": said["pad"][0], "stick": said["pad"][1:], "reason": "recipe"}})
    if kind == "pad": page = min(page + (said["pad"][0] == 0x4000), len(pages) - 1)
    field += said["look"]
field = min(field, 600)
run |= {{"vi_fields": field, "trace": {{"frame": [""] * field, "holds": holds}}}}
{end}
(out / "run.json").write_text(json.dumps(run))
sys.exit(code)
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

    def play(self, pages, *extra, rom=test_recipe.ROM, out="out", fails=False, look="pass", end="pass"):
        probe = self.program("probe", PROBE.format(python=sys.executable, rom=rom, look=look, end=end))
        with mock.patch.object(recipe_lab.stage_d, "run_slot_prefix", return_value=[]), \
                (self.assertRaises(SystemExit) if fails else contextlib.nullcontext()) as ended:
            self.main("run", "--recipe", self.recipe, "--start", "start.json", "--rom", self.file("rom", json.dumps(pages)),
                      "--out", self.tmp / out, "--seconds", 10, "--probe", probe, "--ocr", self.ocr, "--ffmpeg", "ffmpeg", *extra)
        if fails:
            self.assertEqual(ended.exception.code, 1)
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
        for path in [self.tmp / "out", *(self.tmp / "out").rglob("*")]:
            self.assertEqual(path.stat().st_mode & 0o777, 0o700 if path.is_dir() else 0o600, path)
        with self.assertRaisesRegex(SystemExit, "already exists"):
            self.play([self.LAMP])

    def test_a_run_that_stops_says_where_and_why(self):
        for name, pages, outcome, presses in (
                ("still", [self.LAMP], "press had no effect", 1), ("danger", [self.LAMP + "\nDelete"], "dangerous words", 0),
                ("other", [self.HALL], "screen not seen", 0)):
            with self.subTest(name=name):
                if name == "other":
                    self.recipe.write_text(self.recipe.read_text().replace("wait = 600", "wait = 100"))
                result, looks = self.play(pages, out=name)
                self.assertEqual((result["outcome"], result["screen"], result["presses"]), (outcome, "lamp", presses))
                self.assertEqual((result["exit"], result["run"]["stopped_by_reader"]), (0, looks[-1]["field"]))
                self.assertEqual(looks[-1]["reply"], {"stop": {}})

    def test_whatever_else_goes_wrong_has_its_own_name_and_fails_the_command(self):
        for number, (outcome, pages, change) in enumerate((
                ("wrong game", [self.LAMP], {"rom": "cd" * 32}),
                ("reader failed", ["BREAK"], {}), ("reader failed", [self.LAMP, "HANG"], {}), ("reader failed", ["DRIP"], {}),
                # The probe dies, or its record is of another run, not whole, or not of all of this one.
                ("probe failed", ["DIE"], {}), ("probe failed", ["DIE AT ONCE"], {}), ("probe failed", [], {}),
                *(("probe failed", [self.LAMP, self.HALL], {"end": end}) for end in (
                    "code = 4", "sys.exit(0)", "(out / 'run.json').write_text('{'); sys.exit(0)", "run = []",
                    "run['schema'] = 'fn64.stage-d.run.v1'", "run['rom_sha256'] = 'x'", "run['crash'] = {}",
                    "run['timed_out'] = True", "run['stopped_by'] = 'storm'", "run['stopped_at_divergence'] = 5",
                    "run['stopped_by_reader'] = 90", "run['vi_fields'] = 599", "run['vi_fields'] = 599; run['trace']['frame'].pop()",
                    "run['target_fields'] = 660",
                    "run['trace']['frame'].pop()", "del run['trace']", "run['harness_failure'] = 'the screen reader ended'")),
                ("probe failed", [self.LAMP], {"end": "del run['stopped_by_reader']"}),
                ("probe failed", [self.LAMP], {"end": "run['stopped_by_reader'] = 90"}),
                ("picture encoder failed", [self.LAMP], {"end": "run = {'harness_failure': 'the picture was not written: x'}; code = 8"}),
                # Its look is not the one that was due.
                *((f"probe failed: {why}", [self.LAMP], {"look": look}) for why, look in (
                    ("it looked at field 60, and field 90 was due", "sent = sent.replace(' 90,', ' 60,')"),
                    ("it looked at field 91, and field 90 was due", "sent = sent.replace(' 90,', ' 91,')"),
                    ("it sent more than was asked for", "sent = sent * 2"), ("it sent a line without an end", "sent = 'x' * 2000000"),
                    ("its look is malformed", "sent = '{}\\n'"), ("its look is malformed", "sent = sent.replace('false', '0')"),
                    ("its look is malformed", "sent = sent.replace('9,', 'null,')"))),
                # The reader's whole answer counts, not only the lines that help.
                *(("reader failed", [f"{self.LAMP}\nSAY{say}"], {}) for say in (
                    "answer.replace('\"The lamp', 'null, \"y\": \"')", "json.dumps({'path': path.strip(), 'lines': lines + [{'text': None}]}) + '\\n'",
                    "answer.replace('\"go on\"', 'null')", "answer.replace('conf', 'sure')", "answer.replace('0.5', 'NaN')", "answer * 2", "'[]\\n'", "'{\\n'",
                    "answer.replace('look-0', 'look-1')", "json.dumps({'path': path.strip(), 'error': 'x'}) + '\\n'",
                    "' ' * 2000000 + answer"))), 1):
            with self.subTest(outcome=outcome, pages=pages, change=change), mock.patch.object(recipe_lab, "READ_SECS", 1), \
                    mock.patch.object(recipe_lab.stage_d, "capture_wall_secs", return_value=20):
                result, looks = self.play(pages, out=f"run-{number}", fails=True, **change)
                self.assertIn(outcome, (result["outcome"], f"{result['outcome']}: {result['detail']}"), result)
                self.assertNotIn(str(self.tmp), json.dumps(result))
                self.assertNotIn({"text": None}, [line for look in looks for line in look["lines"]])

    def test_the_recorded_pad_is_at_rest_while_a_step_waits(self):
        legal, clock = "All bells reserved", "page += field in (60, 120)"
        result, looks = self.play([legal, self.HALL, self.LAMP, self.HALL], look=clock)
        self.assertEqual((result["outcome"], result["presses"], [look["field"] for look in looks[:4]]), ("finished", 1, [60, 120, 180, 210]))
        result, _ = self.play([legal, self.LAMP, self.HALL], look=clock, out="before")
        self.assertEqual((result["outcome"], result["presses"]), ("dangerous words", 0))
        # Buttons or stick, whoever held them; and the press itself, longer, another or not there.
        for number, end in enumerate((
                "holds.insert(0, dict(holds[0], **{'from': 62, 'to': 63}))", "holds.insert(0, {'from': 5, 'to': 7, 'buttons': 4096, 'stick': [0, 0], 'reason': 'nudge'})",
                "holds.insert(0, {'from': 130, 'to': 170, 'buttons': 0, 'stick': [0, -70], 'reason': 'wander'})",
                "holds.append({'from': 216, 'to': 217, 'buttons': 0, 'stick': [1, 0], 'reason': 'wander'})",
                "holds[0]['to'] += 1", "holds[0]['buttons'] = 32768", "holds[0]['stick'] = [0, 1]", "holds.clear()", "del run['trace']['holds']")):
            with self.subTest(end=end):
                result, _ = self.play([legal, self.HALL, self.LAMP, self.HALL], look=clock, out=f"pad-{number}", end=end, fails=True)
                self.assertEqual((result["outcome"], result["detail"]), ("probe failed", "the pad it recorded is not the one it was told to hold"))

    def test_the_recorded_pad_is_the_generic_players_only_while_it_was_handed_over(self):
        def pad(buttons, hold, look): return {"pad": {"pad": [buttons, 0, 0], "hold": hold, "look": look}}
        def held(since, until, buttons, reason): return {"from": since, "to": until, "buttons": buttons, "stick": [0, 0], "reason": reason, "reads": 1}
        play = {"play": {"look": 60}}
        replies = [(60, pad(0, 0, 60)), (120, play), (180, play), (240, pad(16384, 6, 36)), (276, play), (336, {"stop": {}})]
        press = held(240, 246, 16384, "recipe")
        for holds, right in (
                ([press], True), ([held(120, 240, 4096, "wander"), press, held(276, 336, 4096, "nudge")], True), ([], False),
                ([held(119, 125, 4096, "nudge"), press], False), ([held(230, 241, 4096, "nudge"), press], False),
                ([press, held(250, 260, 4096, "wander")], False), ([press, held(330, 337, 4096, "wander")], False),
                ([held(240, 246, 16384, "wander")], False)):
            self.assertEqual(recipe_lab.pad_as_told(holds, replies, 336), right, holds)
        # The run may end during a press.
        self.assertTrue(recipe_lab.pad_as_told([held(240, 243, 16384, "recipe")], replies[:4], 243))

    def test_a_failure_keeps_how_far_the_recipe_got(self):
        result, _ = self.play([self.LAMP, self.HALL], fails=True, end="code = 4")
        self.assertEqual((result["steps_done"], result["presses"], result["exit"]), (True, 1, 4))

    def test_an_error_nobody_thought_of_still_leaves_a_result(self):
        with mock.patch.object(recipe_lab.recipes, "play", side_effect=RuntimeError("new")), self.assertRaises(RuntimeError):
            self.play([self.LAMP])
        self.assertEqual(json.loads((self.tmp / "out/result.json").read_text())["outcome"], "lab failed")

    def test_one_time_limit_covers_the_run_and_nothing_of_it_is_left(self):
        for name, look, end in (
                ("silent", "time.sleep(60)", "pass"), ("stuck", "pass", "time.sleep(60)"),
                # A look that never ends keeps coming, a byte at a time.
                ("drip", "\n    while True: wire.sendall(b' '); time.sleep(.05)", "pass")):
            with self.subTest(name=name), mock.patch.object(recipe_lab.stage_d, "capture_wall_secs", return_value=1.5):
                began = time.monotonic()
                result, _ = self.play([self.LAMP, self.HALL], out=name, look=look, end=end, fails=True)
                self.assertEqual((result["outcome"], result["detail"]), ("probe failed", "it did not end in time"))
                self.assertLess(time.monotonic() - began, 8)
        # What the probe started goes with it, also when the probe itself ended as it should.
        child = "child = subprocess.Popen(['sleep', '60']); (out / 'child').write_text(str(child.pid))"
        self.assertEqual(self.play([self.LAMP, self.HALL], out="left", end=child)[0]["outcome"], "finished")
        with self.assertRaises(ProcessLookupError):
            os.kill(int((self.tmp / "left/run/child").read_text()), 0)

    def test_a_late_answer_is_late_even_if_it_can_be_read(self):
        ends = os.pipe()
        self.addCleanup(lambda: [os.close(end) for end in ends])
        os.write(ends[1], b"{}")
        clock = iter([10, 31])
        with mock.patch.object(recipe_lab.time, "monotonic", lambda: next(clock)), self.assertRaises(TimeoutError):
            recipe_lab.Lines(ends[0]).next(30)

    def test_a_program_ends_after_a_whole_line_or_it_broke_off(self):
        for sent, ending in ((b"{}\n", contextlib.nullcontext()), (b"{}\n{", self.assertRaisesRegex(ValueError, "half a line"))):
            taken, given = os.pipe()
            os.write(given, sent[:3])
            lines = recipe_lab.Lines(taken)
            self.assertEqual(lines.next(time.monotonic() + 5), b"{}")
            os.write(given, sent[3:])
            os.close(given)
            with ending:
                self.assertIsNone(lines.next(time.monotonic() + 5))
            os.close(taken)

    def test_nothing_private_is_written_into_a_checkout_or_said(self):
        secret = "the-secret-door"
        (self.tmp / "tree" / ".git").mkdir(parents=True)
        (self.tmp / "link").symlink_to(self.tmp / "tree", target_is_directory=True)
        picture = self.tmp / ROM_KEY / "driven" / "snap-01800.png"
        picture.parent.mkdir(parents=True)
        picture.write_text(self.LAMP)
        rows = self.tmp / "rows"
        self.main("read", "--ocr", self.ocr, "--out", rows, picture)
        run = ("--start", "s", "--rom", "r", "--seconds", 10, "--ocr", self.ocr, "--ffmpeg", "f")
        for where in ("tree/a", "tree/a/b", "link/a"):
            for command in (("run", "--recipe", self.recipe, *run), ("read", "--ocr", self.ocr, picture),
                            ("check", "--recipe", self.recipe, rows)):
                with self.subTest(where=where, command=command[0]), self.assertRaisesRegex(SystemExit, "inside a git checkout"):
                    self.main(command[0], "--out", self.tmp / where, *command[1:])
        self.assertEqual([path.name for path in (self.tmp / "tree").iterdir()], [".git"])

        named = self.file(f"{secret}.toml", test_recipe.HEAD + test_recipe.table(name=secret, press="FIRE") + test_recipe.WATCH)
        other = self.file("other.toml", f'{test_recipe.HEAD}[last]\npolicy = "{secret}"\n')
        broken = self.file("broken", f"{secret}")
        missing = self.tmp / ROM_KEY / secret / "snap-1.png"
        new = ("--out", self.tmp / "new")
        for command in (("run", *new, "--recipe", named, *run), ("run", *new, "--recipe", other, *run),
                        ("run", *new, "--recipe", self.tmp / secret, *run), ("read", *new, "--ocr", self.ocr, missing),
                        ("read", *new, "--ocr", self.ocr, self.tmp / secret / "x" / "snap-1.png"),
                        ("read", *new, "--ocr", self.tmp / secret, picture),
                        ("check", *new, "--recipe", self.recipe, broken), ("check", *new, "--recipe", self.recipe, missing)):
            with self.subTest(command=command), self.assertRaises(SystemExit) as refused:
                self.main(*command)
            self.assertTrue(str(refused.exception).startswith("recipe_lab: "), refused.exception)
            self.assertNotIn(secret, str(refused.exception))
            self.assertNotIn(str(self.tmp), str(refused.exception))
        elsewhere = self.tmp / secret / "driven" / "snap-1.png"
        elsewhere.parent.mkdir(parents=True)
        elsewhere.write_text(self.LAMP)
        for picture, ocr, why in ((elsewhere, self.ocr, "is not a RUNS/<key>"), (picture, self.tmp / "none", "cannot be used: No such file")):
            with self.assertRaisesRegex(SystemExit, why):
                self.main("read", *new, "--ocr", ocr, picture)
        self.assertFalse((self.tmp / "new").exists())
        # A summary names no screen.
        self.recipe.write_text(test_recipe.HEAD + test_recipe.table(name=secret) + test_recipe.WATCH)
        with mock.patch.object(recipe_lab.stage_d, "run_slot_prefix", return_value=[]):
            said = self.main("run", *new, "--recipe", self.recipe, *run[:2], "--rom", self.file("rom", json.dumps([self.LAMP])), *run[4:],
                             "--probe", self.program("probe", PROBE.format(python=sys.executable, rom=test_recipe.ROM, look="pass", end="pass")))
        self.assertEqual(said, f"{ROM_KEY}: press had no effect, 1 presses, exit 0\n")

    def test_what_the_reader_says_of_its_pictures_stays_in_the_private_directory(self):
        picture = self.tmp / ROM_KEY / "driven" / "snap-01800.png"
        picture.parent.mkdir(parents=True)
        picture.write_text(self.LAMP)
        locked = self.file("locked", "not a program")
        locked.chmod(0o600)
        said, before = open(self.tmp / "said", "w+b"), os.dup(2)
        self.addCleanup(said.close)
        os.dup2(said.fileno(), 2)
        try:
            result, _ = self.play([self.LAMP, self.HALL])
            self.main("read", "--ocr", self.ocr, "--out", self.tmp / "rows", picture)
            with self.assertRaisesRegex(SystemExit, "^recipe_lab: reader failed: it ended$"):
                self.main("read", "--ocr", locked, "--out", self.tmp / "none", picture)
            self.ocr = locked
            failed, _ = self.play([self.LAMP], out="locked-run", fails=True)
        finally:
            os.dup2(before, 2)
            os.close(before)
        said.seek(0)
        self.assertEqual(said.read(), b"")
        self.assertEqual((result["outcome"], failed["outcome"], failed["detail"]), ("finished", "reader failed", "it ended"))
        self.assertIn("look-0.png", (self.tmp / "out/stderr.log").read_text())
        self.assertIn("locked", (self.tmp / "locked-run/stderr.log").read_text())

    def test_the_answer_on_the_wire_names_the_field_of_its_look(self):
        # The pretend probe refuses another field; here the generic player goes on after the press.
        self.recipe.write_text(test_recipe.HEAD + test_recipe.table() + '[last]\npolicy = "wander"\n')
        result, looks = self.play([self.LAMP, self.HALL], "--policy", self.file("policy.toml", 'name = "wander"\n'))
        self.assertEqual((result["outcome"], looks[-1]["reply"]), ("finished", {"play": {"look": 60}}))

    def test_a_run_too_short_for_its_recipe_did_not_finish(self):
        self.recipe.write_text(self.recipe.read_text().replace("wait = 600", "wait = 6000"))
        self.assertEqual(self.play([self.HALL])[0]["outcome"], "run ended first")

    def test_the_recipe_and_the_player_must_agree(self):
        self.recipe.write_text(test_recipe.HEAD + test_recipe.table() + '[last]\npolicy = "wander"\n')
        with self.assertRaisesRegex(SystemExit, "another generic player than --policy"):
            self.play([self.LAMP])
        self.assertFalse((self.tmp / "out").exists())

    def test_saved_pictures_are_read_once_and_checked(self):
        pictures = []
        for key, field, text in ((ROM_KEY, 1800, self.LAMP), (ROM_KEY, 3600, self.HALL),
                                 (ROM_KEY, 5400, self.LAMP), ("cd" * 6, 1800, self.LAMP)):
            (self.tmp / key / "driven").mkdir(parents=True, exist_ok=True)
            pictures.append(self.file(f"{key}/driven/snap-{field:05}.png", text))
        rows = self.tmp / "rows.jsonl"
        self.assertEqual(self.main("read", "--ocr", self.ocr, "--out", rows, *pictures), "4 pictures, 2 different\n")
        self.assertEqual(self.asked(), 2)
        self.assertEqual(rows.stat().st_mode & 0o777, 0o600)
        intended = self.file("intended.json", json.dumps({"lamp": [1800, 3600]}))
        report = self.tmp / "report.json"
        self.assertEqual(self.main("check", "--recipe", self.recipe, "--intended", intended, "--out", report, rows),
                         "1 found, 1 missed, 1 not intended, 1 other games\n")
        self.assertEqual(json.loads(report.read_text()), {"lamp": {
            "found": [1800], "missed": [3600], "not intended": [5400], "other games": [["cd" * 6, 1800]]}})
        self.assertEqual(report.stat().st_mode & 0o777, 0o600)
        intended.write_text('{"door": []}')
        with self.assertRaisesRegex(SystemExit, "a screen the recipe does not have"):
            self.main("check", "--recipe", self.recipe, "--intended", intended, "--out", self.tmp / "other.json", rows)


if __name__ == "__main__":
    unittest.main()
