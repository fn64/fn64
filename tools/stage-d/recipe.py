"""A recipe: which screens of words a game shows and what to press on each.

One private TOML file per ROM (README.md, "Recipes"). `Recipe` reads it, `Recipe.matches` says which
of its screens a list of text lines is, and `play` decides the pad from one look to the next. Nothing
here reads a picture or runs a game (`recipe_lab.py`), and nothing here is about one game.
"""

from __future__ import annotations

import collections
from collections.abc import Callable, Generator
from dataclasses import dataclass, field
import difflib
import itertools
import re
import sys
import tomllib
import unicodedata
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
# What `dangers` calls a screen that offers yes and no. It may name no dangerous word itself.
CHOICE = "yes/no"
# Letters a word needs to say which screen it is on.
TELLING = 4
# Letters and signs the reader puts for a latin letter: Cyrillic ones, then others.
LOOKALIKES = str.maketrans("\u0430\u0432\u0435\u043a\u043c\u043d\u043e\u0440\u0441\u0442\u0443\u0445" "01!|7", "abekmhopctyx" "oiiit")
STICK = 80
PADS = {name: [bits, 0, 0] for name, bits in {
    "A": 0x8000, "B": 0x4000, "Z": 0x2000, "START": 0x1000, "UP": 0x0800, "DOWN": 0x0400, "LEFT": 0x0200,
    "RIGHT": 0x0100, "L": 0x0020, "R": 0x0010, "C-UP": 8, "C-DOWN": 4, "C-LEFT": 2, "C-RIGHT": 1}.items()} | {
    "STICK-UP": [0, 0, STICK], "STICK-DOWN": [0, 0, -STICK], "STICK-LEFT": [0, -STICK, 0], "STICK-RIGHT": [0, STICK, 0]}
# A slip in one of these is another choice, so no slack is given: nor to a word this short, nor to a number.
BUTTON_WORDS = ("start", "right")
SHORT = 5
# What a look can also say about the fields before it.
SIGNS = {"moving": "changes", "sound": "sound", "reading": "reads"}


class RecipeError(ValueError):
    """A refused recipe. Says which entry of it, and repeats nothing from the file."""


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


def words_of(text: str) -> list[str]:
    """Its words. A C button is one word however it is written, and so is a name joined to a direction:
    "C-RIGHT" and "STICK-RIGHT" are not "RIGHT"."""
    text = re.sub("[\u2010-\u2015]", "-", re.sub("['\u2019]", "", text.lower()))
    text = re.sub(r"\bc[\W_]+(?=(?:up|down|left|right)\b)", "c-", text)
    return re.findall(r"[^\W_]+-(?:up|down|left|right)\b|[^\W_]+", text)


def exact(word: str) -> bool:
    return len(word) < SHORT or word in BUTTON_WORDS or not word.isalpha()


def alike(a: str, b: str) -> float:
    return difflib.SequenceMatcher(None, a, b).ratio()


def same(part: str, word: str) -> bool:
    """`word` is `part`, or a slip of the reading away from it."""
    return part == word or not (exact(part) or word in BUTTON_WORDS or abs(len(part) - len(word)) > 1) \
        and alike(part, word) >= FUZZY_MIN


def starts(read: list[str], parts: list[str]) -> bool:
    """`read` starts with `parts`, word for word. Of words that may slip, the reading can also have
    split one in two, or run two together."""
    if not (parts and read):
        return not parts
    slips = [not exact(part) for part in parts[:2]]
    return (same(parts[0], read[0]) and starts(read[1:], parts[1:])
            or slips[0] and parts[0] == "".join(read[:2]) and starts(read[2:], parts[1:])
            or slips == [True, True] and "".join(parts[:2]) == read[0] and starts(read[1:], parts[2:]))


def says(phrase: str, line: str) -> bool:
    """`phrase` is in `line`, word after word."""
    read, parts = words_of(line), words_of(phrase)
    return any(starts(read[at:], parts) for at in range(len(read)))


