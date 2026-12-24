"""A recipe: which screens of words a game shows and what to press on each.

One private TOML file per ROM (README.md, "Recipes"). `Recipe` reads it, `Recipe.matches` says which
of its screens a list of text lines is, and `play` decides the pad from one look to the next. Nothing
here reads a picture or runs a game (`recipe_lab.py`), and nothing here is about one game.
"""

from __future__ import annotations

import collections
from collections.abc import Generator
from dataclasses import dataclass, field
import difflib
import re
import sys
import tomllib
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "corpus-reel"))
from analysis import FUZZY_MIN, compact, fuzzy_in  # noqa: E402

SCHEMA = "fn64.stage-d.recipe.v1"
HEX64 = re.compile(r"[0-9a-f]{64}")
NAME = re.compile(r"[a-z0-9][a-z0-9-]{0,39}")
# Fields: between looks, until a second look at the same screen, and one tap with the rest after it.
LOOK, AGAIN, TAP, GAP = 60, 30, 6, 30
MAX_FIELDS = 54_000
# Words that can cost a save or the run. A screen that shows one must say it expects to.
DANGER = ("quit", "erase", "delete", "overwrite", "format", "restart", "reset")
STICK = 80
PADS = {name: [bits, 0, 0] for name, bits in {
    "A": 0x8000, "B": 0x4000, "Z": 0x2000, "START": 0x1000, "UP": 0x0800, "DOWN": 0x0400, "LEFT": 0x0200,
    "RIGHT": 0x0100, "L": 0x0020, "R": 0x0010, "C-UP": 8, "C-DOWN": 4, "C-LEFT": 2, "C-RIGHT": 1}.items()} | {
    "STICK-UP": [0, 0, STICK], "STICK-DOWN": [0, 0, -STICK], "STICK-LEFT": [0, -STICK, 0], "STICK-RIGHT": [0, STICK, 0]}
# What a look can also say about the fields before it.
SIGNS = {"moving": "changes", "sound": "sound", "reading": "reads"}


class RecipeError(ValueError):
    """A refused recipe. Names a screen of it, never a path."""


class Stopped(Exception):
    """Why the run must end here. `reason` is one of a few fixed words; `detail` helps the author."""

    def __init__(self, reason: str, screen: str | None, detail: str = ""):
        super().__init__(reason)
        self.reason, self.screen, self.detail = reason, screen, detail


@dataclass
class Look:
    """What the probe sent, with the words read from its picture."""
    field: int
    lines: list[str]
    changes: int = 0
    reads: int = 0
    sound: bool = False


def need(ok: bool, what: str) -> None:
    if not ok:
        raise RecipeError(what)


def whole(value, low: int, high: int) -> bool:
    return type(value) is int and low <= value <= high


def on_lines(words: list[str], lines: list[str]) -> list[int] | None:
    """The line each phrase is on, no two on one, or None. Letters and digits only: spacing and
    punctuation are where the reading slips most."""
    read = [compact(line) for line in lines]
    can = [[i for i, line in enumerate(read) if fuzzy_in(compact(phrase), line)] for phrase in words]
    owner: dict[int, int] = {}

    def place(phrase: int, tried: set[int]) -> bool:
        for line in can[phrase]:
            if line not in tried:
                tried.add(line)
                if line not in owner or place(owner[line], tried):
                    owner[line] = phrase
                    return True
        return False

    if not all(place(phrase, set()) for phrase in range(len(words))):
        return None
    return sorted(owner, key=owner.__getitem__)


def dangers(lines: list[str]) -> set[str]:
    """The `DANGER` words that begin a word of `lines`, allowing a slip in the reading."""
    def begins(word: str, stem: str) -> bool:
        return word.startswith(stem) or (len(stem) > 4 and len(word) >= len(stem) and difflib.SequenceMatcher(
            None, stem, word[:len(stem)]).ratio() >= FUZZY_MIN)

    words = re.findall(r"[a-z0-9]+", " ".join(lines).lower())
    return {stem for stem in DANGER if any(begins(word, stem) for word in words)}


