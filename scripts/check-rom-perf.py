#!/usr/bin/env python3
"""Per-ROM headless perf + sync + audio-underrun gate.

Grades a headless shell log (``worldtour-shell`` / ``fn64-shell``) against
per-field budgets so a perf, presentation-sync, or audio regression fails a
review immediately instead of being discovered by eye.

Two modes:

* ``--log PATH``  -- grade an existing headless shell log.
* ``--cmd "CMD"`` -- run the headless shell (one quoted string; stdout+stderr
  captured), grade the streamed window, and optionally run macOS
  ``sample <pid> 3 1`` at the first live regression
  (``--sample-on-regression``) to name the hot leaves. This script's own flags
  may follow the ``--cmd`` value; an unquoted command with stray flags fails
  loudly as an argparse error rather than being swallowed by the child.

Heartbeat grammar (exact, as emitted by the shells)::

    [worldtour-shell] heartbeat: vi_field #120 unique_presents=+30 (total #46) post_vi=640x237 (non-uniform, rgba_hash=b5f1f286d204d0a6); scanout=Some(1377216); vi_interval_ms[none] pump_ms[n=60 p50=9.7 p95=10.2 p99=10.3 max=11.3]; audio (DISABLED by FN64_NO_AUDIO ...): ai_buffers=0 samples=0 nonzero=0 backend_buffers=0 underrun_window=0/0 slots (0.00% STARVED); cumulative=0/0

Active-audio heartbeats carry ``audio: ... underrun_window=U/W slots (P% ...)``
and may carry ``vi_interval_ms[n=... p50=... ...]`` stats instead of ``none``.

Gates (all steady-state unless noted; steady-state means ``vi_field >
--warmup-fields``, and the run must contain at least one steady-state
heartbeat):

* ``--max-p95-ms``        any steady heartbeat whose ``pump_ms`` p95 exceeds
                          the budget fails. A steady heartbeat without pump
                          stats fails too -- that is an anomaly, not a pass.
* ``--max-underrun-pct``  any steady heartbeat whose audio underrun exceeds
                          the budget fails. The gate uses the exact raw
                          ``underrun_window=U/W`` ratio (W=0 reads 0.0%), not
                          the rounded printed percentage, so a single starved
                          slot can never round its way past a 0.0 budget.
                          A ``DISABLED`` audio note anywhere in the log fails
                          unless ``--allow-audio-disabled`` is given.
* ``--min-unique-presents`` the steady-state span must deliver at least this
                          many unique presents in total; ``+0`` across the
                          whole span means a frozen video.
* ``--expected-hash FIELD=HEX`` (repeatable) the named field's ``rgba_hash``
                          must be present and equal (case-insensitive); a
                          missing field, a missing hash, or drift all fail.

Absolute (not warmup-scoped) loud traps: zero heartbeats, any line that looks
like a heartbeat but does not parse, ``panicked at`` / ``fatal`` (excluding
``non-fatal``), the ``OVER-16.7ms`` over-budget marker, and any sync-bypass
marker. A ``--timeout``-ended run is graded over the collected window; a shell
that exits on its own with a nonzero status fails.

Run with ``--self-test`` to verify parsing, every gate, and the CLI exit
codes against deterministic synthetic logs. Exit code is 0 on PASS, 1 on any
regression (2 on usage errors, via argparse).
"""
from __future__ import annotations

import argparse
import dataclasses
import pathlib
import platform
import re
import shlex
import subprocess
import sys
import tempfile
import threading
import time

HEARTBEAT_MARKER = re.compile(r"^\[[^\]]+\]\s+heartbeat:")

HEARTBEAT = re.compile(
    r"^\[(?P<emitter>[^\]]+)\]\s+heartbeat:\s+"
    r"vi_field\s+#(?P<field>-?\d+)\s+"
    r"unique_presents=(?P<unique>[+-]?\d+)"
    r"(?:\s*\(total\s+#(?P<total>-?\d+)\))?\s+"
    r"post_vi=(?P<width>\d+)x(?P<height>\d+)"
    r"(?:\s+\((?P<post_detail>[^)]*)\))?\s*;\s*"
    r"scanout=(?:Some\((?P<scanout>\d+)\)|None)\s*;\s*"
    r"vi_interval_ms\[(?P<vi_interval>[^\]]*)\]\s+"
    r"pump_ms\[(?P<pump>[^\]]*)\]\s*;\s*"
    r"audio(?:\s+\((?P<audio_note>[^)]*)\))?:\s+"
    r"ai_buffers=(?P<ai_buffers>\d+)\s+"
    r"samples=(?P<samples>\d+)\s+"
    r"nonzero=(?P<nonzero>\d+)\s+"
    r"backend_buffers=(?P<backend_buffers>\d+)\s+"
    r"underrun_window=(?P<underruns>\d+)/(?P<underrun_slots>\d+)\s+"
    r"slots\s+\((?P<underrun_pct>[\d.]+)%\s*(?P<underrun_label>[^)]*)\)"
    r"(?:;\s*cumulative=(?P<cum_underruns>\d+)/(?P<cum_slots>\d+))?"
)

# Absolute loud traps, scanned on every line regardless of warmup.
PANIC_RE = re.compile(r"panicked at")
FATAL_RE = re.compile(r"(?i)(?<!non-)\bfatal\b")
# The shell's per-pump over-budget marker (60 fps budget). A named constant:
# extend the family here if the shell ever names other budgets.
OVER_BUDGET_RE = re.compile(r"OVER-16\.7ms")
SYNC_BYPASS_RE = re.compile(r"(?i)sync[-_ ]?bypass")

