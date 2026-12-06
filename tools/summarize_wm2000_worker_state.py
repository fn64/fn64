#!/usr/bin/env python3
"""Join bracketed Mach thread-state observations to slow raw-DPC worker spans."""

import argparse
from bisect import bisect_right
from collections import Counter
import csv
from dataclasses import dataclass, field
import json
from pathlib import Path
import re
import sys

CLOCK = "CLOCK_MONOTONIC_RAW"
ARMED = "[raw-dpc-slow-batch-armed]"
BATCH = "[raw-dpc-slow-batch]"
COLUMNS = "pid thread_id clock before_ns after_ns run_state current_priority base_priority".split()
STATES = {"running", "waiting", "uninterruptible", "stopped", "halted"}
MAX_ROWS = 128


def uint(value, name, bits=64, minimum=0):
    if not value or not re.fullmatch(r"[0-9]+", value):
        raise ValueError(f"invalid {name}: {value!r}")
    number = int(value)
    if not minimum <= number < 1 << bits:
        raise ValueError(f"{name} outside {bits}-bit range or below {minimum}")
    return number


def priority(value):
    if not value or not re.fullmatch(r"-?[0-9]+", value):
        raise ValueError(f"invalid priority: {value!r}")
    number = int(value)
    if not -(1 << 31) <= number < 1 << 31:
        raise ValueError("priority outside signed 32-bit range")
    return number


@dataclass(frozen=True)
class Session:
    pid: int
    tid: int
    threshold_us: int
    limit: int
    not_before_ns: int


@dataclass
class Batch:
    ordinal: int
    start: int
    finish: int
    cpu: int | None
    members: int
    states: Counter = field(default_factory=Counter)
    # A probe's state was observed once somewhere in its clock bracket.
    last_before: int | None = None
    last_after: int | None = None
    gap: int = 0
    gap_upper: int = 0
    max_probe_width: int = 0
    priorities: dict = field(default_factory=dict)

    @property
    def wall(self):
        return self.finish - self.start

    def observe(self, before, after, state, current, base):
        left_before = self.start if self.last_before is None else self.last_before
        left_after = self.start if self.last_after is None else self.last_after
        self.gap = max(self.gap, before - left_after)
        self.gap_upper = max(self.gap_upper, after - left_before)
        self.max_probe_width = max(self.max_probe_width, after - before)
        self.last_before, self.last_after = before, after
        self.states[state] += 1
        for name, value in (("current", current), ("base", base)):
            low, high = self.priorities.get(name, (value, value))
            self.priorities[name] = (min(low, value), max(high, value))

    def row(self):
        left_before = self.start if self.last_before is None else self.last_before
        left_after = self.start if self.last_after is None else self.last_after
        return {
            "ordinal": self.ordinal, "members": self.members,
            "start_ns": self.start, "finish_ns": self.finish,
            "wall_ns": self.wall, "cpu_ns": self.cpu,
            "cpu_wall_ratio": None if self.cpu is None else round(self.cpu / self.wall, 6),
            "observations": sum(self.states.values()), "state_observations": dict(self.states),
            "priority_ranges": self.priorities,
            "largest_unsampled_gap_ns": max(self.gap, self.finish - left_after),
            "largest_possible_observation_gap_ns": max(self.gap_upper, self.finish - left_before),
            "largest_probe_bracket_ns": self.max_probe_width,
        }


def read_spans(log):
    session = None
    batches = []
    for lineno, line in enumerate(log, 1):
        if not line.lstrip().startswith((ARMED, BATCH)):
            continue
        words = line.strip().split()
        if words[0] not in (ARMED, BATCH):
            raise ValueError(f"runtime log line {lineno}: malformed slow-batch marker")
        try:
            values = dict(word.split("=", 1) for word in words[1:])
            if len(values) != len(words) - 1:
                raise ValueError("duplicate field")
            if values["clock"] != CLOCK:
                raise ValueError("wrong runtime clock")
            tid = uint(values["thread_id"], "thread_id", minimum=1)
            if words[0] == ARMED:
                if session is not None:
                    raise ValueError("duplicate armed record")
                session = Session(uint(values["pid"], "pid", 32, 1), tid,
                                  uint(values["threshold_us"], "threshold_us", minimum=1),
                                  uint(values["limit"], "limit", minimum=1),
                                  uint(values.get("not_before_ns", "0"), "not_before_ns"))
                if session.limit != MAX_ROWS:
                    raise ValueError(f"expected runtime limit {MAX_ROWS}")
                if session.threshold_us * 1000 >= 1 << 64:
                    raise ValueError("threshold exceeds raw nanosecond range")
                continue
            if session is None or session.tid != tid:
                raise ValueError("batch without matching armed worker")
            start = uint(values["start_ns"], "start_ns")
            if start < session.not_before_ns:
                raise ValueError("batch started before the capture window")
            finish = uint(values["finish_ns"], "finish_ns")
            wall = uint(values["wall_ns"], "wall_ns", minimum=1)
            if finish - start != wall or wall < session.threshold_us * 1000:
                raise ValueError("batch endpoints, wall duration or threshold disagree")
            ordinal = uint(values["ordinal"], "ordinal", minimum=1)
            if batches and (ordinal <= batches[-1].ordinal or start < batches[-1].finish):
                raise ValueError("duplicate, overlapping or out-of-order batch")
            if len(batches) >= session.limit:
                raise ValueError("batch count exceeds runtime limit")
            cpu = None if values["cpu_ns"] == "unavailable" else uint(values["cpu_ns"], "cpu_ns")
            batches.append(Batch(ordinal, start, finish, cpu, uint(values["members"], "members", minimum=1)))
        except (KeyError, ValueError) as e:
            raise ValueError(f"runtime log line {lineno}: {e}") from e
    if session is None:
        raise ValueError("missing slow-batch armed record")
    return session, batches


