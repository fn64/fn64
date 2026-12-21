"""The nightly `stage-a` job: Stage A at the night's main sha, from the cold ROM, on every index ROM.

fn64-discover is built with scripts/build-aot-gate.sh in the job's work_dir, the way the perf job
builds it (the same build when both jobs name one work_dir). Each ROM then runs `fn64-discover
gate-rom-recompile` in a run slot with that build's cargo messages as its artifacts. No boot-capture
receipt is used: receipts come from other commits, and a cold sweep measures the night's main alone.
Rows go to the ledger as aot-gate under STAGE_A_POLICY with a complete `--identity`, so an unchanged
main sha reuses every row from main without re-gating.
"""
from __future__ import annotations

import concurrent.futures as cf
import json
import subprocess
import threading
import time
from pathlib import Path

import nightly as N
import nightly_perf

STAGE_A_POLICY = "stage-a-cold-v1"
STAGE_A_ROW_SCHEMA = "fn64.rom-recompile-report.v1"
RECOMPILE_JOBS = 2
GATE_TIMEOUT_S = 3600
# The report's ROM header name is a title: it stays out of the rows.
REPORT_DROP = ("internal_name", "normalized_rom_sha256")


def stage_a_identity(sha: str) -> dict:
    """Everything besides the build a Stage A result depends on (store.parse_identity)."""
    return {
        "base": sha,
        "horizon_fields": 1,
        "timeout_s": GATE_TIMEOUT_S,
        "knobs": ["gate-rom-recompile", "cold", f"jobs={RECOMPILE_JOBS}"],
        "instrumentation": [],
        "env": {"FN64_RECOMPILE_JOBS": str(RECOMPILE_JOBS)},
        "schema": STAGE_A_ROW_SCHEMA,
    }


def err_tail(out: str) -> str:
    lines = out.strip().splitlines()
    line = next((x for x in reversed(lines) if "FAILED:" in x or "panicked at" in x), None)
    return (line or "\n".join(lines[-5:]) or "no output")[:2000]


class StageAJob:
    def __init__(self, night: "N.Night", job: dict):
        self.night, self.job = night, job
        self.build = nightly_perf.PerfJob(night, job)
        self.jdir = N.private_dir(night.dir / job["id"])
        self.reports = N.private_dir(self.jdir / "reports")
        self.rows = self.jdir / "aot-gate.jsonl"
        self.parallel = int(job.get("parallel", 3))

    def gate(self, entry: dict, discover: Path, artifacts: Path, src: Path) -> dict:
        report = self.reports / f"{entry['sha256']}.json"
        report.unlink(missing_ok=True)
        env = nightly_perf.clean_env(FN64_DISCOVER_ROM=entry["path"], FN64_CARGO_ARTIFACTS=str(artifacts),
                                     FN64_RECOMPILE_JOBS=str(RECOMPILE_JOBS), FN64_RECOMPILE_REPORT=str(report),
                                     TMPDIR=str(self.build.tmp))
        cmd = self.build.slotted("run", f"stage-a-{entry['sha256'][:12]}", [discover, "gate-rom-recompile"], src)
        start, timed_out = time.monotonic(), False
        try:
            p = subprocess.run(cmd, cwd=src, env=env, capture_output=True, text=True, errors="replace",
                               timeout=GATE_TIMEOUT_S + nightly_perf.SLOT_WAIT_S)
            rc, out = p.returncode, p.stdout + p.stderr
        except subprocess.TimeoutExpired:
            rc, out, timed_out = -15, "", True
        row = {"sha256": entry["sha256"], "fn64_sha": self.night.sha, "gate_input": "cold", "rc": rc,
               "passed": rc == 0, "secs": round(time.monotonic() - start, 2)}
        if timed_out:
            row["timeout"] = True
        if report.is_file():
            g = json.loads(report.read_text())
            row.update({k: v for k, v in g.items() if k not in row and k not in REPORT_DROP})
        if rc != 0:
            row["err_tail"] = err_tail(out.replace(entry["path"], "<rom>"))
        return row

    def run(self) -> list[Path]:
        done = {json.loads(x)["sha256"] for x in self.rows.read_text().splitlines() if x.strip()} \
            if self.rows.exists() else set()
        todo = [e for e in self.night.index() if e["sha256"] not in done]
        src = self.build.src()
        discover, artifacts = self.build.tools(src, k10=False)
        flags = f"FN64_RECOMPILE_JOBS={RECOMPILE_JOBS}"
        keyed = ["--policy", STAGE_A_POLICY, "--seed", "none",
                 f"--identity={json.dumps(stage_a_identity(self.night.sha))}"]
        described = ["--mode", "aot", "--binary", N.file_sha256(discover), f"--flags={flags}", *keyed]
        if todo and self.job.get("reuse", True):
            todo = self.night.reuse(self.job, described, todo, self.rows, census_dir=None)
        N.log(self.night.dir, f"{self.job['id']}: {len(todo)} ROMs to gate, {len(done)} already done")
        stop = threading.Event()

        def one(entry: dict) -> None:
            if stop.is_set():
                return
            self.night.admit()
            row = self.gate(entry, discover, artifacts, src)
            with self.night.lock:
                N.append_jsonl(self.rows, row)

        if todo:
            with cf.ThreadPoolExecutor(self.parallel) as ex:
                futures = [ex.submit(one, e) for e in todo]
                try:
                    for f in cf.as_completed(futures):
                        f.result()
                except BaseException:
                    stop.set()
                    ex.shutdown(wait=False, cancel_futures=True)
                    raise
        self.night.record(self.job, self.rows, flags=flags, binary=discover,
                          knobs=f"nightly {self.night.dir.name}: fn64-discover gate-rom-recompile, cold, "
                                f"{self.parallel} at a time in run slots",
                          described=keyed)
        return [self.rows]
