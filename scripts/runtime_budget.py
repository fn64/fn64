"""Project a closed UTC day from first-parent landings and saved Stage D times."""
from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import date, datetime, timedelta, timezone
import heapq
import json
from pathlib import Path
import statistics
import time

import runtime_cache as cache
import runtime_receipt as receipt
from runtime_scope import git, runtime_commits

WORKERS = 6
BUILD = 4 * 60
HOUR = 3600
ORDINARY = 6 * HOUR


def schedule(costs: dict[str, float], jobs: list[str], *, longest=True) -> tuple[float, dict[str, float]]:
    pool = [0.0] * WORKERS
    if longest:
        jobs = sorted(jobs, key=costs.get, reverse=True)
    ends = {}
    spans = []
    for key in jobs:
        start = pool[0]
        ends[key] = start + costs[key]
        heapq.heapreplace(pool, ends[key])
        spans.append((start, ends[key]))
    # A failed pair cancels pending work, but already dispatched jobs drain.
    drain = {key: max(end for start, end in spans if start <= stop) for key, stop in ends.items()}
    return max(pool), drain


@dataclass(frozen=True)
class Cold:
    phases: tuple[float, ...]
    builds: int
    losses: dict[str, float]
    diagnosis: dict[str, float]

    @property
    def replay(self) -> float:
        return sum(self.phases)

    @property
    def ordinary(self) -> float:
        return self.replay + BUILD * self.builds


class DeadlineReached(Exception):
    """Do not start another capture or publish this screen."""


