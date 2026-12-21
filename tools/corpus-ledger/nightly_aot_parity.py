"""The nightly `aot-parity` job: lightweight 600-field AOT-vs-Dynamic parity check.

Selects up to ~20 ROMs per night from the convergence of Stage A (cold) and Stage D:
  1. New Stage A ∩ Stage D1 entries not yet verified under `aot-600f` on a prior main run.
  2. Pinned canaries (up to 5, from the job's `canaries` file or `canaries-v1.json`).
  3. A deterministic rotating slice of 15 from Stage A ∩ Stage D2 (covering the full
     converged pool roughly every 10 nights).

For each selected ROM, reuses `PerfJob`'s `work_dir` to build the AOT probe at the job's
preset, replays the first 600 fields of Stage D's recorded input holds (or neutral zero
pads if no Stage D trace is on disk) on both dynamic K10 and AOT, and compares:
  - exit 0 / outcome == "completed"
  - vi_fields, gfx_tasks, first_nonuniform_field
  - checkpoint frame hashes at fields 120, 300, and 600
  - ms/VI on both paths

Rows record to the ledger under kind `aot-600f` with a complete `--identity`, so an
unchanged main sha reuses 100% of cached rows without rebuilding or executing ROMs.
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import statistics
import subprocess
import sys
from datetime import date as _date
from pathlib import Path

import nightly as N
import nightly_perf
import signature

FIELDS = 600
TIMEOUT_S = 300
CHECKPOINTS = (120, 300, 600)
ROTATING_SLICE = 15
MAX_CANARIES = 5
DEFAULT_MAX_ROMS = 20
PARITY_POLICY = "aot-600f-stage-d-holds-v1"
PARITY_ROW_SCHEMA = "fn64.aot-parity-600f.v1"
DEFAULT_CANARIES = N.PM_STATE / "fn64-corpus-audit/canaries-v1.json"


def aot_parity_identity(sha: str, preset: str, k10_artifacts_sha: str | None = None) -> dict:
    """Everything besides the discover binary a parity result depends on (store.parse_identity)."""
    knobs = [
        f"--fields={FIELDS}",
        f"--profile={preset}",
        f"checkpoints={','.join(map(str, CHECKPOINTS))}",
    ]
    if k10_artifacts_sha:
        knobs.append(f"k10_artifacts_sha256={k10_artifacts_sha}")
    return {
        "base": sha,
        "horizon_fields": FIELDS,
        "timeout_s": TIMEOUT_S,
        "knobs": knobs,
        "instrumentation": [],
        "env": dict(nightly_perf.RUN_ENV),
        "schema": PARITY_ROW_SCHEMA,
    }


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
    """Deterministic selection of (sha256, selection_bucket) pairs up to `max_roms`.

    Priority order:
      1. `new_d1`: Stage A ∩ Stage D1 ROMs not in `prior_verified`.
      2. `canary`: pinned canaries present in Stage A ∩ Stage D1 (up to MAX_CANARIES).
      3. `rotating_d2`: deterministic rotating slice of `rotating_slice` from Stage A ∩ Stage D2.
    """
    a_and_d1 = sorted(stage_a_pass & stage_d1)
    a_and_d2 = sorted(stage_a_pass & stage_d2)
    selected: list[tuple[str, str]] = []
    seen: set[str] = set()

    def add(sha: str, bucket: str) -> None:
        if sha not in seen and len(selected) < max_roms:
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

    if a_and_d2 and rotating_slice > 0 and len(selected) < max_roms:
        n = len(a_and_d2)
        start = (day_ordinal(night_name) * rotating_slice) % n
        picked = 0
        for offset in range(n):
            if picked >= rotating_slice or len(selected) >= max_roms:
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


def compare_records(dyn: dict, aot: dict, dyn_rc: int, aot_rc: int) -> dict:
    """Compare dynamic and AOT 600-field probe records into parity verdict fields."""
    dyn_cp = checkpoint_hashes(dyn.get("frame_hashes"))
    aot_cp = checkpoint_hashes(aot.get("frame_hashes"))
    counters_dyn = {k: dyn.get(k) for k in ("vi_fields", "gfx_tasks", "first_nonuniform_field")}
    counters_aot = {k: aot.get(k) for k in ("vi_fields", "gfx_tasks", "first_nonuniform_field")}
    counters_match = (
        aot_rc == 0
        and dyn_rc == 0
        and aot.get("outcome") == "completed"
        and dyn.get("outcome") == "completed"
        and counters_aot == counters_dyn
    )
    checkpoints_match = (
        counters_match
        and all(v is not None for v in aot_cp.values())
        and aot_cp == dyn_cp
    )
    diff_field = first_frame_diff(dyn.get("frame_hashes"), aot.get("frame_hashes"))
    if aot_rc != 0 or aot.get("outcome") != "completed":
        status = "aot_crash"
    elif dyn_rc != 0 or dyn.get("outcome") != "completed":
        status = "dynamic_crash"
    elif not counters_match:
        status = "counter_mismatch"
    elif not checkpoints_match:
        status = "frame_divergence"
    else:
        status = "pass"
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


class AotParityJob:
    def __init__(self, night: "N.Night", job: dict):
        self.night, self.job = night, job
        self.perf = nightly_perf.PerfJob(night, job)
        self.jdir = N.private_dir(night.dir / job["id"])
        self.rows = self.jdir / "aot-600f.jsonl"
        self.preset = job.get("preset", N.PERF_PRESET)
        self.max_roms = int(job.get("max_roms", DEFAULT_MAX_ROMS))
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
        conn = self._ledger_connect()
        if conn is None:
            return set()
        try:
            rows = conn.execute(
                "SELECT DISTINCT x.rom_sha256 FROM results x JOIN runs r USING (run_id) "
                "WHERE r.scope='main' AND r.kind='aot-600f' AND x.rc=0"
            ).fetchall()
            return {r[0] for r in rows}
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

    def _pads_for(self, sha: str, work: Path) -> Path:
        holds: list[dict] = []
        driven = self.night.dir / "stage-d" / "runs" / sha[:12] / "driven" / "run.json"
        if driven.is_file():
            try:
                holds = json.loads(driven.read_text()).get("trace", {}).get("holds") or []
            except ValueError:
                holds = []
        pads_path = work / "pads-600f.json"
        N.write_json(pads_path, pads_from_holds(holds, FIELDS))
        return pads_path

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
        try:
            p = subprocess.run(
                cmd,
                env=nightly_perf.clean_env(**nightly_perf.RUN_ENV),
                capture_output=True,
                text=True,
                errors="replace",
                timeout=TIMEOUT_S + 120 + nightly_perf.SLOT_WAIT_S,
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

    def measure_one(self, entry: dict, bucket: str, discover: Path, k10_msgs: Path, dynamic: Path, src: Path) -> dict:
        sha = entry["sha256"]
        rom = Path(entry["path"])
        rdir = N.private_dir(self.jdir / sha[:12])
        pads = self._pads_for(sha, rdir)
        case = {"rank": f"parity-{sha[:12]}"}
        b = self.perf.build(case, rom, discover, k10_msgs, src)
        base = {
            "sha256": sha,
            "fn64_sha": self.night.sha,
            "mode": "aot",
            "preset": self.preset,
            "selection_bucket": bucket,
        }
        if b.get("status") != "built":
            return {
                **base,
                "rc": 1,
                "outcome": "build_refused",
                "vi_irqs": 0,
                "vi_fields": 0,
                "gfx_tasks": 0,
                "parity_ok": False,
                "parity_status": "build_refused",
                "err_tail": str(b.get("reason") or "AOT build refused")[:300],
            }
        aot_bin = self.perf.work / "bin" / self.night.sha[:12] / case["rank"]
        dyn_rc, dyn_rec, _dyn_log = self._run_probe(
            dynamic, rom, pads, rdir / "dynamic-record.json", f"parity-dyn-{sha[:12]}", src
        )
        aot_rc, aot_rec, aot_log = self._run_probe(
            aot_bin, rom, pads, rdir / "aot-record.json", f"parity-aot-{sha[:12]}", src
        )
        parity = compare_records(dyn_rec, aot_rec, dyn_rc, aot_rc)
        first_nu = aot_rec.get("first_nonuniform_field")
        row = {
            **base,
            "binary_sha256": b.get("binary_sha256"),
            "rc": aot_rc,
            "outcome": aot_rec.get("outcome") or ("completed" if aot_rc == 0 else "failed"),
            "timed_out": aot_rc == -15 or bool(aot_rec.get("timed_out")),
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
        done = (
            {json.loads(x)["sha256"] for x in self.rows.read_text().splitlines() if x.strip()}
            if self.rows.exists()
            else set()
        )
        buckets = dict(picked)
        todo = [index[sha] for sha, _ in picked if sha not in done]
        src = self.perf.src()
        discover, k10_msgs = self.perf.tools(src, k10=True)
        flags = f"--fields {FIELDS} --profile {self.preset}"
        ident = aot_parity_identity(self.night.sha, self.preset, N.file_sha256(k10_msgs))
        keyed = ["--policy", PARITY_POLICY, "--seed", "none", f"--identity={json.dumps(ident)}"]
        described = ["--mode", "aot", "--binary", N.file_sha256(discover), f"--flags={flags}", *keyed]
        if todo and self.job.get("reuse", True):
            todo = self.night.reuse(self.job, described, todo, self.rows, census_dir=None)
        N.log(self.night.dir, f"{self.job['id']}: {len(todo)} ROMs to check, {len(picked) - len(todo)} done/reused")
        if todo:
            dynamic = self.night.binary("k10-probe")
            for entry in todo:
                row = self.measure_one(entry, buckets[entry["sha256"]], discover, k10_msgs, dynamic, src)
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
