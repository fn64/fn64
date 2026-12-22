"""Ledger views: latest-main matrix, run diff, signatures, per-ROM history,
per-sha funnel. Text for the CLI, one static HTML page for the dashboard."""
from __future__ import annotations

import json
import os
import re
import socket
import sqlite3
from collections.abc import Iterable
from dataclasses import dataclass, field
from pathlib import Path

import signature as sig
from normalize import RUNTIME_KINDS, nu_ever
import stage_a
import store
from store import EXACT_SHA, write_private

D_RANK = {"none": 0, "D0": 1, "D1": 2, "D2": 3}
# Metrics a diff and the regression alert compare. Each maps a result row to True/False/None (not measured).
METRICS = ("rc0", "A", "B", "C", "NU", "audio", "D1")
METRIC_LABEL = {
    "rc0": "rc==0",
    "A": "Stage A (gate pass)",
    "B": "Stage B (vi_irqs>0)",
    "C": "Stage C (gfx_tasks>0 or raw-kick gfx>0)",
    "NU": "non-uniform image",
    "audio": "nonzero audio",
    "D1": "Stage D1+ (input-responsive)",
    "D": "Stage D tier (D0+ counted)",
}


def metric(row, name: str, kind: str) -> bool | None:
    """True/False/None (not measured). In a runtime run, a crashed row that
    printed no counters counts as not having shown B/C/NU/audio in that run,
    the convention every sweep report uses. A panic or signal record is a
    crash even when the row carries no exit code."""
    value = _metric(row, name)
    if value is None and kind in RUNTIME_KINDS and name in ("B", "C", "NU", "audio") and crashed(row):
        return False
    return value


def crashed(row) -> bool:
    return row["rc"] not in (0, None) or row["signature_class"] in ("panic", "signal")


def _metric(row, name: str) -> bool | None:
    if name == "rc0":
        return None if row["rc"] is None else row["rc"] == 0
    if name == "A":
        return None if row["stage_a"] is None else row["stage_a"] == "pass"
    if name == "B":
        return None if row["vi_irqs"] is None else row["vi_irqs"] > 0
    if name == "C":
        if row["gfx_tasks"] is None and row["raw_kick_gfx"] is None:
            return None
        return (row["gfx_tasks"] or 0) > 0 or (row["raw_kick_gfx"] or 0) > 0
    if name == "NU":
        return None if row["non_uniform"] is None else bool(row["non_uniform"])
    if name == "audio":
        return None if row["audio_nonzero"] is None else bool(row["audio_nonzero"])
    if name == "D1":
        return None if row["d_tier"] is None else D_RANK[row["d_tier"]] >= 2
    raise KeyError(name)


@dataclass
class State:
    """`results` is keyed by ROM key: the normalized-byte-order sha256 where
    rom_alias knows it, else the key the lane wrote. Byte-order twins in one
    run collapse to one row (the one written under the normalized key, else the
    lowest raw key). `raw` is the same snapshot uncollapsed, one row per index
    entry, the way lanes counted before the index was deduplicated."""
    # Run rows with any rekind applied to `kind` and rescope to `scope`; `recorded_kind` and
    # `recorded_scope` keep the lane's.
    runs: list[dict]
    order: dict[int, tuple]
    results: dict[int, dict[str, sqlite3.Row]]
    sig_meta: dict[str, dict] = field(default_factory=dict)
    aliases: dict[str, str] = field(default_factory=dict)
    raw: State | None = None
    twin_disagreements: list[dict] = field(default_factory=list)
    unattributed: list[tuple[int, str]] = field(default_factory=list)
    home: frozenset[str] = field(default_factory=lambda: home_hosts())

    def key_of(self, rom: str) -> str:
        return self.aliases.get(rom, rom)

    def run(self, run_id: int) -> dict:
        return next(r for r in self.runs if r["run_id"] == run_id)

    def main_runs(self) -> list[dict]:
        return sorted((r for r in self.runs if r["scope"] == "main"), key=lambda r: self.order[r["run_id"]])

    def headline_runs(self) -> list[dict]:
        """The main runs the matrix, funnel and scoreboard read (see `evidence_only`)."""
        return [r for r in self.main_runs() if evidence_only(r, self.home) is None]

    def evidence_only(self) -> list[dict]:
        """Main runs kept as evidence (diff, history, A/B bases) but never counted in the headline."""
        return [{"run_id": r["run_id"], "kind": r["kind"], "fn64_sha": r["fn64_sha"], "host": r["host"], "reason": why}
                for r in self.main_runs() if (why := evidence_only(r, self.home)) is not None]

    def comparable(self, a: dict, b: dict) -> bool:
        """Main runs one may be a regression baseline for the other: both counted in the
        headline, or both evidence-only from one host, so a host or settings change never reads
        as a regression."""
        ea, eb = evidence_only(a, self.home), evidence_only(b, self.home)
        return (ea is None) == (eb is None) and (ea is None or a["host"] == b["host"])


def home_hosts() -> frozenset[str]:
    """The census host class: the hosts whose main runs the headline counts. The ledger lives
    on the census host, so by default that is this host; FN64_LEDGER_HOME_HOSTS (comma-separated)
    names them instead. A run recorded with no host predates `--host` and was recorded here."""
    named = os.environ.get("FN64_LEDGER_HOME_HOSTS")
    return frozenset(h.strip() for h in named.split(",") if h.strip()) if named else frozenset({socket.gethostname()})


# Kinds whose headline runs must carry the nightly's canonical settings when they record any.
CANONICAL_KINDS = frozenset({"census-600f"})


def canonical_census() -> tuple[str, dict]:
    import nightly  # the nightly owns the census settings; imported here so it stays standalone

    return nightly.canonical_census()


def evidence_only(run: dict, home: frozenset[str]) -> str | None:
    """Why a main run is evidence only, or None when the headline counts it: a run from
    another host class, or a census run whose recorded identity or policy is not the nightly's
    canonical one. A census run with no identity predates identities and counts until a
    canonical run supersedes it ROM by ROM."""
    if run["host"] is not None and run["host"] not in home:
        return f"recorded on {run['host']}, not the census host"
    if run["kind"] in CANONICAL_KINDS and run["identity"] is not None:
        policy, settings = canonical_census()
        ident = json.loads(run["identity"])
        ident.pop("base", None)
        ident["instrumentation"] = sorted(set(ident["instrumentation"]))
        if run["policy"] != policy or ident != settings:
            return "census settings differ from the nightly's canonical census"
    return None


def run_order(run) -> tuple:
    """Main-history order: the commit time of the measured sha, else when the run
    started; runs at one sha order by start time, so a late upload of an older
    measurement never supersedes a newer one."""
    started = _epoch(run["started_at"]) or 0
    return (run["commit_time"] or started, started, run["run_id"])


def _epoch(iso: str | None) -> float | None:
    if not iso:
        return None
    from datetime import datetime

    return datetime.fromisoformat(iso).timestamp()