@dataclass(frozen=True)
class Screen:
    name: str
    words: list[str]
    press: list[str]
    not_: list[str] = field(default_factory=list)
    allow: list[str] = field(default_factory=list)
    signs: dict[str, bool] = field(default_factory=dict)
    then: str = "gone"
    within: int = 180
    wait: int = 3600
    tries: int = 1
    limit: int = 0

    def on(self, lines: list[str]) -> list[int] | None:
        return None if any(fuzzy_in(compact(n), compact(line)) for n in self.not_ for line in lines) \
            else on_lines(self.words, lines)

    def fits(self, look: Look) -> bool:
        return all(bool(getattr(look, SIGNS[sign])) == wanted for sign, wanted in self.signs.items())


def screen_of(table, kind: str) -> Screen:
    own = {"step": {"wait"}, "whenever": {"limit"}}[kind]
    need(isinstance(table, dict), f"a {kind} is not a table")
    name = table.get("name")
    need(isinstance(name, str) and NAME.fullmatch(name) is not None, f"a {kind} has no usable name")
    need({"words", "press", "then", "within", *own} <= set(table), f"{name}: a needed key is missing")
    known = {"name", "words", "not", "press", "then", "within", "tries", "allow", *SIGNS, *own}
    need(set(table) <= known, f"{name}: unknown key")

    def texts(key: str, least: int) -> list[str]:
        value = table.get(key, [])
        need(isinstance(value, list) and len(value) >= least and all(
            isinstance(v, str) and len(compact(v)) >= 3 for v in value),
            f"{name}: {key} needs {least} or more phrases of three or more letters")
        return value

    press = [table["press"]] if isinstance(table["press"], str) else table["press"]
    need(isinstance(press, list) and 1 <= len(press) <= 20 and all(isinstance(p, str) and p in PADS for p in press),
         f"{name}: press is not a button, or a list of them")
    need(isinstance(table["then"], str), f"{name}: then is not a name")
    for key, high in (("within", MAX_FIELDS), ("wait", MAX_FIELDS), ("tries", 3), ("limit", 1000)):
        need(whole(table.get(key, 1), 1, high), f"{name}: {key} is not a whole number up to {high}")
    allow = table.get("allow", [])
    need(isinstance(allow, list) and all(isinstance(a, str) and a in DANGER for a in allow),
         f"{name}: allow can only hold {', '.join(DANGER)}")
    signs = {sign: table[sign] for sign in SIGNS if sign in table}
    need(all(isinstance(wanted, bool) for wanted in signs.values()), f"{name}: {', '.join(SIGNS)} are true or false")
    words = texts("words", 2)
    need(dangers(words) <= set(allow), f"{name}: its own words are dangerous; allow must name them")
    return Screen(name, words, press, texts("not", 0), allow, signs, table["then"], table["within"],
                  table.get("wait", 0), table.get("tries", 1), table.get("limit", 0))


class Recipe:
    def __init__(self, text: str):
        try:
            doc = tomllib.loads(text)
        except tomllib.TOMLDecodeError as e:
            raise RecipeError(f"not TOML: {e}") from None
        need(doc.get("schema") == SCHEMA, f"the schema is not {SCHEMA}")
        need(set(doc) <= {"schema", "rom", "step", "whenever", "last"}, "unknown key")
        need(isinstance(doc.get("rom"), str) and HEX64.fullmatch(doc["rom"]) is not None,
             "rom is not a lowercase SHA-256")
        need(all(isinstance(doc.get(kind, []), list) for kind in ("step", "whenever")), "step and whenever are lists")
        self.rom: str = doc["rom"]
        self.steps = [screen_of(t, "step") for t in doc.get("step", [])]
        self.whenever = [screen_of(t, "whenever") for t in doc.get("whenever", [])]
        self.screens = [*self.steps, *self.whenever]
        names = [s.name for s in self.screens]
        need(len(set(names)) == len(names) and "gone" not in names, "two screens have one name, or one is called gone")
        for screen, following in zip(self.steps, [*names[1:len(self.steps)], None]):
            need(screen.then in ("gone", following), f"{screen.name}: then is not gone or the next step's name")
        need(all(s.then == "gone" for s in self.whenever), "a whenever screen can only be gone afterwards")
        last = doc.get("last")
        need(last == {"watch": True} or (isinstance(last, dict) and set(last) == {"policy"}
                                         and isinstance(last["policy"], str)),
             'last is watch = true, or policy = the generic player\'s name')
        # The generic player that goes on after the last step, or None to press nothing.
        self.policy: str | None = last.get("policy")

    def matches(self, lines: list[str]) -> dict[str, list[int]]:
        """Every screen of the recipe that `lines` is, with the line of each of its phrases."""
        return {s.name: found for s in self.screens if (found := s.on(lines)) is not None}


