#!/usr/bin/env python3
"""Run the pinned hardware test ROM on fn64 and compare it with the committed baseline.

The ROM is n64-systemtest (nemu64-test 3.0.0, MIT). tools/ares/fetch-systemtest.sh fetches it
and holds its hash; it stays in a private directory and never enters git. The suite prints
each test to a cartridge debug port, which k10-probe writes to a file (--debug-text).

With --exact-cache the CPU's caches hold their own bytes, as on hardware, and every word is
stepped. It takes three to four minutes, has a baseline of its own and is run by hand. Without it
the suite runs what play runs.

Fails (exit 1) when, against .github/ci/hardware-suite-baseline.json (or
hardware-suite-exact-baseline.json):
  * a test that passed now fails, or a failing test fails for a value it used to pass
  * a test no longer runs, or fn64 stops earlier than it did
Progress (a test newly passing, or the suite getting further) is printed and does not fail.
Record it with --write-baseline, or a later regression of it goes unnoticed.

Exit 2 is a setup problem and exit 3 a run cut short by the host time limit; neither is a
test result. A missing ROM is exit 2, except on GitHub-hosted CI (GITHUB_ACTIONS=true) and
with FN64_HARDWARE_SUITE=skip (a host without the ROM), where it prints a notice and skips.

    hardware-suite.py [--exact-cache] [--package CRATE]... [--rom PATH] [--probe PATH]
                      [--out DIR] [--write-baseline [--allow-regression]] [--self-test]
    --package read by the gate only: scripts/pipeline-affected.py runs this step when CRATE
              is affected
    --probe   use this k10-probe instead of building tools/k10-probe
    --out     where the text log and run record go (default <target>/hardware-suite,
              or <target>/hardware-suite-exact)
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
from collections import Counter
from collections.abc import Sequence
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FETCH = ROOT / "tools" / "ares" / "fetch-systemtest.sh"
PROBE_MANIFEST = ROOT / "tools" / "k10-probe" / "Cargo.toml"
DEFAULT_ROM = Path.home() / ".local/state/pm/fn64-corpus-audit/systemtest/n64-systemtest.z64"

# A finished run takes about 900 fields. The field cap ends a hung suite at the same guest
# time on every host; the host limit only guards against a stuck probe.
FIELD_CAP = 20_000
HOST_LIMIT_SECS = 900
# The first text after the totals line, so the totals are complete when the probe stops.
END_TEXT = "Slowest tests"

ENTRY = re.compile(r"(?m)^(?=Running .*\.\.\.$|Test ')")
STARTED = re.compile(r"Running (.*)\.\.\.$", re.M)
TOTALS = re.compile(r"(?m)^Finished in .*Base: Failed (\d+) of (\d+) tests")
ENDED = re.compile(r"(?m)^(Finished in |Done, but no tests)")


@dataclass(frozen=True)
class Mode:
    """What the CPU caches hold, and the results that belong to it."""

    name: str
    probe_args: Sequence[str]

    @property
    def baseline(self) -> Path:
        return ROOT / ".github" / "ci" / f"{self.name}-baseline.json"

    @property
    def flags(self) -> str:
        return "".join(f" {arg}" for arg in self.probe_args)


PLAY = Mode("hardware-suite", ())
EXACT = Mode("hardware-suite-exact", ("--exact-cache",))


class SuiteError(Exception):
    """The log or the setup cannot be trusted; never a test result."""


@dataclass
class Result:
    """`failed` maps a test to the values it failed for; "" is a test without values."""

    passed: list[str] = field(default_factory=list)
    failed: dict[str, list[str]] = field(default_factory=dict)
    stopped_in: str | None = None
    checks: int | None = None

    def ran(self) -> set[str]:
        return set(self.passed) | set(self.failed)


def numbered(name: str, seen: Counter[str]) -> str:
    seen[name] += 1
    return name if seen[name] == 1 else f"{name} #{seen[name]}"


def parse(text: str) -> Result:
    order: list[str] = []
    failures: dict[str, list[str]] = {}
    names: Counter[str] = Counter()
    values: Counter[str] = Counter()
    raw_name = ""
    reported = 0
    for block in ENTRY.split(text):
        if started := STARTED.match(block):
            raw_name = started[1]
            order.append(numbered(raw_name, names))
            values = Counter()
        elif block.startswith("Test '"):
            if not order or not block.startswith(f"Test '{raw_name}'"):
                raise SuiteError(f"failure outside its test: {block[:120]!r}")
            rest = block[len(f"Test '{raw_name}'"):]
            value = re.match(r" with '(.*?)' failed", rest, re.S)
            failures.setdefault(order[-1], []).append(numbered(value[1] if value else "", values))
            reported += 1
    if not order:
        raise SuiteError("the suite started no test")
    totals = TOTALS.search(text)
    if totals is None and ENDED.search(text):
        raise SuiteError("unknown totals line; teach hardware-suite.py its shape")
    if totals is None:
        ran, stopped_in = order[:-1], order[-1]
        failures.pop(stopped_in, None)
        checks = None
    else:
        ran, stopped_in, checks = order, None, int(totals[2])
        if int(totals[1]) != reported:
            raise SuiteError(f"the suite counts {totals[1]} failures, the log shows {reported}")
    return Result([name for name in ran if name not in failures], failures, stopped_in, checks)


def label(name: str, value: str) -> str:
    return f"{name} [{value}]" if value else name


def regressions(old: Result, new: Result) -> list[str]:
    out = [f"newly failing: {label(name, value)}"
           for name in old.passed for value in new.failed.get(name, [])]
    out += [f"newly failing: {label(name, value)}"
            for name, before in old.failed.items()
            for value in new.failed.get(name, []) if value not in before]
    out += [f"no longer runs: {name}" for name in [*old.passed, *old.failed] if name not in new.ran()]
    if old.stopped_in is None and new.stopped_in is not None:
        out.append(f"the suite used to finish and now stops in: {new.stopped_in}")
    if old.checks is not None and new.checks is not None and new.checks < old.checks:
        out.append(f"the suite ran {new.checks} checks, down from {old.checks}")
    return out


def progress(old: Result, new: Result) -> list[str]:
    now_passing = set(new.passed)
    out = [f"now passes: {name}" for name in old.failed if name in now_passing]
    out += [f"now passes: {label(name, value)}"
            for name, before in old.failed.items() if name in new.failed
            for value in before if value not in new.failed[name]]
    added = new.ran() - old.ran()
    if added:
        failing = sum(name in new.failed for name in added)
        out.append(f"{len(added)} tests run that the baseline does not have ({failing} fail)")
    if old.stopped_in is not None and new.stopped_in is None:
        out.append("the suite now finishes")
    return out


def summary(result: Result) -> str:
    end = "finished" if result.stopped_in is None else f"fn64 stopped in {result.stopped_in!r}"
    failed_checks = sum(len(values) for values in result.failed.values())
    return f"{len(result.passed)} tests passed, {len(result.failed)} failed ({failed_checks} checks); {end}"


def load_baseline(path: Path, rom_sha: str) -> Result:
    doc = json.loads(path.read_text())
    if doc["rom_sha256"] != rom_sha:
        raise SuiteError(f"{path.name} is for ROM {doc['rom_sha256'][:12]}, the pin is {rom_sha[:12]}")
    return Result(doc["passed"], doc["failed"], doc["stopped_in"], doc["checks"])


def save_baseline(mode: Mode, rom_sha: str, result: Result) -> None:
    doc = {
        "_doc": "Hardware test suite results on fn64, by test name. Written by "
                f"scripts/hardware-suite.py{mode.flags} --write-baseline; do not edit by hand. "
                "`stopped_in` is the test during which fn64 stopped, null once the suite finishes.",
        "rom_sha256": rom_sha,
        "stopped_in": result.stopped_in,
        "checks": result.checks,
        "failed": result.failed,
        "passed": result.passed,
    }
    mode.baseline.write_text(json.dumps(doc, indent=1, ensure_ascii=True) + "\n")


def pinned_sha() -> str:
    found = re.search(r'(?m)^ROM_SHA256="([0-9a-f]{64})"$', FETCH.read_text())
    if found is None:
        raise SuiteError(f"no ROM_SHA256 in {FETCH.relative_to(ROOT)}")
    return found[1]


def build_probe() -> tuple[Path, Path]:
    """Build k10-probe; return the executable cargo reports and its target directory."""
    build = subprocess.run(
        ["cargo", "build", "--release", "--locked", "--message-format=json-render-diagnostics",
         "--manifest-path", str(PROBE_MANIFEST)], cwd=ROOT, stdout=subprocess.PIPE, text=True)
    if build.returncode != 0:
        raise SuiteError("k10-probe does not build")
    for line in build.stdout.splitlines():
        message = json.loads(line) if line.startswith("{") else {}
        if message.get("executable") and message.get("target", {}).get("name") == "fn64-k10-probe":
            probe = Path(message["executable"])
            return probe, probe.parent.parent
    raise SuiteError("cargo reported no k10-probe executable")


def run_suite(probe: Path, rom: Path, out: Path, mode: Mode) -> tuple[str, str]:
    """Run the ROM; return the text it printed and the probe's outcome ("crashed" on a host stop)."""
    out.mkdir(parents=True, exist_ok=True)
    text, record, log = out / "text.log", out / "record.json", out / "probe.log"
    for stale in (text, record):
        stale.unlink(missing_ok=True)
    with log.open("wb") as sink:
        done = subprocess.run(
            [str(probe), "--rom", str(rom), "--fields", str(FIELD_CAP), "--timeout-secs", str(HOST_LIMIT_SECS),
             "--record", str(record), "--debug-text", str(text), "--stop-after-text", END_TEXT,
             *mode.probe_args],
            stdout=sink, stderr=subprocess.STDOUT, env={**os.environ, "FN64_NO_AUDIO": "1"})
    if not text.is_file():
        raise SuiteError(f"the probe wrote no text; see {log}")
    printed = text.read_text(errors="replace")
    if done.returncode != 0:
        return printed, "crashed"
    return printed, json.loads(record.read_text())["outcome"]