def load_state(conn: sqlite3.Connection, index_rows: Iterable[str]) -> State:
    """`index_rows` are the ROM index's sha256 entries. The raw view counts
    each result under the index row `record` fixed for it (results.index_row),
    so adding aliases later never moves it. A result written under a key that
    was never indexed and recorded before index_row existed has no fixed
    row: it counts as the lowest active index row aliased to it now (the
    rule the ledger used before), and `unattributed` lists the gap."""
    # One read transaction: a concurrent `record` commits between these SELECTs otherwise,
    # and results would name a run this snapshot never loaded.
    conn.execute("BEGIN")
    try:
        runs = conn.execute("SELECT * FROM runs ORDER BY run_id").fetchall()
        raw: dict[int, dict[str, sqlite3.Row]] = {r["run_id"]: {} for r in runs}
        for row in conn.execute("SELECT * FROM results"):
            raw[row["run_id"]][row["rom_sha256"]] = row
        meta = {r["signature"]: dict(r) for r in conn.execute("SELECT * FROM signature_meta")}
        resigned = {(r["run_id"], r["rom_sha256"]): r["signature"]
                    for r in conn.execute("SELECT run_id, rom_sha256, signature FROM resign ORDER BY resign_id")}
        aliases = {r["raw_sha256"]: r["rom_key"] for r in conn.execute("SELECT raw_sha256, rom_key FROM rom_alias")}
        rekinded = {r["run_id"]: r["kind"] for r in conn.execute("SELECT run_id, kind FROM rekind ORDER BY rekind_id")}
        rescoped = {r["run_id"]: r["scope"] for r in conn.execute("SELECT run_id, scope FROM rescope ORDER BY rescope_id")}
        attributed = {(r["run_id"], r["rom_sha256"]): r["gate_input"]
                      for r in conn.execute("SELECT run_id, rom_sha256, gate_input FROM gate_input_attr ORDER BY attr_id")}
    finally:
        conn.commit()
    for res in raw.values():
        for rom, row in res.items():
            res[rom] = _nu_reading(row)
    known = {r["run_id"] for r in runs}
    if missing := sorted(set(rekinded) - known):
        raise ValueError(f"rekind names run #{missing[0]}, which the ledger never recorded")
    if missing := sorted(set(rescoped) - known):
        raise ValueError(f"rescope names run #{missing[0]}, which the ledger never recorded")
    runs = [{**dict(r), "kind": rekinded.get(r["run_id"], r["kind"]), "recorded_kind": r["kind"],
             "scope": rescoped.get(r["run_id"], r["scope"]), "recorded_scope": r["scope"]} for r in runs]
    for (run_id, rom), value in attributed.items():
        if run_id not in raw or (rom is not None and rom not in raw[run_id]):
            raise ValueError(f"gate_input_attr names run #{run_id}" + (f" ROM {rom[:12]}" if rom else "") + ", which the ledger never recorded")
    for run_id in {run_id for run_id, _ in attributed}:
        for rom, row in raw[run_id].items():
            value = attributed.get((run_id, rom), attributed.get((run_id, None)))
            if value is not None:
                raw[run_id][rom] = {**dict(row), "gate_input": value}
    for (run_id, rom), signature in resigned.items():
        if rom not in raw.get(run_id, {}):
            raise ValueError(f"resign names run #{run_id} ROM {rom[:12]}, which the ledger never recorded")
        raw[run_id][rom] = {**dict(raw[run_id][rom]), "signature": signature, "signature_class": sig.signature_class(signature)}
    order = {r["run_id"]: run_order(r) for r in runs}
    rows = set(index_rows)
    # Alias keys were admitted as index rows and can outlive the active index.
    known_rows = rows | aliases.keys()
    inferred: dict[str, str] = {}
    for raw_key in sorted(rows):
        if raw_key in aliases:
            inferred.setdefault(aliases[raw_key], raw_key)
    unattributed = sorted((row["run_id"], row["rom_sha256"]) for res in raw.values() for row in res.values()
                          if not row["index_row"] and row["rom_sha256"] not in known_rows)

    def row_of(row) -> str:
        if row["index_row"]:
            return row["index_row"]
        key = row["rom_sha256"]
        return key if key in known_rows else inferred.get(key, key)
    raw_rows, _ = _collapse(runs, raw, row_of)
    home = home_hosts()
    raw_state = State(runs, order, raw_rows, meta, home=home)
    results, disagreements = _collapse(runs, raw, lambda row: aliases.get(row["rom_sha256"], row["rom_sha256"]))
    return State(runs, order, results, meta, aliases, raw_state, disagreements, unattributed, home)


def _nu_reading(row) -> dict:
    """NU as ever reached, read from the stored source row, so rows recorded
    under the last-frame reading count the same as new ones. `nu_basis` is
    "ever", or "fallback" where the row carries no first_nonuniform_field."""
    try:
        src = json.loads(row["raw"]) if row["raw"] else {}
    except ValueError:
        src = {}
    ever = nu_ever(src) if isinstance(src, dict) else None
    if ever is None:
        return {**dict(row), "nu_basis": None if row["non_uniform"] is None else "fallback"}
    return {**dict(row), "non_uniform": int(ever), "nu_basis": "ever"}


def _collapse(runs, raw, key_of) -> tuple[dict[int, dict[str, sqlite3.Row]], list[dict]]:
    """Group each run's rows by key_of; keep the row written under the key
    itself, else the lowest written key. Report groups whose rows disagree."""
    out: dict[int, dict[str, sqlite3.Row]] = {}
    disagreements = []
    for run in runs:
        groups: dict[str, list[sqlite3.Row]] = {}
        for row in raw[run["run_id"]].values():
            groups.setdefault(key_of(row), []).append(row)
        chosen = {}
        for key, rows in groups.items():
            rows.sort(key=lambda r: (r["rom_sha256"] != key, r["rom_sha256"]))
            chosen[key] = rows[0]
            if len(rows) > 1:
                differ = [m for m in METRICS if len({metric(r, m, run["kind"]) for r in rows}) > 1]
                differ += ["D tier"] if len({r["d_tier"] for r in rows}) > 1 else []
                if run["kind"] == "aot-gate":
                    gate_evidence = {(r["gate_input"], stage_a.verdict(json.loads(r["raw"] or "{}"),
                                                                      run["fn64_sha"], r["gate_input"])) for r in rows}
                    if len(gate_evidence) > 1:
                        differ.append("Stage A evidence")
                if differ or len({r["signature"] for r in rows}) > 1:
                    disagreements.append({"run_id": run["run_id"], "rom": key, "metrics": differ,
                                          "signatures": sorted({r["signature"] or "" for r in rows})})
        out[run["run_id"]] = chosen
    return out, disagreements