STATS_KV = re.compile(r"([a-z0-9_]+)=(-?\d+(?:\.\d+)?)")
STATS_SECTIONS = (
    "Sort by top of stack, same collapsed",
    "Sort by top of stack, highest aggregated sample count first:",
)
# Real macOS `sample` format: "        symbol  (in binary)        240"
SAMPLE_LEAF_DARWIN = re.compile(
    r"^\s+(.+?)\s+\(in\s+.*?\)\s+(\d+)\s*$"
)
# Legacy count-first format: "   1234 symbol (in binary) + 0x1234"
SAMPLE_LEAF_COUNT_FIRST = re.compile(
    r"^\s*(\d+)\s+(.+?)\s+\(in\s+.*?\)\s+\+\s+0x[0-9a-fA-F]+\s*$"
)

# Print at most this many failing fields per gate; the rest is a count.
FAILURE_LIST_CAP = 25


@dataclasses.dataclass
class Heartbeat:
    line_no: int
    field: int
    unique: int
    total: int | None
    width: int
    height: int
    rgba_hash: str | None
    scanout: int | None
    vi_interval: dict[str, float] | None
    pump: dict[str, float] | None
    audio_note: str | None
    ai_buffers: int
    samples: int
    nonzero: int
    backend_buffers: int
    underruns: int
    underrun_slots: int
    underrun_pct_printed: float
    cum_underruns: int | None
    cum_slots: int | None

    @property
    def audio_disabled(self) -> bool:
        return self.audio_note is not None and "disabled" in self.audio_note.lower()

    @property
    def underrun_pct(self) -> float:
        # Exact ratio; the shells print a rounded percentage for humans, and
        # a 0.0 budget must never be roundable past by a single starved slot.
        if self.underrun_slots == 0:
            return 0.0
        return 100.0 * self.underruns / self.underrun_slots


@dataclasses.dataclass
class Config:
    warmup_fields: int = 60
    max_p95_ms: float = 16.7
    max_underrun_pct: float = 0.0
    min_unique_presents: int = 1
    expected_hashes: list[tuple[int, str]] = dataclasses.field(default_factory=list)
    allow_audio_disabled: bool = False


@dataclasses.dataclass
class Report:
    source: str
    heartbeats: list[Heartbeat]
    steady: list[Heartbeat]
    failures: list[str]
    notes: list[str]
    sample_leaves: list[tuple[int, str]] | None = None
    timed_out: bool = False

    @property
    def verdict(self) -> str:
        return "PASS" if not self.failures else "FAIL"


def parse_stats(text: str) -> dict[str, float] | None:
    """Parse ``n=60 p50=9.7 ...`` stats; ``none`` reads as no stats."""
    if text.strip() == "none":
        return None
    return {match[0]: float(match[1]) for match in STATS_KV.findall(text)}


def parse_rgba_hash(post_detail: str | None) -> str | None:
    if post_detail is None:
        return None
    match = re.search(r"rgba_hash=([0-9a-fA-F]+)", post_detail)
    return match[1] if match else None


def build_heartbeat(line_no: int, line: str) -> Heartbeat | None:
    match = HEARTBEAT.match(line.rstrip("\r\n"))
    if match is None:
        return None
    return Heartbeat(
        line_no=line_no,
        field=int(match["field"]),
        unique=int(match["unique"]),
        total=int(match["total"]) if match["total"] is not None else None,
        width=int(match["width"]),
        height=int(match["height"]),
        rgba_hash=parse_rgba_hash(match["post_detail"]),
        scanout=int(match["scanout"]) if match["scanout"] is not None else None,
        vi_interval=parse_stats(match["vi_interval"]),
        pump=parse_stats(match["pump"]),
        audio_note=match["audio_note"],
        ai_buffers=int(match["ai_buffers"]),
        samples=int(match["samples"]),
        nonzero=int(match["nonzero"]),
        backend_buffers=int(match["backend_buffers"]),
        underruns=int(match["underruns"]),
        underrun_slots=int(match["underrun_slots"]),
        underrun_pct_printed=float(match["underrun_pct"]),
        cum_underruns=(
            int(match["cum_underruns"]) if match["cum_underruns"] is not None else None
        ),
        cum_slots=int(match["cum_slots"]) if match["cum_slots"] is not None else None,
    )


def _list_capped(values: list[str]) -> str:
    if len(values) <= FAILURE_LIST_CAP:
        return ", ".join(values)
    shown = ", ".join(values[:FAILURE_LIST_CAP])
    return f"{shown} (+{len(values) - FAILURE_LIST_CAP} more)"