def on_lines(phrases: list[str], lines: list[str]) -> list[int] | None:
    """The line each phrase is on, no two on one, or None."""
    can = [[i for i, line in enumerate(lines) if says(phrase, line)] for phrase in phrases]
    owner: dict[int, int] = {}

    def place(phrase: int, tried: set[int]) -> bool:
        for line in can[phrase]:
            if line not in tried:
                tried.add(line)
                if line not in owner or place(owner[line], tried):
                    owner[line] = phrase
                    return True
        return False

    if not all(place(phrase, set()) for phrase in range(len(phrases))):
        return None
    return sorted(owner, key=owner.__getitem__)


def latin(line: str) -> list[str]:
    """Its words as the latin letters they look like."""
    return re.findall(r"[a-z]+", unicodedata.normalize("NFKD", line.lower().translate(LOOKALIKES)))


def pieces(line: str) -> list[tuple[str, set[int]]]:
    """Its letters without the spaces, from where each word begins; and each word from its second letter."""
    words = latin(line)
    return [("".join(words), {0, *itertools.accumulate(map(len, words))}), *((word, {1}) for word in words)]


def slips(stem: str, text: str, starts: set[int], whole: bool = False) -> int:
    """The fewest wrong, missing or extra letters that make `stem` of a piece of `text`, or of the whole."""
    row = list(itertools.accumulate((0 if at in starts else len(stem) for at in range(len(text) + 1)), lambda a, b: min(a + 1, b)))
    for done, letter in enumerate(stem, 1):
        above, row = row, [done + row[0]]
        for at, read in enumerate(text, 1):
            row.append(min(above[at - 1] + (letter != read), above[at] + 1, row[-1] + 1))
    return row[-1] if whole else min(row)


def offers_yes_and_no(lines: list[str]) -> bool:
    """A line is just a yes; or a yes and a no, with at most one more word; or one line is or begins with
    a yes and another with a no. A single letter alone is a cursor or a button's name. A yes may have one
    letter wrong, missing or extra, and next to a no each may have one more in front."""
    def yes(*parts: str) -> bool:
        return any(abs(len(part) - 3) <= 1 and slips("yes", part, {0}, whole=True) <= 1 for part in parts)

    def both(some: list[str], others: list[str]) -> bool:
        return any(yes(word, word[1:]) for word in some) and any("no" in (word, word[1:]) for word in others)

    read = [words for line in lines if (words := [word for word in latin(line) if len(word) > 1])]
    alone, first = [words[0] for words in read if len(words) == 1], [words[0] for words in read]
    return yes(*alone) or both(alone, alone) or any(len(words) <= 3 and both(words, words) for words in read) \
        or "yes" in first and both(["yes"], first)


def telling(lines: list[str]) -> set[str]:
    """The words that can tell one screen from another."""
    return {word for line in lines for word in latin(line) if len(word) >= TELLING}


def related(a: set[str], b: set[str]) -> bool:
    """They have a word in common, if a slip of the reading is allowed for."""
    return any(same(x, y) for x in a for y in b)


def dangers(lines: list[str]) -> set[str]:
    """The `DANGER` words in `lines`, with up to one letter wrong, missing or extra, and `CHOICE`. A word
    may be split by spaces. It may begin at the second letter of a word that is not split, for a cursor
    in front is often read as a letter."""
    read = [piece for line in lines for piece in pieces(line)]
    # Eight letters are enough: "overwritten" is dangerous too.
    found = {stem for stem in DANGER if any(slips(stem[:8], *piece) <= 1 for piece in read)}
    return found | {CHOICE} if offers_yes_and_no(lines) else found


