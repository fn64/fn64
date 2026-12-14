"""Ledger views: latest-main matrix, run diff, signatures, per-ROM history,
per-sha funnel. Text for the CLI, one static HTML page for the dashboard."""
from __future__ import annotations

import json
import sqlite3
from dataclasses import dataclass, field
from pathlib import Path

from normalize import RUNTIME_KINDS
from store import write_private

D_RANK = {"none": 0, "D0": 1, "D1": 2, "D2": 3}
# Metrics a diff and the regression alert compare. Each maps a result row to True/False/None (not measured).
METRICS = ("rc0", "A", "B", "C", "NU", "audio", "D1")
METRIC_LABEL = {
    "rc0": "rc==0",
    "A": "Stage A (gate pass)",
    "B": "Stage B (vi_irqs>0)",
    "C": "Stage C (gfx_tasks>0)",
    "NU": "non-uniform image",
    "audio": "nonzero audio",
    "D1": "Stage D1+ (input-responsive)",
}


def metric(row, name: str, kind: str) -> bool | None:
    """True/False/None (not measured). In a runtime run, a crashed row that
    printed no counters counts as not having shown B/C/NU/audio in that run,
    the convention every sweep report uses."""
    value = _metric(row, name)
    if value is None and kind in RUNTIME_KINDS and name in ("B", "C", "NU", "audio") and row["rc"] not in (0, None):
        return False
    return value


def _metric(row, name: str) -> bool | None:
    if name == "rc0":
        return None if row["rc"] is None else row["rc"] == 0
    if name == "A":
        return None if row["stage_a"] is None else row["stage_a"] == "pass"
    if name == "B":
        return None if row["vi_irqs"] is None else row["vi_irqs"] > 0
    if name == "C":
        return None if row["gfx_tasks"] is None else row["gfx_tasks"] > 0
    if name == "NU":
        return None if row["non_uniform"] is None else bool(row["non_uniform"])
    if name == "audio":
        return None if row["audio_nonzero"] is None else bool(row["audio_nonzero"])
    if name == "D1":
        return None if row["d_tier"] is None else D_RANK[row["d_tier"]] >= 2
    raise KeyError(name)


@dataclass
class State:
    runs: list[sqlite3.Row]
    order: dict[int, tuple]
    results: dict[int, dict[str, sqlite3.Row]]
    sig_meta: dict[str, dict] = field(default_factory=dict)

    def run(self, run_id: int) -> sqlite3.Row:
        return next(r for r in self.runs if r["run_id"] == run_id)

    def main_runs(self) -> list[sqlite3.Row]:
        return sorted((r for r in self.runs if r["scope"] == "main"), key=lambda r: self.order[r["run_id"]])


def run_order(run) -> tuple:
    """Main-history order: the commit time of the measured sha, else when the run started."""
    return (run["commit_time"] or _epoch(run["started_at"]) or 0, run["run_id"])


def _epoch(iso: str | None) -> int | None:
    if not iso:
        return None
    from datetime import datetime

    return int(datetime.fromisoformat(iso).timestamp())


def load_state(conn: sqlite3.Connection) -> State:
    runs = conn.execute("SELECT * FROM runs ORDER BY run_id").fetchall()
    results: dict[int, dict[str, sqlite3.Row]] = {r["run_id"]: {} for r in runs}
    for row in conn.execute("SELECT * FROM results"):
        results[row["run_id"]][row["rom_sha256"]] = row
    meta = {r["signature"]: dict(r) for r in conn.execute("SELECT * FROM signature_meta")}
    return State(runs, {r["run_id"]: run_order(r) for r in runs}, results, meta)


def run_name(run) -> str:
    sha = (run["fn64_sha"] or "?")[:8]
    return f"#{run['run_id']} {run['kind']} @{sha} {run['label']}"


# --- latest-main matrix -----------------------------------------------------------

STAGE_COLUMNS = ("A", "B", "C", "NU", "D")
# The matrix and funnel read each stage from one run kind so a longer or shorter
# horizon never flips a ROM; other kinds show in history and diff.
STAGE_KINDS = {"A": "aot-gate", "B": "sweep-60f", "C": "sweep-60f", "NU": "sweep-60f", "D": "stage-d"}