def grade_log(source: str, text: str, config: Config) -> Report:
    """Grade a whole headless shell log; never stops at the first failure."""
    failures: list[str] = []
    notes: list[str] = []
    heartbeats: list[Heartbeat] = []

    for line_no, line in enumerate(text.splitlines(), 1):
        stripped = line.strip()
        heartbeat: Heartbeat | None = None
        if HEARTBEAT_MARKER.match(line):
            heartbeat = build_heartbeat(line_no, line)
            if heartbeat is None:
                failures.append(
                    f"line {line_no}: heartbeat line does not parse: {stripped[:160]}"
                )
            else:
                heartbeats.append(heartbeat)
        in_warmup_hb = heartbeat is not None and heartbeat.field <= config.warmup_fields
        if PANIC_RE.search(line):
            failures.append(f"line {line_no}: panic in shell log: {stripped[:160]}")
        elif FATAL_RE.search(line):
            failures.append(f"line {line_no}: fatal error in shell log: {stripped[:160]}")
        if OVER_BUDGET_RE.search(line) and not in_warmup_hb:
            failures.append(f"line {line_no}: over-budget marker OVER-16.7ms")
        if SYNC_BYPASS_RE.search(line):
            failures.append(f"line {line_no}: sync-bypass marker: {stripped[:160]}")

    if not heartbeats:
        failures.append(f"{source}: log contains zero heartbeats")

    steady = [hb for hb in heartbeats if hb.field > config.warmup_fields]
    if heartbeats and not steady:
        failures.append(
            f"{source}: no steady-state heartbeats (every vi_field <= "
            f"{config.warmup_fields}); extend the run or lower --warmup-fields"
        )

    p95_failures: list[str] = []
    underrun_failures: list[str] = []
    for hb in steady:
        if hb.pump is None or "p95" not in hb.pump:
            p95_failures.append(
                f"field #{hb.field}: steady-state heartbeat carries no pump_ms "
                "p95 stats"
            )
        elif hb.pump["p95"] > config.max_p95_ms:
            p95_failures.append(
                f"field #{hb.field}: pump_ms p95={hb.pump['p95']:g} exceeds "
                f"--max-p95-ms {config.max_p95_ms:g}"
            )
        pct = hb.underrun_pct
        if pct > config.max_underrun_pct:
            underrun_failures.append(
                f"field #{hb.field}: audio underrun {hb.underruns}/{hb.underrun_slots} "
                f"slots ({pct:.2f}%) exceeds --max-underrun-pct "
                f"{config.max_underrun_pct:g}"
            )
    failures.extend(p95_failures)
    failures.extend(underrun_failures)

    disabled_fields = [
        f"#{hb.field}" for hb in heartbeats if hb.audio_disabled
    ]
    if disabled_fields and not config.allow_audio_disabled:
        failures.append(
            "audio DISABLED by FN64_NO_AUDIO without --allow-audio-disabled "
            f"(fields: {_list_capped(disabled_fields)})"
        )

    unique_total = sum(hb.unique for hb in steady)
    if steady and unique_total < config.min_unique_presents:
        failures.append(
            f"steady-state span delivered {unique_total} unique presents "
            f"(need >= {config.min_unique_presents}); video may be frozen"
        )

    for expected_field, expected_hash in config.expected_hashes:
        occurrences = [hb for hb in heartbeats if hb.field == expected_field]
        if not occurrences:
            failures.append(
                f"expected rgba_hash for field #{expected_field} is not present "
                "in the log"
            )
            continue
        for hb in occurrences:
            if hb.rgba_hash is None:
                failures.append(
                    f"field #{expected_field}: heartbeat carries no rgba_hash "
                    f"(expected {expected_hash})"
                )
            elif hb.rgba_hash.lower() != expected_hash.lower():
                failures.append(
                    f"field #{expected_field}: rgba_hash={hb.rgba_hash} does not "
                    f"match expected {expected_hash}"
                )

    return Report(
        source=source,
        heartbeats=heartbeats,
        steady=steady,
        failures=failures,
        notes=notes,
    )


def format_report(report: Report, config: Config) -> str:
    lines = ["== per-ROM perf gate =="]
    lines.append(f"source:                {report.source}")
    lines.append(
        f"heartbeats:             {len(report.heartbeats)} parsed, "
        f"{len(report.steady)} steady-state (warmup: vi_field <= "
        f"{config.warmup_fields})"
    )
    if report.steady:
        fields = [hb.field for hb in report.steady]
        lines.append(
            f"fields checked:         vi_field {min(fields)}..{max(fields)} "
            f"({len(fields)} steady)"
        )
    else:
        lines.append("fields checked:         (none)")

    with_pump = [hb for hb in report.steady if hb.pump is not None]
    if with_pump:
        lines.append(
            f"worst steady p50:       {max(hb.pump['p50'] for hb in with_pump if 'p50' in hb.pump):g} ms"
            if any("p50" in hb.pump for hb in with_pump)
            else "worst steady p50:       (n/a)"
        )
        lines.append(
            f"worst steady p95:       {max(hb.pump['p95'] for hb in with_pump if 'p95' in hb.pump):g} ms"
            if any("p95" in hb.pump for hb in with_pump)
            else "worst steady p95:       (n/a)"
        )
        lines.append(
            f"worst steady max:       {max(hb.pump['max'] for hb in with_pump if 'max' in hb.pump):g} ms"
            if any("max" in hb.pump for hb in with_pump)
            else "worst steady max:       (n/a)"
        )
    else:
        lines.append("worst steady p50:       (n/a)")
        lines.append("worst steady p95:       (n/a)")
        lines.append("worst steady max:       (n/a)")

    if report.steady:
        worst = max(report.steady, key=lambda hb: hb.underrun_pct)
        audio = "DISABLED (not allowed)" if any(
            hb.audio_disabled and not config.allow_audio_disabled for hb in report.heartbeats
        ) else ("DISABLED (allowed)" if any(hb.audio_disabled for hb in report.heartbeats) else "active")
        lines.append(
            f"worst underrun:         {worst.underrun_pct:.2f}% "
            f"({worst.underruns}/{worst.underrun_slots} slots, field #{worst.field})"
        )
        lines.append(f"audio:                 {audio}")
        lines.append(
            f"unique presents:        {sum(hb.unique for hb in report.steady)} "
            f"across steady span (min {config.min_unique_presents})"
        )
    else:
        lines.append("worst underrun:         (n/a)")
        lines.append("audio:                 (n/a)")
        lines.append("unique presents:        (n/a)")

    if config.expected_hashes:
        matched = sum(
            1
            for field, expected in config.expected_hashes
            if any(
                hb.field == field and hb.rgba_hash is not None
                and hb.rgba_hash.lower() == expected.lower()
                for hb in report.heartbeats
            )
        )
        lines.append(
            f"expected hashes:        {matched}/{len(config.expected_hashes)} matched"
        )
    if report.timed_out:
        lines.append("note:                  run ended by --timeout; graded the collected window")
    for note in report.notes:
        lines.append(f"note:                  {note}")
    if report.sample_leaves is not None:
        lines.append("sampling (top-10 leaves at first regression):")
        for count, symbol in report.sample_leaves:
            lines.append(f"    {count:>7}  {symbol}")

    lines.append(f"verdict:               {report.verdict}")
    for failure in report.failures:
        lines.append(f"  - {failure}")
    return "\n".join(lines)