def stop_reason(log: Path) -> str:
    lines = log.read_text(errors="replace").splitlines()
    for index, line in enumerate(lines):
        if " panicked at " in line:
            return " ".join(lines[index:index + 2])[:600]
    return "no panic in the probe log"


def check(result: Result, mode: Mode, rom_sha: str, write: bool, allow_regression: bool) -> int:
    baseline = mode.baseline
    print(f"{mode.name}: {summary(result)}")
    if not baseline.is_file():
        if not write:
            raise SuiteError(f"no baseline at {baseline.relative_to(ROOT)}; create it with --write-baseline")
        save_baseline(mode, rom_sha, result)
        print("baseline created")
        return 0
    old = load_baseline(baseline, rom_sha)
    worse, better = regressions(old, result), progress(old, result)
    for line in better:
        print(f"  progress: {line}")
    for line in worse:
        print(f"  REGRESSION: {line}", file=sys.stderr)
    if worse and not (write and allow_regression):
        print(f"hardware suite: {len(worse)} regressions against {baseline.relative_to(ROOT)}", file=sys.stderr)
        return 1
    if write:
        save_baseline(mode, rom_sha, result)
        print("baseline written")
    elif better:
        print(f"record the progress with scripts/hardware-suite.py{mode.flags} --write-baseline")
    return 0


