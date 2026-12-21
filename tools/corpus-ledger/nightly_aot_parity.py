"""The nightly `aot-parity` job: lightweight 600-field AOT-vs-Dynamic parity check.

Selects up to 20 ROMs per night from the convergence of Stage A (cold) and Stage D:
  1. New Stage A ∩ Stage D1 entries not yet parity-verified (`parity_ok: true`) under
     `aot-600f` on a prior main run.
  2. Pinned canaries (up to 5, from the job's `canaries` file or `canaries-v1.json`).
  3. A deterministic rotating slice of 15 from Stage A ∩ Stage D2 (covering the full
     converged pool roughly every 10 nights).

For each selected ROM, reuses `PerfJob`'s `work_dir` to build the AOT probe at the job's
preset, restores the actual Stage D driven input holds (refusing with `missing_replay`
rather than falling back to neutral pads when trace evidence is unavailable), replays the
first 600 fields on both dynamic K10 and AOT, and compares:
  - exit 0 / outcome == "completed" / vi_fields == 600 / not timed_out on BOTH arms
  - vi_fields, gfx_tasks, first_nonuniform_field
  - checkpoint frame hashes at fields 120, 300, and 600
  - ms/VI on both paths

Rows record to the ledger under kind `aot-600f` with a complete `--identity` keyed on
both AOT and Dynamic binaries plus the replay inputs digest, so an unchanged main sha and
unchanged replay inputs reuse cached passing parity rows cleanly.

CLI comparison mode (used by `tools/cluster-packet.py repro` for `aot-parity` packets):
    python3 tools/corpus-ledger/nightly_aot_parity.py compare \\
        --rom <rom> --replay <pads-600f.json> --dynamic-bin <k10-probe> --aot-bin <aot-bin>
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import statistics
import subprocess
import sys
import tempfile
from datetime import date as _date
from pathlib import Path

_LEDGER_DIR = Path(__file__).resolve().parent
if str(_LEDGER_DIR) not in sys.path:
    sys.path.insert(0, str(_LEDGER_DIR))

import nightly as N
import nightly_perf
import signature

FIELDS = 600
TIMEOUT_S = 300
CHECKPOINTS = (120, 300, 600)
ROTATING_SLICE = 15
MAX_CANARIES = 5
DEFAULT_MAX_ROMS = 20
MAX_ROMS_CEILING = 20
PARITY_POLICY = "aot-600f-stage-d-holds-v1"
PARITY_ROW_SCHEMA = "fn64.aot-parity-600f.v1"
DEFAULT_CANARIES = N.PM_STATE / "fn64-corpus-audit/canaries-v1.json"


def replay_inputs_digest(pads_shas: dict[str, str]) -> str:
    """Deterministic SHA-256 digest covering every ROM's resolved replay pads."""
    canonical = json.dumps(
        {k.lower(): v.lower() for k, v in sorted(pads_shas.items())},
        sort_keys=True,
        separators=(",", ":"),
    )
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def aot_parity_identity(
    sha: str,
    preset: str,
    aot_builder_sha: str,
    k10_artifacts_sha: str,
    dynamic_k10_sha: str,
    replay_inputs_sha: str,
) -> dict:
    """Everything besides the discover binary a parity result depends on (store.parse_identity)."""
    knobs = [
        f"--fields={FIELDS}",
        f"--profile={preset}",
        f"checkpoints={','.join(map(str, CHECKPOINTS))}",
        f"aot_builder_sha256={aot_builder_sha}",
        f"k10_artifacts_sha256={k10_artifacts_sha}",
        f"dynamic_k10_sha256={dynamic_k10_sha}",
        f"replay_inputs_sha256={replay_inputs_sha}",
    ]
    return {
        "base": sha,
        "horizon_fields": FIELDS,
        "timeout_s": TIMEOUT_S,
        "knobs": knobs,
        "instrumentation": [],
        "env": dict(nightly_perf.RUN_ENV),
        "schema": PARITY_ROW_SCHEMA,
    }