def key_titles(state: State, index: list[dict]) -> dict[str, str]:
    """Display titles by ROM key, from the index file names; a twin pair shows
    the title of the file already listed under the normalized key."""
    out: dict[str, str] = {}
    for e in sorted(index, key=lambda e: state.key_of(e["sha256"]) != e["sha256"]):
        out.setdefault(state.key_of(e["sha256"]), Path(e.get("path") or "").stem)
    return out


def index_keys(state: State, index: list[dict]) -> list[str]:
    """The index's ROMs as ROM keys, first occurrence order, twins once."""
    return list(dict.fromkeys(state.key_of(e["sha256"]) for e in index))


def run_name(run) -> str:
    sha = (run["fn64_sha"] or "?")[:8]
    return f"#{run['run_id']} {run['kind']} @{sha} {run['label']}"


# --- latest-main matrix -----------------------------------------------------------

STAGE_COLUMNS = ("A", "B", "C", "NU", "D")
# The matrix and funnel read each stage from one run kind so a longer or shorter
# horizon never flips a ROM; other kinds show in history and diff.
# 600 fields is the canonical horizon: C and NU come from census-600f.
# sweep-60f stays as an early-warning column (EARLY_KINDS) and, being short of
# the horizon, is never a regression basis on its own (EARLY_WARNING_KINDS).
STAGE_KINDS = {"A": "aot-gate", "B": "sweep-60f", "C": "census-600f", "NU": "census-600f", "D": "stage-d"}
EARLY_KINDS = {**STAGE_KINDS, "C": "sweep-60f", "NU": "sweep-60f"}
EARLY_WARNING_KINDS = frozenset({"sweep-60f"})


def latest_matrix(state: State, roms: list[str], kinds: dict[str, str] = STAGE_KINDS) -> dict[str, dict]:
    """Per ROM, per stage: the latest measured result among headline runs (main
    scope, not evidence only) of that stage's kind in `kinds`. `signature` is the latest census-600f
    failure, else the latest sweep-60f one, else the Stage D blocker;
    `refusal` is the latest Stage A refusal."""
    def blank():
        return {"stages": {}, "signature": None, "sig_run": None, "sig60": None, "sig60_run": None, "refusal": None, "refusal_run": None, "d_sig": None, "d_run": None}

    out = {rom: blank() for rom in roms}
    for run in state.headline_runs():
        kind = run["kind"]
        for rom, row in state.results[run["run_id"]].items():
            cell = out.setdefault(rom, blank())
            for stage in STAGE_COLUMNS:
                if kinds[stage] != kind:
                    continue
                if stage == "D":
                    if measured_tier(row) is not None:
                        cell["stages"]["D"] = (row["d_tier"], run["run_id"])
                    continue
                value = metric(row, stage, kind)
                if value is not None:
                    cell["stages"][stage] = (value, run["run_id"])
            if kind == "census-600f":
                cell["signature"], cell["sig_run"] = row["signature"], run["run_id"]
            elif kind == "sweep-60f":
                cell["sig60"], cell["sig60_run"] = row["signature"], run["run_id"]
            elif kind == "aot-gate" and row["stage_a"] is not None:
                cell["refusal"], cell["refusal_run"] = (row["signature"] if row["stage_a"] == "refuse" else None), run["run_id"]
            elif kind == "stage-d" and measured_tier(row) is not None:
                cell["d_sig"], cell["d_run"] = row["signature"], run["run_id"]
    for cell in out.values():
        if cell["sig_run"] is None and cell["sig60_run"] is not None:
            cell["signature"], cell["sig_run"] = cell["sig60"], cell["sig60_run"]
        if cell["signature"] is None and cell["d_sig"]:
            cell["signature"], cell["sig_run"] = cell["d_sig"], cell["d_run"]
    return out


# --- diff ------------------------------------------------------------------------

def diff_runs(state: State, a: int, b: int) -> dict[str, dict[str, list[str]]]:
    ra, rb = state.results[a], state.results[b]
    ka, kb = state.run(a)["kind"], state.run(b)["kind"]
    common = sorted(set(ra) & set(rb))
    out = {}
    for m in METRICS:
        up, down, measured = [], [], []
        for rom in common:
            va, vb = metric(ra[rom], m, ka), metric(rb[rom], m, kb)
            if va is None or vb is None:
                continue
            measured.append((va, vb))
            if vb and not va:
                up.append(rom)
            elif va and not vb:
                down.append(rom)
        # A metric neither run ever printed (only crash-implied False) is not a measurement.
        printed = any(_metric(ra[r], m) is not None or _metric(rb[r], m) is not None for r in common)
        if measured and printed:
            out[m] = {"up": up, "down": down, "a": sum(bool(x) for x, _ in measured),
                      "b": sum(bool(y) for _, y in measured), "n": len(measured)}
    tiers = [(rom, ra[rom]["d_tier"], rb[rom]["d_tier"]) for rom in common if ra[rom]["d_tier"] and rb[rom]["d_tier"]]
    if tiers:
        out["D"] = {"up": [r for r, x, y in tiers if D_RANK[y] > D_RANK[x]], "down": [r for r, x, y in tiers if D_RANK[y] < D_RANK[x]],
                    "a": sum(D_RANK[x] > 0 for _, x, _ in tiers), "b": sum(D_RANK[y] > 0 for _, _, y in tiers), "n": len(tiers)}
    return out


RUNTIME_LADDER = ("B", "C", "NU")


def measured_tier(row) -> str | None:
    """The Stage D tier, or None when Stage D judged nothing: a no_record
    verdict is unmeasured, not tier none."""
    return None if row["d_tier"] is None or row["d_blocker"] == "no_record" else row["d_tier"]


def stage_reached(row, kind: str) -> tuple[str, int, int | None] | None:
    """The highest stage a ROM reached in one run, its rank, and how far it got
    (VI fields reached; runtime kinds only). None when the run kind has no
    ladder or the row measured none of it. Runtime ladder: none < B (VI
    live) < C (gfx tasks) < NU (non-uniform image), the highest rung shown
    counting; aot-gate: none < A; stage-d: the tier; discover and boot
    capture: failed < ok."""
    if kind in RUNTIME_KINDS:
        shown = [metric(row, m, kind) for m in RUNTIME_LADDER]
        if all(v is None for v in shown):
            return None
        rank = max((i + 1 for i, v in enumerate(shown) if v), default=0)
        return (RUNTIME_LADDER[rank - 1] if rank else "none", rank, row["vi_fields"])
    if kind == "stage-d":
        tier = measured_tier(row)
        return None if tier is None else (tier, D_RANK[tier], row["vi_fields"])
    value = metric(row, "A" if kind == "aot-gate" else "rc0", kind)
    if value is None:
        return None
    return ("A" if kind == "aot-gate" else "ok", 1, None) if value else ("none" if kind == "aot-gate" else "failed", 0, None)


def _first_gfx_field(row) -> int | None:
    try:
        value = json.loads(row["raw"] or "{}").get("first_gfx_field")
    except ValueError:
        return None
    return value if isinstance(value, int) and not isinstance(value, bool) and value >= 0 else None