@dataclass(frozen=True)
class Screen:
    name: str
    words: list[str]
    press: list[str]
    not_: list[str] = field(default_factory=list)
    allow: set[str] = field(default_factory=set)
    signs: dict[str, bool] = field(default_factory=dict)
    then: str = "gone"
    within: int = 180
    wait: int = 3600
    tries: int = 1
    limit: int = 0

    def on(self, lines: list[str]) -> list[int] | None:
        """Where its phrases are. `not_` keeps the slack for every word: a slip there only costs a press."""
        return None if any(fuzzy_in(compact(n), compact(line)) for n in self.not_ for line in lines) \
            else on_lines(self.words, lines)

    def fits(self, look: Look) -> bool:
        return all(bool(getattr(look, SIGNS[sign])) == wanted for sign, wanted in self.signs.items())


def screen_of(table, kind: str, number: int) -> Screen:
    own = {"step": {"wait"}, "whenever": {"limit"}}[kind]
    name = f"{kind} {number}"
    need(isinstance(table, dict), f"{name} is not a table")
    called = table.get("name")
    need(isinstance(called, str) and NAME.fullmatch(called) is not None, f"{name} has no usable name")
    need({"words", "press", "then", "within", *own} <= set(table), f"{name}: a needed key is missing")
    known = {"name", "words", "not", "press", "then", "within", "tries", "allow", "question", "answer", *SIGNS, *own}
    need(set(table) <= known, f"{name}: unknown key")

    def texts(key: str, least: int) -> list[str]:
        value = table.get(key, [])
        need(isinstance(value, list) and len(value) >= least and all(
            isinstance(v, str) and len("".join(words_of(v))) >= 3 for v in value),
            f"{name}: {key} needs {least} or more phrases of three or more letters")
        return value

    press = [table["press"]] if isinstance(table["press"], str) else table["press"]
    need(isinstance(press, list) and 1 <= len(press) <= 20 and all(isinstance(p, str) and p in PADS for p in press),
         f"{name}: press is not a button, or a list of them")
    need(isinstance(table["then"], str), f"{name}: then is not a name")
    for key, low, high in (("within", TAP + GAP, MAX_FIELDS), ("wait", 1, MAX_FIELDS), ("tries", 1, 3), ("limit", 1, 1000)):
        need(whole(table.get(key, low), low, high), f"{name}: {key} is not a whole number from {low} to {high}")
    allow = table.get("allow", [])
    need(isinstance(allow, list) and all(isinstance(a, str) and a in DANGER for a in allow),
         f"{name}: allow can only hold {', '.join(DANGER)}")
    question, answer = table.get("question"), table.get("answer")
    need((question is None) == (answer is None), f"{name}: question and answer go together")
    signs = {sign: table[sign] for sign in SIGNS if sign in table}
    need(all(isinstance(wanted, bool) for wanted in signs.values()), f"{name}: {', '.join(SIGNS)} are true or false")
    words = texts("words", 2)
    if question is not None:
        need(question in words and set(words_of(question)) - {"yes", "no"} != set(), f"{name}: question is not one of its words")
        need(answer in ("yes", "no"), f"{name}: answer is not yes or no")
    allowed = {*allow, *([CHOICE] if question is not None else [])}
    need(dangers(words) <= allowed, f"{name}: its own words are dangerous; allow must name them")
    return Screen(called, words, press, texts("not", 0), allowed, signs, table["then"], table["within"],
                  table.get("wait", 0), table.get("tries", 1), table.get("limit", 0))


