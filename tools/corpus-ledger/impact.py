"""The impact queue: one ranked list of failure signatures for every lane.

Each ROM's furthest stage on latest main is gated by at most one signature:
  boot  no live VI in the latest census (weight 3);
  draw  live VI but no non-uniform picture in the latest census (weight 2);
  late  a picture, but Stage D short of D2, or a crash after the picture (weight 1).
A ROM at D2 with a clean census is not blocked. A cohort ROM's watched check
(a near miss) adds its signature with weight 0 (`watch`): listed, never a block. A Stage A refusal gates the AOT
path, not the dynamic ladder, so it is its own block class (`aot`, weight 1)
and a ROM may count once there as well.

A signature's weighted reach is the sum of its ROMs' weights; the queue is
ordered by it, then by ROM count. Owners come from the ledger's owner rules
and per-signature overrides, so each signature has exactly one.

Cohorts (`fn64.corpus-cohort.v1` files) are a discovery source, not a work unit: a
cohort ROM's failed check becomes a signature (its check_signatures entry) measured
across the corpus like any other. A cohort-only signature with reach 1 sinks to the bottom unless it is
the last thing blocking that ROM.
"""
from __future__ import annotations

import json
import re
from pathlib import Path

import views

SCHEMA = "fn64.corpus-impact-queue.v1"
COHORT_SCHEMA = "fn64.corpus-cohort.v1"
HEX = re.compile(r"[0-9a-f]{12}([0-9a-f]{52})?")
WEIGHTS = {"boot": 3, "draw": 2, "late": 1, "aot": 1, "watch": 0}
CENSUS, STAGE_D, GATE = "census-600f", "stage-d", "aot-gate"
PERF = "perf-aot"
FIELD_MS = 1000 / 60
SLOW = "perf:aot-p95"


def latest_rows(state: views.State, kind: str) -> dict[str, tuple[dict, object]]:
    """Per ROM key, its latest headline (main, counted) row of `kind` and the run."""
    out: dict[str, tuple[dict, object]] = {}
    for run in state.headline_runs():
        if run["kind"] != kind:
            continue
        for rom, row in state.results[run["run_id"]].items():
            if kind != STAGE_D or views.measured_tier(row) is not None:
                out[rom] = (run, row)
    return out


def blocks(state: views.State, roms: list[str]) -> dict[str, list[tuple[str, str, dict]]]:
    """Per ROM, the (block class, signature, run) triples gating it: at most one on the dynamic ladder,
    plus any Stage A refusal."""
    census, stage_d, gate = latest_rows(state, CENSUS), latest_rows(state, STAGE_D), latest_rows(state, GATE)
    out: dict[str, list[tuple[str, str]]] = {}
    for rom in roms:
        got: list[tuple[str, str, dict]] = []
        crun, c = census.get(rom, (None, None))
        drun, d = stage_d.get(rom, (None, None))
        if c is not None:
            if not views.metric(c, "B", CENSUS):
                if c["signature"]:
                    got.append(("boot", c["signature"], crun))
            elif not views.metric(c, "NU", CENSUS):
                if c["signature"]:
                    got.append(("draw", c["signature"], crun))
            elif d is not None and d["d_tier"] != "D2" and d["signature"]:
                got.append(("late", d["signature"], drun))
            elif views.crashed(c) and c["signature"]:
                got.append(("late", c["signature"], crun))
        grun, g = gate.get(rom, (None, None))
        if g is not None and g["stage_a"] == "refuse" and g["signature"]:
            got.append(("aot", g["signature"], grun))
        if got:
            out[rom] = got
    return out


def last_moved(state: views.State, sig: str) -> tuple[str | None, int | None]:
    """The sha of the latest main run whose set of ROMs with `sig` differs from the previous main run of
    its kind, over the ROMs both runs measured."""
    moved: tuple[str | None, int | None] = (None, None)
    prev: dict[str, dict[str, bool]] = {}
    for run in state.headline_runs():
        res = state.results[run["run_id"]]
        now = {rom: row["signature"] == sig for rom, row in res.items()}
        before = prev.get(run["kind"])
        if before is None:
            if any(now.values()):
                moved = (run["fn64_sha"], run["run_id"])
        elif any(now[r] != before[r] for r in now.keys() & before.keys()):
            moved = (run["fn64_sha"], run["run_id"])
        prev[run["kind"]] = now
    return moved