def quiet(fields: int) -> dict:
    return {"pad": {"pad": [0, 0, 0], "hold": 0, "look": fields}}


Playing = Generator[dict | None, Look, Look]


def play(recipe: Recipe, note=lambda what, screen: None) -> Generator[dict | None, Look, None]:
    """Send it each look and give the probe what it yields, starting with `next`. Raises `Stopped`;
    otherwise it goes on for as long as the run does. `note` hears when a screen was recognised and
    when the last step was done ("finished")."""
    kept_returning: collections.Counter = collections.Counter()

    # The screens whose `allow` counts now. After the last step only a screen the reader may press on
    # is held to the dangerous words: the generic player goes on as it does without a recipe.
    expected = recipe.whenever
    done = False

    def safe(look: Look, where: str | None) -> None:
        found = dangers(look.lines) - {word for screen in expected for word in screen.allow}
        if found and not (done and all(screen.on(look.lines) is None for screen in expected)):
            raise Stopped("dangerous words", where, ", ".join(sorted(found)))

    def seen(look: Look, among: list[Screen], where: str | None) -> Generator[dict, Look, tuple[Screen | None, Look]]:
        """The one screen of `among` that two looks show."""
        first = [s for s in among if s.on(look.lines) is not None]
        if not first:
            return None, look
        look = yield quiet(AGAIN)
        safe(look, where)
        if first != [s for s in among if s.on(look.lines) is not None]:
            return None, look
        if len(first) > 1:
            raise Stopped("two screens match", where, ", ".join(s.name for s in first))
        if not first[0].fits(look):
            return None, look
        note("recognised", first[0].name)
        return first[0], look

    def press(screen: Screen, look: Look, following: Screen | None) -> Playing:
        """Press on a recognised screen until it has gone, or `following` is there."""
        among = [screen, following] if following else [screen]
        for _ in range(screen.tries):
            for number, name in enumerate(screen.press):
                if number and screen.on(look.lines) is None:
                    raise Stopped("unexpected screen", screen.name, f"it left before press {number + 1}")
                look = yield {"pad": {"pad": PADS[name], "hold": TAP, "look": TAP + GAP}}
                safe(look, screen.name)
            deadline = look.field + screen.within
            while True:
                if following:
                    found, look = yield from seen(look, among, screen.name)
                    if found is following:
                        return look
                elif screen.on(look.lines) is None:
                    look = yield quiet(AGAIN)
                    if screen.on(look.lines) is None:
                        return look
                there = screen.on(look.lines) is not None
                if look.field >= deadline:
                    break
                look = yield quiet(AGAIN)
                safe(look, screen.name)
            if not there:
                raise Stopped("unexpected screen", screen.name, f"{following.name} not seen")
        raise Stopped("press had no effect", screen.name)

    def interrupt(screen: Screen, look: Look) -> Playing:
        kept_returning[screen.name] += 1
        if kept_returning[screen.name] > screen.limit:
            raise Stopped("screen kept returning", screen.name)
        return (yield from press(screen, look, None))

    look = yield None
    arrived = None
    for number, step in enumerate(recipe.steps):
        following = recipe.steps[number + 1] if step.then != "gone" else None
        among = [step, *recipe.whenever]
        expected = [*among, following] if following else among
        deadline = look.field + step.wait
        while arrived is not step:
            safe(look, step.name)
            found, look = yield from seen(look, among, step.name)
            if found is step:
                break
            if found:
                began = look.field
                look = yield from interrupt(found, look)
                deadline += look.field - began
                continue
            if look.field >= deadline:
                raise Stopped("screen not seen", step.name)
            look = yield quiet(LOOK)
        look = yield from press(step, look, following)
        arrived = following
    expected, done = recipe.whenever, True
    note("finished", None)
    onward = {"play": {"look": LOOK}} if recipe.policy else quiet(LOOK)
    while True:
        look = yield onward
        found, look = yield from seen(look, recipe.whenever, None)
        if found:
            look = yield from interrupt(found, look)