def live_regression(line: str, config: Config) -> bool:
    """Best-effort live trigger for --sample-on-regression (never the verdict).

    The verdict always comes from grade_log over the full window; this only
    decides when to profile the still-running process.
    """
    if (
        SYNC_BYPASS_RE.search(line)
        or PANIC_RE.search(line)
        or FATAL_RE.search(line)
    ):
        return True
    heartbeat = build_heartbeat(0, line)
    if heartbeat is not None:
        if heartbeat.field <= config.warmup_fields:
            return False
        if OVER_BUDGET_RE.search(line):
            return True
    else:
        if OVER_BUDGET_RE.search(line):
            return True
        return False
    if heartbeat.pump is None or "p95" not in heartbeat.pump:
        return True
    if heartbeat.pump["p95"] > config.max_p95_ms:
        return True
    if heartbeat.underrun_pct > config.max_underrun_pct:
        return True
    for field, expected in config.expected_hashes:
        if heartbeat.field == field and (heartbeat.rgba_hash or "").lower() != expected.lower():
            return True
    return False


def sample_leaf_summary(text: str, top: int = 10) -> list[tuple[int, str]] | None:
    """Parse the top-of-stack leaf section of macOS `sample` output."""
    lines = text.splitlines()
    try:
        start = next(
            index
            for index, line in enumerate(lines)
            if any(line.strip().startswith(prefix) for prefix in STATS_SECTIONS)
        )
    except StopIteration:
        return None
    leaves: list[tuple[int, str]] = []
    for line in lines[start + 1 :]:
        stripped = line.strip()
        if not stripped:
            continue
        darwin = SAMPLE_LEAF_DARWIN.match(line)
        if darwin is not None:
            leaves.append((int(darwin[2]), darwin[1].strip()))
        else:
            legacy = SAMPLE_LEAF_COUNT_FIRST.match(line)
            if legacy is None:
                break
            leaves.append((int(legacy[1]), legacy[2].strip()))
        if len(leaves) == top:
            break
    return leaves or None


def run_sample(pid: int) -> tuple[list[tuple[int, str]] | None, str]:
    """Run `sample <pid> 3 1` and summarize; diagnostics never fail the gate."""
    if platform.system() != "Darwin":
        return None, "sampling skipped (macOS `sample` unavailable on this platform)"
    try:
        completed = subprocess.run(
            ["sample", str(pid), "3", "1"],
            capture_output=True,
            text=True,
            timeout=60,
        )
    except (OSError, subprocess.SubprocessError) as error:
        return None, f"sampling failed: {error}"
    leaves = sample_leaf_summary(completed.stdout)
    if leaves is None:
        return None, "sampling produced no parseable top-of-stack section"
    return leaves, "sampled at first regression"


def run_cmd(args: argparse.Namespace, config: Config) -> int:
    try:
        command = shlex.split(args.cmd)
    except ValueError as error:
        print(f"check-rom-perf: cannot split --cmd {args.cmd!r}: {error}", file=sys.stderr)
        return 2
    if not command:
        print("check-rom-perf: --cmd was given an empty command", file=sys.stderr)
        return 2
    try:
        process = subprocess.Popen(
            command,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
            bufsize=1,
        )
    except OSError as error:
        print(f"check-rom-perf: cannot launch {command[0]!r}: {error}", file=sys.stderr)
        return 2
    state = {"timed_out": False}
    if args.timeout is not None:

        def watchdog() -> None:
            time.sleep(args.timeout)
            if process.poll() is None:
                state["timed_out"] = True
                process.terminate()

        threading.Thread(target=watchdog, daemon=True).start()

    lines: list[str] = []
    sample_leaves: list[tuple[int, str]] | None = None
    sample_note: str | None = None
    assert process.stdout is not None
    for line in process.stdout:
        lines.append(line)
        if (
            args.sample_on_regression
            and sample_leaves is None
            and sample_note is None
            and live_regression(line, config)
        ):
            if process.poll() is not None:
                sample_note = "process already exited; sampling skipped"
            else:
                sample_leaves, sample_note = run_sample(process.pid)
    if state["timed_out"]:
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
    else:
        process.wait()

    text = "".join(lines)
    report = grade_log(args.cmd, text, config)
    report.timed_out = state["timed_out"]
    if not state["timed_out"] and process.returncode != 0:
        report.failures.append(
            f"headless shell exited with status {process.returncode}"
        )
    if sample_note is not None:
        report.notes.append(sample_note)
    report.sample_leaves = sample_leaves
    print(format_report(report, config))
    return 0 if not report.failures else 1


