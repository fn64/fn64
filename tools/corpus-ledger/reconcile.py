"""Compare ledger counts with the numbers lanes already reported: the audit's
latest-summary.json, the corpus reel's summary/progress, and the Stage D
summary. Each check names its source so a gap can be chased to one file."""
from __future__ import annotations

import json
from pathlib import Path

import signature
import views


def _run(state: views.State, sha: str, kind: str, label_has: str = "") -> object | None:
    """The run a claim is about: main scope before candidate, then the most
    index rows (the view the counts read), then the latest."""
    hits = [r for r in state.runs if (r["fn64_sha"] or "").startswith(sha) and r["kind"] == kind and label_has in r["label"]]
    return max(hits, key=lambda r: (r["scope"] == "main", len(state.results[r["run_id"]]), state.order[r["run_id"]])) if hits else None


def _from_source(state: views.State, kind: str, source: str, pm_state: Path):
    """The latest main-scope run of `kind` recorded from exactly `pm_state/source`:
    the legacy manifest's relative spelling, `record`'s ~ spelling or the absolute path."""
    spellings = {source}
    for full in {str(pm_state / source), str((pm_state / source).resolve())}:
        spellings |= {full, full.replace(str(Path.home()), "~", 1)}
    hits = [r for r in state.runs if r["kind"] == kind and r["scope"] == "main" and r["source_file"].rstrip("/") in spellings]
    return max(hits, key=lambda r: state.order[r["run_id"]]) if hits else None


def _count(state: views.State, run, pred, needs: tuple[str, ...] = ()) -> int | None:
    """Rows of `run` matching `pred`; None (a gap) when no row measured every column in `needs`."""
    if run is None:
        return None
    rows = list(state.results[run["run_id"]].values())
    if needs and not any(all(r[c] is not None for c in needs) for r in rows):
        return None
    return sum(1 for row in rows if pred(row))


def _metric_count(state: views.State, run, name: str) -> int | None:
    """Rows of `run` where views.metric is True; None when no row measured it."""
    if run is None:
        return None
    values = [views.metric(r, name, run["kind"]) for r in state.results[run["run_id"]].values()]
    return None if all(v is None for v in values) else sum(v is True for v in values)


def _matrix_count(matrix: dict, stage: str, want) -> int | None:
    """None (a gap) when no main-scope run measured the stage at all."""
    measured = [c for c in matrix.values() if stage in c["stages"]]
    return sum(1 for c in measured if c["stages"][stage][0] == want) if measured else None


def _cum_a_at(state: views.State, sha: str) -> int | None:
    rows = [f for f in views.funnel(state, 350) if (f["sha"] or "").startswith(sha)]
    return rows[-1]["A"] if rows else None


def _rows(state: views.State, run) -> int | None:
    """Index rows a run measured, from the same view the pass counts read."""
    return None if run is None else len(state.results[run["run_id"]])


def at(obj, *path):
    """A summary claim, or None (a gap) when any step of the path is missing."""
    for step in path:
        if not isinstance(obj, dict) or step not in obj:
            return None
        obj = obj[step]
    return obj