def latest_matrix(state: State, roms: list[str]) -> dict[str, dict]:
    """Per ROM, per stage: the latest measured result among main-scope runs of
    that stage's kind. `signature` is the latest sweep-60f failure, else the
    Stage D blocker; `refusal` is the latest Stage A refusal."""
    def blank():
        return {"stages": {}, "signature": None, "sig_run": None, "refusal": None, "refusal_run": None, "d_sig": None, "d_run": None}

    out = {rom: blank() for rom in roms}
    for run in state.main_runs():
        kind = run["kind"]
        for rom, row in state.results[run["run_id"]].items():
            cell = out.setdefault(rom, blank())
            for stage in STAGE_COLUMNS:
                if STAGE_KINDS[stage] != kind:
                    continue
                if stage == "D":
                    if row["d_tier"] is not None:
                        cell["stages"]["D"] = (row["d_tier"], run["run_id"])
                    continue
                value = metric(row, stage, kind)
                if value is not None:
                    cell["stages"][stage] = (value, run["run_id"])
            if kind == "sweep-60f":
                cell["signature"], cell["sig_run"] = row["signature"], run["run_id"]
            elif kind == "aot-gate" and row["stage_a"] is not None:
                cell["refusal"], cell["refusal_run"] = (row["signature"] if row["stage_a"] == "refuse" else None), run["run_id"]
            elif kind == "stage-d":
                cell["d_sig"], cell["d_run"] = row["signature"], run["run_id"]
    for cell in out.values():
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
    return out


def regressions_vs_previous(state: State, run_id: int) -> list[dict]:
    """ROMs in `run_id` that dropped a metric against their latest earlier
    main-scope result of the same kind, in main-history order. Candidate runs
    are compared with main but never become the baseline."""
    run = state.run(run_id)
    kind = run["kind"]
    earlier = sorted((r for r in state.runs if r["kind"] == kind and r["scope"] == "main" and r["run_id"] != run_id
                      and state.order[r["run_id"]] < state.order[run_id]), key=lambda r: state.order[r["run_id"]])
    out = []
    for rom, row in sorted(state.results[run_id].items()):
        prev_run = next((p for p in reversed(earlier) if rom in state.results[p["run_id"]]), None)
        if prev_run is None:
            continue
        prev = state.results[prev_run["run_id"]][rom]
        dropped = [m for m in METRICS if metric(prev, m, kind) is True and metric(row, m, kind) is False]
        if prev["d_tier"] and row["d_tier"] and D_RANK[row["d_tier"]] < D_RANK[prev["d_tier"]] and "D1" not in dropped:
            dropped.append(f"D {prev['d_tier']}->{row['d_tier']}")
        if dropped:
            out.append({
                "rom": rom, "dropped": dropped, "run_id": run_id, "kind": run["kind"], "fn64_sha": run["fn64_sha"],
                "prev_run_id": prev_run["run_id"], "prev_fn64_sha": prev_run["fn64_sha"],
                "signature": row["signature"], "prev_signature": prev["signature"],
            })
    return out


# --- funnel ----------------------------------------------------------------------

def funnel(state: State, total: int) -> list[dict]:
    """Per main sha: cumulative latest-per-ROM state over main runs up to that sha."""
    acc: dict[str, dict] = {}
    rows, seen = [], []
    for run in state.main_runs():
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


# --- signatures ------------------------------------------------------------------

def signature_table(state: State, matrix: dict[str, dict]) -> list[dict]:
    now: dict[str, int] = {}
    for cell in matrix.values():
        for key in ("signature", "refusal"):
            if cell[key]:
                now[cell[key]] = now.get(cell[key], 0) + 1
    seen: dict[str, dict] = {}
    for run in sorted(state.runs, key=lambda r: state.order[r["run_id"]]):
        for row in state.results[run["run_id"]].values():
            s = row["signature"]
            if not s:
                continue
            e = seen.setdefault(s, {"signature": s, "class": row["signature_class"], "roms": set(), "first": run, "last": run})
            e["roms"].add(row["rom_sha256"])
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

def render_html(state: State, index: list[dict], titles: dict[str, str], out_path: Path, generated_at: str) -> None:
    roms = [e["sha256"] for e in index]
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
        "roms": [{"sha": r, "title": titles.get(r, ""), "in_index": r in titles} for r in roms],
        "runs": runs_js,
        "results": results_js,
        "sigs": sigs,
        "sig_table": [{**e, "signature": sig_ix[e["signature"]]} for e in sig_rows],
        "funnel": funnel(state, len(index)),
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


HTML_TEMPLATE = (Path(__file__).resolve().parent / "dashboard.html").read_text(encoding="utf-8")