def identity_digest(ident: dict) -> str:
    """Canonical SHA-256 digest of a full aot-parity identity object."""
    canonical = json.dumps(ident, sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


_VALID_PARITY_STATUSES = frozenset({
    "pass",
    "aot_timeout",
    "dynamic_timeout",
    "aot_crash",
    "dynamic_crash",
    "counter_mismatch",
    "frame_divergence",
    "missing_replay",
    "build_error",
    "build_refused",
})


def _resumed_row_has_result_evidence(row: dict) -> bool:
    """Require explicit completed/classified result evidence on resumed checkpoint rows
    so bare identity-only or partial dicts can never skip measurement."""
    if not isinstance(row, dict):
        return False
    status = row.get("parity_status")
    if not isinstance(status, str) or status not in _VALID_PARITY_STATUSES:
        return False
    parity_ok = row.get("parity_ok")
    if not isinstance(parity_ok, bool):
        return False
    rc = row.get("rc")
    if isinstance(rc, bool) or not isinstance(rc, int):
        return False
    outcome = row.get("outcome")
    if not isinstance(outcome, str) or not outcome.strip():
        return False
    if status == "pass":
        return rc == 0 and outcome == "completed" and _is_verified_parity_raw(row)
    if parity_ok is not False:
        return False
    for flag in (
        "timed_out",
        "aot_timed_out",
        "dynamic_timed_out",
        "aot_complete",
        "dynamic_complete",
        "parity_counters_match",
        "parity_checkpoints_match",
    ):
        if not isinstance(row.get(flag), bool):
            return False
    return True


def _resumed_row_matches_identity(
    row: dict,
    *,
    expected_sha: str,
    expected_fn64_sha: str,
    expected_preset: str,
    expected_discover_sha: str,
    expected_k10_artifacts_sha: str,
    expected_dynamic_sha: str,
    expected_replay_inputs_sha: str,
    expected_identity_sha: str,
    expected_replay_sha: str | None,
) -> bool:
    """Validate that a checkpoint row resumed from aot-600f.jsonl matches the full current
    identity and carries explicit result evidence."""
    if not isinstance(row, dict):
        return False
    if not _resumed_row_has_result_evidence(row):
        return False
    if row.get("sha256") != expected_sha:
        return False
    if row.get("fn64_sha") != expected_fn64_sha:
        return False
    if row.get("preset") != expected_preset:
        return False
    if row.get("aot_builder_sha256") != expected_discover_sha:
        return False
    if row.get("k10_artifacts_sha256") != expected_k10_artifacts_sha:
        return False
    if row.get("dynamic_binary_sha256") != expected_dynamic_sha:
        return False
    if row.get("replay_inputs_sha256") != expected_replay_inputs_sha:
        return False
    if row.get("identity_sha256") != expected_identity_sha:
        return False
    if expected_replay_sha is None:
        return row.get("parity_status") == "missing_replay"
    if row.get("parity_status") == "missing_replay":
        return False
    return row.get("replay_sha256") == expected_replay_sha


def _write_jsonl_atomic(path: Path, rows: list[dict]) -> None:
    if not rows:
        path.unlink(missing_ok=True)
        return
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.", suffix=".tmp")
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            for r in rows:
                fh.write(json.dumps(r, sort_keys=True) + "\n")
        os.replace(tmp, path)
    except BaseException:
        Path(tmp).unlink(missing_ok=True)
        raise


def pads_from_holds(holds: list[dict], fields: int = FIELDS) -> list[list[int]]:
    """600-field K10 field replay ([buttons, stick_x, stick_y]) from Stage D holds."""
    pads = [[0, 0, 0] for _ in range(fields)]
    for h in holds:
        for f in range(max(0, int(h["from"])), min(fields, int(h["to"]))):
            pads[f] = [int(h["buttons"]), int(h["stick"][0]), int(h["stick"][1])]
    return pads


def day_ordinal(night_name: str) -> int:
    """Deterministic integer rotation key from a night directory name (YYYY-MM-DD or arbitrary)."""
    m = re.match(r"(\d{4})-(\d{2})-(\d{2})", night_name)
    if m:
        try:
            return _date(int(m.group(1)), int(m.group(2)), int(m.group(3))).toordinal()
        except ValueError:
            pass
    return int(hashlib.sha256(night_name.encode()).hexdigest()[:8], 16)


def select_parity_roms(
    *,
    stage_a_pass: set[str],
    stage_d1: set[str],
    stage_d2: set[str],
    prior_verified: set[str],
    canaries: list[str],
    night_name: str,
    rotating_slice: int = ROTATING_SLICE,
    max_roms: int = DEFAULT_MAX_ROMS,
) -> list[tuple[str, str]]:
    """Deterministic selection of (sha256, selection_bucket) pairs up to `min(max_roms, 20)`.

    Priority order:
      1. `new_d1`: Stage A ∩ Stage D1 ROMs not in `prior_verified`.
      2. `canary`: pinned canaries present in Stage A ∩ Stage D1 (up to MAX_CANARIES).
      3. `rotating_d2`: deterministic rotating slice of `rotating_slice` from Stage A ∩ Stage D2.
    """
    cap = max(0, min(int(max_roms), MAX_ROMS_CEILING))
    if cap == 0:
        return []
    a_and_d1 = sorted(stage_a_pass & stage_d1)
    a_and_d2 = sorted(stage_a_pass & stage_d2)
    selected: list[tuple[str, str]] = []
    seen: set[str] = set()

    def add(sha: str, bucket: str) -> None:
        if sha not in seen and len(selected) < cap:
            seen.add(sha)
            selected.append((sha, bucket))

    for sha in a_and_d1:
        if sha not in prior_verified:
            add(sha, "new_d1")

    canary_added = 0
    for sha in canaries:
        if canary_added >= MAX_CANARIES:
            break
        if sha in stage_a_pass and sha in stage_d1 and sha not in seen:
            add(sha, "canary")
            canary_added += 1

    if a_and_d2 and rotating_slice > 0 and len(selected) < cap:
        n = len(a_and_d2)
        start = (day_ordinal(night_name) * rotating_slice) % n
        picked = 0
        for offset in range(n):
            if picked >= rotating_slice or len(selected) >= cap:
                break
            sha = a_and_d2[(start + offset) % n]
            if sha not in seen:
                add(sha, "rotating_d2")
                picked += 1

    return selected


def checkpoint_hashes(frame_hashes: list | None, checkpoints: tuple[int, ...] = CHECKPOINTS) -> dict[str, str | None]:
    """Frame hash at each 1-indexed checkpoint field (None when the run ended earlier)."""
    hashes = frame_hashes if isinstance(frame_hashes, list) else []
    return {str(f): (hashes[f - 1] if len(hashes) >= f else None) for f in checkpoints}


def first_frame_diff(left: list | None, right: list | None) -> int | None:
    """1-indexed first field where frame hashes differ, or None when equal across common prefix."""
    if not isinstance(left, list) or not isinstance(right, list):
        return None
    for idx, (a, b) in enumerate(zip(left, right), 1):
        if a != b:
            return idx
    if len(left) != len(right):
        return min(len(left), len(right)) + 1
    return None


def mean_ms_per_vi(record: dict) -> float | None:
    cpu = record.get("field_cpu_ns") or []
    valid = [ns for ns in cpu if isinstance(ns, (int, float)) and ns > 0]
    return round(statistics.mean(valid) / 1e6, 4) if valid else None


def _arm_timed_out(rec: dict, rc: int) -> bool:
    return rc == -15 or bool(rec.get("timed_out")) or rec.get("outcome") == "timeout"


def _arm_complete(rec: dict, rc: int, timed_out: bool, fields: int) -> bool:
    return (
        rc == 0
        and not timed_out
        and rec.get("outcome") == "completed"
        and rec.get("vi_fields") == fields
    )


def compare_records(dyn: dict, aot: dict, dyn_rc: int, aot_rc: int, *, fields: int = FIELDS) -> dict:
    """Compare dynamic and AOT 600-field probe records into parity verdict fields."""
    dyn_cp = checkpoint_hashes(dyn.get("frame_hashes"))
    aot_cp = checkpoint_hashes(aot.get("frame_hashes"))
    counters_dyn = {k: dyn.get(k) for k in ("vi_fields", "gfx_tasks", "first_nonuniform_field")}
    counters_aot = {k: aot.get(k) for k in ("vi_fields", "gfx_tasks", "first_nonuniform_field")}

    aot_to = _arm_timed_out(aot, aot_rc)
    dyn_to = _arm_timed_out(dyn, dyn_rc)
    aot_complete = _arm_complete(aot, aot_rc, aot_to, fields)
    dyn_complete = _arm_complete(dyn, dyn_rc, dyn_to, fields)

    counters_match = aot_complete and dyn_complete and counters_aot == counters_dyn
    checkpoints_match = (
        counters_match
        and all(v is not None for v in aot_cp.values())
        and aot_cp == dyn_cp
    )
    diff_field = first_frame_diff(dyn.get("frame_hashes"), aot.get("frame_hashes"))
    if aot_to:
        status = "aot_timeout"
    elif dyn_to:
        status = "dynamic_timeout"
    elif not aot_complete:
        status = "aot_crash"
    elif not dyn_complete:
        status = "dynamic_crash"
    elif not counters_match:
        status = "counter_mismatch"
    elif not checkpoints_match:
        status = "frame_divergence"
    else:
        status = "pass"
    aot_outcome = aot.get("outcome") or ("timeout" if aot_to else ("completed" if aot_rc == 0 else "failed"))
    dyn_outcome = dyn.get("outcome") or ("timeout" if dyn_to else ("completed" if dyn_rc == 0 else "failed"))
    return {
        "parity_ok": status == "pass",
        "parity_status": status,
        "parity_counters_match": counters_match,
        "parity_checkpoints_match": checkpoints_match,
        "first_diff_field": diff_field,
        "aot_checkpoints": aot_cp,
        "dynamic_checkpoints": dyn_cp,
        "dynamic_counters": counters_dyn,
        "aot_ms_per_vi": mean_ms_per_vi(aot),
        "dynamic_ms_per_vi": mean_ms_per_vi(dyn),
        "aot_rc": aot_rc,
        "dynamic_rc": dyn_rc,
        "aot_outcome": aot_outcome,
        "dynamic_outcome": dyn_outcome,
        "aot_timed_out": aot_to,
        "dynamic_timed_out": dyn_to,
        "aot_complete": aot_complete,
        "dynamic_complete": dyn_complete,
        "timed_out": aot_to or dyn_to,
    }


def _extract_failure_details(text: str, rc: int) -> dict:
    out: dict = {}
    if sig_name := signature.build_slot_signal(text, rc=rc):
        out["signal"] = sig_name
    if pm := re.search(r"panicked at ([^\n]*):\n([^\n]{0,300})", text):
        out["panic_loc"] = pm.group(1).split("/crates/")[-1]
        out["panic_msg"] = pm.group(2)
        if sel := signature.combiner_selector(text[pm.start():]):
            out["combiner_selector"] = sel
    return out


def _is_verified_parity_raw(raw: dict) -> bool:
    """Explicit parity-pass evidence: both arms completed with rc==0, not timed out,
    counters & checkpoints matched. Fails closed when any required field is missing."""
    if not isinstance(raw, dict):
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


def _load_driven_holds(path: Path) -> list[dict] | None:
    """Load non-empty Stage D driven holds from a run.json, or None if missing/malformed."""
    return N.load_stage_d_driven_holds(path)


class AotParityJob:
    def __init__(self, night: "N.Night", job: dict):
        self.night, self.job = night, job
        self.perf = nightly_perf.PerfJob(night, job)
        self.jdir = N.private_dir(night.dir / job["id"])
        self.rows = self.jdir / "aot-600f.jsonl"
        self.preset = job.get("preset", N.PERF_PRESET)
        requested_max = int(job.get("max_roms", DEFAULT_MAX_ROMS))
        self.max_roms = max(1, min(requested_max, MAX_ROMS_CEILING))
        self.rotating_slice = int(job.get("rotating_slice", ROTATING_SLICE))

    def _stage_a_passes(self) -> set[str]:
        sa_path = self.night.dir / "stage-a" / "aot-gate.jsonl"
        if sa_path.is_file():
            rows = [json.loads(x) for x in sa_path.read_text().splitlines() if x.strip()]
            return {r["sha256"] for r in rows if r.get("passed") or (r.get("rc") == 0 and not r.get("timeout"))}
        return self._ledger_stage_passes("aot-gate")

    def _stage_d_tiers(self) -> tuple[set[str], set[str]]:
        sd_path = self.night.dir / "stage-d" / "verdicts.json"
        if sd_path.is_file():
            verdicts = json.loads(sd_path.read_text())
            d1 = {sha for sha, v in verdicts.items() if v.get("d1") or v.get("d2")}
            d2 = {sha for sha, v in verdicts.items() if v.get("d2")}
            return d1, d2
        return self._ledger_stage_d_tiers()

    def _ledger_connect(self):
        tools = str(self.night.src() / "tools/corpus-ledger")
        if tools not in sys.path:
            sys.path.insert(0, tools)
        import store as S
        ldir = Path(self.night.ledger_dir) if self.night.ledger_dir else S.DEFAULT_DIR
        if not (ldir / "ledger.sqlite").is_file():
            return None
        return S.connect(ldir)

    def _ledger_stage_passes(self, kind: str) -> set[str]:
        conn = self._ledger_connect()
        if conn is None:
            return set()
        try:
            run = conn.execute(
                "SELECT run_id FROM runs WHERE scope='main' AND kind=? ORDER BY run_id DESC LIMIT 1",
                (kind,),
            ).fetchone()
            if not run:
                return set()
            return {
                r[0]
                for r in conn.execute(
                    "SELECT rom_sha256 FROM results WHERE run_id=? AND stage_a='pass'",
                    (run[0],),
                )
            }
        finally:
            conn.close()

    def _ledger_stage_d_tiers(self) -> tuple[set[str], set[str]]:
        conn = self._ledger_connect()
        if conn is None:
            return set(), set()
        try:
            run = conn.execute(
                "SELECT run_id FROM runs WHERE scope='main' AND kind='stage-d' ORDER BY run_id DESC LIMIT 1",
            ).fetchone()
            if not run:
                return set(), set()
            d1, d2 = set(), set()
            for rom, tier in conn.execute("SELECT rom_sha256, d_tier FROM results WHERE run_id=?", (run[0],)):
                if tier in ("D1", "D2"):
                    d1.add(rom)
                if tier == "D2":
                    d2.add(rom)
            return d1, d2
        finally:
            conn.close()

    def _prior_verified_aot_600f(self) -> set[str]:
        """ROMs with explicit recorded parity-pass evidence (`parity_ok: true`, both arms
        completed without timeout) on a prior main `aot-600f` run."""
        conn = self._ledger_connect()
        if conn is None:
            return set()
        try:
            rows = conn.execute(
                "SELECT x.rom_sha256, x.raw, x.timed_out FROM results x JOIN runs r USING (run_id) "
                "WHERE r.scope='main' AND r.kind='aot-600f' AND x.rc=0 "
                "AND (x.timed_out IS NULL OR x.timed_out=0)"
            ).fetchall()
            verified: set[str] = set()
            for rom, raw_text, timed_out in rows:
                if timed_out or not raw_text:
                    continue
                try:
                    raw = json.loads(raw_text)
                except ValueError:
                    continue
                if _is_verified_parity_raw(raw):
                    verified.add(rom)
            return verified
        finally:
            conn.close()

    def _load_canaries(self) -> list[str]:
        path = Path(self.job["canaries"]) if self.job.get("canaries") else DEFAULT_CANARIES
        if not path.is_file():
            return []
        try:
            doc = json.loads(path.read_text())
        except ValueError:
            return []
        entries = doc.get("canaries") if isinstance(doc, dict) else doc
        if not isinstance(entries, list):
            return []
        return [c["sha256"] for c in entries if isinstance(c, dict) and isinstance(c.get("sha256"), str)]

    def _stage_d_run_source_dir(self, run_id: int) -> Path | None:
        conn = self._ledger_connect()
        if conn is None:
            return None
        try:
            row = conn.execute("SELECT source_file FROM runs WHERE run_id=?", (run_id,)).fetchone()
        finally:
            conn.close()
        if not row or not row["source_file"]:
            return None
        p = Path(os.path.expanduser(row["source_file"]))
        if p.is_file() and p.name == "verdicts.json":
            p = p.parent
        return p if p.is_dir() else None

    def _latest_ledger_stage_d_driven(self, sha: str) -> Path | None:
        conn = self._ledger_connect()
        if conn is None:
            return None
        try:
            rows = conn.execute(
                "SELECT r.source_file FROM results x JOIN runs r USING (run_id) "
                "WHERE r.scope='main' AND r.kind='stage-d' AND x.rom_sha256=? "
                "ORDER BY r.run_id DESC",
                (sha,),
            ).fetchall()
        finally:
            conn.close()
        for row in rows:
            sf = row["source_file"]
            if not sf:
                continue
            p = Path(os.path.expanduser(sf))
            if p.is_file() and p.name == "verdicts.json":
                p = p.parent
            cand = p / "runs" / sha[:12] / "driven" / "run.json"
            if cand.is_file():
                return cand
        return None

    def _resolve_stage_d_driven(self, sha: str, sd_verdicts: dict | None = None) -> tuple[list[dict], Path] | None:
        """Locate and validate the actual Stage D driven replay trace for `sha`, following
        `reused_from.run_id` and ledger main `stage-d` history when Stage D was reused."""
        candidates: list[Path] = [self.night.dir / "stage-d" / "runs" / sha[:12] / "driven" / "run.json"]
        if sd_verdicts is None:
            sd_path = self.night.dir / "stage-d" / "verdicts.json"
            if sd_path.is_file():
                try:
                    sd_verdicts = json.loads(sd_path.read_text(encoding="utf-8"))
                except (OSError, ValueError):
                    sd_verdicts = {}
        if isinstance(sd_verdicts, dict):
            v = sd_verdicts.get(sha)
            rf = v.get("reused_from") if isinstance(v, dict) else None
            if isinstance(rf, dict) and rf.get("run_id") is not None:
                sdir = self._stage_d_run_source_dir(int(rf["run_id"]))
                if sdir is not None:
                    candidates.append(sdir / "runs" / sha[:12] / "driven" / "run.json")
        if ledger_cand := self._latest_ledger_stage_d_driven(sha):
            candidates.append(ledger_cand)

        seen: set[Path] = set()
        for cand in candidates:
            if cand in seen:
                continue
            seen.add(cand)
            holds = _load_driven_holds(cand)
            if holds is not None:
                return holds, cand
        return None

    def _prepare_replay(self, sha: str, work: Path, sd_verdicts: dict | None = None) -> tuple[Path, str, Path] | None:
        """Materialize 600-field pads from actual Stage D driven holds, or None if unavailable.
        Never falls back to neutral zero pads."""
        resolved = self._resolve_stage_d_driven(sha, sd_verdicts)
        if resolved is None:
            return None
        holds, driven_path = resolved
        pads_path = work / "pads-600f.json"
        N.write_json(pads_path, pads_from_holds(holds, FIELDS))
        return pads_path, N.file_sha256(pads_path), driven_path

    def _run_probe(self, binary: Path, rom: Path, pads: Path, record: Path, label: str, src: Path) -> tuple[int, dict, str]:
        record.unlink(missing_ok=True)
        self.night.admit()
        cmd = self.perf.slotted(
            "run",
            label,
            [
                binary, "--rom", rom, "--fields", str(FIELDS),
                "--timeout-secs", str(TIMEOUT_S), "--field-replay", pads,
                "--record", record,
            ],
            src,
        )
        wait_budget = 0 if os.environ.get("FN64_RUN_SLOT") == "off" else nightly_perf.SLOT_WAIT_S
        try:
            p = subprocess.run(
                cmd,
                env=nightly_perf.clean_env(**nightly_perf.RUN_ENV),
                capture_output=True,
                text=True,
                errors="replace",
                timeout=TIMEOUT_S + 120 + wait_budget,
            )
            rc, text = p.returncode, (p.stdout + p.stderr).replace(str(rom), "<rom>")
        except subprocess.TimeoutExpired:
            rc, text = -15, "timeout"
        record.with_suffix(".log").write_text(text)
        data: dict = {}
        if record.is_file():
            try:
                loaded = json.loads(record.read_text())
                if isinstance(loaded, dict):
                    data = loaded
            except ValueError:
                data = {}
        return rc, data, text

    def _error_row(
        self,
        *,
        sha: str,
        bucket: str,
        status: str,
        reason: str,
        rc: int = 1,
        timed_out: bool = False,
        extra: dict | None = None,
    ) -> dict:
        row = {
            "sha256": sha,
            "fn64_sha": self.night.sha,
            "mode": "aot",
            "preset": self.preset,
            "selection_bucket": bucket,
            "rc": rc,
            "outcome": "timeout" if timed_out else status,
            "timed_out": timed_out,
            "aot_timed_out": timed_out and status == "aot_timeout",
            "dynamic_timed_out": timed_out and status == "dynamic_timeout",
            "aot_complete": False,
            "dynamic_complete": False,
            "vi_irqs": 0,
            "vi_fields": 0,
            "gfx_tasks": 0,
            "parity_ok": False,
            "parity_status": status,
            "parity_counters_match": False,
            "parity_checkpoints_match": False,
            "err_tail": reason[:300],
        }
        if extra:
            row.update(extra)
        return row

    def measure_one(
        self,
        entry: dict,
        bucket: str,
        discover: Path,
        k10_msgs: Path,
        dynamic: Path,
        src: Path,
        *,
        pads: Path | None = None,
        pads_sha: str | None = None,
        discover_sha: str | None = None,
        k10_artifacts_sha: str | None = None,
        dynamic_sha: str | None = None,
        replay_inputs_sha: str | None = None,
        identity_sha: str | None = None,
    ) -> dict:
        sha = entry["sha256"]
        rom = Path(entry["path"])
        rdir = N.private_dir(self.jdir / sha[:12])
        discover_sha = discover_sha or N.file_sha256(discover)
        k10_artifacts_sha = k10_artifacts_sha or N.file_sha256(k10_msgs)
        dynamic_sha = dynamic_sha or N.file_sha256(dynamic)
        ident_meta = {
            "aot_builder_sha256": discover_sha,
            "k10_artifacts_sha256": k10_artifacts_sha,
            "dynamic_binary_sha256": dynamic_sha,
            "dynamic_binary": str(dynamic),
        }
        if replay_inputs_sha is not None:
            ident_meta["replay_inputs_sha256"] = replay_inputs_sha
        if identity_sha is not None:
            ident_meta["identity_sha256"] = identity_sha
        if pads is None or pads_sha is None:
            prep = self._prepare_replay(sha, rdir)
            if prep is None:
                return self._error_row(
                    sha=sha,
                    bucket=bucket,
                    status="missing_replay",
                    reason=f"missing Stage D driven replay trace for {sha[:12]}",
                    extra=ident_meta,
                )
            pads, pads_sha, _driven_path = prep
        case = {"rank": f"parity-{sha[:12]}", "sha256": sha}
        base = {
            "sha256": sha,
            "fn64_sha": self.night.sha,
            "mode": "aot",
            "preset": self.preset,
            "selection_bucket": bucket,
            "replay_path": str(pads),
            "replay_sha256": pads_sha,
            **ident_meta,
        }
        try:
            b = self.perf.build(case, rom, discover, k10_msgs, src)
        except (KeyboardInterrupt, SystemExit, N.WindowClosed, N.JobPaused):
            raise
        except (N.NightlyError, OSError, ValueError) as err:
            msg = str(err).replace(str(rom), "<rom>")
            is_to = "timed out" in msg.lower()
            return self._error_row(
                sha=sha,
                bucket=bucket,
                status="aot_timeout" if is_to else "build_error",
                reason=msg,
                rc=-15 if is_to else 1,
                timed_out=is_to,
                extra={k: v for k, v in base.items() if k not in ("sha256", "fn64_sha", "mode", "preset", "selection_bucket")},
            )
        if b.get("status") != "built":
            return self._error_row(
                sha=sha,
                bucket=bucket,
                status="build_refused",
                reason=str(b.get("reason") or "AOT build refused"),
                extra={k: v for k, v in base.items() if k not in ("sha256", "fn64_sha", "mode", "preset", "selection_bucket")},
            )
        aot_bin = self.perf.work / "bin" / self.night.sha[:12] / case["rank"]
        dyn_rc, dyn_rec, _dyn_log = self._run_probe(
            dynamic, rom, pads, rdir / "dynamic-record.json", f"parity-dyn-{sha[:12]}", src
        )
        aot_rc, aot_rec, aot_log = self._run_probe(
            aot_bin, rom, pads, rdir / "aot-record.json", f"parity-aot-{sha[:12]}", src
        )
        parity = compare_records(dyn_rec, aot_rec, dyn_rc, aot_rc)
        first_nu = aot_rec.get("first_nonuniform_field")
        effective_rc = aot_rc if aot_rc != 0 else (dyn_rc if dyn_rc != 0 else 0)
        row = {
            **base,
            "binary_sha256": b.get("binary_sha256"),
            "aot_binary": str(aot_bin),
            "rc": effective_rc,
            "outcome": "completed" if parity["parity_ok"] else ("timeout" if parity["timed_out"] else parity["parity_status"]),
            "vi_fields": aot_rec.get("vi_fields"),
            "vi_irqs": aot_rec.get("vi_irqs", aot_rec.get("vi_fields")),
            "gfx_tasks": aot_rec.get("gfx_tasks"),
            "audio_tasks": aot_rec.get("audio_tasks"),
            "first_nonuniform_field": first_nu,
            "blank": (first_nu < 0) if isinstance(first_nu, int) else aot_rec.get("blank"),
            "ms_per_vi": parity["aot_ms_per_vi"],
            **parity,
        }
        if aot_rc != 0:
            row.update(_extract_failure_details(aot_log, aot_rc))
        return row

    def run(self) -> list[Path]:
        index = {e["sha256"]: e for e in self.night.index(limit=False)}
        stage_a = self._stage_a_passes() & set(index)
        d1, d2 = self._stage_d_tiers()
        d1, d2 = d1 & set(index), d2 & set(index)
        picked = select_parity_roms(
            stage_a_pass=stage_a,
            stage_d1=d1,
            stage_d2=d2,
            prior_verified=self._prior_verified_aot_600f(),
            canaries=self._load_canaries(),
            night_name=self.night.dir.name,
            rotating_slice=self.rotating_slice,
            max_roms=self.max_roms,
        )
        if self.night.roms_limit:
            picked = picked[: self.night.roms_limit]
        if not picked:
            N.log(self.night.dir, f"{self.job['id']}: 0 ROMs in Stage A ∩ Stage D1; nothing to verify")
            return []
        buckets = dict(picked)
        src = self.perf.src()
        discover, k10_msgs = self.perf.tools(src, k10=True)
        dynamic = self.night.binary("k10-probe")
        discover_sha = N.file_sha256(discover)
        k10_artifacts_sha = N.file_sha256(k10_msgs)
        dynamic_sha = N.file_sha256(dynamic)

        sd_verdicts: dict | None = None
        sd_path = self.night.dir / "stage-d" / "verdicts.json"
        if sd_path.is_file():
            try:
                sd_verdicts = json.loads(sd_path.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                sd_verdicts = {}

        # Restore actual Stage D driven replay traces for every picked ROM BEFORE resume/reuse/identity.
        replays: dict[str, tuple[Path, str]] = {}
        missing_replay_shas: list[str] = []
        for sha, _ in picked:
            rdir = N.private_dir(self.jdir / sha[:12])
            prep = self._prepare_replay(sha, rdir, sd_verdicts)
            if prep is None:
                missing_replay_shas.append(sha)
            else:
                replays[sha] = (prep[0], prep[1])

        pads_shas = {sha: psha for sha, (_, psha) in replays.items()}
        replay_digest = replay_inputs_digest(pads_shas)
        flags = (
            f"--fields {FIELDS} --profile {self.preset} "
            f"--aot-builder-sha256={discover_sha} --dynamic-k10-sha256={dynamic_sha}"
        )
        ident = aot_parity_identity(
            self.night.sha,
            self.preset,
            discover_sha,
            k10_artifacts_sha,
            dynamic_sha,
            replay_digest,
        )
        ident_sha = identity_digest(ident)
        keyed = ["--policy", PARITY_POLICY, "--seed", "none", f"--identity={json.dumps(ident)}"]
        described = ["--mode", "aot", "--binary", discover_sha, f"--flags={flags}", *keyed]

        # Validate any checkpoint rows already on disk against the full current identity
        # and explicit result evidence; discard corrupt/stale/mismatched rows and normalize
        # missing trailing newlines so subsequent appends never concatenate JSON objects.
        picked_set = {sha for sha, _ in picked}
        kept_by_sha: dict[str, dict] = {}
        total_existing = 0
        dropped_existing = 0
        needs_rewrite = False
        if self.rows.exists():
            raw_bytes = self.rows.read_bytes()
            if raw_bytes and not raw_bytes.endswith(b"\n"):
                needs_rewrite = True
            for raw_line in raw_bytes.split(b"\n"):
                if not raw_line.strip():
                    continue
                total_existing += 1
                try:
                    line = raw_line.decode("utf-8")
                    row = json.loads(line)
                except (UnicodeDecodeError, ValueError):
                    dropped_existing += 1
                    continue
                rsha = row.get("sha256") if isinstance(row, dict) else None
                if not isinstance(rsha, str) or rsha not in picked_set:
                    dropped_existing += 1
                    continue
                expected_rsha = replays[rsha][1] if rsha in replays else None
                if not _resumed_row_matches_identity(
                    row,
                    expected_sha=rsha,
                    expected_fn64_sha=self.night.sha,
                    expected_preset=self.preset,
                    expected_discover_sha=discover_sha,
                    expected_k10_artifacts_sha=k10_artifacts_sha,
                    expected_dynamic_sha=dynamic_sha,
                    expected_replay_inputs_sha=replay_digest,
                    expected_identity_sha=ident_sha,
                    expected_replay_sha=expected_rsha,
                ):
                    dropped_existing += 1
                    continue
                if rsha in kept_by_sha:
                    dropped_existing += 1
                kept_by_sha[rsha] = row
            if dropped_existing or needs_rewrite:
                _write_jsonl_atomic(self.rows, list(kept_by_sha.values()))
                if dropped_existing:
                    N.log(
                        self.night.dir,
                        f"{self.job['id']}: discarded {dropped_existing} of {total_existing} stale/mismatched "
                        f"resumed checkpoint row(s) before continuing",
                    )
                else:
                    N.log(
                        self.night.dir,
                        f"{self.job['id']}: normalized resumed checkpoint trailing newline before continuing",
                    )
        done = set(kept_by_sha)

        ident_extra = {
            "aot_builder_sha256": discover_sha,
            "k10_artifacts_sha256": k10_artifacts_sha,
            "dynamic_binary_sha256": dynamic_sha,
            "dynamic_binary": str(dynamic),
            "replay_inputs_sha256": replay_digest,
            "identity_sha256": ident_sha,
        }

        for sha in missing_replay_shas:
            if sha not in done:
                N.log(self.night.dir, f"{self.job['id']}: refusing {sha[:12]}: missing Stage D driven replay trace")
                N.append_jsonl(
                    self.rows,
                    self._error_row(
                        sha=sha,
                        bucket=buckets[sha],
                        status="missing_replay",
                        reason=f"missing Stage D driven replay trace for {sha[:12]}",
                        extra=ident_extra,
                    ),
                )
                done.add(sha)

        todo = [index[sha] for sha, _ in picked if sha not in done and sha in replays]
        reused_count = 0
        if todo and self.job.get("reuse", True):
            found = self.night.reuse_query(self.job, described, [e["sha256"] for e in todo])
            taken: set[str] = set()
            for item in found:
                sha = item["rom"]
                row = item["row"]
                if not _is_verified_parity_raw(row):
                    continue
                if row.get("replay_sha256") != replays[sha][1]:
                    continue
                if row.get("dynamic_binary_sha256") != dynamic_sha:
                    continue
                row["fn64_sha"] = self.night.sha
                row["preset"] = self.preset
                row["replay_path"] = str(replays[sha][0])
                row["replay_sha256"] = replays[sha][1]
                row.update(ident_extra)
                N.append_jsonl(self.rows, row)
                taken.add(sha)
            reused_count = len(taken)
            js = self.night.job_state(self.job["id"])
            js["reused"] = js.get("reused", 0) + reused_count
            self.night.save()
            if taken:
                runs = sorted({
                    f"#{item['row']['reused_from']['run_id']}"
                    for item in found
                    if item["rom"] in taken and item["row"].get("reused_from")
                })
                N.log(self.night.dir, f"{self.job['id']}: {reused_count} ROMs reused from main run(s) {', '.join(runs)}")
            todo = [e for e in todo if e["sha256"] not in taken]

        N.log(self.night.dir, f"{self.job['id']}: {len(todo)} ROMs to check, {reused_count} reused, "
                              f"{len(missing_replay_shas)} missing replay")
        for entry in todo:
            sha = entry["sha256"]
            pads_path, pads_sha = replays[sha]
            try:
                row = self.measure_one(
                    entry,
                    buckets[sha],
                    discover,
                    k10_msgs,
                    dynamic,
                    src,
                    pads=pads_path,
                    pads_sha=pads_sha,
                    discover_sha=discover_sha,
                    k10_artifacts_sha=k10_artifacts_sha,
                    dynamic_sha=dynamic_sha,
                    replay_inputs_sha=replay_digest,
                    identity_sha=ident_sha,
                )
            except (KeyboardInterrupt, SystemExit, N.WindowClosed, N.JobPaused):
                raise
            except (N.NightlyError, OSError, ValueError) as err:
                msg = str(err).replace(entry["path"], "<rom>")
                N.log(self.night.dir, f"{self.job['id']}: isolated error on {sha[:12]}: {msg[:200]}")
                row = self._error_row(
                    sha=sha,
                    bucket=buckets[sha],
                    status="build_error",
                    reason=msg,
                    extra={
                        "replay_path": str(pads_path),
                        "replay_sha256": pads_sha,
                        **ident_extra,
                    },
                )
            N.append_jsonl(self.rows, row)

        self.night.record(
            self.job,
            self.rows,
            flags=flags,
            binary=discover,
            knobs=f"nightly {self.night.dir.name}: aot-600f parity vs dynamic K10 ({len(picked)} ROMs, profile {self.preset})",
            described=keyed,
        )
        return [self.rows]


def _run_standalone_probe(
    binary: Path,
    rom: Path,
    replay: Path,
    record: Path,
    *,
    fields: int,
    timeout_s: int,
) -> tuple[int, dict, str]:
    cmd = [
        str(binary),
        "--rom", str(rom),
        "--fields", str(fields),
        "--timeout-secs", str(timeout_s),
        "--field-replay", str(replay),
        "--record", str(record),
    ]
    try:
        p = subprocess.run(
            cmd,
            env=nightly_perf.clean_env(**nightly_perf.RUN_ENV),
            capture_output=True,
            text=True,
            errors="replace",
            timeout=timeout_s + 60,
        )
        rc, text = p.returncode, (p.stdout + p.stderr).replace(str(rom), "<rom>")
    except subprocess.TimeoutExpired:
        rc, text = -15, "timeout"
    data: dict = {}
    if record.is_file():
        try:
            loaded = json.loads(record.read_text(encoding="utf-8"))
            if isinstance(loaded, dict):
                data = loaded
        except (OSError, ValueError):
            data = {}
    return rc, data, text


def run_compare(argv: list[str]) -> int:
    """Two-arm AOT-vs-Dynamic parity comparison runner used by `cluster-packet.py repro`."""
    ap = argparse.ArgumentParser(prog="nightly_aot_parity.py compare")
    ap.add_argument("--rom", required=True)
    ap.add_argument("--replay", required=True)
    ap.add_argument("--dynamic-bin", required=True)
    ap.add_argument("--aot-bin", required=True)
    ap.add_argument("--discover-bin", default=None)
    ap.add_argument("--k10-artifacts", default=None)
    ap.add_argument("--preset", default=N.PERF_PRESET)
    ap.add_argument("--fields", type=int, default=FIELDS)
    ap.add_argument("--timeout-secs", type=int, default=120)
    args = ap.parse_args(argv)

    rom = Path(args.rom).expanduser()
    replay = Path(args.replay).expanduser()
    dyn_bin = Path(args.dynamic_bin).expanduser()
    aot_bin = Path(args.aot_bin).expanduser()

    if not rom.is_file():
        print("aot-parity compare: ROM file not found", file=sys.stderr)
        return 2
    if not replay.is_file():
        print(f"aot-parity compare: replay file not found: {replay}", file=sys.stderr)
        return 2
    try:
        pads = json.loads(replay.read_text(encoding="utf-8"))
    except (OSError, ValueError) as err:
        print(f"aot-parity compare: unreadable replay file: {err}", file=sys.stderr)
        return 2
    if not isinstance(pads, list) or len(pads) < args.fields:
        print(f"aot-parity compare: invalid replay pads (need list of >= {args.fields} fields)", file=sys.stderr)
        return 2
    if not dyn_bin.is_file():
        print(f"aot-parity compare: dynamic K10 binary not found: {dyn_bin}", file=sys.stderr)
        return 2

    with tempfile.TemporaryDirectory(prefix="fn64-aot-parity-") as td:
        tdir = Path(td)
        os.chmod(tdir, 0o700)
        if not aot_bin.is_file():
            if not (args.discover_bin and args.k10_artifacts and Path(args.discover_bin).is_file()
                    and Path(args.k10_artifacts).is_file()):
                print(f"aot-parity compare: AOT binary not found: {aot_bin}", file=sys.stderr)
                return 2
            aot_bin = tdir / "aot-probe"
            build_cmd = [
                str(args.discover_bin), "build-aot-probe",
                "--rom", str(rom),
                "--probe-artifacts", str(args.k10_artifacts),
                "--profile", args.preset,
                "--out", str(aot_bin),
            ]
            try:
                bp = subprocess.run(
                    build_cmd,
                    env=nightly_perf.clean_env(FN64_RECOMPILE_JOBS="2", **nightly_perf.RUN_ENV),
                    capture_output=True,
                    text=True,
                    errors="replace",
                    timeout=nightly_perf.BUILD_TIMEOUT_S,
                )
            except subprocess.TimeoutExpired:
                print("aot-parity compare: AOT build timed out", file=sys.stderr)
                return 124
            if bp.returncode != 0 or not aot_bin.is_file():
                print(f"aot-parity compare: AOT build failed (rc={bp.returncode})", file=sys.stderr)
                return 1

        dyn_rc, dyn_rec, _dyn_log = _run_standalone_probe(
            dyn_bin, rom, replay, tdir / "dynamic-record.json",
            fields=args.fields, timeout_s=args.timeout_secs,
        )
        aot_rc, aot_rec, _aot_log = _run_standalone_probe(
            aot_bin, rom, replay, tdir / "aot-record.json",
            fields=args.fields, timeout_s=args.timeout_secs,
        )
        parity = compare_records(dyn_rec, aot_rec, dyn_rc, aot_rc, fields=args.fields)
        summary = {
            "parity_ok": parity["parity_ok"],
            "parity_status": parity["parity_status"],
            "first_diff_field": parity["first_diff_field"],
            "aot_rc": parity["aot_rc"],
            "dynamic_rc": parity["dynamic_rc"],
            "aot_timed_out": parity["aot_timed_out"],
            "dynamic_timed_out": parity["dynamic_timed_out"],
            "aot_ms_per_vi": parity["aot_ms_per_vi"],
            "dynamic_ms_per_vi": parity["dynamic_ms_per_vi"],
        }
        print(json.dumps(summary, sort_keys=True))
        return 0 if parity["parity_ok"] else 1


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "compare":
        return run_compare(argv[1:])
    print("usage: nightly_aot_parity.py compare --rom <rom> --replay <pads> --dynamic-bin <bin> --aot-bin <bin>",
          file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