# A perf row regresses when its ms/VI rises by more than this fraction over
# the previous main run's, or when a ROM that measured now fails to.
PERF_REGRESSION = 0.05


def perf_regression(prev, row) -> str | None:
    a, b = prev["ms_per_vi"], row["ms_per_vi"]
    if a is None:
        return None
    if b is None:
        return f"perf {a:.2f} ms/VI -> failed ({row['signature'] or 'no measurement'})"
    if b > a * (1 + PERF_REGRESSION):
        return f"perf {a:.2f} -> {b:.2f} ms/VI (+{(b / a - 1) * 100:.1f}%)"
    return None


def regression(prev, row, kind: str) -> str | None:
    """A regression is a drop in the highest stage reached, or, at the same
    stage, a crash at fewer VI fields than the earlier run reached. A drop
    needs evidence: the earlier run's top rung must be measured and lost in
    the new run (False, which includes a crash that printed no counters); a
    rung the new run did not measure leaves the stage unknown, not lower. A crash on
    its own is not one: a ROM that now reaches gfx tasks and then panics has
    progressed from a clean run that never submitted one. Fields count only
    when the new run crashed: a run that exits cleanly or hits a wall or CPU
    cap short of the horizon stopped because of host speed, not the ROM.
    Perf kinds compare ms/VI instead (`perf_regression`)."""
    if kind in store.PERF_KINDS:
        return perf_regression(prev, row)
    a, b = stage_reached(prev, kind), stage_reached(row, kind)
    if a is None or b is None:
        return None
    if b[1] < a[1]:
        if kind in RUNTIME_KINDS and metric(row, a[0], kind) is not False:
            return None
        return f"stage {a[0]} -> {b[0]}"
    if (b[1] == a[1] and a[2] is not None and b[2] is not None and b[2] < a[2]
            and crashed(row) and not row["timed_out"]):
        return f"fields {a[2]} -> {b[2]} at stage {b[0]}"
    return None


# Changes before which a run's knobs did not measure what they say. Before
# 3b7d4c91f (#326) the PIF refreshed pad state only on the SI write (about
# 1 Hz), so a `--press-a-at` press never reached the game: a run with it
# measured the attract or title loop, the same as a run without it.
INPUT_BOUNDARIES = (
    {"change": "3b7d4c91f73af7eaa801db13b487c5dec28d4ae4", "issue": 326,
     "why": "A-press input reaches the game only from here"},
)
_PRESS = re.compile(r"--press-a-at\s+\d|press[- _]?a(?:[- _]?at)?\s*@?\s*\d", re.I)


def presses(run: dict) -> bool:
    """The run pressed A, as its runner flags or knobs say."""
    return any(_PRESS.search(run.get(field) or "") for field in ("flags", "knobs"))


def input_boundary(prev_run: dict, run: dict, contains) -> dict | None:
    """The input boundary two runs straddle such that their rows do not measure
    the same thing: one side is built past the change and pressed (input
    reached the game), the other is not past it (input could not). A side not
    past it measured no input with or without a press, so a pair whose later
    side did not press still compares. `contains(change, sha)` is True, False,
    or None when git cannot tell; None compares as before."""
    for b in INPUT_BOUNDARIES:
        sides = [contains(b["change"], r["fn64_sha"]) for r in (prev_run, run)]
        if None in sides or sides[0] == sides[1]:
            continue
        if presses((prev_run, run)[sides.index(True)]):
            return b
    return None


def input_dependent(what: str, kind: str) -> bool:
    """A stage drop that input can cause: from C or NU to a rung that still has
    VI live, or any Stage D drop. A drop to no VI at all, and a crash-field
    drop, still compare."""
    words = what.split()
    return words[0] == "stage" and (kind == "stage-d" or (words[1] in ("C", "NU") and words[3] != "none"))


def gate_inputs_differ(prev, row) -> bool:
    """Both rows record a gate input and they differ: a cold gate recompiles only
    what it finds unaided, a capture gate also what a boot capture reached, so
    the two do not measure the same thing."""
    a, b = prev["gate_input"], row["gate_input"]
    return a is not None and b is not None and a != b


def regressions_vs_previous(state: State, run_id: int, base: str | None = None, contains=None,
                            held: list | None = None) -> list[dict]:
    """ROMs in `run_id` that regressed (see `regression`) against a main-scope
    result of the same kind. A main run is compared with the latest earlier one,
    in main-history order. A candidate is compared only with main runs measured
    at `base`, the main commit it was built on: a main run at any other commit
    differs by every change between the two, so its rows say nothing about the
    candidate's own change. No base, or no main run at it: nothing to compare.
    Candidate runs never become the baseline. With `contains` (see
    `input_boundary`), a drop `input_dependent` on across an input boundary is
    not a regression; it goes to `held` with the boundary instead. A row is
    compared with the latest earlier row at the same gate input
    (`gate_inputs_differ`); a drop from a later row at the other input goes to
    `held` with both inputs."""
    run = state.run(run_id)
    kind = run["kind"]
    if run["scope"] == "main":
        earlier = sorted((r for r in state.runs if r["kind"] == kind and r["scope"] == "main" and r["run_id"] != run_id
                          and state.order[r["run_id"]] < state.order[run_id] and state.comparable(r, run)),
                         key=lambda r: state.order[r["run_id"]])
    elif base is None:
        return []
    else:
        earlier = sorted((r for r in state.runs if r["kind"] == kind and r["scope"] == "main" and r["fn64_sha"] == base),
                         key=lambda r: state.order[r["run_id"]])
    out = []
    for rom, row in sorted(state.results[run_id].items()):
        holding = [p for p in reversed(earlier) if rom in state.results[p["run_id"]]]
        prev_run = next((p for p in holding if not gate_inputs_differ(state.results[p["run_id"]][rom], row)), None)
        if held is not None and holding and holding[0] is not prev_run:
            other = state.results[holding[0]["run_id"]][rom]
            if what := regression(other, row, kind):
                held.append({"rom": rom, "regression": what, "run_id": run_id, "prev_run_id": holding[0]["run_id"],
                             "gate_input": [other["gate_input"], row["gate_input"]]})
        if prev_run is None:
            continue
        prev = state.results[prev_run["run_id"]][rom]
        what = regression(prev, row, kind)
        if what and contains and input_dependent(what, kind) and (b := input_boundary(prev_run, run, contains)):
            if held is not None:
                held.append({"rom": rom, "regression": what, "run_id": run_id, "prev_run_id": prev_run["run_id"],
                             "boundary": b})
            continue
        if what:
            out.append({
                "rom": rom, "regression": what, "run_id": run_id, "kind": run["kind"], "fn64_sha": run["fn64_sha"],
                "prev_run_id": prev_run["run_id"], "prev_fn64_sha": prev_run["fn64_sha"],
                "rule": "perf-ms-per-vi" if kind in store.PERF_KINDS else "stage-reached", "first_gfx_field": [_first_gfx_field(prev), _first_gfx_field(row)],
                "signature": row["signature"], "prev_signature": prev["signature"],
            })
    return out


