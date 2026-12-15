#!/usr/bin/env python3
"""Lint: retail game titles must not appear in tracked files (docs/CLEAN-ROOM.md).

The title list is private. scripts/gen-title-denylist.py builds it from the
authorized ROM index into ~/.local/state/pm/fn64-corpus-audit/clean-room/ (outside git,
like the gate canaries file). This lint matches every tracked text file's content and
path against it, ignoring case and punctuation, and reports `path:line` only so a log
never repeats a title.

Existing hits are held in a ratchet: .github/ci/clean-room-names-baseline.json maps
sha256(path)[:16] -> hit count, so the baseline itself holds no titles. A file may
not exceed its baseline count, and a file with no baseline entry may have no hits.
`--write-baseline` lowers the baseline after a scrub; it refuses to raise any count.

Missing denylist: fails closed (exit 2) on any host, except on GitHub-hosted CI
(GITHUB_ACTIONS=true), where it prints a notice and skips because the list cannot
live in a public repository. FN64_TITLE_LINT=skip skips on a host without the list
(a MacBook lane) and says so loudly; the Studio gate does not set it.

    lint-clean-room-names.py [--denylist PATH] [--write-baseline [--allow-raise]] [--self-test]

The denylist also holds the 4-character cart IDs (header game codes). They identify a title as well
as its name does, so they match as whole tokens, ignoring case (`NXXX`, `nxxx_boot`, not `NXXXS`).
Cart IDs that are ordinary words are listed in the private cart-id-exclusions.txt.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BASELINE = ROOT / ".github" / "ci" / "clean-room-names-baseline.json"
EXEMPT = ROOT / ".github" / "ci" / "clean-room-names-exempt.json"
DEFAULT_DENYLIST = (
    Path.home() / ".local" / "state" / "pm" / "fn64-corpus-audit" / "clean-room" / "title-denylist.json"
)
SCHEMA = "fn64.title-denylist.v1"
MESSAGE = (
    "retail game title in a tracked file; use a neutral id such as `rom-<sha prefix>` "
    "(see docs/CLEAN-ROOM.md)"
)
NON_ALNUM = re.compile(r"[^a-z0-9]")
TOKEN = re.compile(r"[A-Za-z0-9]+")
CAMEL = re.compile(r"(?<=[a-z])(?=[A-Z])")


def normalize(text: str) -> str:
    return NON_ALNUM.sub("", text.lower())


class Denylist:
    """Normalized title names plus whole-token cart IDs."""

    def __init__(self, names: re.Pattern[str], ids: re.Pattern[str] | None) -> None:
        self.names = names
        self.ids = ids

    def mentions(self, text: str) -> bool:
        return bool(self.names.search(normalize(text)) or (self.ids and self.ids.search(text)))

    def count(self, text: str) -> int:
        return count_hits(self.names, text) + (len(self.ids.findall(text)) if self.ids else 0)


def count_hits(pattern: re.Pattern[str], text: str) -> int:
    """Count title matches in `text` that start and end on word boundaries.

    Punctuation and case are ignored, so a title may span several words
    (`Some_Title-64` matches `sometitle64`), but a match inside a longer word
    (`...rampaged`) does not count. CamelCase humps are word boundaries.
    """
    chars: list[str] = []
    starts: set[int] = set()
    ends: set[int] = set()
    for token in TOKEN.finditer(text):
        for part in CAMEL.split(token.group()):
            starts.add(len(chars))
            chars.extend(part.lower())
            ends.add(len(chars))
    joined = "".join(chars)
    return sum(1 for m in pattern.finditer(joined) if m.start() in starts and m.end() in ends)


def path_key(path: str) -> str:
    return hashlib.sha256(path.encode()).hexdigest()[:16]


def load_denylist(path: Path) -> Denylist:
    doc = json.loads(path.read_text())
    if doc.get("schema") != SCHEMA or not doc.get("names"):
        raise ValueError(f"{path}: not a {SCHEMA} file with names")
    names = sorted(doc["names"], key=len, reverse=True)
    ids = sorted({i for i in doc.get("cart_ids", []) if re.fullmatch(r"[A-Za-z0-9]{4}", i)})
    id_pattern = (
        re.compile(r"(?<![A-Za-z0-9])(?:" + "|".join(map(re.escape, ids)) + r")(?![A-Za-z0-9])", re.IGNORECASE)
        if ids
        else None
    )
    return Denylist(re.compile("|".join(map(re.escape, names))), id_pattern)


def load_exempt() -> set[str]:
    return set(json.loads(EXEMPT.read_text())["paths"]) if EXEMPT.is_file() else set()


def tracked_files() -> list[str]:
    out = subprocess.run(
        ["git", "ls-files", "-z"], cwd=ROOT, check=True, capture_output=True
    ).stdout.decode("utf-8", "surrogateescape")
    return [f for f in out.split("\0") if f]


def scan_text(pattern: Denylist, path: str, data: bytes) -> list[int]:
    """Line numbers (0 = the path itself) of every hit; one entry per hit."""
    hits = [0] * pattern.count(path)
    if b"\0" in data[:4096]:
        return hits
    text = data.decode("utf-8", "ignore")
    if not pattern.mentions(text):
        return hits
    for number, line in enumerate(text.splitlines(), 1):
        hits.extend([number] * pattern.count(line))
    return hits


def content_key(data: bytes) -> str:
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def scan_tree(
    pattern: Denylist,
    files: list[str],
    exempt: set[str],
    cache: dict[str, list[int]] | None = None,
) -> dict[str, list[int]]:
    """Hits per file. `cache` maps a content hash to that content's body-hit lines
    (path hits are recomputed: they are cheap and depend on the name)."""
    found: dict[str, list[int]] = {}
    cache = {} if cache is None else cache
    for rel in files:
        if rel in exempt:
            continue
        try:
            data = (ROOT / rel).read_bytes()
        except OSError:
            continue
        key = content_key(data)
        if key not in cache:
            cache[key] = [n for n in scan_text(pattern, "", data)]
        hits = [0] * pattern.count(rel) + cache[key]
        if hits:
            found[rel] = hits
    return found


def load_cache(path: Path, denylist_sha: str) -> dict[str, list[int]]:
    try:
        doc = json.loads(path.read_text())
    except (OSError, ValueError):
        return {}
    return doc.get("hits", {}) if doc.get("denylist_sha256") == denylist_sha else {}


def save_cache(path: Path, denylist_sha: str, cache: dict[str, list[int]]) -> None:
    tmp = path.with_name(f"{path.name}.{os.getpid()}.tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as handle:
        json.dump({"denylist_sha256": denylist_sha, "hits": cache}, handle)
    os.replace(tmp, path)


def load_baseline() -> dict[str, int]:
    return json.loads(BASELINE.read_text())["counts"] if BASELINE.is_file() else {}


def excess(found: dict[str, list[int]], baseline: dict[str, int]) -> dict[str, list[int]]:
    over = {}
    for rel, hits in found.items():
        allowed = baseline.get(path_key(rel), 0)
        if len(hits) > allowed:
            over[rel] = hits
    return over


def write_baseline(found: dict[str, list[int]], baseline: dict[str, int], allow_raise: bool = False) -> int:
    counts = {path_key(rel): len(hits) for rel, hits in found.items()}
    raised = [k for k, v in counts.items() if v > baseline.get(k, 0)]
    if baseline and raised and not allow_raise:
        print(f"refusing to raise the baseline for {len(raised)} file(s); scrub them instead "
              "(--allow-raise only when the denylist gained a new kind of name)", file=sys.stderr)
        return 1
    doc = {
        "_doc": "Ratchet for scripts/lint-clean-room-names.py: sha256(path)[:16] -> allowed title hits. "
        "It only goes down; it holds no titles. Regenerate with --write-baseline after a scrub.",
        "counts": dict(sorted(counts.items())),
    }
    BASELINE.write_text(json.dumps(doc, indent=1) + "\n")
    print(f"baseline: {len(counts)} files, {sum(counts.values())} hits")
    return 0


def run(denylist: Path, rewrite: bool, allow_raise: bool = False) -> int:
    if not denylist.is_file():
        if os.environ.get("GITHUB_ACTIONS") == "true":
            print(f"::notice::title lint skipped: no denylist on a hosted runner ({denylist.name})")
            return 0
        if os.environ.get("FN64_TITLE_LINT") == "skip":
            print("NOTICE: title lint SKIPPED by FN64_TITLE_LINT=skip; the Studio gate still enforces it", file=sys.stderr)
            return 0
        print(
            f"title denylist not found: {denylist}\n"
            "generate it with scripts/gen-title-denylist.py (Studio), or set FN64_TITLE_LINT=skip "
            "on a host without the authorized index",
            file=sys.stderr,
        )
        return 2
    pattern = load_denylist(denylist)
    sha = hashlib.sha256(denylist.read_bytes()).hexdigest()
    cache_path = denylist.with_name("scan-cache.json")
    cache = load_cache(cache_path, sha)
    found = scan_tree(pattern, tracked_files(), load_exempt(), cache)
    try:
        save_cache(cache_path, sha, cache)
    except OSError:
        pass
    baseline = load_baseline()
    if rewrite:
        return write_baseline(found, baseline, allow_raise)
    over = excess(found, baseline)
    if not over:
        print(f"title lint: ok ({sum(map(len, found.values()))} baselined hits in {len(found)} files)")
        return 0
    for rel, hits in sorted(over.items()):
        lines = sorted(set(hits))
        shown = ",".join(str(n) for n in lines[:8]) + ("..." if len(lines) > 8 else "")
        print(f"{rel}:{shown}: {MESSAGE} ({len(hits)} hits, {baseline.get(path_key(rel), 0)} allowed)")
    return 1


def self_test() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        deny = Path(tmp) / "d.json"
        deny.write_text(json.dumps({"schema": SCHEMA, "names": ["zzfakegame", "qqotherfake"], "cart_ids": ["NZQX", "Nq9e"]}))
        pattern = load_denylist(deny)
        cases = [
            ("a.rs", b"// ZZ-Fake Game boots\n", [1]),
            ("a.rs", b"let x = 1; // zz_fake_game and qq other fake\n", [1, 1]),
            ("a.rs", b"clean line\nand another\n", []),
            ("a.rs", b"// zzfakegamed and xzzfakegame are other words\n", []),
            ("a.rs", b"fn ZzFakeGame_boots() {} // CamelCase hump starts a word\n", [1]),
            ("a.rs", b"fn testZzFakeGame() {}\n", [1]),
            ("zz-fake-game.md", b"clean\n", [0]),
            ("blob.bin", b"\0\0zzfakegame", []),
            ("a.rs", b"// NZQX boots; also nzqx_rom and (NQ9E)\n", [1, 1, 1]),
            ("a.rs", b"// NZQXS and XNZQX and NZQX2 are other words\n", []),
            ("nzqx-trace.md", b"clean\n", [0]),
        ]
        bad = 0
        for path, data, want in cases:
            got = scan_text(pattern, path, data)
            if got != want:
                print(f"self-test FAIL {path!r}: {got} != {want}")
                bad += 1
        over = excess({"x": [1, 2]}, {path_key("x"): 2})
        over2 = excess({"x": [1, 2, 3], "y": [1]}, {path_key("x"): 2})
        if over or set(over2) != {"x", "y"}:
            print("self-test FAIL: ratchet")
            bad += 1
        missing = Path(tmp) / "none.json"
        env = {k: v for k, v in os.environ.items() if k not in ("GITHUB_ACTIONS", "FN64_TITLE_LINT")}
        saved = dict(os.environ)
        os.environ.clear(); os.environ.update(env)
        try:
            closed = run(missing, False)
            os.environ["GITHUB_ACTIONS"] = "true"
            hosted = run(missing, False)
            del os.environ["GITHUB_ACTIONS"]
            os.environ["FN64_TITLE_LINT"] = "skip"
            skipped = run(missing, False)
        finally:
            os.environ.clear(); os.environ.update(saved)
        if (closed, hosted, skipped) != (2, 0, 0):
            print(f"self-test FAIL: missing-denylist modes {(closed, hosted, skipped)}")
            bad += 1
    print("self-test:", "FAIL" if bad else "ok")
    return 1 if bad else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--denylist", default=os.environ.get("FN64_TITLE_DENYLIST", str(DEFAULT_DENYLIST)))
    parser.add_argument("--write-baseline", action="store_true")
    parser.add_argument("--allow-raise", action="store_true", help="with --write-baseline: accept higher counts (a new kind of name joined the denylist)")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    return run(Path(args.denylist), args.write_baseline, args.allow_raise)


if __name__ == "__main__":
    sys.exit(main())