class Recipe:
    def __init__(self, text: str):
        try:
            doc = tomllib.loads(text)
        except tomllib.TOMLDecodeError as e:
            where = re.search(r"\(at [^()]*\)", str(e))
            raise RecipeError(f"not TOML {where[0] if where else ''}") from None
        need(doc.get("schema") == SCHEMA, f"the schema is not {SCHEMA}")
        need(set(doc) <= {"schema", "rom", "step", "whenever", "last"}, "unknown key")
        need(isinstance(doc.get("rom"), str) and HEX64.fullmatch(doc["rom"]) is not None,
             "rom is not a lowercase SHA-256")
        need(all(isinstance(doc.get(kind, []), list) for kind in ("step", "whenever")), "step and whenever are lists")
        self.rom: str = doc["rom"]
        self.steps = [screen_of(t, "step", i) for i, t in enumerate(doc.get("step", []), 1)]
        self.whenever = [screen_of(t, "whenever", i) for i, t in enumerate(doc.get("whenever", []), 1)]
        self.screens = [*self.steps, *self.whenever]
        names = [s.name for s in self.screens]
        need(len(set(names)) == len(names) and "gone" not in names, "two screens have one name, or one is called gone")
        for number, (screen, following) in enumerate(zip(self.steps, [*names[1:len(self.steps)], None]), 1):
            need(screen.then in ("gone", following), f"step {number}: then is not gone or the next step's name")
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


Looks = Generator[dict | None, Look, None]
Wanted = Callable[[Screen | None], Screen | bool | None]