def main(args: argparse.Namespace) -> int:
    rom_sha = pinned_sha()
    rom = args.rom
    if not rom.is_file():
        if os.environ.get("GITHUB_ACTIONS") == "true":
            print("::notice::hardware suite skipped: the ROM is not on a hosted runner")
            return 0
        if os.environ.get("FN64_HARDWARE_SUITE") == "skip":
            print("NOTICE: hardware suite SKIPPED by FN64_HARDWARE_SUITE=skip; the Studio gate still runs it",
                  file=sys.stderr)
            return 0
        raise SuiteError(f"no ROM at {rom}; fetch it with tools/ares/fetch-systemtest.sh {rom.parent}")
    if hashlib.sha256(rom.read_bytes()).hexdigest() != rom_sha:
        raise SuiteError(f"{rom} is not the pinned build")
    if args.probe is not None:
        probe, target = args.probe, ROOT / "target"
    else:
        probe, target = build_probe()
    mode = EXACT if args.exact_cache else PLAY
    out = args.out or target / mode.name
    text, outcome = run_suite(probe, rom, out, mode)
    if outcome == "timed_out" and not TOTALS.search(text):
        print(f"hardware suite: cut short after {HOST_LIMIT_SECS} s of host time; not a test result. "
              f"Run it again on a quieter machine. Logs: {out}", file=sys.stderr)
        return 3
    print(f"logs: {out}")
    if not STARTED.search(text):
        raise SuiteError(f"fn64 stopped before the first test: {stop_reason(out / 'probe.log')}")
    result = parse(text)
    if result.stopped_in is not None:
        reason = stop_reason(out / "probe.log") if outcome == "crashed" else f"probe outcome {outcome}"
        print(f"stopped in {result.stopped_in!r}: {reason}")
    return check(result, mode, rom_sha, args.write_baseline, args.allow_regression)


