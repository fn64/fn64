#!/usr/bin/env python3
"""Flag event rates that leave their documented hardware range.

Reads `docs/timing-invariants.toml` and one or more probe output directories,
each holding a `diag-census.json` (`fn64-stage-d --diag-census`; its `timing`
section) and, optionally, the probe's `run.json` for the ROM digest. Prints one verdict line
per (ROM, invariant) that fails, and with `--jsonl` writes every verdict as a
row a corpus ledger can ingest. ROMs are named only by a 12-character SHA-256
prefix of the ROM file as it is on disk, the key the corpus index uses.

Exit status: 0 when nothing fails, 1 when an invariant fails, 2 on bad input.

    scripts/check-timing-invariants.py RUN_DIR [RUN_DIR ...] [--jsonl OUT]
    scripts/check-timing-invariants.py --self-test
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
INVARIANTS = ROOT / "docs" / "timing-invariants.toml"
CENSUS_SCHEMA = "fn64.timing-census.v1"
INVARIANTS_SCHEMA = "fn64.timing-invariants.v1"


@dataclass
class Second:
    """One emulated second of census counts."""

    index: int
    counts: dict[str, int]
    spans: dict[str, tuple[int, int, int, int]]
    ai_programmed_cycles: int
    pi_bytes: int
    master_hz: int
    previous: "Second | None"
    next: "Second | None" = None
    vi_seen: bool = False
    vi_event_seen: bool = False
    compare_armed: bool = True

    def c(self, name: str) -> int:
        return self.counts[name]

    def span_mean_us(self, name: str) -> float | None:
        count, total, _, _ = self.spans.get(name, (0, 0, 0, 0))
        return None if count == 0 else total / count / (self.master_hz / 1e6)


def _ratio(num: float, den: float) -> float | None:
    return None if den == 0 else num / den


def _vi_manager_divisor_error(s: Second) -> float | None:
    sent = s.c("deliver_vi_manager") + s.c("deliver_vi_manager_full")
    fields = s.c("vi_interrupt")
    if sent == 0 or fields == 0:
        return None
    divisor = max(1, round(fields / sent))
    return abs(fields / divisor - sent) / sent


def _span_ms(s: Second, name: str, field: int) -> float | None:
    span = s.spans.get(name)
    if span is None or span[0] == 0:
        return None
    return span[field] / s.master_hz * 1e3


def _pi_mbytes_per_s(s: Second) -> float | None:
    count, total, _, _ = s.spans["pi_dma"]
    if count == 0 or total == 0:
        return math.inf if count else None
    return s.pi_bytes / (total / s.master_hz) / 1e6


_DROP_SOURCES = ("si", "pi", "sp", "dp")

METRICS = {
    "vi_interrupts": lambda s: s.c("vi_interrupt"),
    "vi_event_delivery_per_interrupt": lambda s: _ratio(
        s.c("deliver_os_event_vi") + s.c("deliver_os_event_vi_full"), s.c("vi_interrupt")
    ),
    "vi_manager_divisor_error": _vi_manager_divisor_error,
    "si_read_fresh_fraction": lambda s: _ratio(
        s.c("si_read_fresh"), s.c("si_read_fresh") + s.c("si_read_stale")
    ),
    "si_read_mean_us": lambda s: s.span_mean_us("si_dma_read"),
    "ai_programmed_seconds_per_second": lambda s: s.ai_programmed_cycles / s.master_hz,
    "ai_fifo_drains": lambda s: s.c("ai_fifo_drained"),
    "ai_interrupts_per_dma_start": lambda s: _ratio(
        s.c("deliver_os_event_ai") + s.c("deliver_os_event_ai_full"), s.c("ai_dma_started")
    ),
    "pi_mbytes_per_s": _pi_mbytes_per_s,
    "rcp_task_mean_us": lambda s: s.span_mean_us("rcp_task"),
    "rdp_tail_mean_us": lambda s: s.span_mean_us("rdp_tail"),
    "vi_field_min_ms": lambda s: _span_ms(s, "vi_field", 2),
    "vi_field_max_ms": lambda s: _span_ms(s, "vi_field", 3),
    "os_event_drop_fraction": lambda s: _ratio(
        sum(s.c(f"deliver_os_event_{x}_full") for x in _DROP_SOURCES),
        sum(s.c(f"deliver_os_event_{x}") + s.c(f"deliver_os_event_{x}_full") for x in _DROP_SOURCES),
    ),
    "checkpoint_equal_priority_handoffs": lambda s: s.c("checkpoint_equal_priority_handoff"),
    "timer_interrupts_per_compare_match": lambda s: _ratio(
        s.c("guest_interrupt_timer"), s.c("cp0_compare_match")
    ),
}


def _ai_steady(s: Second) -> bool:
    """Audio ran through this whole second: at least 30 buffers here and in
    both neighbours, so buffer edges move the per-second sum by at most ~3%."""
    return all(x is not None and x.c("ai_dma_complete") >= 30 for x in (s.previous, s, s.next))


def _guest_kernel(s: Second) -> bool:
    return s.c("guest_interrupt_rcp") + s.c("guest_interrupt_timer") > 0


APPLIES = {
    "always": lambda s: True,
    "vi_started": lambda s: s.vi_seen,
    "si_reads": lambda s: s.c("si_read_fresh") + s.c("si_read_stale") > 0,
    "ai_steady": _ai_steady,
    "pi_bulk": lambda s: s.spans["pi_dma"][0] > 0 and s.pi_bytes >= 1024,
    "rdp_tails": lambda s: s.spans.get("rdp_tail", (0,))[0] > 0,
    "guest_kernel_compare": lambda s: s.compare_armed and s.c("cp0_compare_match") > 0 and _guest_kernel(s),
    "os_events": lambda s: sum(
        s.c(f"deliver_os_event_{x}") + s.c(f"deliver_os_event_{x}_full") for x in _DROP_SOURCES
    ) > 0,
    "vi_fields": lambda s: s.spans.get("vi_field", (0,))[0] > 0,
    "rcp_tasks": lambda s: s.spans["rcp_task"][0] > 0,
    "checkpoints": lambda s: s.c("checkpoint_yield") > 0,
    "vi_manager_active": lambda s: s.c("deliver_vi_manager") + s.c("deliver_vi_manager_full") > 0,
    "os_event_vi_registered": lambda s: s.vi_event_seen,
    "os_event_ai": lambda s: s.c("deliver_os_event_ai") + s.c("deliver_os_event_ai_full") > 0,
}


@dataclass(frozen=True)
class Invariant:
    id: str
    metric: str
    applies: str
    warmup_s: int
    min: float | None
    max: float | None
    bands: tuple[tuple[float, float], ...]
    min_fraction: float
    min_applicable_s: int
    confidence: str
    owner: str

    def accepts(self, value: float) -> bool:
        if self.bands:
            return any(lo <= value <= hi for lo, hi in self.bands)
        return (self.min is None or value >= self.min) and (self.max is None or value <= self.max)

    def range_text(self) -> str:
        if self.bands:
            return " or ".join(f"[{lo}, {hi}]" for lo, hi in self.bands)
        return f"[{'-inf' if self.min is None else self.min}, {'inf' if self.max is None else self.max}]"


def load_invariants(path: Path = INVARIANTS) -> list[Invariant]:
    doc = tomllib.loads(path.read_text(encoding="utf-8"))
    if doc.get("schema") != INVARIANTS_SCHEMA:
        raise ValueError(f"{path}: schema {doc.get('schema')!r}, want {INVARIANTS_SCHEMA}")
    out = []
    for raw in doc["invariant"]:
        for key in ("id", "source", "quote", "owner", "confidence"):
            if key not in raw:
                raise ValueError(f"{path}: invariant {raw.get('id')!r} lacks {key}")
        kind = raw.get("kind", "measured")
        if kind == "structural":
            if "enforced_by" not in raw:
                raise ValueError(f"{path}: structural invariant {raw['id']} lacks enforced_by")
            continue
        if kind == "open":
            if "question" not in raw:
                raise ValueError(f"{path}: open invariant {raw['id']} lacks question")
            continue
        if kind != "measured":
            raise ValueError(f"{path}: {raw['id']}: unknown kind {kind!r}")
        if raw["metric"] not in METRICS:
            raise ValueError(f"{path}: {raw['id']}: unknown metric {raw['metric']!r}")
        applies = raw.get("applies", "always")
        if applies not in APPLIES:
            raise ValueError(f"{path}: {raw['id']}: unknown applies {applies!r}")
        bands = tuple(tuple(b) for b in raw.get("bands", ()))
        if not bands and "min" not in raw and "max" not in raw:
            raise ValueError(f"{path}: {raw['id']}: no bounds")
        out.append(
            Invariant(
                id=raw["id"],
                metric=raw["metric"],
                applies=applies,
                warmup_s=int(raw.get("warmup_s", 0)),
                min=raw.get("min"),
                max=raw.get("max"),
                bands=bands,
                min_fraction=float(raw.get("min_fraction", 1.0)),
                min_applicable_s=int(raw.get("min_applicable_s", 1)),
                confidence=raw["confidence"],
                owner=raw["owner"],
            )
        )
    return out


# Count advances every second master cycle, so it meets an unchanged Compare
# once per 2**33 of them: every 91.6 s.
_COUNT_WRAP_CYCLES = 2**33


def _compare_armed(seconds: list[Second]) -> bool:
    """False when nothing shows that the guest ever set a timer: no timer
    interrupt was taken, and one free-running Count explains every
    Count==Compare match. The census does not record Compare writes, so a timer
    that fires exactly once per wrap and is lost every time looks the same."""
    if any(s.c("guest_interrupt_timer") for s in seconds):
        return True
    matches = [s for s in seconds if s.c("cp0_compare_match")]
    if any(s.c("cp0_compare_match") > 1 for s in matches):
        return True
    # A match is known to its whole second. Moved back to the first match, each
    # one bounds when that happened; the bounds must share a cycle.
    first = [s.index * s.master_hz - wrap * _COUNT_WRAP_CYCLES for wrap, s in enumerate(matches)]
    return bool(first) and max(first) >= min(first) + matches[0].master_hz


def load_census(doc: dict) -> list[Second]:
    if doc.get("schema") != CENSUS_SCHEMA:
        raise ValueError(f"census schema {doc.get('schema')!r}, want {CENSUS_SCHEMA}")
    hz = int(doc["master_cycles_per_second"])
    columns = doc["columns"]
    complete = int(doc["end_cycles"]) // hz
    seconds: list[Second] = []
    previous = None
    vi_seen = vi_event_seen = False
    for i, row in enumerate(doc["per_second"][:complete]):
        s = Second(
            index=i,
            counts=dict(zip(columns, row["counts"], strict=True)),
            spans={k: tuple(v) for k, v in row["spans"].items()},
            ai_programmed_cycles=int(row["ai_programmed_cycles"]),
            pi_bytes=int(row["pi_bytes"]),
            master_hz=hz,
            previous=previous,
        )
        vi_seen = vi_seen or s.c("vi_interrupt") > 0
        vi_event_seen = vi_event_seen or s.c("deliver_os_event_vi") + s.c("deliver_os_event_vi_full") > 0
        s.vi_seen, s.vi_event_seen = vi_seen, vi_event_seen
        if previous is not None:
            previous.next = s
        seconds.append(s)
        previous = s
    armed = _compare_armed(seconds)
    for s in seconds:
        s.compare_armed = armed
    return seconds


def evaluate(invariants: list[Invariant], seconds: list[Second]) -> list[dict]:
    verdicts = []
    for inv in invariants:
        values = []
        for s in seconds:
            if s.index < inv.warmup_s or not APPLIES[inv.applies](s):
                continue
            value = METRICS[inv.metric](s)
            if value is not None:
                values.append((s.index, value))
        failing = [(i, v) for i, v in values if not inv.accepts(v)]
        if len(values) < inv.min_applicable_s or not values:
            status = "not_applicable"
        else:
            passing = 1 - len(failing) / len(values)
            status = "pass" if passing >= inv.min_fraction else "fail"
        verdicts.append(
            {
                "invariant": inv.id,
                "status": status,
                "metric": inv.metric,
                "range": inv.range_text(),
                "applicable_seconds": len(values),
                "failing_seconds": len(failing),
                "first_failures": [[i, _round(v)] for i, v in failing[:5]],
                "median": _round(_median([v for _, v in values])) if values else None,
                "confidence": inv.confidence,
                "owner": inv.owner,
            }
        )
    return verdicts


def _median(xs: list[float]) -> float:
    xs = sorted(xs)
    return xs[len(xs) // 2]


def _round(v: float) -> float | str:
    return "inf" if math.isinf(v) else round(v, 4)


_ROM_KEY = re.compile(r"[0-9a-f]{12}")


def _layout_key(at: Path) -> str | None:
    """The corpus key of runs/<corpus key>/<role>, where stage_d.py files a run.
    Another case of that path counts only where it is the same directory."""
    key = at.parent.name.lower()
    if at.parent.parent.name.lower() != "runs" or not _ROM_KEY.fullmatch(key):
        return None
    filed = at.parent.parent.with_name("runs") / key / at.name
    same = str(at) == str(filed) or (at.exists() and filed.exists() and at.samefile(filed))
    return key if same else None


def rom_id(run_dir: Path) -> str:
    """The corpus key of the run's ROM: the start of its file's SHA-256. In
    run.json that is the stamp's `raw_file_key`. `rom_sha256` there is of the
    big-endian image, so for a .n64 or .v64 file it names no corpus entry."""
    run = run_dir / "run.json"
    doc = json.loads(run.read_text(encoding="utf-8")) if run.exists() else {}
    resolved = run_dir.resolve()
    # Either end of a link may be the corpus layout, so the path counts as given
    # and as resolved.
    keys = {
        (doc.get("timing_stamp") or {}).get("raw_file_key"),
        _layout_key(Path(os.path.abspath(run_dir))),
        _layout_key(resolved),
    } - {None}
    if len(keys) > 1:
        raise ValueError(f"{run_dir}: one run names several ROMs: {', '.join(sorted(keys))}")
    return keys.pop() if keys else (doc.get("rom_sha256") or resolved.name)[:12]


def census_doc(run_dir: Path) -> dict | None:
    diag = run_dir / "diag-census.json"
    if diag.exists():
        return json.loads(diag.read_text()).get("timing")
    legacy = run_dir / "timing-census.json"
    return json.loads(legacy.read_text()) if legacy.exists() else None


def check_dir(invariants: list[Invariant], run_dir: Path) -> list[dict]:
    doc = census_doc(run_dir)
    if doc is None:
        return [{"rom": rom_id(run_dir), "invariant": "*", "status": "no_census"}]
    seconds = load_census(doc)
    return [{"rom": rom_id(run_dir), **v} for v in evaluate(invariants, seconds)]


def _synthetic(per_second: list[dict[str, int]], **row_extra) -> dict:
    columns = sorted({k for row in per_second for k in row} | _COLUMNS_NEEDED)
    rows = []
    for counts in per_second:
        rows.append(
            {
                "counts": [counts.get(c, 0) for c in columns],
                "spans": {k: [0, 0, 0, 0] for k in ("pi_dma", "si_dma_write", "si_dma_read", "rcp_task", "vi_field", "rdp_tail")},
                "ai_frames_completed": 0,
                "ai_programmed_cycles": row_extra.get("ai_programmed_cycles", 0),
                "pi_bytes": 0,
            }
        )
    return {
        "schema": CENSUS_SCHEMA,
        "master_cycles_per_second": 93_750_000,
        "end_cycles": 93_750_000 * len(per_second),
        "columns": columns,
        "per_second": rows,
    }


_COLUMNS_NEEDED = {
    f"deliver_os_event_{x}{suffix}" for x in ("vi", "si", "pi", "sp", "dp", "ai") for suffix in ("", "_full")
} | {
    "vi_interrupt", "deliver_vi_manager", "deliver_vi_manager_full", "si_read_fresh", "si_read_stale",
    "ai_fifo_drained", "ai_dma_started", "ai_dma_complete", "checkpoint_equal_priority_handoff",
    "checkpoint_yield", "guest_interrupt_timer", "cp0_compare_match",
}


def self_test() -> None:
    invariants = load_invariants()
    healthy = [{"vi_interrupt": 60, "deliver_os_event_vi": 60, "si_read_fresh": 60, "checkpoint_yield": 100}] * 5
    by_id = {v["invariant"]: v for v in evaluate(invariants, load_census(_synthetic(healthy)))}
    assert by_id["vi.interrupt_rate"]["status"] == "pass", by_id["vi.interrupt_rate"]
    assert by_id["si.read_fresh"]["status"] == "pass"
    assert by_id["sched.no_equal_priority_timeslice"]["status"] == "pass"
    stale = [{"vi_interrupt": 60, "si_read_fresh": 1, "si_read_stale": 59}] * 5
    by_id = {v["invariant"]: v for v in evaluate(invariants, load_census(_synthetic(stale)))}
    assert by_id["si.read_fresh"]["status"] == "fail"
    slow_vi = [{"vi_interrupt": 30}] * 5
    by_id = {v["invariant"]: v for v in evaluate(invariants, load_census(_synthetic(slow_vi)))}
    assert by_id["vi.interrupt_rate"]["status"] == "fail"
    pal = [{"vi_interrupt": 50}, {"vi_interrupt": 49}] * 3
    by_id = {v["invariant"]: v for v in evaluate(invariants, load_census(_synthetic(pal)))}
    assert by_id["vi.interrupt_rate"]["status"] == "pass"
    outage = [{"vi_interrupt": 60, "deliver_os_event_vi": 60}] * 3 + [{"vi_interrupt": 60}] * 3
    by_id = {v["invariant"]: v for v in evaluate(invariants, load_census(_synthetic(outage)))}
    assert by_id["vi.retrace_event_delivered"]["status"] == "fail", by_id["vi.retrace_event_delivered"]
    vi_stops = [{"vi_interrupt": 60}] * 3 + [{}] * 3
    by_id = {v["invariant"]: v for v in evaluate(invariants, load_census(_synthetic(vi_stops)))}
    assert by_id["vi.interrupt_rate"]["status"] == "fail", by_id["vi.interrupt_rate"]
    sliced = [{"checkpoint_yield": 10, "checkpoint_equal_priority_handoff": 3}] * 3
    by_id = {v["invariant"]: v for v in evaluate(invariants, load_census(_synthetic(sliced)))}
    assert by_id["sched.no_equal_priority_timeslice"]["status"] == "fail"
    print(f"self-test ok ({len(invariants)} measured invariants)")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("run_dirs", nargs="*", type=Path)
    parser.add_argument("--jsonl", type=Path, help="write every verdict as a JSON line")
    parser.add_argument("--invariants", type=Path, default=INVARIANTS)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return 0
    if not args.run_dirs:
        parser.error("give at least one run directory")
    if args.jsonl and args.jsonl.is_file():
        # An error below must not leave an earlier run's verdicts to be read as
        # this one's. Emptied in place: the path may be a link.
        args.jsonl.write_text("")
    try:
        invariants = load_invariants(args.invariants)
        rows = [row for d in args.run_dirs for row in check_dir(invariants, d)]
    except (ValueError, KeyError, json.JSONDecodeError) as e:
        print(f"check-timing-invariants: {e}", file=sys.stderr)
        return 2
    if args.jsonl:
        args.jsonl.write_text("".join(json.dumps(r) + "\n" for r in rows))
    failed = [r for r in rows if r["status"] == "fail"]
    for r in failed:
        print(
            f"FAIL {r['rom']} {r['invariant']} [{r['confidence']}, {r['owner']}]: "
            f"{r['metric']} median {r['median']} outside {r['range']} in "
            f"{r['failing_seconds']}/{r['applicable_seconds']} s; first {r['first_failures']}"
        )
    roms = {r["rom"] for r in rows}
    print(f"{len(failed)} failing verdicts across {len(roms)} ROM(s), {len(rows)} verdicts total")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