class Player:
    """One run of a recipe. Every look comes in through `see`, so nothing is pressed or handed over
    before the same check."""

    def __init__(self, recipe: Recipe, note: Callable[[str, str | None], None]):
        self.recipe, self.note = recipe, note
        self.look, self.screen = Look(0, []), None
        # While a step only waits, nothing is pressed.
        self.waiting = bool(recipe.steps)
        # What a look did not read is not known to be safe, so a dangerous word is remembered until other
        # screens were surely there. `before` is for a question, which may be about any of them; `clean` is
        # the named screen of the look before, and `unclean` has those that ever showed such a word.
        self.before, self.clean, self.unclean = set(), None, set()
        # `passed` would have stopped a press: those words, the telling words of the screens they were on,
        # and those of each screen since then that is surely another one; `last` has the look before.
        self.passed, self.risky, self.others, self.last = set(), set(), [], set()
        # The entry it is at, for a stop's report.
        self.at: str | None = recipe.steps[0].name if recipe.steps else None
        self.returned: collections.Counter = collections.Counter()

    def see(self, reply: dict | None, held: bool = True) -> Looks:
        """The next look, and the one screen of the whole recipe it shows. Only that screen's `allow`
        counts. When the pad was not `held` for the recipe, only a `whenever` screen can be dangerous.
        While a step only waits, a screen the recipe does not name may be, but not one just before a
        named screen. "Are you sure?" says nothing of what it is about, so a screen that should ask
        also has the dangerous words of the screens before it."""
        self.look = yield reply
        on = [screen for screen in self.recipe.screens if screen.on(self.look.lines) is not None]
        if len(on) > 1:
            raise Stopped("two screens match", self.at, ", ".join(screen.name for screen in on))
        self.screen = on[0] if on else None
        shown, allow = dangers(self.look.lines), self.screen.allow if self.screen else set()
        about = self.before if CHOICE in allow else set()
        # A screen's `allow` says what it shows, read or not.
        if self.screen and shown | allow:
            self.unclean.add(self.screen.name)
        clean = self.screen if self.screen and self.screen.name not in self.unclean else None
        self.before = set() if clean and clean is self.clean else self.before | shown | allow
        self.clean = clean
        found = (shown | about) - allow
        if self.waiting and not self.screen:
            self.remember(found)
            return
        if self.screen and self.just_before(telling(self.look.lines)):
            found |= self.passed
        self.passed, self.risky, self.others, self.last = set(), set(), [], set()
        if found and (held or self.screen in self.recipe.whenever):
            raise Stopped("dangerous words", self.at, ", ".join(sorted(found)))

    def remember(self, found: set[str]) -> None:
        """A look at a screen the recipe does not name, while a step only waits."""
        words = telling(self.look.lines)
        if found:
            self.passed, self.risky, self.others, self.last = found, self.risky | words, [], set()
        elif self.passed:
            other = set() if related(words, self.risky) else words
            if other & self.last:
                self.others.append(other | self.last)
            self.last = other

    def just_before(self, words: set[str]) -> bool:
        """Whether nothing shows that another screen came between `passed` and the one with these words:
        two looks in a row, with a word in common, and with none of either screen's."""
        return all(related(words, other) for other in self.others)

    def twice(self, wanted: Wanted, until: int, every: int = LOOK) -> Generator[dict | None, Look, Screen | bool | None]:
        """What `wanted` says of two looks in a row: one screen, with its signs, or True. The first
        look must come by field `until`; the second may come after it. None if they never did."""
        while self.look.field <= until:
            if first := wanted(self.screen):
                yield from self.see(quiet(AGAIN))
                if wanted(self.screen) is first and (first is True or first.fits(self.look)):
                    if first is not True:
                        self.note("recognised", first.name)
                    return first
            elif self.look.field == until:
                break
            else:
                yield from self.see(quiet(min(every, until - self.look.field)))
        return None

    def press(self, target: Screen, following: Screen | None = None) -> Looks:
        """Press on a screen two looks have just shown, until it has gone or `following` is there."""
        came_from, self.at = self.at, target.name
        for attempt in range(target.tries):
            if attempt and not (yield from self.twice(one_of([target]), self.look.field)):
                raise Stopped("unexpected screen", target.name, "it changed before another try")
            for number, name in enumerate(target.press):
                if number and self.screen is not target:
                    raise Stopped("unexpected screen", target.name, f"it left before press {number + 1}")
                until = self.look.field + target.within
                yield from self.see({"pad": {"pad": PADS[name], "hold": TAP, "look": TAP + GAP}})

            def wanted(screen: Screen | None) -> Screen | bool | None:
                if following and screen in self.recipe.whenever:
                    raise Stopped("unexpected screen", target.name, f"{screen.name} came before what should follow")
                return one_of([following])(screen) if following else screen is not target

            if (yield from self.twice(wanted, until, AGAIN)):
                self.at = came_from
                return
            if self.screen is not target:
                raise Stopped("unexpected screen", target.name, "what should follow was not seen in time")
        raise Stopped("press had no effect", target.name)

    def interrupt(self, screen: Screen) -> Looks:
        self.returned[screen.name] += 1
        if self.returned[screen.name] > screen.limit:
            raise Stopped("screen kept returning", screen.name)
        yield from self.press(screen)

    def wait_for(self, step: Screen) -> Looks:
        until = self.look.field + step.wait
        while True:
            self.waiting = True
            found = yield from self.twice(one_of([step, *self.recipe.whenever]), until)
            self.waiting = False
            if found is step:
                return
            if not found:
                raise Stopped("screen not seen", step.name)
            began = self.look.field - AGAIN
            yield from self.interrupt(found)
            until += self.look.field - began

    def run(self) -> Looks:
        steps, whenever, arrived = self.recipe.steps, self.recipe.whenever, None
        yield from self.see(None, held=bool(steps))
        for step, following in zip(steps, [*steps[1:], None]):
            self.at = step.name
            if step is not arrived:
                yield from self.wait_for(step)
            arrived = None if step.then == "gone" else following
            yield from self.press(step, arrived)
        self.at = None
        self.note("finished", None)
        onward = {"play": {"look": LOOK}} if self.recipe.policy else quiet(LOOK)
        while True:
            first = self.screen
            if first in whenever:
                if found := (yield from self.twice(one_of(whenever), self.look.field)):
                    yield from self.interrupt(found)
                    continue
                if self.screen is not first:
                    continue
            yield from self.see(onward, held=False)


def one_of(among: list[Screen]) -> Wanted:
    return lambda screen: screen if screen in among else None


def play(recipe: Recipe, note: Callable[[str, str | None], None] = lambda what, screen: None) -> Looks:
    """Send it each look and give the probe what it yields, starting with `next`. Raises `Stopped`;
    otherwise it goes on for as long as the run does. `note` hears when a screen was recognised and
    when the last step was done ("finished")."""
    return Player(recipe, note).run()