def parse_expected_hash(value: str) -> tuple[int, str]:
    field, separator, digest = value.partition("=")
    if not separator or not re.fullmatch(r"[0-9a-fA-F]+", digest):
        raise argparse.ArgumentTypeError(
            f"expected --expected-hash FIELD=HEX, got {value!r}"
        )
    try:
        return int(field), digest
    except ValueError:
        raise argparse.ArgumentTypeError(
            f"--expected-hash FIELD must be an integer, got {field!r}"
        )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="run deterministic self-test cases and exit",
    )
    parser.add_argument("--log", type=pathlib.Path, help="grade an existing headless shell log")
    parser.add_argument(
        "--cmd",
        default=None,
        metavar="CMD",
        help=(
            "run this headless shell command (one quoted string; this script's "
            "own flags may follow it) and grade the streamed window"
        ),
    )
    parser.add_argument(
        "--warmup-fields",
        type=int,
        default=60,
        help="ignore vi_field <= this cold-boot window for steady-state gates (default: 60)",
    )
    parser.add_argument(
        "--max-p95-ms",
        type=float,
        default=16.7,
        help="fail when any steady-state pump_ms p95 exceeds this (default: 16.7)",
    )
    parser.add_argument(
        "--max-underrun-pct",
        type=float,
        default=0.0,
        help="fail when any steady-state audio underrun exceeds this percent (default: 0.0)",
    )
    parser.add_argument(
        "--min-unique-presents",
        type=int,
        default=1,
        help="minimum unique presents the steady-state span must deliver (default: 1)",
    )
    parser.add_argument(
        "--expected-hash",
        type=parse_expected_hash,
        action="append",
        default=[],
        metavar="FIELD=HEX",
        help="require this field's rgba_hash (repeatable)",
    )
    parser.add_argument(
        "--allow-audio-disabled",
        action="store_true",
        help="permit FN64_NO_AUDIO heartbeats instead of failing",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=None,
        metavar="SECONDS",
        help="with --cmd: stop the run after this many seconds and grade the window",
    )
    parser.add_argument(
        "--sample-on-regression",
        action="store_true",
        help="with --cmd: run macOS `sample <pid> 3 1` at the first live regression",
    )
    return parser


# --------------------------------------------------------------------------
# Self-test
# --------------------------------------------------------------------------

# The exact heartbeat from the gate contract, kept as a fixed fixture: the
# parser must read every field of the shell's real emission shape.
SPEC_HEARTBEAT = (
    "[worldtour-shell] heartbeat: vi_field #120 unique_presents=+30 (total #46) "
    "post_vi=640x237 (non-uniform, rgba_hash=b5f1f286d204d0a6); "
    "scanout=Some(1377216); vi_interval_ms[none] "
    "pump_ms[n=60 p50=9.7 p95=10.2 p99=10.3 max=11.3]; "
    "audio (DISABLED by FN64_NO_AUDIO diagnostic): ai_buffers=0 samples=0 "
    "nonzero=0 backend_buffers=0 underrun_window=0/0 slots (0.00% STARVED); "
    "cumulative=0/0"
)


def heartbeat_line(
    field: int,
    *,
    unique: int = 30,
    total: int | None = 46,
    rgba_hash: str | None = "b5f1f286d204d0a6",
    scanout: int | None = 1377216,
    vi_interval: str = "none",
    pump: str = "n=60 p50=9.7 p95=10.2 p99=10.3 max=11.3",
    audio: str = "active",
    underruns: int = 0,
    underrun_slots: int = 0,
    underrun_pct: str = "0.00",
    underrun_label: str = "STARVED",
    ai_buffers: int = 0,
    samples: int = 0,
    nonzero: int = 0,
    backend_buffers: int = 0,
    cum_underruns: int = 0,
    cum_slots: int = 0,
    emitter: str = "worldtour-shell",
) -> str:
    post_detail = f"non-uniform, rgba_hash={rgba_hash}" if rgba_hash is not None else "non-uniform"
    scanout_text = f"Some({scanout})" if scanout is not None else "None"
    if audio == "disabled":
        audio_text = (
            "audio (DISABLED by FN64_NO_AUDIO diagnostic): "
            "ai_buffers=0 samples=0 nonzero=0 backend_buffers=0 "
            "underrun_window=0/0 slots (0.00% STARVED)"
        )
    else:
        audio_text = (
            f"audio: ai_buffers={ai_buffers} samples={samples} nonzero={nonzero} "
            f"backend_buffers={backend_buffers} "
            f"underrun_window={underruns}/{underrun_slots} slots "
            f"({underrun_pct}% {underrun_label})"
        )
    total_text = f" (total #{total})" if total is not None else ""
    unique_sign = "+" if unique >= 0 else ""
    return (
        f"[{emitter}] heartbeat: vi_field #{field} unique_presents={unique_sign}{unique}"
        f"{total_text} post_vi=640x237 ({post_detail}); scanout={scanout_text}; "
        f"vi_interval_ms[{vi_interval}] pump_ms[{pump}]; {audio_text}; "
        f"cumulative={cum_underruns}/{cum_slots}"
    )


def graded_log(fields: range | list[int], line_for) -> str:
    return "\n".join(line_for(field) for field in fields) + "\n"


def steady_log(
    *,
    p95: float = 10.2,
    pump: str | None = None,
    warmup_steady_from: int = 61,
    count: int = 5,
    **line_kwargs,
) -> str:
    def line_for(field: int) -> str:
        return heartbeat_line(
            field,
            pump=pump
            if pump is not None
            else f"n=60 p50={p95 / 2:.1f} p95={p95} p99={p95 + 0.1} max={p95 + 0.5}",
            **line_kwargs,
        )

    return graded_log(range(warmup_steady_from, warmup_steady_from + count), line_for)


def expect(condition: bool, message: str) -> None:
    if not condition:
        raise AssertionError(message)