def stage_regressions(state: State, run_a: int, run_b: int) -> list[dict]:
    """`regression` between two runs of one kind, over the ROMs both hold."""
    kind = state.run(run_b)["kind"]
    a, b = state.results[run_a], state.results[run_b]
    return [{"rom": rom, "regression": what} for rom in sorted(set(a) & set(b)) if (what := regression(a[rom], b[rom], kind))]


# --- reuse -----------------------------------------------------------------------

# Timings measure the host on the day, not the ROM: a reused row never carries them.
TIMING_FIELDS = ("elapsed", "elapsed_s", "elapsed_secs", "secs", "cpu", "fields_per_s", "fields_per_wall_s",
                 "fields_per_second", "pump_thread_cpu_ms_per_field", "ms_per_vi", "trials_ms", "field_cpu_ns", "load1")


STAGE_D_NON_REUSABLE_BLOCKERS = frozenset({
    "timeout",
    "probe_timeout",
    "probe_missing",
    "control_missing",
    "no_record",
    "short_run",
    "nondeterministic",
    "muted_run_failed",
})
STAGE_D_CRASH_BLOCKER_PREFIXES = ("crash:", "late_crash:", "probe_crash:")


def _stage_d_verdict_complete(row) -> bool:
    """Validate that a stored Stage D row holds a complete, non-crashing, non-truncated verdict."""
    if measured_tier(row) is None:
        return False
    if row["signature_class"] in ("panic", "signal", "timeout"):
        return False
    blocker = row["d_blocker"]
    if blocker is not None:
        if blocker.startswith(STAGE_D_CRASH_BLOCKER_PREFIXES) or blocker in STAGE_D_NON_REUSABLE_BLOCKERS:
            return False
    try:
        raw = json.loads(row["raw"] or "")
    except (TypeError, ValueError):
        return False
    if not isinstance(raw, dict) or not raw:
        return False
    for key in ("d0", "d1", "d2"):
        if not isinstance(raw.get(key), bool):
            return False
    if not raw["d0"]:
        return False
    if raw.get("timed_out") is not False:
        return False
    if raw.get("crash") is not None or raw.get("control_crash") is not None:
        return False
    fields = raw.get("fields")
    if isinstance(fields, bool) or not isinstance(fields, int) or fields <= 0:
        return False
    raw_blocker = raw.get("blocker")
    if raw_blocker is not None:
        if not isinstance(raw_blocker, str) or not raw_blocker:
            return False
        if raw_blocker.startswith(STAGE_D_CRASH_BLOCKER_PREFIXES) or raw_blocker in STAGE_D_NON_REUSABLE_BLOCKERS:
            return False
    if not raw["d2"] and not raw_blocker:
        return False
    for detail_key in ("d1_detail", "probe_detail"):
        detail = raw.get(detail_key)
        if isinstance(detail, dict) and detail.get("verdict") in ("muted_run_failed", "nondeterministic"):
            return False
    return True


def _aot_parity_row_reusable(row) -> bool:
    """For aot-600f rows, unconditionally require explicit parity pass evidence with both arms
    complete, rc==0, completed outcomes, and explicit False timeout flags. Fails closed when
    any required field is absent."""
    try:
        raw = json.loads(row["raw"] or "")
    except (TypeError, ValueError):
        return False
    if not isinstance(raw, dict):
        return False
    if isinstance(row["rc"], bool) or row["rc"] != 0:
        return False
    if raw.get("timed_out") is not False:
        return False
    if raw.get("aot_timed_out") is not False or raw.get("dynamic_timed_out") is not False:
        return False
    if raw.get("parity_ok") is not True or raw.get("parity_status") != "pass":
        return False
    if raw.get("parity_counters_match") is not True or raw.get("parity_checkpoints_match") is not True:
        return False
    if raw.get("aot_complete") is not True or raw.get("dynamic_complete") is not True:
        return False
    if raw.get("aot_outcome") != "completed" or raw.get("dynamic_outcome") != "completed":
        return False
    aot_rc = raw.get("aot_rc")
    dyn_rc = raw.get("dynamic_rc")
    if isinstance(aot_rc, bool) or aot_rc != 0:
        return False
    if isinstance(dyn_rc, bool) or dyn_rc != 0:
        return False
    return True


def reusable(row, kind: str) -> bool:
    """A complete correctness result: keyed, measured, and not cut short by a
    timeout. Perf rows are timings and are never reused."""
    if kind in store.PERF_KINDS or row["result_key"] is None or row["timed_out"]:
        return False
    if sig.signature_class(row["signature"]) == "timeout":
        return False
    if kind == "stage-d":
        return _stage_d_verdict_complete(row)
    if row["rc"] in (None, -999):
        return False
    if kind == "aot-600f" and not _aot_parity_row_reusable(row):
        return False
    return kind not in RUNTIME_KINDS or stage_reached(row, kind) is not None


def reuse_lookup(state: State, kind: str, keys: dict[str, str]) -> dict[str, tuple[dict, sqlite3.Row]]:
    """For each ROM whose result key `keys` names, the latest main run (in main
    history order) holding a reusable result under that key, and that result.
    Only main runs count: a candidate's rows are never main evidence."""
    raw = state.raw or state
    wanted = {k: rom for rom, k in keys.items()}
    found: dict[str, tuple[dict, sqlite3.Row]] = {}
    if kind == "aot-gate":
        from nightly_stage_a import STAGE_A_POLICY
    else:
        STAGE_A_POLICY = None

    for run in sorted(raw.runs, key=lambda r: raw.order[r["run_id"]]):
        if run["scope"] != "main" or run["kind"] != kind:
            continue
        for row in raw.results[run["run_id"]].values():
            rom = wanted.get(row["result_key"])
            if rom is None or not reusable(row, kind):
                continue
            if kind == "aot-gate" and run["policy"] == STAGE_A_POLICY:
                source = json.loads(row["raw"] or "{}")
                if (run["recorded_scope"] != "main" or run["recorded_kind"] != kind
                        or run["sha_confidence"] not in EXACT_SHA or row["gate_input"] != "cold"
                        or stage_a.verdict(source, run["fn64_sha"], "cold") is None):
                    continue
            found[rom] = (run, row)
    return found


def reused_row(run: dict, row) -> dict:
    """The stored row as a runner would write it again, without timings, with
    where it came from."""
    out = {k: v for k, v in json.loads(row["raw"] or "{}").items() if k not in TIMING_FIELDS}
    out["reused_from"] = {"run_id": run["run_id"], "fn64_sha": run["fn64_sha"], "label": run["label"],
                          "result_key": row["result_key"]}
    return out


# --- perf ------------------------------------------------------------------------