def summarize(log, samples, limit=8, *, state=None):
    if not 1 <= limit <= MAX_ROWS:
        raise ValueError(f"row limit must be between 1 and {MAX_ROWS}")
    if state is not None and state not in STATES:
        raise ValueError(f"unknown thread state {state!r}")
    session, batches = read_spans(log)
    begins = [batch.start for batch in batches]
    reader = csv.DictReader(samples, strict=True)
    if reader.fieldnames is None or sorted(reader.fieldnames) != sorted(COLUMNS):
        raise ValueError("incorrect probe CSV columns")
    count = joined = 0
    previous = None
    first_probe_ns = None
    for row in reader:
        try:
            if None in row or None in row.values():
                raise ValueError("wrong number of columns")
            if (uint(row["pid"], "pid", 32, 1), uint(row["thread_id"], "thread_id", minimum=1),
                row["clock"]) != (session.pid, session.tid, CLOCK):
                raise ValueError("probe PID, thread ID or clock differs from armed worker")
            before = uint(row["before_ns"], "before_ns")
            after = uint(row["after_ns"], "after_ns")
            if after < before or (previous and (before < previous[1] or previous == (before, after))):
                raise ValueError("duplicate, overlapping, reversed or out-of-order probe")
            previous = (before, after)
            if first_probe_ns is None:
                first_probe_ns = before
            run_state = row["run_state"]
            if run_state not in STATES:
                raise ValueError(f"unknown thread state {run_state!r}")
            current, base = priority(row["current_priority"]), priority(row["base_priority"])
            count += 1
            index = bisect_right(begins, before) - 1
            if index >= 0:
                batch = batches[index]
                if before < batch.finish and after <= batch.finish:
                    batch.observe(before, after, run_state, current, base)
                    joined += 1
        except ValueError as e:
            raise ValueError(f"probe CSV line {reader.line_num}: {e}") from e
    if not count:
        raise ValueError("empty thread-state sampling session")
    states = sum((batch.states for batch in batches), Counter())
    result = {
        "pid": session.pid, "thread_id": session.tid, "clock": CLOCK,
        "threshold_us": session.threshold_us, "not_before_ns": session.not_before_ns,
        "slow_batches_logged": len(batches), "runtime_limit_reached": len(batches) == session.limit,
        "batches_with_observations": sum(bool(batch.states) for batch in batches),
        "all_probes": count, "joined_probes": joined, "unjoined_probes": count - joined,
        "sampling_start_ns": first_probe_ns, "sampling_finish_ns": previous[1],
        "state_observations": dict(states),
        "interpretation": "One observation per probe. Running can include a runnable thread awaiting CPU.",
        "worst_by_worker_wall": [batch.row() for batch in sorted(batches, key=lambda b: -b.wall)[:limit]],
    }
    if state is not None:
        matching = [b for b in batches if b.states[state]]
        timed = [b for b in matching if b.cpu is not None]
        timed.sort(key=lambda b: b.wall - b.cpu, reverse=True)
        result.update(
            selected_state=state,
            batches_with_selected_state=len(matching),
            batches_with_selected_state_and_cpu_time=len(timed),
            largest_observed_wall_minus_cpu=[
                b.row() | {"wall_minus_cpu_ns": b.wall - b.cpu} for b in timed[:limit]
            ],
        )
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runtime_log", type=Path)
    parser.add_argument("samples_csv", type=Path)
    parser.add_argument("--limit", type=int, default=8, help="number of worst batches to display")
    parser.add_argument("--state", choices=sorted(STATES),
                        help="also rank batches observed in this state by wall time minus thread CPU time")
    args = parser.parse_args()
    try:
        with args.runtime_log.open() as log, args.samples_csv.open(newline="") as samples:
            result = summarize(log, samples, args.limit, state=args.state)
    except (ValueError, OSError, csv.Error) as e:
        parser.exit(2, f"worker-state analysis failed: {e}\n")
    rows = result.pop("worst_by_worker_wall")
    print("{")
    for key, value in result.items():
        print(f"  {json.dumps(key)}: {json.dumps(value)},")
    print('  "worst_by_worker_wall": [')
    print(",\n".join("    " + json.dumps(row) for row in rows))
    print("  ]\n}")


if __name__ == "__main__":
    main()