def case_spec_heartbeat_parses() -> None:
    heartbeat = build_heartbeat(1, SPEC_HEARTBEAT)
    expect(heartbeat is not None, "spec heartbeat did not parse")
    assert heartbeat is not None
    expect(heartbeat.field == 120, f"field={heartbeat.field}")
    expect(heartbeat.unique == 30, f"unique={heartbeat.unique}")
    expect(heartbeat.total == 46, f"total={heartbeat.total}")
    expect(heartbeat.width == 640 and heartbeat.height == 237, "post_vi geometry")
    expect(heartbeat.rgba_hash == "b5f1f286d204d0a6", f"hash={heartbeat.rgba_hash}")
    expect(heartbeat.scanout == 1377216, f"scanout={heartbeat.scanout}")
    expect(heartbeat.vi_interval is None, "vi_interval should be none")
    assert heartbeat.pump is not None
    expect(heartbeat.pump["n"] == 60, f"pump n={heartbeat.pump}")
    expect(heartbeat.pump["p50"] == 9.7, f"p50={heartbeat.pump['p50']}")
    expect(heartbeat.pump["p95"] == 10.2, f"p95={heartbeat.pump['p95']}")
    expect(heartbeat.pump["p99"] == 10.3, f"p99={heartbeat.pump['p99']}")
    expect(heartbeat.pump["max"] == 11.3, f"max={heartbeat.pump['max']}")
    expect(heartbeat.audio_disabled, "audio should read DISABLED")
    expect(heartbeat.underruns == 0 and heartbeat.underrun_slots == 0, "underrun counts")
    expect(heartbeat.cum_underruns == 0 and heartbeat.cum_slots == 0, "cumulative")


def case_active_audio_variant_parses() -> None:
    line = heartbeat_line(
        121,
        emitter="fn64-shell",
        vi_interval="n=60 p50=16.6 p95=16.8 p99=17.1 max=18.2",
        audio="active",
        ai_buffers=64,
        samples=57600,
        nonzero=57600,
        backend_buffers=2,
        underruns=2,
        underrun_slots=60,
        underrun_pct="3.33",
        cum_underruns=2,
        cum_slots=120,
    )
    heartbeat = build_heartbeat(1, line)
    expect(heartbeat is not None, "active-audio heartbeat did not parse")
    assert heartbeat is not None
    expect(not heartbeat.audio_disabled, "active audio must not read DISABLED")
    assert heartbeat.vi_interval is not None
    expect(heartbeat.vi_interval["p95"] == 16.8, f"vi_interval p95={heartbeat.vi_interval}")
    expect(heartbeat.underruns == 2 and heartbeat.underrun_slots == 60, "underrun counts")
    expect(abs(heartbeat.underrun_pct - 100.0 * 2 / 60) < 1e-9, f"pct={heartbeat.underrun_pct}")
    expect(heartbeat.cum_underruns == 2 and heartbeat.cum_slots == 120, "cumulative")


def case_optional_total_and_cumulative_parse() -> None:
    line = heartbeat_line(122, total=None)
    line = line.replace("; cumulative=0/0", "")
    heartbeat = build_heartbeat(1, line)
    expect(heartbeat is not None, "heartbeat without total/cumulative did not parse")
    assert heartbeat is not None
    expect(heartbeat.total is None, f"total={heartbeat.total}")
    expect(heartbeat.cum_underruns is None, f"cum={heartbeat.cum_underruns}")


def case_steady_p95_pass() -> None:
    config = Config()
    report = grade_log("<synthetic>", steady_log(p95=10.2), config)
    expect(not report.failures, f"unexpected failures: {report.failures}")
    expect(len(report.steady) == 5, f"steady={len(report.steady)}")


def case_steady_p95_fail() -> None:
    config = Config()
    report = grade_log("<synthetic>", steady_log(p95=17.0), config)
    expect(bool(report.failures), "p95=17.0 must fail the 16.7 budget")
    expect(
        any("field #61" in failure and "p95=17" in failure for failure in report.failures),
        f"failure must name the exact field: {report.failures}",
    )


def case_warmup_exempt() -> None:
    config = Config()
    text = graded_log(
        range(1, 61),
        lambda field: heartbeat_line(
            field, pump="n=60 p50=80.0 p95=99.0 p99=99.5 max=120.0 OVER-16.7ms"
        ),
    ) + steady_log(p95=10.2)
    report = grade_log("<synthetic>", text, config)
    expect(
        not report.failures,
        f"warmup p95 and OVER-16.7ms must be exempt and the rest is clean: {report.failures}",
    )
    expect(len(report.steady) == 5, f"steady={len(report.steady)}")


def case_underrun_fail_and_gate() -> None:
    log = steady_log(
        audio="active",
        ai_buffers=64,
        samples=57600,
        nonzero=57600,
        backend_buffers=2,
        underruns=2,
        underrun_slots=60,
        underrun_pct="3.33",
    )
    report = grade_log("<synthetic>", log, Config())
    expect(
        any("underrun 2/60" in failure for failure in report.failures),
        f"2/60 underrun must fail a 0.0 budget: {report.failures}",
    )
    raised = Config(max_underrun_pct=5.0)
    report = grade_log("<synthetic>", log, raised)
    expect(not report.failures, f"3.33% must pass a 5.0 budget: {report.failures}")


def case_audio_disabled_gate() -> None:
    log = steady_log(audio="disabled")
    report = grade_log("<synthetic>", log, Config())
    expect(
        any("DISABLED" in failure for failure in report.failures),
        f"DISABLED audio must fail without the flag: {report.failures}",
    )
    allowed = Config(allow_audio_disabled=True)
    report = grade_log("<synthetic>", log, allowed)
    expect(not report.failures, f"DISABLED audio must pass with the flag: {report.failures}")


