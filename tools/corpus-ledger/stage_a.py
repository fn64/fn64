"""Comparable Stage A evidence for the scoreboard and cold parity."""
from __future__ import annotations

from dataclasses import dataclass, field
import hashlib
import json

import store


@dataclass
class GateColumn:
    runs: set[int] = field(default_factory=set)
    tested: set[str] = field(default_factory=set)
    passed: set[str] = field(default_factory=set)
    modeled: set[str] = field(default_factory=set)


def verdict(source: dict, revision: str, lane: str) -> tuple[bool, bool] | None:
    """A completed attempt, and whether it passed using modeled tasks."""
    rc = source.get("rc")
    if (source.get("fn64_sha") != revision or source.get("gate_input") != lane
            or type(rc) is not int or rc < 0 or source.get("timeout") or source.get("gate_timeout")):
        return None
    if lane == "capture" and source.get("stage") != "capture":
        if (source.get("receipt_fn64_sha") != revision
                or not store.HEX64.fullmatch(str(source.get("receipt_sha256", "")))):
            return None
    if rc != 0:
        return False, False
    tasks = source.get("boot_capture_rsp_modeled_tasks")
    if (source.get("schema") != "fn64.rom-recompile-report.v1"
            or type(source.get("unsupported_destinations")) is not int
            or source["unsupported_destinations"] != 0
            or source.get("rustc_compiles") is not True or source.get("harness_runs") is not True
            or not store.HEX64.fullmatch(str(source.get("runner_sha256", "")))
            or type(tasks) is not int or tasks < 0 or (lane == "cold" and tasks != 0)
            or source.get("stage") == "capture"):
        return None
    return True, tasks > 0


def columns(state, keys: set[str], revision: str | None = None) -> tuple[str | None, GateColumn, GateColumn]:
    from nightly_stage_a import STAGE_A_POLICY, STAGE_A_ROW_SCHEMA, stage_a_identity

    runs = [r for r in state.headline_runs() if r["kind"] == r["recorded_kind"] == "aot-gate"
            and r["scope"] == r["recorded_scope"] == "main"
            and r["sha_confidence"] in store.EXACT_SHA and store.HEX40.fullmatch(r["fn64_sha"] or "")]
    cold = [r for r in runs if r["policy"] == STAGE_A_POLICY and (revision is None or r["fn64_sha"] == revision)]
    if not cold:
        return revision, GateColumn(), GateColumn()
    revision = cold[-1]["fn64_sha"]
    conflicts = {(d["run_id"], d["rom"]) for d in state.twin_disagreements}

    def select(candidates, lane):
        column = GateColumn()
        if not candidates:
            return column
        anchor = candidates[-1]
        try:
            identity = store.parse_identity(anchor["identity"])
        except (TypeError, ValueError):
            return column
        if (not anchor["run_key"] or anchor["exec_mode"] != "aot" or identity["base"] != revision
                or identity["schema"] != STAGE_A_ROW_SCHEMA
                or (lane == "cold" and identity != stage_a_identity(revision))
                or (lane == "capture" and not any(k.startswith("capture-profile=") and k.removeprefix("capture-profile=")
                                                     for k in identity["knobs"]))):
            return column
        seen = set()
        for run in reversed(candidates):
            if run["fn64_sha"] != revision:
                continue
            if (run["run_key"], run["identity"]) != (anchor["run_key"], anchor["identity"]):
                break
            rid = run["run_id"]
            column.runs.add(rid)
            for key, row in state.results[rid].items():
                if key in seen or key not in keys:
                    continue
                seen.add(key)
                if ((rid, key) in conflicts or row["gate_input"] != lane
                        or row["result_key"] != store.result_key(run["run_key"], run["identity"], row["rom_sha256"])):
                    continue
                measured = verdict(json.loads(row["raw"] or "{}"), revision, lane)
                if measured is None or (row["stage_a"] == "pass") != measured[0]:
                    continue
                column.tested.add(key)
                if measured[0]:
                    column.passed.add(key)
                if measured[1]:
                    column.modeled.add(key)
        return column

    assisted = [r for r in runs if r["fn64_sha"] == revision and r["policy"] != STAGE_A_POLICY
                and any(row["gate_input"] == "capture" for row in state.results[r["run_id"]].values())]
    return revision, select(cold, "cold"), select(assisted, "capture")


def fingerprint(revision: str | None, indexed_keys: list[tuple[str, str]], cold: GateColumn) -> str:
    payload = [revision, sorted(indexed_keys), sorted(cold.tested), sorted(cold.passed), sorted(cold.runs)]
    return hashlib.sha256(store.canonical(payload).encode()).hexdigest()