def perf_hotspots(row) -> list[dict]:
    """A perf row's top self-time frames, [{"frame", "share"}], share of its profile."""
    try:
        return json.loads(row["raw"] or "{}").get("hotspots") or []
    except ValueError:
        return []


def shared_hotspots(rows: Iterable, top: int = 10) -> list[dict]:
    """Frames by mean self-time share across the rows (a frame absent from a
    row counts 0 there), with how many rows have it in their top list."""
    rows = list(rows)
    total: dict[str, float] = {}
    seen: dict[str, int] = {}
    for row in rows:
        for h in perf_hotspots(row):
            total[h["frame"]] = total.get(h["frame"], 0.0) + h["share"]
            seen[h["frame"]] = seen.get(h["frame"], 0) + 1
    ranked = sorted(total, key=lambda f: (-total[f], f))[:top]
    return [{"frame": f, "share": total[f] / len(rows), "ranks": seen[f]} for f in ranked]


def perf_trend(state: State, last: int = 8) -> dict:
    """The latest `last` main perf runs, oldest first, and each ROM's ms/VI
    in them (None: no row, or the run did not measure)."""
    runs = sorted((r for r in state.runs if r["kind"] in store.PERF_KINDS and r["scope"] == "main"),
                  key=lambda r: state.order[r["run_id"]])[-last:]
    roms = sorted({rom for r in runs for rom in state.results[r["run_id"]]})
    series = {}
    for rom in roms:
        rows = [state.results[r["run_id"]].get(rom) for r in runs]
        rank = next((json.loads(row["raw"] or "{}").get("rank") for row in reversed(rows) if row is not None), None)
        series[rom] = {"rank": rank, "ms": [row["ms_per_vi"] if row is not None else None for row in rows],
                       "signature": next((row["signature"] for row in reversed(rows) if row is not None), None),
                       "hotspots": next((perf_hotspots(row) for row in reversed(rows) if row is not None), [])}
    latest = state.results[runs[-1]["run_id"]].values() if runs else []
    return {"runs": runs, "roms": series, "shared": shared_hotspots(r for r in latest if r["ms_per_vi"] is not None)}


# --- funnel ----------------------------------------------------------------------

def funnel(state: State, total: int) -> list[dict]:
    """Per main sha: cumulative latest-per-ROM state over headline runs up to that sha."""
    acc: dict[str, dict] = {}
    rows, seen = [], []
    for run in state.headline_runs():
        for rom, row in state.results[run["run_id"]].items():
            cell = acc.setdefault(rom, {})
            for m in ("A", "B", "C", "NU"):
                v = metric(row, m, run["kind"]) if STAGE_KINDS[m] == run["kind"] else None
                if v is not None:
                    cell[m] = v
            if row["d_tier"] is not None and run["kind"] == STAGE_KINDS["D"]:
                cell["D"] = row["d_tier"]
        key = run["fn64_sha"] or f"run{run['run_id']}"
        entry = {
            "sha": run["fn64_sha"], "label": run["label"], "run_id": run["run_id"], "kind": run["kind"],
            "total": total,
            "A": sum(c.get("A") is True for c in acc.values()),
            "B": sum(c.get("B") is True for c in acc.values()),
            "C": sum(c.get("C") is True for c in acc.values()),
            "NU": sum(c.get("NU") is True for c in acc.values()),
            "D1": sum(D_RANK.get(c.get("D"), 0) >= 2 for c in acc.values()),
            "D2": sum(c.get("D") == "D2" for c in acc.values()),
            "measured": {m: sum(m in c for c in acc.values()) for m in ("A", "B", "C", "NU", "D")},
        }
        if seen and seen[-1] == key:
            rows[-1] = entry
        else:
            rows.append(entry)
            seen.append(key)
    return rows


# --- same-build A->D chain -----------------------------------------------------------

IMAGE_KINDS = ("sweep-60f", "sweep-180f", "census-600f", "census-1800f", "aot-60f", "aot-600f", "reel")
CHAIN_STEPS = ("A", "image", "D0", "D1", "D2")


def chain(state: State, sha: str, roms: list[str], mode: str | None = None) -> dict:
    """Per ROM at one fn64 commit: the Stage A gate result, the image run
    (B, C and NU all true), and the Stage D tier, each from runs that measured
    exactly that commit. `mode` keeps image and D runs that recorded that exec
    mode (the gate is the AOT compile itself). Each link names its run and run
    key; a chain reaching D says whether image and D ran on one recorded build
    (True), on two (False), or that a build is not recorded (None).
    `standalone` counts each link alone at this commit. `earlier_a` takes A
    from the latest main-scope gate at an earlier commit, for commits the gate
    never ran on: a different build, so never part of the same-build chain."""
    # Attributed shas (landed-pr, worktree-base, mtime-main) did not measure this tree.
    at = [r for r in state.runs if r["fn64_sha"] == sha and r["sha_confidence"] in EXACT_SHA]
    ordered = sorted(at, key=lambda r: state.order[r["run_id"]])
    when = min((r["commit_time"] for r in at if r["commit_time"]), default=None)
    gates_before = sorted((r for r in state.runs if r["kind"] == "aot-gate" and r["scope"] == "main" and r["fn64_sha"] != sha
                           and when is not None and r["commit_time"] and r["commit_time"] <= when),
                          key=lambda r: state.order[r["run_id"]])

    def walk(reached, counts, unmeasured):
        for step in CHAIN_STEPS:
            if reached[step] is None:
                unmeasured[step] += 1
                return
            if not reached[step]:
                return
            counts[step] += 1

    def latest(rom, kinds, want_mode):
        hit = None
        for run in ordered:
            if run["kind"] in kinds and (want_mode is None or run["exec_mode"] == want_mode):
                row = state.results[run["run_id"]].get(rom)
                if row is not None and (run["kind"] != "stage-d" or measured_tier(row) is not None):
                    hit = (run, row)
        return hit

    zero = lambda: {step: 0 for step in CHAIN_STEPS}
    per_rom, counts, unmeasured = {}, zero(), zero()
    standalone, standalone_measured = zero(), zero()
    early = {"reached": zero(), "unmeasured": zero(), "gate_runs": set()}
    builds = {"same": 0, "different": 0, "unknown": 0}
    for rom in roms:
        a, img, d = latest(rom, ("aot-gate",), None), latest(rom, IMAGE_KINDS, mode), latest(rom, ("stage-d",), mode)
        a_pass = None if a is None else metric(a[1], "A", "aot-gate")
        image = None
        if img is not None:
            vals = [metric(img[1], m, img[0]["kind"]) for m in ("B", "C", "NU")]
            image = None if None in vals else all(vals)
        tier = measured_tier(d[1]) if d is not None else None
        reached = {"A": a_pass, "image": image,
                   "D0": None if tier is None else D_RANK[tier] >= 1,
                   "D1": None if tier is None else D_RANK[tier] >= 2,
                   "D2": None if tier is None else D_RANK[tier] >= 3}
        walk(reached, counts, unmeasured)
        for step in CHAIN_STEPS:
            if reached[step] is not None:
                standalone_measured[step] += 1
                standalone[step] += bool(reached[step])
        prior = None
        for run in gates_before:
            row = state.results[run["run_id"]].get(rom)
            if row is not None:
                prior = (run, row)
        if prior is not None:
            early["gate_runs"].add(prior[0]["run_id"])
        walk({**reached, "A": a_pass if a is not None else (None if prior is None else metric(prior[1], "A", "aot-gate"))},
             early["reached"], early["unmeasured"])
        same = None
        if img is not None and d is not None and img[0]["build_key"] and d[0]["build_key"]:
            same = img[0]["build_key"] == d[0]["build_key"]
        if reached["A"] and reached["image"] and reached["D0"]:
            builds["same" if same else "unknown" if same is None else "different"] += 1
        per_rom[rom] = {
            "A": a_pass, "image": image, "tier": tier, "same_build": same,
            "runs": {k: (v[0]["run_id"] if v else None) for k, v in (("A", a), ("image", img), ("D", d))},
        }
    used = sorted({rid for c in per_rom.values() for rid in c["runs"].values() if rid is not None})
    return {
        "sha": sha, "mode": mode, "roms": len(roms), "reached": counts, "unmeasured": unmeasured, "d_builds": builds,
        "standalone": standalone, "standalone_measured": standalone_measured,
        "earlier_a": {"reached": early["reached"], "unmeasured": early["unmeasured"],
                      "gate_runs": [{"run_id": rid, "fn64_sha": state.run(rid)["fn64_sha"]} for rid in sorted(early["gate_runs"])]},
        "runs": [{"run_id": rid, "kind": state.run(rid)["kind"],
                  "exec_mode": state.run(rid)["exec_mode"], "build_key": state.run(rid)["build_key"],
                  "run_key": state.run(rid)["run_key"]} for rid in used],
        "per_rom": per_rom,
    }


