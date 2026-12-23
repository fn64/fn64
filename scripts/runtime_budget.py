"""Project a closed UTC day from first-parent landings and saved Stage D times."""
import argparse
from datetime import date, datetime, timedelta, timezone
import heapq
import json
import statistics
from pathlib import Path

import runtime_cache as cache
import runtime_receipt as receipt
from runtime_scope import git, runtime_commits


def makespan(costs: dict, jobs: list[str], workers: int) -> float:
    pool = [0.0] * workers
    for key in sorted(jobs, key=costs.get, reverse=True):
        heapq.heapreplace(pool, pool[0] + costs[key])
    return max(pool)


def project(day: date, ref: str, hours: int) -> dict:
    keys = receipt.inventory(receipt.INDEX.read_bytes())
    costs = cache.estimates(keys, None)
    short = [s for s, _ in costs.values() if s]
    full = [f for _, f in costs.values() if f]
    if not short or not full:
        raise ValueError("missing saved 2026-12-23 timings")
    short_cost = {k: t[0] or statistics.mean(short) for k, t in costs.items()}
    full_cost = {k: t[1] or statistics.mean(full) for k, t in costs.items()}
    spec = json.loads(Path(receipt.GUARD_FILE).read_bytes())

    def needs_short(key):
        saved = receipt.HOME.parent / "nightly/2026-12-23/stage-d/runs" / key[:12] / "driven/run.json"
        if not saved.is_file():
            return True
        row = json.loads(saved.read_bytes())
        return row.get("vi_fields", 0) <= receipt.SHORT or row.get("timed_out", False)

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
            # Charge the slowest possible base samples and retain the phase barrier.
            sampled = sorted(panel & warm, key=full_cost.get, reverse=True)[:receipt.FULL_SAMPLE]
            samples = sorted(keys, key=short_cost.get, reverse=True)[:receipt.SHORT_SAMPLE]
            cold_s = makespan(full_cost, sorted(panel) * 2, 6) + makespan(short_cost, rest * 2, 6)
            warm_s = (makespan(full_cost, sorted(panel) + sorted(panel - warm) + sampled, 6)
                      + makespan(short_cost, rest + sorted(fallback - warm) + samples, 6))
            rows.append(dict(base=base, head=head, runtime=count, guards=len(panel),
                             protected_commits=len(receipt.protected_commits(base, head)),
                             misses=len(panel - warm), fallback=len(fallback),
                             cold_minutes=round(cold_s / 60, 2), warm_minutes=round(warm_s / 60, 2)))
            warm = panel
        base = head
    return dict(day=day.isoformat(), window_hours=hours, workers=6, inputs=len(keys),
                saved_driven=len(short), windows=rows,
                warm_hours=round(sum(r["warm_minutes"] for r in rows) / 60, 2),
                cold_hours=round(sum(r["cold_minutes"] for r in rows) / 60, 2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("day", type=date.fromisoformat)
    parser.add_argument("--ref", default="origin/main")
    args = parser.parse_args()
    print(json.dumps([project(args.day, args.ref, h) for h in (24, 12)], indent=2))
