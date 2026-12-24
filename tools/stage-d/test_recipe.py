"""Recipes, played against a pretend game: python3 -m unittest tools/stage-d/test_recipe.py

Every word here is made up."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import recipe as recipes  # noqa: E402
from recipe import Look, Recipe, RecipeError, Stopped  # noqa: E402

ROM = "ab" * 32
LAMP = ["The lamp is out", "Go on without light", "go on"]
DOORS = ["Pick a door", "Red door", "Blue door"]
HALL = ["Hall of clocks"]
NAP = ["The guard naps", "Wake him?"]
HEAD = f'schema = "{recipes.SCHEMA}"\nrom = "{ROM}"\n'
WATCH = "[last]\nwatch = true\n"
ONWARD = '[last]\npolicy = "wander"\n'
HANDED_OVER = {"play": {"look": recipes.LOOK}}


def table(kind="step", **keys):
    base = {"step": {"wait": 600}, "whenever": {"limit": 2}}[kind]
    keys = {"name": "lamp", "words": LAMP[:2], "press": "B", "then": "gone", "within": 120} | base | keys
    # Python writes texts, numbers and lists as TOML does, but not True and False.
    text = "".join(f"{key} = {repr(value).lower() if isinstance(value, bool) else repr(value)}\n"
                   for key, value in keys.items() if value is not None)
    return f"[[{kind}]]\n{text}"


def recipe(*tables, last=WATCH):
    return Recipe(HEAD + "".join(tables) + last)


class Pretend:
    """Shows `shows[at]`; a press listed for the place moves it. `slow` presses are ignored first."""

    def __init__(self, at, shows, moves, slow=0, changes=1):
        self.at, self.shows, self.moves, self.slow, self.changes = at, shows, moves, slow, changes
        self.field, self.pressed, self.noted, self.replies = 60, [], [], []

    def lines(self):
        shown = self.shows[self.at]
        return shown(self.field) if callable(shown) else shown

    def play(self, recipe, fields=3000):
        """The reason and screen it stopped with, or None when the run was over first."""
        playing = recipes.play(recipe, lambda what, screen: self.noted.append((what, screen)))
        next(playing)
        while self.field < fields:
            try:
                reply = playing.send(Look(self.field, self.lines(), changes=self.changes))
            except Stopped as stop:
                return stop.reason, stop.screen
            self.replies.append(reply)
            if "play" in reply:
                self.field += reply["play"]["look"] or fields
                continue
            pad, hold = reply["pad"]["pad"], reply["pad"]["hold"]
            if hold:
                button = next(name for name, value in recipes.PADS.items() if value == pad)
                self.pressed.append((self.field, button))
                self.slow -= 1
                if self.slow < 0:
                    self.at = self.moves.get((self.at, button), self.at)
            self.field += reply["pad"]["look"]
        return None

    @property
    def buttons(self):
        return [button for _, button in self.pressed]


def two_rooms(**change):
    return Pretend("lamp", {"lamp": LAMP, "doors": DOORS, "hall": HALL, "nap": NAP},
                   {("lamp", "B"): "doors", ("doors", "A"): "hall", ("nap", "START"): "hall"}, **change)


DOOR = {"name": "doors", "words": DOORS, "press": "A"}
GUARD = {"name": "nap", "words": NAP, "press": "START"}


class Matching(unittest.TestCase):
    def test_every_phrase_needs_a_line_of_its_own(self):
        self.assertEqual(recipes.on_lines(LAMP, ["x", *LAMP]), [1, 2, 3])
        self.assertIsNone(recipes.on_lines(LAMP, LAMP[:2]))
        # The first phrase fits both lines and must leave the first to the second.
        self.assertEqual(recipes.on_lines(["door", "red door"], ["Red door", "Blue door"]), [1, 0])
        self.assertEqual(recipes.on_lines(["Go on without light", "Pick a door"], ["Go on with out light.", "Now: PICK A DOOR"]), [0, 1])

    def test_a_short_word_a_number_or_a_button_must_be_read_exactly(self):
        for phrase, line, found in (
                ("Press A", "Press B", False), ("Press A", "press a.", True), ("Press A", "PressA", False),
                ("Press A", "Press B or A", False), ("Slot 1", "Slot 2", False), ("Slot 1", "Slot 1: empty", True),
                ("Slot 1", "Slot 11", False), ("Slot 1", "Slots 1", False), ("Press START", "Press SMART", False),
                ("Press START", "Pness START", True), ("Turn right", "Turn light", False), ("File 10234", "File 10235", False),
                ("Don't save", "Dont save", True), ("Don't save", "Do save", False), ("No lantern", "On lantern", False),
                # Longer words keep their slack, also for a space too many or too few.
                ("Lantern menu", "Lanlern menu", True), ("Lantern menu", "Lan tern menu", True),
                ("Lantern options", "Lanternoptions", True), ("Lantern options", "Lantern", False),
                ("Lantern menu", "Lantern the menu", False)):
            with self.subTest(phrase=phrase, line=line):
                self.assertEqual(recipes.on_lines([phrase], [line]), [0] if found else None)

    def test_words_are_compared_one_by_one(self):
        for phrase, line, found in (
                # A word more, less or in another place is another choice.
                ("Select lantern", "Select paper lantern", False), ("Light lanterns", "Light all lanterns", False),
                ("Select paper lantern", "Select lantern", False), ("Paper lantern", "Lantern paper", False),
                ("Select lantern", "Select nolantern", False), ("Select lantern", "Select no lantern", False),
                ("Lantern", "Lanternoptions", False), ("Select lantern", "Now select lantern 2", True),
                # The reader's space too many or too few: one word in two, or two in one, and not a letter else.
                ("Select paper lantern", "Sel ect paper lantern", True), ("Select paper lantern", "Select paperlantern", True),
                ("Select paper lantern", "Selectpaperlantern", False), ("Select lantern", "Select lan te rn", False),
                ("Select lantern", "Select lan tem", False), ("Show lantern", "Showlantern", False),
                ("Press START", "Press ST ART", False), ("Paper lantern", "Paperlanternoptions", False),
                ("Paper lantern", "Paper", False), ("Paper lantern", "Paper lan", False),
                # Slack is within a word, and never makes a button's word of another.
                ("Select paper lantern", "Se1ect papor lanlern", True), ("Select lantern", "Select unlanterns", False),
                ("Select lantern", "Select lectern", False),
                ("Turn lights", "Turn right", False), ("Light it", "Right it", False)):
            with self.subTest(phrase=phrase, line=line):
                self.assertEqual(recipes.on_lines([phrase], [line]), [0] if found else None)

    def test_a_c_button_is_not_the_other_button_of_that_name(self):
        for way in ("UP", "DOWN", "LEFT", "RIGHT"):
            for c in ("C-", "C ", "c - ", "C\u2013"):
                with self.subTest(way=way, c=c):
                    self.assertIsNone(recipes.on_lines([f"Press {way}"], [f"Press {c}{way}"]))
                    self.assertIsNone(recipes.on_lines([f"{way} button"], [f"{c}{way} button"]))
                    self.assertIsNone(recipes.on_lines([f"Press C-{way}"], [f"Press {way}"]))
                    self.assertEqual(recipes.on_lines([f"Press C-{way}"], [f"Press {c}{way}"]), [0])
            for button in (way, f"C-{way}"):
                for other in ("G-", "STICK-", "D\u2013"):
                    self.assertIsNone(recipes.on_lines([f"{button} button"], [f"{other}{way} button"]))
            self.assertEqual(recipes.on_lines([f"STICK-{way}"], [f"Stick\u2013{way}"]), [0])
        self.assertIsNone(recipes.on_lines(["Press C-LEFT"], ["Press C-RIGHT"]))
        # What the review pressed on.
        self.assertEqual(shown(recipe(table(words=["Press C-LEFT", "Slot 1"], press="C-LEFT")), *2 * (["Press LEFT", "Slot 1"],)),
                         [(60, "-"), (120, "-")])

    def test_a_word_that_rules_a_screen_out(self):
        lamp = recipe(table(**{"not": ["Blue door"]}))
        self.assertEqual(lamp.matches(LAMP), {"lamp": [0, 1]})
        self.assertEqual(lamp.matches([*LAMP, "BLUE D0OR"]), {})

    def test_dangerous_words(self):
        for line, found in (("Quit game", {"quit"}), ("QUITTING", {"quit"}), ("Formatted", {"format"}),
                            ("Deiete it?", {"delete"}), ("0verwrite", {"overwrite"}),
                            ("Start", set())):
            self.assertEqual(recipes.dangers([line]), found, line)

    def test_a_dangerous_word_is_seen_with_one_letter_wrong(self):
        for word in recipes.DANGER:
            at = range(len(word))
            slips = {word, word + "ing", *(word[:i] + word[i + 1:] for i in at), *(word[:i] + "x" + word[i:] for i in at),
                     *(word[:i] + "x" + word[i + 1:] for i in at), *(word[:i] + "!" + word[i + 1:] for i in at)}
            for slip in slips:
                # Also with one more letter in front, a cursor's, and with a space anywhere.
                for text in (slip, "d" + slip, "\u25b6" + slip, *(slip[:i] + " " + slip[i:] for i in range(1, len(slip)))):
                    self.assertIn(word, recipes.dangers([f"Lamp {text.upper()} lamp"]), text)
            self.assertIn(word, recipes.dangers([f"ID{word.upper()}"]))
        # What reviewers thought of, and what a reader has written.
        for word, lines in {
                "quit": "QU ITTING;DQU IT;QU!T;QU|T;GUIT;DGUIT;9UIT;QVIT;QUI7;QU\u0399T;QU\u0406T;OUIT;DOUIT;PQUIT;0UIT;CUIT;WUIT;O UIT;QUTT;QUI\u20ba",
                "erase": "ERA SED;DER ASE;ER\u0391SE;ERAS\u0415", "delete": "DE LETED;DE!ETE;DEETE;D\u0395LETE;D\u00c9L\u00c9TE",
                "overwrite": "OVER WRITTEN;OVER WRITING;OVERWR!TE;OVERWRT;0VERWR1TE;OVERNRITTEN",
                "format": "FOR MATTED;FOMAT;F0RMAT", "restart": "RE STARTING;RSTART;REST ART", "reset": "RE SETTING;\u0420ESET;RE5ET"}.items():
            for line in lines.split(";"):
                self.assertIn(word, recipes.dangers([line]), line)
        for line in ("Press START", "Please select", "Selected", "Button", "Built", "Unit", "Normal", "Automatic", "Overtime", "Override",
                     "Culture", "Biscuit", "Performance", "Result", "Resume", "Forest", "Memory",
                     "Press to go", "Press the B button", "Light the start lamp"):
            self.assertEqual(recipes.dangers([line]), set(), line)
        # The price: these stop a run that did not need to.
        for line, word in (("Quick", "quit"), ("Suit", "quit"), ("Information", "format"), ("Reserved", "reset"), ("Phrase", "erase"), ("PRESE GO", "reset")):
            self.assertEqual(recipes.dangers([line]), {word}, line)
        # The limit: two letters wrong, or a cursor's letter and a wrong one before a space.
        for line in ("GUTT", "DOU IT", "OVERVVRITE", "FORRNAT"):
            self.assertEqual(recipes.dangers([line]), set(), line)

    def test_a_yes_and_a_no_are_a_dangerous_choice(self):
        for lines in (["Yes"], ["Yes", "DNO"], ["Yes", "D NO"], ["D YES", "NO"], ["A: Yes", "B: No"], ["YES DNO"], ["DYES NO"], ["VES / NO"], ["YES D NO"],
                      ["YES", "NQ"], ["YCS", "DNO"], ["DVES", "N0"], ["YE5 DN0"], ["A: Ves", "B: Na"], ["Yes", "No", "Back"], ["Yes No Back"],
                      ["Yes, wake him", "DNO"], ["VES", "No lamp"], ["Yes", "Nobody"],
                      ["Yes", "No"], ["\u2022 N0", "YES"], ["VES", "NO"], ["YE5", "NO"], ["Yes No"], ["NO / YES"], ["Yes, wake him", "No, let him nap"]):
            self.assertEqual(recipes.dangers(["Wake him?", *lines, "12:30"]), {recipes.CHOICE}, lines)
        self.assertEqual(recipes.dangers(["Quit?", "Yes", "No"]), {recipes.CHOICE, "quit"})
        for lines in (["No", "Lamp"], ["Bells: yes", "Clocks: no"], ["Eyesight", "No"], ["Yes and no and maybe"], ["Yes, the lamp"], ["No", "Lamp", "D"], []):
            self.assertEqual(recipes.dangers(lines), set(), lines)

    def test_a_choice_under_the_cursor_stops_the_run_before_a_press(self):
        self.assertEqual(shown(recipe(table()), LAMP + ["CANCEL", "DOUIT LAMP"]), [(60, "dangerous words")])
        self.assertEqual(shown(recipe(table()), LAMP, LAMP + ["IDERASE"]), [(60, "-"), (90, "dangerous words")])


class Playing(unittest.TestCase):
    def test_each_step_presses_once_and_only_on_its_screen(self):
        game = two_rooms()
        self.assertIsNone(game.play(recipe(table(then="doors"), table(**DOOR))))
        self.assertEqual(game.buttons, ["B", "A"])
        self.assertEqual(game.noted, [("recognised", "lamp"), ("recognised", "doors"), ("finished", None)])
        # The first press waits for a second look at the same screen.
        self.assertEqual(game.pressed[0][0], 60 + recipes.AGAIN)

    def test_a_screen_that_never_comes_gets_no_press(self):
        for lines in (HALL, [], LAMP[:1]):
            game = Pretend("only", {"only": lines}, {})
            self.assertEqual(game.play(recipe(table())), ("screen not seen", "lamp"))
            self.assertEqual((game.pressed, game.field), ([], 660))

    def test_one_look_is_not_enough(self):
        game = Pretend("only", {"only": lambda field: LAMP if field % 60 == 0 else HALL}, {})
        self.assertEqual(game.play(recipe(table())), ("screen not seen", "lamp"))
        self.assertEqual(game.pressed, [])

    def test_a_press_that_does_nothing_is_tried_as_often_as_allowed(self):
        for slow, tries, stop, presses in ((1, 1, ("press had no effect", "lamp"), 1), (2, 3, None, 3),
                                           (3, 3, ("press had no effect", "lamp"), 3)):
            game = two_rooms(slow=slow)
            self.assertEqual(game.play(recipe(table(tries=tries))), stop)
            self.assertEqual(game.buttons, ["B"] * presses)

    def test_a_screen_has_gone_when_two_looks_say_so(self):
        # It blinks off for one look after the first press, and the second press works.
        game = two_rooms(slow=1)
        game.shows["lamp"] = lambda field: [] if field == 126 else LAMP
        self.assertIsNone(game.play(recipe(table(tries=2))))
        self.assertEqual(game.buttons, ["B", "B"])

    def test_another_screen_than_the_named_one(self):
        game = two_rooms()
        game.moves["lamp", "B"] = "hall"
        self.assertEqual(game.play(recipe(table(then="doors", tries=3), table(**DOOR))), ("unexpected screen", "lamp"))
        self.assertEqual(game.buttons, ["B"])

    def test_two_screens_at_once(self):
        both = Pretend("only", {"only": LAMP + NAP}, {})
        self.assertEqual(both.play(recipe(table(), table("whenever", **GUARD))), ("two screens match", "lamp"))
        self.assertEqual(both.pressed, [])

    def test_later_presses_of_a_list_need_the_screen_still_there(self):
        game = two_rooms()
        self.assertEqual(game.play(recipe(table(press=["UP", "B", "A"]))), ("unexpected screen", "lamp"))
        self.assertEqual(game.buttons, ["UP", "B"])
        game = two_rooms()
        self.assertIsNone(game.play(recipe(table(press=["DOWN", "STICK-UP", "B"]))))
        self.assertEqual(game.buttons, ["DOWN", "STICK-UP", "B"])

    def test_dangerous_words_stop_it_unless_the_screen_expects_them(self):
        risky = [*LAMP, "Erase all lamps"]
        for allow, stop, presses in ([], ("dangerous words", "lamp"), []), (["erase"], None, ["B"]):
            game = two_rooms()
            game.shows["lamp"] = risky
            self.assertEqual(game.play(recipe(table(allow=allow))), stop)
            self.assertEqual(game.buttons, presses)
        # Also between two looks, and after a press.
        game = Pretend("only", {"only": lambda field: LAMP if field == 60 else risky}, {})
        self.assertEqual(game.play(recipe(table())), ("dangerous words", "lamp"))
        self.assertEqual(game.pressed, [])
        game = two_rooms()
        game.shows["doors"] = ["Reset?"]
        self.assertEqual(game.play(recipe(table())), ("dangerous words", "lamp"))

    def test_the_named_next_screen_may_show_its_own(self):
        game = two_rooms()
        game.shows["doors"] = [*DOORS, "Reset doors"]
        self.assertIsNone(game.play(recipe(table(then="doors"), table(**DOOR, allow=["reset"]))))
        self.assertEqual(game.buttons, ["B", "A"])

    def test_after_the_last_step_only_a_screen_it_would_press_on_is_held_to_them(self):
        nap = [*NAP, "Quit"]
        for lines, stop in ((["Quit"], None), (nap, ("dangerous words", None))):
            game = Pretend("only", {"only": lambda field: HALL if field == 60 else lines}, {})
            self.assertEqual((game.play(recipe(table("whenever", **GUARD))), game.pressed), (stop, []))
        # So is a look that would give the pad back.
        game = Pretend("nap", {"nap": NAP, "hall": ["Quit"]}, {("nap", "START"): "hall"})
        self.assertEqual(game.play(recipe(table("whenever", **GUARD), last=ONWARD))[0], "dangerous words")
        self.assertNotIn(HANDED_OVER, game.replies)
        # Without steps the first look is already one of these.
        for tables in ([], [table("whenever", **GUARD)]):
            self.assertEqual(shown(recipe(*tables, last=ONWARD), ["Quit"], HALL), [(60, "plays on"), (120, "plays on")])
            self.assertEqual(shown(recipe(*tables), ["Quit"], HALL), [(60, "-"), (120, "-")])
        self.assertEqual(shown(recipe(table("whenever", **GUARD), last=ONWARD), nap), [(60, "dangerous words")])
        # What the last step allows counts only on its own screen.
        game = two_rooms()
        game.shows["doors"] = nap
        self.assertEqual(game.play(recipe(table(allow=["quit"]), table("whenever", **GUARD))), ("dangerous words", "lamp"))

    def test_a_screen_that_may_come_back(self):
        game = two_rooms()
        game.at = "nap"
        game.moves["nap", "START"] = "lamp"
        self.assertIsNone(game.play(recipe(table(), table("whenever", **GUARD))))
        self.assertEqual(game.buttons, ["START", "B"])
        # A stop after it names the step that waits again.
        game = Pretend("nap", {"nap": NAP, "hall": lambda field: LAMP + ERASE if field > 200 else HALL}, {("nap", "START"): "hall"})
        self.assertEqual(game.play(recipe(table(), table("whenever", **GUARD))), ("dangerous words", "lamp"))
        # While the generic player has the pad, and no more often than allowed.
        game = Pretend("hall", {"hall": lambda field: NAP if field % 600 < 200 else HALL}, {})
        stop = game.play(recipe(table("whenever", **GUARD, within=300), last=ONWARD))
        self.assertEqual((stop, game.buttons), (("screen kept returning", "nap"), ["START"] * 2))
        self.assertIn(HANDED_OVER, game.replies)

    def test_the_time_a_returning_screen_takes_is_given_back(self):
        game = two_rooms()
        game.shows["nap"] = lambda field: NAP if field < 560 else HALL
        game.at = "nap"
        game.shows["hall"] = lambda field: LAMP if field >= 700 else HALL
        game.moves["hall", "B"] = "doors"
        self.assertIsNone(game.play(recipe(table(), table("whenever", **GUARD, within=600))))
        self.assertEqual(game.buttons, ["START", "B"])

    def test_the_signs_a_screen_may_need(self):
        for wanted, changes, stop in ((True, 1, None), (True, 0, ("screen not seen", "lamp")),
                                      (False, 0, None), (False, 3, ("screen not seen", "lamp"))):
            self.assertEqual(two_rooms(changes=changes).play(recipe(table(moving=wanted))), stop)

    def test_a_recipe_without_screens_only_looks(self):
        game = two_rooms()
        self.assertIsNone(game.play(recipe(last=ONWARD)))
        self.assertEqual(game.replies, [HANDED_OVER] * 49)

    def test_what_happens_after_the_last_step(self):
        game = two_rooms()
        self.assertIsNone(game.play(recipe(table(), last=ONWARD)))
        self.assertEqual(game.replies[-2:], [HANDED_OVER] * 2)
        game = two_rooms()
        self.assertIsNone(game.play(recipe(table())))
        self.assertEqual(game.replies[-1]["pad"]["pad"], [0, 0, 0])


def shown(recipe, *pages, first=60):
    """What it does on each of `pages` in turn, looked at when it asks to: [(field, button, "-" for
    none, "plays on" or why it stopped)]. A page is its lines, or (lines, changes, reads, sound)."""
    playing, field, done = recipes.play(recipe), first, []
    next(playing)
    for page in pages:
        lines, *signs = page if isinstance(page, tuple) else (page,)
        try:
            reply = playing.send(Look(field, lines, *signs))
        except Stopped as stop:
            return [*done, (field, stop.reason)]
        pad = reply.get("pad")
        done.append((field, "plays on" if pad is None else "-" if not pad["hold"] else next(
            name for name, value in recipes.PADS.items() if value == pad["pad"])))
        field += (pad or reply["play"])["look"]
    return done


ERASE = ["Erase it"]
SAFE = 2 * (LAMP,)


class EveryLook(unittest.TestCase):
    """No press and no hand-over without the whole check, wherever the recipe is."""

    def test_only_the_screen_that_is_there_may_allow_a_dangerous_word(self):
        for tables in ([table(then="doors"), table(**DOOR, allow=["erase"])], [table(), table("whenever", **GUARD, allow=["erase"])]):
            self.assertEqual(shown(recipe(*tables), LAMP + ERASE), [(60, "dangerous words")])
        handed = recipe(table(then="doors", allow=["erase"]), table(**DOOR))
        self.assertEqual(shown(handed, *SAFE, DOORS + ERASE), [(60, "-"), (90, "B"), (126, "dangerous words")])
        self.assertEqual(shown(handed, *SAFE, DOORS, DOORS + ERASE)[-1], (156, "dangerous words"))
        # Nor does a screen that was there a moment ago.
        self.assertEqual(shown(recipe(table(allow=["erase"])), LAMP + ERASE, LAMP + ERASE, ERASE)[-1], (126, "dangerous words"))

    def test_a_step_that_only_waits_passes_dangerous_words_by_until_a_named_screen(self):
        lamp = recipe(table(), table(**DOOR), table("whenever", **GUARD))
        quiet = lambda *fields: [(field, "-") for field in fields]  # noqa: E731
        for risky in (ERASE, ["All bells reserved"], ["Wake him?", "Yes", "No"]):
            self.assertEqual(shown(lamp, risky, HALL, HALL, LAMP, LAMP), [*quiet(60, 120, 180, 240), (270, "B")])
            # The last words before the screen count, over an empty picture and whichever screen it is, at either look.
            for there in (LAMP, NAP, DOORS):
                self.assertEqual(shown(lamp, HALL, risky, there), [*quiet(60, 120), (180, "dangerous words")])
            self.assertEqual(shown(lamp, risky, [], [], LAMP), [*quiet(60, 120, 180), (240, "dangerous words")])
            self.assertEqual(shown(lamp, LAMP, risky, LAMP), [*quiet(60, 90), (150, "dangerous words")])
            self.assertEqual(shown(lamp, LAMP, LAMP + risky), [(60, "-"), (90, "dangerous words")])
            # A press ends the waiting until two looks agree that its screen has gone; then the next step only waits.
            pressed = [(60, "-"), (90, "B")]
            self.assertEqual(shown(lamp, *SAFE, risky), [*pressed, (126, "dangerous words")])
            self.assertEqual(shown(lamp, *SAFE, HALL, risky), [*pressed, (126, "-"), (156, "dangerous words")])
            self.assertEqual(shown(lamp, *SAFE, HALL, HALL, risky, HALL, HALL, DOORS, DOORS)[2:], [*quiet(126, 156, 216, 276, 336, 396), (426, "A")])
            self.assertEqual(shown(lamp, NAP, NAP, risky), [(60, "-"), (90, "START"), (126, "dangerous words")])
            self.assertEqual(shown(lamp, NAP, NAP, HALL, HALL, risky, HALL)[2:], quiet(126, 156, 216, 276))
        # What a screen allows on itself says nothing of the words before it.
        self.assertEqual(shown(recipe(table(allow=["erase"])), ERASE, LAMP + ERASE), [(60, "-"), (120, "dangerous words")])
        # A named next screen is not waited for in this sense: it follows a press.
        named = recipe(table(then="doors"), table(**DOOR))
        self.assertEqual(shown(named, *SAFE, HALL, ERASE, DOORS)[-1], (156, "dangerous words"))
        # It waits no longer than it did, and never presses there.
        self.assertEqual(shown(recipe(table(wait=100)), ERASE, ERASE, ERASE), [*quiet(60, 120), (160, "screen not seen")])

    def test_what_a_look_failed_to_read_is_not_safe(self):
        lamp, stops = recipe(table()), lambda *pages, of: self.assertEqual(shown(of, *pages)[-1][1], "dangerous words", pages)
        # Nothing on the picture, or nothing that says which screen it is.
        for blank in ([], [""], ["12:30"], ["\u25b6"], ["---"], ["12:3O"], ["x 1 y"], ["Go on"]):
            stops(ERASE, blank, *SAFE, of=lamp)
            stops(ERASE, *3 * (blank,), *SAFE, of=lamp)
        # The same screen, with the word itself or most of it misread, or half of the screen that is waited for.
        risky = ["Old lanterns", "Erase them"]
        for half in (["Old lanterns", "E5a5e them"], ["Old lantems"], ["0ld lanterns", "12:30"], LAMP[:1], ["Go on without 1ight"]):
            stops(risky, *3 * (half,), *SAFE, of=lamp)
        # Another screen, but only once, not in a row, or never the same words twice.
        for looks in ([HALL], [HALL, [], HALL], [HALL, ["12:30"], HALL], [HALL, risky, HALL], [HALL, DOORS], [HALL, LAMP[:1], HALL],
                      # Other words, but beside some of the screen that is waited for, or of one of the dangerous two.
                      [HALL + LAMP[:1], HALL], [HALL, HALL + LAMP[:1]], [["Quit?"], *2 * (risky[:1],)], [HALL, HALL, ["Quit?"]]):
            stops(risky, *looks, *SAFE, of=lamp)
        for looks in ([HALL, HALL], [["12:30"], HALL, ["Ha11 of clocks", "12:31"]], [HALL, HALL, LAMP[:1]], [HALL, HALL, []], 2 * [["Bell tent"]]):
            self.assertEqual(shown(lamp, risky, *looks, *SAFE)[-1][1], "B", looks)

    def test_a_question_keeps_the_words_before_it_until_a_named_screen_is_there_twice(self):
        asked, menu = [*NAP, "Yes", "No"], ["The guard's menu", "Quit the hall"]
        named = {**GUARD, "question": "Wake him?", "answer": "no"}
        after = recipe(table(words=menu, allow=["quit"], then="nap"), table(**named))
        onward = recipe(table("whenever", **named), table("whenever", name="doors", words=DOORS, press="A"), last=ONWARD)
        half = ([*NAP, "Yes"], [*NAP, "Yes", "DNO"], [*NAP, "No"], [*NAP, "Yes", "Nq"], [*NAP, "YCS", "NO"], [*NAP, "Y3S"], NAP)
        for first in half:
            self.assertEqual(shown(after, menu, menu, first, asked), [(60, "-"), (90, "B"), (126, "dangerous words")], first)
            self.assertEqual(shown(onward, menu, first, asked), [(60, "plays on"), (120, "dangerous words")], first)
        for first in ([], ["12:30"], HALL, NAP[:1], ["Yes"], ["Wake h1m?", "No"]):
            for looks in ([first], [first, first]):
                self.assertIn((shown(after, menu, menu, *looks, asked, asked)[-1][1]), ("dangerous words", "unexpected screen"), looks)
                self.assertEqual(shown(onward, menu, *looks, asked, asked)[-1][1], "dangerous words", looks)
        # Only another screen the recipe names clears them, seen in two looks that follow each other.
        self.assertEqual(shown(onward, menu, DOORS, HALL, DOORS, HALL, asked, asked)[-1][1], "dangerous words")
        self.assertEqual(shown(onward, menu, DOORS, DOORS, HALL, HALL, asked, asked)[-1][1], "START")
        self.assertEqual(shown(onward, menu, DOORS, DOORS + ERASE)[-1][1], "dangerous words")
        # A screen that has shown such a word, or should by its `allow`, clears none, however it is read.
        listed = recipe(table(words=["The guard's menu", "Bells"], allow=["quit"], press=["UP", "UP", "B"], then="nap"), table(**named))
        bells = ["The guard's menu", "Bells", "Qxxt the hall"]
        self.assertEqual(shown(listed, *4 * (bells,), asked), [(60, "-"), (90, "UP"), (126, "UP"), (162, "B"), (198, "dangerous words")])
        played = recipe(table(), table("whenever", **named), last=ONWARD)
        self.assertEqual(shown(played, *SAFE, HALL, HALL, LAMP + ERASE, LAMP, LAMP, asked)[-1][1], "dangerous words")
        self.assertEqual(shown(played, *SAFE, HALL, HALL, LAMP, LAMP, asked, asked)[-1][1], "START")

    def test_only_a_screen_that_names_question_and_answer_may_be_answered(self):
        asked, menu = [*NAP, "Yes", "No"], ["The guard's menu", "Quit the hall"]
        named = {**GUARD, "question": "Wake him?", "answer": "no"}
        for tables in ([table()], [table(), table("whenever", **named)]):
            self.assertEqual(shown(recipe(*tables), [*LAMP, "VES", "NO"]), [(60, "dangerous words")])
        self.assertEqual(shown(recipe(table(**GUARD)), asked), [(60, "dangerous words")])
        self.assertEqual(shown(recipe(table(**named)), asked, asked, HALL), [(60, "-"), (90, "START"), (126, "-")])
        # It says nothing of what it is about: the last words before it count, over an empty picture and at every look.
        after = recipe(table(words=menu, allow=["quit"], then="nap"), table(**named))
        came = [(60, "-"), (90, "B")]
        self.assertEqual(shown(after, menu, menu, asked), [*came, (126, "dangerous words")])
        self.assertEqual(shown(after, menu, menu, [], asked), [*came, (126, "-"), (156, "dangerous words")])
        self.assertEqual(shown(after, menu, menu, HALL, asked), [*came, (126, "-"), (156, "dangerous words")])
        both = recipe(table(words=menu, allow=["quit"], then="nap"), table(**named, allow=["quit"]))
        self.assertEqual(shown(both, menu, menu, asked, asked), [*came, (126, "-"), (156, "START")])
        # The generic player may open the menu; the recipe still does not answer, even if one look misses the question.
        onward = recipe(table("whenever", **named), last=ONWARD)
        self.assertEqual(shown(onward, menu, asked), [(60, "plays on"), (120, "dangerous words")])
        self.assertEqual(shown(onward, menu, asked[1:], asked), [(60, "plays on"), (120, "plays on"), (180, "dangerous words")])
        self.assertEqual(shown(onward, menu, HALL, HALL, asked)[-1], (240, "dangerous words"))
        self.assertEqual(shown(onward, HALL, asked, asked)[-1], (150, "START"))

    def test_another_try_needs_two_new_looks_and_the_signs(self):
        again = recipe(table(tries=2, within=36, moving=True))
        moving = (LAMP, 1)
        self.assertEqual(shown(again, LAMP, moving, HALL, LAMP + ERASE), [(60, "-"), (90, "B"), (126, "-"), (156, "dangerous words")])
        self.assertEqual(shown(again, LAMP, moving, HALL, LAMP, moving), [(60, "-"), (90, "B"), (126, "-"), (156, "-"), (186, "B")])
        for last in (LAMP, HALL):
            self.assertEqual(shown(again, LAMP, moving, HALL, LAMP, last)[-2:], [(156, "-"), (186, "unexpected screen")])

    def test_the_pad_is_handed_over_only_after_the_check(self):
        onward = recipe(table(), table("whenever", **GUARD), last=ONWARD)
        gone = [(60, "-"), (90, "B"), (126, "-")]
        self.assertEqual(shown(onward, *SAFE, HALL, HALL), [*gone, (156, "plays on")])
        self.assertEqual(shown(onward, *SAFE, HALL, ["Delete"]), [*gone, (156, "dangerous words")])
        self.assertEqual(shown(onward, *SAFE, NAP, NAP, NAP), [*gone, (156, "-"), (186, "START")])
        self.assertEqual(shown(onward, *SAFE, HALL, NAP, HALL), [*gone, (156, "-"), (186, "plays on")])
        self.assertEqual(shown(onward, *SAFE, HALL, LAMP + NAP)[-1], (156, "two screens match"))
        # The generic player has the pad at 156; from the first look at a screen that may come, it does not.
        played = [*gone, (156, "plays on")]
        self.assertEqual(shown(onward, *SAFE, HALL, HALL, NAP + ERASE), [*played, (216, "dangerous words")])
        self.assertEqual(shown(onward, *SAFE, HALL, HALL, NAP, NAP + ERASE)[-2:], [(216, "-"), (246, "dangerous words")])
        self.assertEqual(shown(onward, *SAFE, HALL, HALL, ERASE, HALL)[-2:], [(216, "plays on"), (276, "plays on")])
        # One screen that may come right after another is looked at twice too.
        two = recipe(table("whenever", **GUARD), table("whenever", name="two", words=DOORS, press="A"), last=ONWARD)
        self.assertEqual(shown(two, NAP, DOORS, DOORS), [(60, "-"), (90, "-"), (120, "A")])

    def test_two_screens_at_any_look_stop_it(self):
        named = recipe(table(then="doors"), table(**DOOR), table("whenever", **GUARD))
        self.assertEqual(shown(named, *SAFE, DOORS + NAP)[-1], (126, "two screens match"))
        self.assertEqual(shown(named, *SAFE, DOORS, DOORS + NAP)[-1], (156, "two screens match"))
        listed = recipe(table(press=["DOWN", "A"]), table("whenever", **GUARD))
        self.assertEqual(shown(listed, *SAFE, LAMP + NAP), [(60, "-"), (90, "DOWN"), (126, "two screens match")])
        # Also one that is a later step's.
        later = recipe(table(), table(**DOOR), table(name="hall", words=[*HALL, "Midnight"]))
        self.assertEqual(shown(later, LAMP + HALL + ["Midnight"]), [(60, "two screens match")])

    def test_a_screen_that_may_come_must_not_come_between_a_press_and_the_named_next_one(self):
        named = recipe(table(then="doors", tries=2), table(**DOOR), table("whenever", **GUARD))
        pressed = [(60, "-"), (90, "B")]
        self.assertEqual(shown(named, *SAFE, NAP, NAP, DOORS, DOORS), [*pressed, (126, "unexpected screen")])
        self.assertEqual(shown(named, *SAFE, HALL, NAP, DOORS), [*pressed, (126, "-"), (156, "unexpected screen")])
        self.assertEqual(shown(named, *SAFE, DOORS, NAP, DOORS), [*pressed, (126, "-"), (156, "unexpected screen")])
        # With "gone" it may, and is pressed on in its turn.
        gone = recipe(table(), table(**DOOR), table("whenever", **GUARD))
        self.assertEqual(shown(gone, *SAFE, NAP, NAP, NAP)[2:], [(126, "-"), (156, "-"), (186, "START")])

    def test_a_first_look_after_the_time_is_too_late_and_a_second_is_not(self):
        waiting = recipe(table(wait=50))
        self.assertEqual(shown(waiting, HALL, LAMP, LAMP), [(60, "-"), (110, "-"), (140, "B")])
        self.assertEqual(shown(waiting, HALL, HALL), [(60, "-"), (110, "screen not seen")])
        self.assertEqual(shown(waiting, HALL, LAMP, HALL)[-1], (140, "screen not seen"))
        self.assertEqual(shown(recipe(table(wait=1)), HALL, LAMP, LAMP), [(60, "-"), (61, "-"), (91, "B")])
        # The time a returning screen takes is given back whole, or one field would not be left.
        self.assertEqual(shown(recipe(table(wait=1), table("whenever", **GUARD)), NAP, NAP, HALL, HALL, LAMP, LAMP),
                         [(60, "-"), (90, "START"), (126, "-"), (156, "-"), (157, "-"), (187, "B")])
        then = recipe(table(then="doors", within=50), table(**DOOR))
        pressed = [(60, "-"), (90, "B"), (126, "-")]
        self.assertEqual(shown(then, *SAFE, HALL, DOORS, DOORS), [*pressed, (140, "-"), (170, "A")])
        self.assertEqual(shown(then, *SAFE, HALL, HALL), [*pressed, (140, "unexpected screen")])
        self.assertEqual(shown(then, *SAFE, LAMP, DOORS, HALL)[-1], (170, "unexpected screen"))
        # `within` counts from the last press, and a screen still there in time but not after it is late.
        short = recipe(table(within=36))
        self.assertEqual(shown(short, *SAFE, HALL, HALL)[-1], (156, "-"))
        self.assertEqual(shown(short, *SAFE, LAMP), [(60, "-"), (90, "B"), (126, "press had no effect")])

    def test_each_sign_is_asked_of_the_second_look(self):
        still = (LAMP, 0, 0, False)
        for sign, there in (("moving", (LAMP, 1, 0, False)), ("reading", (LAMP, 0, 1, False)), ("sound", (LAMP, 0, 0, True))):
            for wanted in (True, False):
                asked = recipe(table(**{sign: wanted}))
                with self.subTest(sign=sign, wanted=wanted):
                    self.assertEqual(shown(asked, still, there)[-1], (90, "B" if wanted else "-"))
                    self.assertEqual(shown(asked, there, still)[-1], (90, "-" if wanted else "B"))
                    # The next step's screen needs its own, right after a press too.
                    named = recipe(table(then="doors", within=36), table(**DOOR, **{sign: wanted}))
                    for page, fits in ((still, not wanted), (there, wanted)):
                        self.assertEqual(shown(named, *SAFE, DOORS, (DOORS, *page[1:]))[-1], (156, "A" if fits else "unexpected screen"))


class Forms(unittest.TestCase):
    def test_the_pads_and_the_length_of_a_press(self):
        # The controller's own bits, one a button; a press is held six fields and rests thirty.
        self.assertEqual({name: pad[0] for name, pad in recipes.PADS.items() if pad[0]}, {
            "A": 1 << 15, "B": 1 << 14, "Z": 1 << 13, "START": 1 << 12, "UP": 1 << 11, "DOWN": 1 << 10, "LEFT": 1 << 9,
            "RIGHT": 1 << 8, "L": 1 << 5, "R": 1 << 4, "C-UP": 1 << 3, "C-DOWN": 1 << 2, "C-LEFT": 1 << 1, "C-RIGHT": 1})
        self.assertEqual([recipes.PADS[f"STICK-{way}"] for way in ("UP", "DOWN", "LEFT", "RIGHT")],
                         [[0, 0, 80], [0, 0, -80], [0, -80, 0], [0, 80, 0]])
        game = two_rooms()
        game.play(recipe(table()))
        self.assertIn({"pad": {"pad": [0x4000, 0, 0], "hold": 6, "look": 36}}, game.replies)

    def test_a_recipe_that_could_not_mean_what_it_says_is_refused(self):
        self.assertEqual(recipe(table(then="doors"), table(**DOOR), last=ONWARD).policy, "wander")
        step = table()
        for why, text in {
            "not TOML": "x", "the schema": 'schema = "v0"', "rom is not": HEAD.replace("ab", "AB") + step + WATCH,
            "unknown key": HEAD + "[extra]\n" + step + WATCH, "last is": HEAD + step,
            "last is watch": HEAD + step + "[last]\nwatch = false\n",
            "one name": HEAD + step * 2 + WATCH,
            "next step's name": HEAD + table(then="doors") + step.replace("lamp", "other") + WATCH,
            "only be gone": HEAD + step + table("whenever", **GUARD, then="lamp") + WATCH,
        }.items():
            with self.subTest(why=why), self.assertRaisesRegex(RecipeError, why):
                Recipe(text)
        for why, change in {
            "2 or more phrases": {"words": ["The lamp is out"]}, "three or more letters": {"words": ["The lamp", "o k"]},
            "not a button": {"press": "FIRE"}, "or a list": {"press": []}, "whole number from 1 to 3": {"tries": 4},
            "within is not a whole number from 36": {"within": 35}, "wait is not": {"wait": 1.5}, "a needed key": {"wait": None},
            "unknown key": {"limit": 2}, "allow can only": {"allow": ["win"]}, "true or false": {"moving": 1},
            "own words are dangerous": {"words": ["Erase it", "The lamp is out"]}, "usable name": {"name": "The Lamp"},
            "go together": {"question": LAMP[0]}, "question and answer go": {"answer": "no"}, "one of its words": {"question": "Wake him?", "answer": "no"},
            "question is not one": {"words": ["yes no", "lamp"], "question": "yes no", "answer": "no"}, "yes or no": {"question": LAMP[0], "answer": "maybe"},
        }.items():
            with self.subTest(why=why), self.assertRaisesRegex(RecipeError, why) as refused:
                recipe(table(**change))
            self.assertNotIn("lamp", str(refused.exception).lower())
        with self.assertRaisesRegex(RecipeError, r"^not TOML \(at line 2, column \d+\)$"):
            Recipe('schema = "x"\nlamp = lamp\n')


if __name__ == "__main__":
    unittest.main()