def case_expected_hash() -> None:
    good = Config(expected_hashes=[(61, "b5f1f286d204d0a6")])
    report = grade_log("<synthetic>", steady_log(p95=10.2), good)
    expect(not report.failures, f"matching hash must pass: {report.failures}")

    drifted = Config(expected_hashes=[(61, "13c65b1784947bb3")])
    report = grade_log("<synthetic>", steady_log(p95=10.2), drifted)
    expect(
        any("does not match expected" in failure for failure in report.failures),
        f"hash drift must fail: {report.failures}",
    )

    absent = Config(expected_hashes=[(999, "b5f1f286d204d0a6")])
    report = grade_log("<synthetic>", steady_log(p95=10.2), absent)
    expect(
        any("not present" in failure for failure in report.failures),
        f"missing expected field must fail: {report.failures}",
    )

    no_hash = Config(expected_hashes=[(61, "b5f1f286d204d0a6")])
    report = grade_log(
        "<synthetic>", steady_log(p95=10.2, rgba_hash=None), no_hash
    )
    expect(
        any("carries no rgba_hash" in failure for failure in report.failures),
        f"missing hash must fail: {report.failures}",
    )


def case_frozen_video() -> None:
    frozen = steady_log(unique=0)
    report = grade_log("<synthetic>", frozen, Config())
    expect(
        any("unique presents" in failure for failure in report.failures),
        f"+0 across the span must fail: {report.failures}",
    )
    moving = steady_log(unique=30)
    report = grade_log("<synthetic>", moving, Config())
    expect(not report.failures, f"moving video must pass: {report.failures}")
    # 5 steady fields x 30 = 150: the span total (not a per-field value) is
    # what --min-unique-presents gates.
    strict = Config(min_unique_presents=151)
    report = grade_log("<synthetic>", moving, strict)
    expect(
        any("unique presents" in failure for failure in report.failures),
        f"span total 150 < min 151 must fail: {report.failures}",
    )


def case_over_budget_and_bypass_tokens() -> None:
    log = steady_log(p95=10.2) + "[worldtour-shell] pump took OVER-16.7ms this field\n"
    report = grade_log("<synthetic>", log, Config())
    expect(
        any("OVER-16.7ms" in failure for failure in report.failures),
        f"OVER-16.7ms marker must fail: {report.failures}",
    )
    log = steady_log(p95=10.2) + "[worldtour-shell] sync_bypass detected around swap 90\n"
    report = grade_log("<synthetic>", log, Config())
    expect(
        any("sync-bypass" in failure for failure in report.failures),
        f"sync-bypass marker must fail: {report.failures}",
    )


def case_panic_and_fatal() -> None:
    log = steady_log(p95=10.2) + "thread '<unnamed>' panicked at src/shell.rs:1:1\n"
    report = grade_log("<synthetic>", log, Config())
    expect(
        any("panic" in failure for failure in report.failures),
        f"panic must fail: {report.failures}",
    )
    log = steady_log(p95=10.2) + "[worldtour-shell] fatal: cannot open display\n"
    report = grade_log("<synthetic>", log, Config())
    expect(
        any("fatal" in failure for failure in report.failures),
        f"fatal must fail: {report.failures}",
    )
    log = steady_log(p95=10.2) + "[worldtour-shell] non-fatal hiccup retained\n"
    report = grade_log("<synthetic>", log, Config())
    expect(not report.failures, f"non-fatal must not trip the fatal trap: {report.failures}")


def case_zero_and_warmup_only_heartbeats() -> None:
    report = grade_log("<synthetic>", "no heartbeats here at all\n", Config())
    expect(
        any("zero heartbeats" in failure for failure in report.failures),
        f"zero heartbeats must fail: {report.failures}",
    )
    text = graded_log(
        range(1, 61),
        lambda field: heartbeat_line(field),
    )
    report = grade_log("<synthetic>", text, Config())
    expect(
        any("no steady-state heartbeats" in failure for failure in report.failures),
        f"warmup-only log must fail: {report.failures}",
    )


def case_unparseable_heartbeat_is_loud() -> None:
    broken = "[worldtour-shell] heartbeat: vi_field #61 unique_presents=+30 corrupted\n"
    report = grade_log("<synthetic>", steady_log(p95=10.2) + broken, Config())
    expect(
        any("does not parse" in failure for failure in report.failures),
        f"unparseable heartbeat must fail loudly, not be skipped: {report.failures}",
    )


def case_steady_without_pump_stats_is_loud() -> None:
    log = steady_log(pump="none")
    report = grade_log("<synthetic>", log, Config())
    expect(
        any("no pump_ms" in failure for failure in report.failures),
        f"steady heartbeat without pump stats must fail: {report.failures}",
    )


def case_worst_stats_aggregation() -> None:
    text = (
        heartbeat_line(61, pump="n=60 p50=5.0 p95=8.0 p99=9.0 max=10.0")
        + "\n"
        + heartbeat_line(62, pump="n=60 p50=7.0 p95=12.5 p99=13.0 max=11.0")
        + "\n"
        + heartbeat_line(63, pump="n=60 p50=6.0 p95=9.0 p99=14.0 max=15.0")
        + "\n"
    )
    report = grade_log("<synthetic>", text, Config())
    expect(not report.failures, f"clean log should pass: {report.failures}")
    output = format_report(report, Config())
    expect("worst steady p50:       7 ms" in output, f"worst p50 wrong:\n{output}")
    expect("worst steady p95:       12.5 ms" in output, f"worst p95 wrong:\n{output}")
    expect("worst steady max:       15 ms" in output, f"worst max wrong:\n{output}")