# --- scoreboard ----------------------------------------------------------------------

SCOREBOARD_DEFINITIONS = {
    "stage_a_passed": "Cold Stage A passes at the selected main revision",
    "stage_a_cold_tested": "Completed cold attempts in the selected comparable run series",
    "stage_a_assisted_tested": "Completed capture attempts in one comparable series at the cold revision",
    "stage_a_assisted_passed": "Capture successes with a completed gate report",
    "stage_a_assisted_modeled": "Capture successes whose gate report records modeled RSP tasks",
    "stage_a_assisted_unmodeled": "Capture successes whose gate report records zero modeled RSP tasks",
    "stage_a_union_passed": "Same-revision union of cold and capture successes",
    "stage_b_live_vi": "ROMs whose latest main-scope sweep-60f result has vi_irqs > 0, whatever its exit code",
    "stage_b_clean": "stage_b_live_vi ROMs whose result exited 0",
    "stage_b_crashed_after_boot": "stage_b_live_vi ROMs that booted and then panicked; the probe's panic hook printed their counters",
    "stage_b_other": "stage_b_live_vi ROMs that exited nonzero without panic-hook counters",
    "stage_c_rendered_gfx": "ROMs whose latest main-scope census-600f result has gfx_tasks > 0 or a raw-kick gfx start",
    "stage_c_nonuniform": "ROMs whose latest main-scope census-600f result ever presented a non-uniform image "
                          "(first_nonuniform_field >= 0; a row without it falls back to its other NU fields)",
    "stage_c_nonuniform_fallback": "stage_c_nonuniform ROMs whose row carries no first_nonuniform_field",
    "stage_c_rendered_gfx_60f": "early warning, not the canonical count: stage_c_rendered_gfx read from the latest main-scope sweep-60f",
    "stage_c_nonuniform_60f": "early warning, not the canonical count: stage_c_nonuniform read from the latest main-scope sweep-60f",
    "stage_d_measured": "ROMs with a Stage D verdict in a main-scope stage-d run",
    "stage_d1_input_responsive": "ROMs whose latest Stage D tier is D1 or D2",
    "stage_d_playable": "ROMs whose latest Stage D tier is D2",
}


def counters_from(row) -> str | None:
    """A row recorded by a ledger older than schema 5, or by an older checkout
    writing into a newer ledger, has no counters_from column value; its stored
    source row still names it."""
    if row["counters_from"] is not None:
        return row["counters_from"]
    raw = json.loads(row["raw"]) if row["raw"] else {}
    return raw.get("counters_from") if isinstance(raw, dict) else None


def scoreboard(state: State, index: list[dict]) -> dict:
    """Headline numbers over distinct ROMs (normalized sha256), with the same
    counts over index rows beside them, each naming the runs it reads.
    A unique index uses the normalized projection for both counts so results
    attributed to retired twin rows still contribute."""
    keys = index_keys(state, index)
    rows = [e["sha256"] for e in index]

    revision, cold, assisted = stage_a.columns(state, set(keys))
    stage_a_sets = {
        "stage_a_passed": cold.passed,
        "stage_a_cold_tested": cold.tested,
        "stage_a_assisted_tested": assisted.tested,
        "stage_a_assisted_passed": assisted.passed,
        "stage_a_assisted_modeled": assisted.modeled,
        "stage_a_assisted_unmodeled": assisted.passed - assisted.modeled,
        "stage_a_union_passed": cold.passed | assisted.passed,
    }

    def tally(st: State, roms: list[str]) -> dict:
        m = latest_matrix(st, roms)
        cells = [m[r] for r in roms]
        stage = lambda name: sum(1 for c in cells if name in c["stages"] and c["stages"][name][0] is True)
        early = latest_matrix(st, roms, EARLY_KINDS)
        early_stage = lambda name: sum(1 for r in roms if early[r]["stages"].get(name, (None,))[0] is True)
        b_rows = [st.results[m[r]["stages"]["B"][1]][r] for r in roms if m[r]["stages"].get("B", (None,))[0] is True]
        crashed_after_boot = sum(1 for row in b_rows if row["rc"] != 0 and counters_from(row) == store.PANIC_HOOK)
        clean = sum(1 for row in b_rows if row["rc"] == 0)
        tiers = [c["stages"]["D"][0] for c in cells if "D" in c["stages"]]
        return {"total": len(roms),
                **{name: sum(state.key_of(r) in members for r in roms) for name, members in stage_a_sets.items()},
                "stage_b_live_vi": stage("B"),
                "stage_b_clean": clean, "stage_b_crashed_after_boot": crashed_after_boot,
                "stage_b_other": len(b_rows) - clean - crashed_after_boot,
                "stage_c_rendered_gfx": stage("C"), "stage_c_nonuniform": stage("NU"),
                "stage_c_nonuniform_fallback": sum(
                    1 for r in roms if m[r]["stages"].get("NU", (None,))[0] is True
                    and st.results[m[r]["stages"]["NU"][1]][r]["nu_basis"] == "fallback"),
                "stage_c_rendered_gfx_60f": early_stage("C"), "stage_c_nonuniform_60f": early_stage("NU"),
                "stage_d_measured": len(tiers), "stage_d1_input_responsive": sum(D_RANK[t] >= 2 for t in tiers),
                "stage_d_playable": sum(t == "D2" for t in tiers),
                "runs": sorted(cold.runs | assisted.runs |
                               {v[1] for c in cells for name, v in c["stages"].items() if name != "A"})}

    distinct = tally(state, keys)
    by_rows = dict(distinct) if len(keys) == len(rows) else tally(state.raw or state, rows)
    return {"distinct": distinct, "rows": by_rows, "definitions": SCOREBOARD_DEFINITIONS,
            "evidence_only": state.evidence_only(),
            "stage_a_reference": {"revision": revision, "complete": bool(keys) and cold.tested == set(keys),
                                  "cold_runs": sorted(cold.runs), "assisted_runs": sorted(assisted.runs),
                                  "fingerprint": stage_a.fingerprint(revision, [(r, state.key_of(r)) for r in rows], cold)},
            "runs": [{"run_id": rid, "kind": state.run(rid)["kind"], "fn64_sha": state.run(rid)["fn64_sha"],
                      "sha_confidence": state.run(rid)["sha_confidence"]} for rid in distinct["runs"]]}