def run(keyed: views.State, index: list[dict], pm_state: Path, summary_path: Path | None = None) -> list[dict]:
    """Lanes counted index rows (350, byte-order twins twice), so the checks
    read the uncollapsed snapshot; the twin checks read the keyed one."""
    summary_path = summary_path or pm_state / "fn64-corpus-audit/wave2/latest-summary.json"
    state = keyed.raw or keyed
    out: list[dict] = []

    def check(name, claimed, ledger, source):
        # Missing evidence on either side is a gap, never a match.
        out.append({"check": name, "claimed": claimed, "ledger": ledger, "source": source,
                    "match": claimed is not None and ledger is not None and claimed == ledger})

    rows, keys = len(index), len(views.index_keys(keyed, index))
    unaliased = sum(e["sha256"] not in keyed.aliases for e in index)
    check("index rows with a normalized ROM key", rows, rows - unaliased, "rom_alias (ledger.py alias)")
    check("distinct ROMs by normalized sha256", 341, keys, "Lane 7 index audit (341 of 350)")
    check("byte-order twins agree within a run", 0, len(keyed.twin_disagreements), "rom_alias + results")
    check("results under a non-index key with a recorded index row", 0, len(keyed.unattributed), "results.index_row")

    label = str(summary_path.relative_to(pm_state)) if summary_path.is_relative_to(pm_state) else summary_path.name
    check("latest-summary.json present", True, summary_path.is_file() or None, label)
    s = json.loads(summary_path.read_text(encoding="utf-8")) if summary_path.is_file() else {}
    matrix = views.latest_matrix(state, [])
    src = "latest-summary.json"
    # Fields the ledger writes itself are not claims to check.
    owned = set(at(s, "ledger", "owned_fields") or [])
    if "stage_a_passed" not in owned:
        check("Stage A passed (latest main, cumulative)", at(s, "stage_a_passed"), _matrix_count(matrix, "A", True), src)
    if "stage_b_live_vi" not in owned:
        check("Stage B live VI (latest main)", at(s, "stage_b_live_vi"), _matrix_count(matrix, "B", True), src)

    a1 = _run(state, "a1116f79", "sweep-60f")
    one = at(s, "single_commit_60f")
    check("a1116f79 60f rc==0", at(one, "rc0"), _metric_count(state, a1, "rc0"), src + " single_commit_60f")
    check("a1116f79 60f vi_irqs>0", at(one, "vi_irqs_gt0"), _metric_count(state, a1, "B"), src + " single_commit_60f")
    check("a1116f79 60f non-uniform", at(one, "nonuniform"), _metric_count(state, a1, "NU"), src + " single_commit_60f")
    check("a1116f79 60f gfx_tasks>0", at(one, "gfx_tasks_gt0"), _metric_count(state, a1, "C"), src + " single_commit_60f")

    union_runs = [_run(state, "cc5d3579", "sweep-60f"), _run(state, "e3c34760", "sweep-60f"), _run(state, "e768faed", "census-600f"),
                  _run(state, "89aee26c", "census-1800f", "341"), a1]
    union = {rom for r in union_runs if r for rom, row in state.results[r["run_id"]].items() if (row["gfx_tasks"] or 0) > 0}
    if "stage_c_rendered_gfx" not in owned:
        check("Stage C union gfx_tasks>0 over the 5 named sweeps", at(s, "stage_c_rendered_gfx"),
              len(union) if all(r is not None and _metric_count(state, r, "C") is not None for r in union_runs) else None,
              src + " stage_c_definition")

    lw = at(s, "long_window_1800f")
    c18 = _run(state, "89aee26c", "census-1800f", "341")
    src18 = src + " long_window_1800f"
    check("89aee26c 1800f rows", at(lw, "rows"), _rows(state, c18), src18)
    check("89aee26c 1800f rc==0 reaching 1800 fields", at(lw, "survives_1800_rc0"),
          _count(state, c18, lambda r: r["rc"] == 0 and (r["vi_fields"] or 0) >= 1800, ("rc", "vi_fields")), src18)
    check("89aee26c 1800f panics before 1800", at(lw, "panic_before_1800"), _count(state, c18, lambda r: r["rc"] not in (0, None), ("rc",)), src18)
    check("89aee26c 1800f still-uniform rc==0", at(lw, "still_uniform_rc0"), _count(state, c18, lambda r: r["rc"] == 0 and r["non_uniform"] == 0, ("rc", "non_uniform")), src18)
    for key, prefix in (("A_no_vi_irq", "stall:no-vi"), ("B_vi_live_zero_pi_dma", "stall:no-pi"), ("C_pi_dma_no_rsp_task", "stall:pi-no-rsp-task"),
                        ("D_audio_no_gfx", "stall:audio-no-gfx"), ("E_gfx_uniform", "stall:gfx-uniform")):
        check(f"89aee26c 1800f cluster {key}", at(lw, "clusters", key),
              _count(state, c18, lambda r, p=prefix: (r["signature"] or "").split(" ")[0].startswith(p), ("rc", "vi_irqs")), src18)

    for label, sha in (("#765c TLB Alias", "06c85b50"), ("#765d Value-Set", "bedf2577"), ("#765e RSP task model", "9501231a"),
                       ("#765f boot capture beside", "1372a2de")):
        claim = next((at(h, "passed") for h in (at(s, "history") or []) if label in (at(h, "label") or "")), None)
        check(f"Stage A cumulative at {sha} ({label})", claim, _cum_a_at(state, sha), src + " history")
    claim = next((at(h, "passed") for h in (at(s, "history") or []) if "#721a/b" in (at(h, "label") or "")), None)
    check("#721b gate passes (222)", claim, _metric_count(state, _run(state, "55061e4d", "aot-gate"), "A"), src + " history")
    claim = next((at(h, "passed") for h in (at(s, "history") or []) if "#721d" in (at(h, "label") or "")), None)
    check("Stage A cumulative at ddd690af (#721d + full 350)", claim, _cum_a_at(state, "ddd690af"), src + " history")

    e3 = _run(state, "e3c34760", "sweep-60f")
    check("e3c34760 60f rc==0", 340, _metric_count(state, e3, "rc0"), src + " history #722 PR 13-16 note")
    check("e3c34760 60f vi_irqs>0", 316, _metric_count(state, e3, "B"), src + " history #722 PR 13-16 note")
    check("e3c34760 60f non-uniform", 107, _metric_count(state, e3, "NU"), src + " history #722 PR 13-16 note")
    cc = _run(state, "cc5d3579", "sweep-60f")
    check("cc5d3579 60f rc==0", 326, _metric_count(state, cc, "rc0"), src + " wins PR #261")
    check("cc5d3579 60f vi_irqs>0", 297, _metric_count(state, cc, "B"), src + " wins PR #261")
    check("cc5d3579 60f non-uniform ('96 gfx within 60f')", 96, _metric_count(state, cc, "NU"), src + " wins PR #261")

    reel_dir = pm_state / "fn64-corpus-reel/full-b11613ef4c"
    reel = _from_source(state, "reel", "fn64-corpus-reel/full-b11613ef4c", pm_state)
    check("reel source, run and summaries present", True,
          bool(reel_dir.is_dir() and reel and all((reel_dir / f).is_file() for f in ("summary.json", "progress.json", "signatures.json"))) or None,
          "fn64-corpus-reel/full-b11613ef4c")
    if reel_dir.is_dir() and reel and all((reel_dir / f).is_file() for f in ("summary.json", "progress.json", "signatures.json")):
        rs = json.loads((reel_dir / "summary.json").read_text(encoding="utf-8"))
        rp = json.loads((reel_dir / "progress.json").read_text(encoding="utf-8"))
        rsrc = "reel full-b11613ef4c"
        check("reel play records", at(rs, "roms"), _rows(state, reel), rsrc + " summary.json")
        check("reel stage C (non-black)", at(rs, "by_stage", "C"), _metric_count(state, reel, "NU"), rsrc + " summary.json")
        check("reel crashed", at(rp, "results", "crashed"), _count(state, reel, lambda r: r["signature_class"] == "panic"), rsrc + " progress.json")
        check("reel timed out", at(rp, "results", "timed_out"), _count(state, reel, lambda r: r["signature_class"] == "timeout"), rsrc + " progress.json")
        sigs = json.loads((reel_dir / "signatures.json").read_text(encoding="utf-8"))
        sigs = sigs if isinstance(sigs, dict) else {}
        # A pass from f99d143d on keys crashes without the line (signature.line_free).
        ledger_sigs = {}
        for row in state.results[reel["run_id"]].values():
            if row["signature_class"] == "panic":
                key = row["signature"]
                key = key if key in sigs or signature.line_free(key) not in sigs else signature.line_free(key)
                ledger_sigs[key] = ledger_sigs.get(key, 0) + 1
        for sig, e in sigs.items():
            if at(e, "roms") or ledger_sigs.get(sig):
                check(f"reel signature #{at(e, 'issue')} ROM count", len(at(e, "roms") or []), ledger_sigs.get(sig, 0), rsrc + " signatures.json")
        for sig, n in ledger_sigs.items():
            if sig not in sigs:
                check(f"reel signature missing from signatures.json: {sig[:60]}", 0, n, rsrc + " signatures.json")
        check("reel run fn64 sha", "b11613ef4c", (reel["fn64_sha"] or "")[:10], rsrc + " record.json fn64_commit")

    sd_dir = pm_state / "fn64-stage-d/sample"
    # The run recorded from this very directory, never another Stage D run.
    sd = _from_source(state, "stage-d", "fn64-stage-d/sample", pm_state)
    check("Stage D source (verdicts.json) and its main run present", True,
          bool((sd_dir / "verdicts.json").is_file() and sd) or None, "fn64-stage-d/sample")
    check("Stage D summary present", True, (sd_dir / "summary.json").is_file() or None, "fn64-stage-d/sample/summary.json")
    if (sd_dir / "verdicts.json").is_file() and sd and (sd_dir / "summary.json").is_file():
        ss = json.loads((sd_dir / "summary.json").read_text(encoding="utf-8"))
        dsrc = "stage-d sample summary.json"
        check("Stage D ROMs measured", at(ss, "roms"), _rows(state, sd), dsrc)
        check("Stage D D0 (survived)", at(ss, "d0_survived"), _count(state, sd, lambda r: json.loads(r["raw"]).get("d0") is True, ("d_tier",)), dsrc)
        check("Stage D D1+ (input-responsive)", at(ss, "d1_input_responsive"), _count(state, sd, lambda r: r["d_tier"] in ("D1", "D2"), ("d_tier",)), dsrc)
        check("Stage D D2 (sustained play)", at(ss, "d2_sustained_play"), _count(state, sd, lambda r: r["d_tier"] == "D2", ("d_tier",)), dsrc)
        if "stage_d_playable" not in owned:
            check("Stage D playable (latest-summary)", at(s, "stage_d_playable"), _count(state, sd, lambda r: r["d_tier"] == "D2", ("d_tier",)), src)
    return out