def read_cohorts(directory: Path) -> list[dict]:
    out = []
    for path in sorted(directory.glob("cohort-*.json")) if directory.is_dir() else []:
        doc = json.loads(path.read_text(encoding="utf-8"))
        if doc.get("schema") != COHORT_SCHEMA:
            raise ValueError(f"{path}: schema {doc.get('schema')!r} is not {COHORT_SCHEMA}")
        for c in doc["roms"]:
            if not (isinstance(c.get("rom"), str) and HEX.fullmatch(c["rom"])):
                raise ValueError(f"{path}: rom {c.get('rom')!r} is neither a 12- nor a 64-hex ROM id")
        out.append(doc)
    return out


def full_speed(c: dict) -> bool | None:
    """A cohort ROM's full-speed check; unset, it is measured VI rate >= 100% when one is recorded."""
    if (ok := c.get("checks", {}).get("full_speed")) is not None:
        return ok
    return None if c.get("vi_rate_pct") is None else c["vi_rate_pct"] >= 100


def failed_checks(c: dict) -> dict[str, str | None]:
    """A cohort ROM's failed checks and the signature each carries (check_signatures, written by the
    nightly cohort job). A failed full_speed with none is perf:aot-p95."""
    named = c.get("check_signatures") or {}
    out = {k: named.get(k) for k, v in (c.get("checks") or {}).items() if v is False}
    if full_speed(c) is False:
        out["full_speed"] = named.get("full_speed") or SLOW
    return out


def cohort_signatures(doc: dict) -> dict[tuple[str, str], list[str]]:
    """(cohort name, ROM sha12) -> its blocking signatures, from a built queue."""
    return {(c["cohort"], c["rom_sha12"]): c["blocking_signatures"] for c in doc["cohort"]}


def slow_roms(state: views.State, roms: list[str]) -> set[str]:
    """ROMs whose latest main perf-aot run measured more than one NTSC field's time per VI. The census
    pace is no speed measurement: it runs many probes at once under a shared load."""
    perf = latest_rows(state, PERF)
    return {rom for rom in roms if (row := perf.get(rom, (None, None))[1]) is not None
            and row["ms_per_vi"] is not None and row["ms_per_vi"] > FIELD_MS}