class ReplaySlot:
    """One fixed 06:00 UTC deadline, including any diagnosis and retries."""

    def __init__(self, now=None):
        self.start = time.time() if now is None else now
        self.deadline = (int(self.start) // 86400 + 1) * 86400 + 6 * HOUR
        self.started = time.monotonic()
        self.live = now is None
        self.plan: Cold | None = None

    def remaining(self) -> float:
        now = self.start + (time.monotonic() - self.started)
        if self.live:
            now = max(now, time.time())
        return self.deadline - now

    def fits(self, seconds: float) -> bool:
        return self.start % 86400 >= 14 * HOUR and seconds < self.remaining()

    def require(self, seconds: float = 0) -> None:
        if not self.fits(seconds):
            raise DeadlineReached()

    def admit(self, plan: Cold, *, diagnose: bool) -> bool:
        reserve = max(ORDINARY, plan.ordinary)
        if diagnose and self.plan is None:
            # Replace the modeled survivor cost with its admission minimum.
            reserve += max(plan.losses.values()) - plan.ordinary
        self.plan = plan
        return self.fits(reserve)

    def can_diagnose(self, key: str) -> bool:
        return self.plan is not None and self.fits(
            self.plan.diagnosis[key] + max(ORDINARY, self.plan.ordinary))


def timings(keys: list[str]) -> tuple[dict, dict, int]:
    costs = cache.estimates(keys, None)
    short = [s for s, _ in costs.values() if s]
    full = [f for _, f in costs.values() if f]
    if not short or not full:
        raise ValueError("missing saved 2026-12-23 timings")
    mean_short, mean_full = statistics.mean(short), statistics.mean(full)
    return ({k: t[0] or mean_short for k, t in costs.items()},
            {k: t[1] or mean_full for k, t in costs.items()}, len(short))


def needs_short(key: str) -> bool:
    saved = receipt.HOME.parent / "nightly/2026-12-23/stage-d/runs" / key[:12] / "driven/run.json"
    if not saved.is_file():
        return True
    row = json.loads(saved.read_bytes())
    return row.get("vi_fields", 0) <= receipt.SHORT or row.get("timed_out", False)


def cold_plan(short: dict, full: dict, panel: list[str], commits: int, *, benchmark=False) -> Cold:
    if benchmark:
        # Charge another complete short run for 600 fields, with no derived prefixes.
        guards, _ = schedule(full, [k for k in panel for _ in range(2)], longest=False)
        census, _ = schedule(short, [k for k in short for _ in range(2)], longest=False)
        return Cold((census, census, guards), 2, {}, {})
    rest = [k for k in short if k not in panel or needs_short(k)]
    guards, full_stop = schedule(full, [k for k in panel for _ in range(2)])
    census, short_stop = schedule(short, [k for k in rest for _ in range(2)])
    replay = guards + census
    midpoints = (commits - 1).bit_length()
    # One tip repeat, then one pair per midpoint and two boundary confirmations.
    # The boundary runs use the original binaries, both arms can run together.
    diagnosis = {k: (midpoints + 3) * (full[k] if k in panel else short[k]) + midpoints * BUILD
                 for k in short}
    losses = {}
    for key in short:
        first = full_stop[key] if key in panel else guards + short_stop[key]
        losses[key] = first + diagnosis[key] + replay + 4 * BUILD
    return Cold((guards, census), 2, losses, diagnosis)


def project(day: date, ref: str, hours: int) -> dict:
    keys = receipt.inventory(receipt.INDEX.read_bytes())
    short_cost, full_cost, saved = timings(keys)
    spec = json.loads(Path(receipt.GUARD_FILE).read_bytes())

    def boundary(hour):
        end = datetime.combine(day, datetime.min.time(), timezone.utc) + timedelta(hours=hour)
        return git("rev-list", "--first-parent", "-1", f"--before={int(end.timestamp()) - 1}", ref).decode().strip()

    def guards(sha):
        return set(receipt.select_guards(keys, sha, spec))

    base = boundary(0)
    warm = guards(boundary(-hours)) | guards(base)
    rows = []
    for hour in range(hours, 25, hours):
        head = boundary(hour)
        count = len(runtime_commits(base, head))
        if count:
            panel = guards(base) | guards(head)
            fallback = {k for k in panel if needs_short(k)}
            rest = sorted(set(keys) - (panel - fallback))
            sampled = sorted(panel & warm, key=full_cost.get, reverse=True)[:receipt.FULL_SAMPLE]
            samples = sorted(keys, key=short_cost.get, reverse=True)[:receipt.SHORT_SAMPLE]
            commits = int(git("rev-list", "--count", f"{base}..{head}"))
            cold = cold_plan(short_cost, full_cost, sorted(panel), commits)
            warm_s = (schedule(full_cost, sorted(panel) + sorted(panel - warm) + sampled)[0]
                      + schedule(short_cost, rest + sorted(fallback - warm) + samples)[0])
            rows.append(dict(base=base, head=head, runtime=count, commits=commits, guards=len(panel),
                             protected_commits=len(receipt.protected_commits(base, head)),
                             misses=len(panel - warm), fallback=len(fallback),
                             cold_minutes=round(cold.replay / 60, 2), warm_minutes=round(warm_s / 60, 2),
                             cold_with_builds_minutes=round(cold.ordinary / 60, 2),
                             unsigned_loss_hours=dict(
                                 guard_median=round(statistics.median(cold.losses[k] for k in panel) / HOUR, 2),
                                 short_median=round(statistics.median(cold.losses[k] for k in set(keys) - panel) / HOUR, 2),
                                 worst=round(max(cold.losses.values()) / HOUR, 2))))
            warm = panel
        base = head
    return dict(day=day.isoformat(), window_hours=hours, workers=WORKERS, inputs=len(keys),
                cold_hours=round(sum(r["cold_minutes"] for r in rows) / 60, 2),
                cold_with_builds_hours=round(sum(r["cold_with_builds_minutes"] for r in rows) / 60, 2),
                warm_hours=round(sum(r["warm_minutes"] for r in rows) / 60, 2),
                saved_driven=saved, windows=rows)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("day", type=date.fromisoformat)
    parser.add_argument("--ref", default="origin/main")
    args = parser.parse_args()
    print(json.dumps([project(args.day, args.ref, h) for h in (24, 12)], indent=2))