# --- signatures ------------------------------------------------------------------

def signature_table(state: State, matrix: dict[str, dict]) -> list[dict]:
    now: dict[str, int] = {}
    for cell in matrix.values():
        for key in ("signature", "refusal"):
            if cell[key]:
                now[cell[key]] = now.get(cell[key], 0) + 1
    seen: dict[str, dict] = {}
    for run in sorted(state.runs, key=lambda r: state.order[r["run_id"]]):
        for rom, row in state.results[run["run_id"]].items():
            s = row["signature"]
            if not s:
                continue
            e = seen.setdefault(s, {"signature": s, "class": row["signature_class"], "roms": set(), "first": run, "last": run})
            e["roms"].add(rom)
            e["last"] = run
    out = []
    for s, e in seen.items():
        meta = state.sig_meta.get(s, {})
        out.append({
            "signature": s, "class": e["class"], "now": now.get(s, 0), "ever": len(e["roms"]),
            "issue": meta.get("issue"), "owner": meta.get("owner_lane"),
            "first": e["first"]["fn64_sha"], "first_run": e["first"]["run_id"],
            "last": e["last"]["fn64_sha"], "last_run": e["last"]["run_id"],
        })
    out.sort(key=lambda e: (-e["now"], -e["ever"], e["signature"]))
    return out


# --- HTML ------------------------------------------------------------------------

def funnel_both(state: State, index: list[dict]) -> list[dict]:
    """Funnel over ROM keys, with a raw index-row projection for older indexes."""
    total = len(index_keys(state, index))
    keyed = funnel(state, total)
    rows = keyed if total == len(index) else funnel(state.raw or state, len(index))
    assert [f["run_id"] for f in keyed] == [f["run_id"] for f in rows]
    return [{**k, "rows": {m: r[m] for m in ("total", "A", "B", "C", "NU", "D1", "D2")}} for k, r in zip(keyed, rows)]


def render_html(state: State, index: list[dict], titles: dict[str, str], out_path: Path, generated_at: str) -> None:
    roms = index_keys(state, index)
    files: dict[str, int] = {}
    stems: dict[str, list[str]] = {}
    for e in index:
        key = state.key_of(e["sha256"])
        files[key] = files.get(key, 0) + 1
        stems.setdefault(key, []).append(Path(e.get("path") or "").stem)
    extra = sorted({rom for res in state.results.values() for rom in res} - set(roms))
    roms += extra
    rom_ix = {rom: i for i, rom in enumerate(roms)}
    sigs: list[str] = []
    sig_ix: dict[str, int] = {}

    def s_ix(s):
        if s is None:
            return -1
        if s not in sig_ix:
            sig_ix[s] = len(sigs)
            sigs.append(s)
        return sig_ix[s]

    def b(v):
        return None if v is None else int(bool(v))

    runs_js, results_js = [], {}
    for run in sorted(state.runs, key=lambda r: state.order[r["run_id"]]):
        runs_js.append({k: run[k] for k in ("run_id", "fn64_sha", "sha_confidence", "sha_note", "kind", "scope", "label",
                                             "knobs", "owner_lane", "rom_count", "started_at", "source_file")})
        results_js[run["run_id"]] = [
            [rom_ix[rom], *(b(metric(row, m, run["kind"])) for m in ("rc0", "A", "B", "C", "NU", "audio")), row["d_tier"], s_ix(row["signature"]), row["vi_fields"],
             row["fields_per_sec"], row["stage_a_reason"]]
            for rom, row in sorted(state.results[run["run_id"]].items())
        ]
    matrix = latest_matrix(state, roms)
    sig_rows = signature_table(state, matrix)
    for e in sig_rows:
        s_ix(e["signature"])
    data = {
        "generated_at": generated_at,
        "roms": [{"sha": r, "title": titles.get(r, ""), "in_index": r in files, "files": files.get(r, 0),
                  "alt": sorted(set(stems.get(r, [])) - {titles.get(r, "")})} for r in roms],
        "rows_total": len(index),
        "unaliased": sum(e["sha256"] not in state.aliases for e in index),
        "twin_disagreements": len(state.twin_disagreements),
        "runs": runs_js,
        "results": results_js,
        "sigs": sigs,
        "sig_table": [{**e, "signature": sig_ix[e["signature"]]} for e in sig_rows],
        "funnel": funnel_both(state, index),
        "evidence_only": state.evidence_only(),
        "perf": _perf_js(state, rom_ix),
        "matrix": [
            {"rom": rom_ix[rom], "stages": {k: [v[0], v[1]] for k, v in cell["stages"].items()},
             "sig": s_ix(cell["signature"]), "sig_run": cell["sig_run"],
             "ref": s_ix(cell["refusal"]), "ref_run": cell["refusal_run"]}
            for rom, cell in matrix.items()
        ],
    }
    payload = json.dumps(data, separators=(",", ":")).replace("</", "<\\/")
    page = HTML_TEMPLATE.replace("/*DATA*/null", payload)
    write_private(out_path, page)


def _perf_js(state: State, rom_ix: dict[str, int]) -> dict:
    trend = perf_trend(state)
    return {"runs": [{"run_id": r["run_id"], "sha": r["fn64_sha"], "label": r["label"]} for r in trend["runs"]],
            "roms": sorted(({"rom": rom_ix[rom], **v} for rom, v in trend["roms"].items()),
                           key=lambda x: (x["rank"] is None, x["rank"] or 0)),
            "shared": trend["shared"], "threshold": PERF_REGRESSION}


HTML_TEMPLATE = (Path(__file__).resolve().parent / "dashboard.html").read_text(encoding="utf-8")