def build(state: views.State, roms: list[str], owner_of, cohorts: list[dict] = ()) -> dict:
    """The queue over `roms` (ROM keys). `owner_of(signature)` names one lane."""
    by_rom = blocks(state, roms)
    entries: dict[str, dict] = {}

    def add(sig: str, block: str, rom: str, source: str, run=None, sha: str | None = None) -> None:
        e = entries.setdefault(sig, {"signature": sig, "roms": {}, "sources": set(), "run": None, "shas": set()})
        if rom not in e["roms"] or WEIGHTS[block] > WEIGHTS[e["roms"][rom]]:
            e["roms"][rom] = block
        e["sources"].add(source)
        if run is not None and (e["run"] is None or views.run_order(run) > views.run_order(e["run"])):
            e["run"] = run
        if sha:
            e["shas"].add(sha)

    for rom, triples in by_rom.items():
        for block, sig, run in triples:
            add(sig, block, rom, "corpus", run)
    cohort_out = []
    active = set(roms)
    keys = {r: r for r in active}
    keys.update((raw, key) for raw, key in state.aliases.items() if key in active)
    slow = None
    for doc in cohorts:
        for c in doc.get("roms", []):
            matches = {key for raw, key in keys.items() if raw.startswith(c["rom"])}
            if not matches:
                continue
            if len(matches) != 1:
                raise ValueError(f"cohort {doc['name']} has an ambiguous ROM prefix")
            rom, = matches
            sigs = [sig for _, sig, _ in by_rom.get(rom, [])]
            measured = (c.get("measured") or {}).get("fn64_sha")
            for check, sig in failed_checks(c).items():
                if sig is None:
                    raise ValueError(f"cohort {doc['name']} ROM {c['rom'][:12]}: {check} failed with no check_signatures entry")
                if sig == SLOW:
                    slow = slow_roms(state, roms) if slow is None else slow
                    for other in slow | {rom}:
                        add(SLOW, "late", other, "cohort", sha=measured)
                else:
                    add(sig, "late", rom, "cohort", sha=measured)
                if sig not in sigs:
                    sigs.append(sig)
            watched = c.get("watch_signatures") or {}
            for sig in watched.values():
                add(sig, "watch", rom, "cohort", sha=measured)
            cohort_out.append({"cohort": doc["name"], "rom_sha12": c["rom"][:12], "blocking_signatures": sigs,
                               "watch_signatures": sorted(set(watched.values())),
                               "unmeasured_checks": sorted(k for k, v in c.get("checks", {}).items()
                                                           if v is None and not (k == "full_speed" and full_speed(c) is not None))})
    last_blockers = {s["blocking_signatures"][0] for s in cohort_out if len(s["blocking_signatures"]) == 1}
    out = []
    for sig, e in entries.items():
        meta = state.sig_meta.get(sig, {})
        sha, run_id = last_moved(state, sig)
        filed = meta.get("issue")
        reach = len(e["roms"])
        out.append({
            "signature": sig, "roms": reach, "weighted_reach": sum(WEIGHTS[b] for b in e["roms"].values()),
            "by_block": {b: sum(1 for x in e["roms"].values() if x == b) for b in WEIGHTS},
            "owner": meta.get("owner_lane") or owner_of(sig),
            "issue": filed, "status": "filed" if filed else "unfiled",
            "last_moved_sha": sha, "last_moved_run": run_id,
            "measured_sha": e["run"]["fn64_sha"] if e["run"] is not None else min(e["shas"]) if len(e["shas"]) == 1 else None,
            "measured_run": e["run"]["run_id"] if e["run"] is not None else None,
            "sources": sorted(e["sources"]), "rom_sha12": sorted(r[:12] for r in e["roms"]),
            "sinks": reach == 1 and e["sources"] == {"cohort"} and sig not in last_blockers,
        })
    out.sort(key=lambda e: (e["sinks"], -e["weighted_reach"], -e["roms"], e["signature"]))
    for rank, e in enumerate(out, 1):
        e["rank"] = rank
    return {"schema": SCHEMA, "weights": WEIGHTS, "field_ms": round(FIELD_MS, 3), "queue": out, "cohort": cohort_out}


def freshness(doc: dict, landing_of, contains) -> dict:
    """Mark each filed entry stale when the newest main commit landed on its issue (`landing_of(issue)`)
    is not in the history of the sha its newest data measured: lanes re-measure before they chase it.
    `contains(change, sha)` is True, False, or None when git cannot tell."""
    for e in doc["queue"]:
        landed = landing_of(e["issue"]) if e["issue"] else None
        inside = contains(landed, e["measured_sha"]) if landed and e["measured_sha"] else None
        e["landed_sha"], e["stale"] = landed, None if inside is None else not inside
    return doc


def top_lines(doc: dict, top: int = 15) -> list[str]:
    q = doc["queue"]
    if not q:
        return ["Nothing blocks a ROM on latest main."]
    out = [f"{len(q)} signature(s); weights boot {WEIGHTS['boot']}, draw {WEIGHTS['draw']}, late {WEIGHTS['late']}, "
           f"Stage A refusal {WEIGHTS['aot']}, watch {WEIGHTS['watch']}. Lanes take their next item from the top.", "",
           "STALE rows (in italics): a commit landed on the issue after the newest data was measured; re-measure "
           "before working from them.", "",
           "| # | weighted | ROMs | boot/draw/late/A/watch | owner | status | measured at | last moved | signature |",
           "|---|---|---|---|---|---|---|---|---|"]
    for e in q[:top]:
        b = e["by_block"]
        status = f"#{e['issue']}" if e["issue"] else "unfiled"
        if e.get("stale"):
            status += f" STALE ({e['landed_sha'][:10]} landed)"
        moved = (e["last_moved_sha"] or "?")[:10]
        sig = e["signature"].replace("|", "\\|")[:120]
        cells = [str(e["rank"]), str(e["weighted_reach"]), str(e["roms"]), f"{b['boot']}/{b['draw']}/{b['late']}/{b['aot']}/{b['watch']}",
                 e["owner"] or "UNOWNED", status, (e.get("measured_sha") or "?")[:10], moved]
        if e.get("stale"):
            cells = [f"_{c}_" for c in cells]
        out.append("| " + " | ".join(cells) + f" | `{sig}` |")
    return out
