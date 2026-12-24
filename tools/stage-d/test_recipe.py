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
        self.assertEqual(recipes.on_lines(["Go on without light", "Pick a door"], ["G0 on wlthout light.", "PICKADOOR"]), [0, 1])

    def test_a_word_that_rules_a_screen_out(self):
        lamp = recipe(table(**{"not": ["Blue door"]}))
        self.assertEqual(lamp.matches(LAMP), {"lamp": [0, 1]})
        self.assertEqual(lamp.matches([*LAMP, "BLUE D0OR"]), {})

    def test_dangerous_words(self):
        for line, found in (("Quit game", {"quit"}), ("QUITTING", {"quit"}), ("Formatted", {"format"}),
                            ("Deiete it?", {"delete"}), ("0verwrite", {"overwrite"}),
                            ("Information", set()), ("Start", set()), ("quiet", set()), ("rest", set())):
            self.assertEqual(recipes.dangers([line]), found, line)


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
        # Also while it waits, between two looks, and after a press.
        game = Pretend("only", {"only": ["Quit?"]}, {})
        self.assertEqual(game.play(recipe(table())), ("dangerous words", "lamp"))
        self.assertEqual(game.field, 60)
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
        for lines, stop, presses in ((["Quit"], None, 0), (nap, ("dangerous words", None), 0)):
            game = Pretend("only", {"only": lines}, {})
            self.assertEqual(game.play(recipe(table("whenever", **GUARD))), stop)
            self.assertEqual(len(game.pressed), presses)
        game = Pretend("nap", {"nap": NAP, "hall": ["Quit"]}, {("nap", "START"): "hall"})
        self.assertIsNone(game.play(recipe(table("whenever", **GUARD))))
        self.assertEqual(game.buttons, ["START"])
        # What the last step expected no longer counts.
        game = two_rooms()
        game.shows["doors"] = nap
        self.assertEqual(game.play(recipe(table(allow=["quit"]), table("whenever", **GUARD))), ("dangerous words", None))

    def test_a_screen_that_may_come_back(self):
        game = two_rooms()
        game.at = "nap"
        game.moves["nap", "START"] = "lamp"
        self.assertIsNone(game.play(recipe(table(), table("whenever", **GUARD))))
        self.assertEqual(game.buttons, ["START", "B"])
        # While the generic player has the pad, and no more often than allowed.
        game = Pretend("hall", {"hall": lambda field: NAP if field % 600 < 200 else HALL}, {})
        stop = game.play(recipe(table("whenever", **GUARD, within=300), last='[last]\npolicy = "wander"\n'))
        self.assertEqual((stop, game.buttons), (("screen kept returning", "nap"), ["START"] * 2))
        self.assertIn({"play": {"look": recipes.LOOK}}, game.replies)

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
        self.assertIsNone(game.play(recipe(last='[last]\npolicy = "wander"\n')))
        self.assertEqual(game.replies, [{"play": {"look": recipes.LOOK}}] * 49)

    def test_what_happens_after_the_last_step(self):
        game = two_rooms()
        self.assertIsNone(game.play(recipe(table(), last='[last]\npolicy = "wander"\n')))
        self.assertEqual(game.replies[-2:], [{"play": {"look": recipes.LOOK}}] * 2)
        game = two_rooms()
        self.assertIsNone(game.play(recipe(table())))
        self.assertEqual(game.replies[-1]["pad"]["pad"], [0, 0, 0])


class Forms(unittest.TestCase):
    def test_a_recipe_that_could_not_mean_what_it_says_is_refused(self):
        self.assertEqual(recipe(table(then="doors"), table(**DOOR), last='[last]\npolicy = "wander"\n').policy, "wander")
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
            "not a button": {"press": "FIRE"}, "or a list": {"press": []}, "whole number up to 3": {"tries": 4},
            "within is not": {"within": 0}, "wait is not": {"wait": 1.5}, "a needed key": {"wait": None},
            "unknown key": {"limit": 2}, "allow can only": {"allow": ["win"]}, "true or false": {"moving": 1},
            "own words are dangerous": {"words": ["Erase it", "The lamp is out"]}, "usable name": {"name": "The Lamp"},
        }.items():
            with self.subTest(why=why), self.assertRaisesRegex(RecipeError, why):
                recipe(table(**change))


if __name__ == "__main__":
    unittest.main()