def case_sample_leaf_summary() -> None:
    darwin_text = (
        "Analysis of sampling worldtour-shell (pid 4321) every 1 millisecond\n"
        "Sort by top of stack, same collapsed (when >= 5):\n"
        "        _platform_memmove  (in libsystem_platform.dylib)        240\n"
        "        fn64_render::swap  (in worldtour-shell)        123\n"
        "\n"
        "Binary Images:\n"
    )
    leaves = sample_leaf_summary(darwin_text)
    expect(
        leaves == [(240, "_platform_memmove"), (123, "fn64_render::swap")],
        f"darwin leaves={leaves}",
    )

    legacy_text = (
        "Analysis of sampling fn64-shell (pid 4321) every 1 milliseconds\n"
        "Process:         fn64-shell [4321]\n"
        "\n"
        + STATS_SECTIONS[1]
        + "\n"
        "\n"
        "   1234 fn64_render::swap (in /usr/local/lib/libfn64.dylib) + 0x1234\n"
        "    567 core::slice::iter (in /usr/local/lib/libfn64.dylib) + 0x56\n"
        "    123 small_leaf (in /usr/local/lib/libfn64.dylib) + 0x78\n"
        "\n"
        "Total number in stack (recursive, includes parent calls)\n"
        "   1400 ...\n"
    )
    leaves = sample_leaf_summary(legacy_text)
    expect(leaves is not None, "leaf section must parse")
    expect(
        leaves == [(1234, "fn64_render::swap"), (567, "core::slice::iter"), (123, "small_leaf")],
        f"leaves={leaves}",
    )
    expect(sample_leaf_summary("no section here") is None, "missing section reads None")


def case_cli_exit_codes() -> None:
    script = pathlib.Path(__file__).resolve()
    with tempfile.TemporaryDirectory() as directory:
        passing = pathlib.Path(directory) / "pass.log"
        passing.write_text(steady_log(p95=10.2))
        code = subprocess.run(
            [sys.executable, str(script), "--log", str(passing)],
            capture_output=True,
            text=True,
        ).returncode
        expect(code == 0, f"passing log must exit 0, got {code}")

        failing = pathlib.Path(directory) / "fail.log"
        failing.write_text(steady_log(p95=17.0))
        code = subprocess.run(
            [sys.executable, str(script), "--log", str(failing)],
            capture_output=True,
            text=True,
        ).returncode
        expect(code == 1, f"regressing log must exit 1, got {code}")

        code = subprocess.run(
            [sys.executable, str(script), "--log", str(passing), "--expected-hash", "nothex"],
            capture_output=True,
            text=True,
        ).returncode
        expect(code == 2, f"malformed --expected-hash must exit 2, got {code}")


SELF_TEST_CASES = [
    ("spec heartbeat parses field-for-field", case_spec_heartbeat_parses),
    ("active-audio heartbeat variant parses", case_active_audio_variant_parses),
    ("optional total/cumulative parse", case_optional_total_and_cumulative_parse),
    ("steady p95 within budget passes", case_steady_p95_pass),
    ("steady p95 over budget fails with exact field", case_steady_p95_fail),
    ("warmup fields are exempt from steady gates", case_warmup_exempt),
    ("audio underrun fails 0.0 budget and passes a raised gate", case_underrun_fail_and_gate),
    ("disabled audio gated by --allow-audio-disabled", case_audio_disabled_gate),
    ("expected rgba_hash match/drift/absence", case_expected_hash),
    ("frozen-video span fails min-unique-presents", case_frozen_video),
    ("OVER-16.7ms and sync-bypass markers fail", case_over_budget_and_bypass_tokens),
    ("panic and fatal lines fail; non-fatal does not", case_panic_and_fatal),
    ("zero heartbeats and warmup-only logs fail", case_zero_and_warmup_only_heartbeats),
    ("unparseable heartbeat line is loud, never skipped", case_unparseable_heartbeat_is_loud),
    ("steady heartbeat without pump stats is loud", case_steady_without_pump_stats_is_loud),
    ("worst steady stats aggregate across fields", case_worst_stats_aggregation),
    ("sample top-of-stack leaf summary parses", case_sample_leaf_summary),
    ("CLI exit codes 0/1/2", case_cli_exit_codes),
]


def self_test() -> int:
    failed = 0
    for label, case in SELF_TEST_CASES:
        try:
            case()
        except Exception as error:  # noqa: BLE001 - self-test must report, not crash
            failed += 1
            print(f"SELF-TEST FAIL: {label}: {error}", file=sys.stderr)
        else:
            print(f"SELF-TEST ok: {label}")
    if failed:
        print(f"{failed} self-test case(s) failed", file=sys.stderr)
        return 1
    print(f"per-ROM perf gate self-test: {len(SELF_TEST_CASES)} cases passed")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.self_test:
        return self_test()
    if (args.log is None) == (args.cmd is None):
        parser.error("exactly one of --log or --cmd is required")
    if args.timeout is not None and args.cmd is None:
        parser.error("--timeout requires --cmd")
    if args.sample_on_regression and args.cmd is None:
        parser.error("--sample-on-regression requires --cmd")
    if args.warmup_fields < 0:
        parser.error("--warmup-fields must be >= 0")

    config = Config(
        warmup_fields=args.warmup_fields,
        max_p95_ms=args.max_p95_ms,
        max_underrun_pct=args.max_underrun_pct,
        min_unique_presents=args.min_unique_presents,
        expected_hashes=list(args.expected_hash),
        allow_audio_disabled=args.allow_audio_disabled,
    )
    if args.log is not None:
        try:
            text = args.log.read_text(encoding="utf-8", errors="replace")
        except OSError as error:
            print(f"check-rom-perf: cannot read {args.log}: {error}", file=sys.stderr)
            return 2
        report = grade_log(str(args.log), text, config)
        print(format_report(report, config))
        return 0 if not report.failures else 1
    return run_cmd(args, config)


if __name__ == "__main__":
    raise SystemExit(main())