def self_test() -> None:
    head = "Running Startup...\nRunning Add...\nTest 'Add' with '(1, 2)' failed: a == b expected\n\n"
    twice = "Running Slt...\nRunning Slt...\nTest 'Slt' failed: a=[\n    1,\n] b=2\n\n"
    end = "\nn64-systemtest 3.0.0 (base=1)\nFinished in 1.00s. Base: Failed 2 of 9 tests (77% success rate)\n"
    full = parse(head + twice + end)
    assert full.passed == ["Startup", "Slt"] and full.stopped_in is None and full.checks == 9, full
    assert full.failed == {"Add": ["(1, 2)"], "Slt #2": [""]}, full.failed

    cut = parse(head + twice)
    assert cut.stopped_in == "Slt #2" and cut.failed == {"Add": ["(1, 2)"]}, "an unfinished test has no result"
    assert "Slt #2" not in cut.ran()

    repeated = parse("Running A...\nTest 'A' with '1' failed: x\n\nTest 'A' with '1' failed: x\n\nRunning B...\n")
    assert repeated.failed == {"A": ["1", "1 #2"]}, repeated.failed

    odd = parse("Running It's 'odd'...\nTest 'It's 'odd'' with 'v' failed: x\n\nRunning B...\n")
    assert odd.failed == {"It's 'odd'": ["v"]}, odd.failed

    for bad in ("", "boot text\n", "Test 'A' failed: x\n", "Running A...\nTest 'B' failed: x\n",
                head + twice + end.replace("Failed 2", "Failed 3"),
                "Running A...\nFinished in 1.00s. Base: 9 tests passed\n"):
        try:
            parse(bad)
        except SuiteError:
            continue
        raise AssertionError(f"accepted an untrustworthy log: {bad!r}")

    assert not regressions(full, full) and not progress(full, full)
    assert not regressions(cut, full), "getting further is not a regression"
    assert "the suite now finishes" in progress(cut, full)
    assert regressions(full, cut) == ["no longer runs: Slt #2", "the suite used to finish and now stops in: Slt #2"]
    broke = Result(["Slt"], {"Startup": [""], "Add": ["(1, 2)", "(3, 4)"], "Slt #2": [""]}, None, 9)
    assert regressions(full, broke) == ["newly failing: Startup", "newly failing: Add [(3, 4)]"]
    assert progress(broke, full) == ["now passes: Startup", "now passes: Add [(3, 4)]"]
    moved = Result(full.passed, {"Add": ["(3, 4)"], "Slt #2": [""]}, None, 9)
    assert regressions(full, moved) == ["newly failing: Add [(3, 4)]"], "a fixed value does not hide a broken one"
    assert regressions(full, Result(full.passed, full.failed, None, 8)) == ["the suite ran 8 checks, down from 9"]
    earlier = parse("Running Startup...\n")
    assert regressions(cut, earlier) == ["no longer runs: Startup", "no longer runs: Slt", "no longer runs: Add"]
    assert re.fullmatch(r"[0-9a-f]{64}", pinned_sha())
    for mode in (PLAY, EXACT):
        if mode.baseline.is_file():
            load_baseline(mode.baseline, pinned_sha())
    print("hardware-suite self-test ok")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Run the hardware test ROM and compare it with the baseline.")
    parser.add_argument("--package", action="append", default=[], metavar="CRATE")
    parser.add_argument("--exact-cache", action="store_true")
    parser.add_argument("--rom", type=Path, default=Path(os.environ.get("FN64_SYSTEMTEST_ROM", DEFAULT_ROM)))
    parser.add_argument("--probe", type=Path)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--write-baseline", action="store_true")
    parser.add_argument("--allow-regression", action="store_true")
    parser.add_argument("--self-test", action="store_true")
    options = parser.parse_args()
    if options.self_test:
        self_test()
        sys.exit(0)
    try:
        sys.exit(main(options))
    except SuiteError as error:
        print(f"hardware suite: {error}", file=sys.stderr)
        sys.exit(2)
