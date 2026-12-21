"""The nightly `perf` job: AOT host CPU per VI field (ms/VI) for the perf
ranks at the night's main sha, each with a self-time profile.

Per rank, on a fixed field replay: build the AOT binary (`fn64-discover
build-aot-probe` at the job's preset), run it `trials` times timed, then once
under xctrace's CPU Profiler. ms/VI is the mean of `field_cpu_ns` over the
trials' 600 fields; hotspots are the profile's exclusive (self) time, which
docs/plans/resolvable-self-time-profile.md explains `sample` cannot give.
Rows go to the ledger as kind perf-aot, where a rise over
views.PERF_REGRESSION against the previous night is a regression.

Until probe-at-main builds AOT drivers (#409), the job builds fn64-discover
and the K10 runtime itself with scripts/build-aot-gate.sh, in the job's
work_dir: a stable source copy (unchanged files keep their mtimes, so cargo
rebuilds only what the night changed), its own target dir and shard cache.
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import statistics
import subprocess
import sys
from pathlib import Path

import nightly as N
import signature

FIELDS = 600
TIMEOUT_S = 300
BUILD_TIMEOUT_S = 1800
SLOT_WAIT_S = 10800
RUN_ENV = {"FN64_ABSENT_N64DD": "1", "FN64_MPROTECT_BARRIER": "1"}
# The K10 runtime the AOT drivers link against, built as Lane 8's play runs built it.
K10_PROFILE_ENV = {"CARGO_PROFILE_RELEASE_CODEGEN_UNITS": "1", "CARGO_PROFILE_RELEASE_OPT_LEVEL": "3",
                   "CARGO_PROFILE_RELEASE_LTO": "fat", "CARGO_PROFILE_RELEASE_PANIC": "unwind"}
HOTSPOTS = 10
# xctrace launches its target through its own service, which macOS privacy (TCC) attributes
# separately from the night: on 2026-12-16 such a target blocked for an hour in dyld's open() of
# its own binary on /Volumes/External. The profiled run therefore uses copies on the internal disk.
STAGE_ROOT = Path.home() / ".cache" / "fn64-perf"
HEX64 = re.compile(r"[0-9a-f]{64}")


def sha256(path: Path) -> str:
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def load_cases(path: Path) -> list[dict]:
    """The private cases file: {"ranks": {"<rank>": {"sha256", "pads", "pads_sha256"}}},
    ROM sha256 and an absolute field-replay pads file. Checked loudly."""
    try:
        data = json.loads(path.read_text())
    except (OSError, ValueError) as err:
        raise N.NightlyError(f"perf cases {path}: {err}") from None
    out = []
    for rank, c in sorted((data.get("ranks") or {}).items(), key=lambda kv: int(kv[0])):
        if not (rank.isdigit() and isinstance(c, dict) and HEX64.fullmatch(str(c.get("sha256")))
                and HEX64.fullmatch(str(c.get("pads_sha256"))) and os.path.isabs(str(c.get("pads")))):
            raise N.NightlyError(f"perf cases {path}: rank {rank!r} needs sha256, an absolute pads path and pads_sha256")
        pads = Path(c["pads"])
        if not pads.is_file() or sha256(pads) != c["pads_sha256"]:
            raise N.NightlyError(f"perf cases {path}: rank {rank} pads {pads} is missing or its sha256 changed")
        out.append({"rank": int(rank), "sha256": c["sha256"], "pads": pads, "pads_sha256": c["pads_sha256"]})
    if not out:
        raise N.NightlyError(f"perf cases {path}: no ranks")
    return out


def frame_name(name: str) -> str:
    """Unsymbolicated frames (mostly generated shard code) count as one."""
    return "<unnamed code>" if re.fullmatch(r"0x[0-9a-fA-F]+", name) else name


def hotspots(summary: dict, top: int = HOTSPOTS) -> list[dict]:
    """Top self-time frames, as shares of the whole profile, from a
    tools/summarize_xctrace_time_profile.py summary."""
    unit = "weight_ms" if summary.get("weight_unit") == "nanoseconds" else "cycles"
    total = summary.get(unit) or 0
    if not total:
        raise N.NightlyError("the profile summary has no weight")
    merged: dict[str, float] = {}
    for e in summary["exclusive"]:
        merged[frame_name(e["symbol"])] = merged.get(frame_name(e["symbol"]), 0.0) + e[unit]
    ranked = sorted(merged, key=lambda f: (-merged[f], f))[:top]
    return [{"frame": f, "share": round(merged[f] / total, 6)} for f in ranked]


def clean_env(**extra: str) -> dict:
    """The parent's environment without fn64/recomp knobs, so nothing a lane
    exported leaks into a measurement."""
    env = {k: v for k, v in os.environ.items() if not k.startswith(("FN64_", "RECOMP_"))}
    if os.environ.get("FN64_RUN_SLOT") == "off":
        env["FN64_RUN_SLOT"] = "off"
    env.update(extra)
    return env


class PerfJob:
    def __init__(self, night: "N.Night", job: dict):
        self.night, self.job = night, job
        self.sha = night.sha
        self.work = N.private_dir(Path(job["work_dir"]))
        self.jdir = N.private_dir(night.dir / job["id"])
        self.preset = job.get("preset", N.PERF_PRESET)
        self.trials = int(job.get("trials", 2))
        self.tmp = N.private_dir(self.work / "tmp")

    # -- slots --

    def slotted(self, pool: str, label: str, cmd: list, src: Path) -> list:
        if os.environ.get("FN64_RUN_SLOT") == "off":
            return ["nice", "-n", "10", *map(str, cmd)]
        return [str(src / "scripts/pipeline-slot.sh"), "--pool", pool, "--holder", f"nightly-perf-{label}",
                "--wait-sec", str(SLOT_WAIT_S), "--", "nice", "-n", "10", *map(str, cmd)]

    # -- sources and tools --

    def src(self) -> Path:
        """The night's export copied into one stable path, by content."""
        src = self.work / "src"
        stamp = src / ".fn64-nightly-sha"
        if stamp.exists() and stamp.read_text().strip() == self.sha:
            return src
        src.mkdir(exist_ok=True)
        p = subprocess.run(["rsync", "-r", "-l", "-p", "--checksum", "--delete", "--exclude", ".fn64-nightly-sha",
                            f"{self.night.src()}/", f"{src}/"], capture_output=True, text=True)
        if p.returncode:
            raise N.NightlyError(f"perf: rsync of the night's source failed: {p.stderr.strip()[-300:]}")
        stamp.write_text(self.sha + "\n")
        return src

    def tools(self, src: Path, k10: bool = True) -> tuple[Path, Path]:
        """fn64-discover and the cargo messages of its build (the Stage A gate's artifacts) or, with
        `k10`, of the K10 runtime's, at the night's sha."""
        out = N.private_dir(self.work / "tools" / self.sha[:12])
        env = clean_env(CARGO_TARGET_DIR=str(self.work / "target"), FN64_BUILD_SHA=self.sha,
                        FN64_BUILD_DIRTY="false", TMPDIR=str(self.tmp), FN64_LANE="nightly-perf")
        builds = (("discover", [], {}), ("k10", ["--k10"], K10_PROFILE_ENV))
        for name, args, extra in builds if k10 else builds[:1]:
            msgs = out / f"{name}.jsonl"
            if msgs.exists() and self._last_ok(msgs):
                continue
            N.log(self.night.dir, f"perf: building {name} at {self.sha[:12]} (scripts/build-aot-gate.sh {' '.join(args)})")
            with msgs.open("w") as stdout, (out / f"{name}.log").open("w") as stderr:
                rc = subprocess.run(["bash", "scripts/build-aot-gate.sh", *args], cwd=src, env={**env, **extra},
                                    stdout=stdout, stderr=stderr).returncode
            if rc != 0 or not self._last_ok(msgs):
                raise N.NightlyError(f"perf: build-aot-gate.sh {' '.join(args)} failed ({rc}); see {out / (name + '.log')}")
        return self._exe(out / "discover.jsonl", "fn64-discover"), out / ("k10.jsonl" if k10 else "discover.jsonl")

    @staticmethod
    def _last_ok(msgs: Path) -> bool:
        lines = [json.loads(line) for line in msgs.read_text().splitlines() if line.strip()]
        return bool(lines) and lines[-1].get("success") is True

    @staticmethod
    def _exe(msgs: Path, target: str) -> Path:
        exes = [Path(m["executable"]) for m in map(json.loads, msgs.read_text().splitlines())
                if m.get("executable") and m.get("target", {}).get("name") == target]
        if len(exes) != 1 or not exes[0].is_file():
            raise N.NightlyError(f"perf: {msgs} names {len(exes)} {target} executables")
        return exes[0]

    def build(self, case: dict, rom: Path, discover: Path, k10: Path, src: Path,
              *, build_timeout_s: int = BUILD_TIMEOUT_S) -> dict:
        bdir = N.private_dir(self.work / "bin" / self.sha[:12])
        out, receipt = bdir / str(case["rank"]), bdir / f"{case['rank']}.receipt.json"
        expected_inputs = {
            "fn64_sha": self.sha,
            "profile": self.preset,
            "discover_sha256": sha256(discover),
            "k10_artifacts_sha256": sha256(k10),
            "rom_sha256": case.get("sha256") or sha256(rom),
        }
        if receipt.exists():
            try:
                b = json.loads(receipt.read_text())
            except (OSError, ValueError):
                b = None
            inputs_ok = isinstance(b, dict) and all(b.get(k) == v for k, v in expected_inputs.items())
            artifact_ok = isinstance(b, dict) and (
                (b.get("status") == "refused" and not out.exists())
                or (b.get("status") == "built" and out.is_file() and sha256(out) == b.get("binary_sha256"))
            )
            if inputs_ok and artifact_ok:
                return b
            receipt.unlink(missing_ok=True)
            out.unlink(missing_ok=True)
        out.unlink(missing_ok=True)
        cmd = self.slotted("build", f"{case['rank']}", ["bash", "-c", 'export FN64_RECOMPILE_JOBS="${CARGO_BUILD_JOBS:-2}"; exec "$@"',
                                                         "direct", discover, "build-aot-probe", "--rom", rom,
                                                         "--probe-artifacts", k10, "--profile", self.preset, "--out", out], src)
        env = clean_env(TMPDIR=str(self.tmp), FN64_AOT_ROOT=str(self.work / "aot-cache"), CARGO_TARGET_DIR=str(self.work / "target"),
                        **RUN_ENV)
        tmp = receipt.with_suffix(".tmp")
        wait_budget = 0 if os.environ.get("FN64_RUN_SLOT") == "off" else SLOT_WAIT_S
        build_log = bdir / f"{case['rank']}.build.log"
        try:
            with tmp.open("w") as stdout, build_log.open("a") as log:
                rc = subprocess.run(
                    cmd, cwd=src, env=env, stdout=stdout, stderr=log,
                    timeout=build_timeout_s + wait_budget,
                ).returncode
        except subprocess.TimeoutExpired:
            tmp.unlink(missing_ok=True)
            out.unlink(missing_ok=True)
            raise N.NightlyError(
                f"perf rank {case['rank']}: build-aot-probe timed out after {build_timeout_s}s; see {build_log}"
            ) from None
        try:
            b = json.loads(tmp.read_text())
        except (OSError, ValueError):
            tmp.unlink(missing_ok=True)
            out.unlink(missing_ok=True)
            raise N.NightlyError(f"perf rank {case['rank']}: build-aot-probe exited {rc} without a receipt; "
                                 f"see {build_log}") from None
        finally:
            tmp.unlink(missing_ok=True)
        if not isinstance(b, dict) or b.get("fn64_sha") != self.sha or b.get("profile") != self.preset:
            out.unlink(missing_ok=True)
            got_sha = b.get("fn64_sha") if isinstance(b, dict) else None
            got_prof = b.get("profile") if isinstance(b, dict) else None
            raise N.NightlyError(f"perf rank {case['rank']}: receipt is for {got_sha} / {got_prof}")
        if b.get("status") == "built" and rc == 0 and out.is_file():
            b["binary_sha256"] = sha256(out)
        elif not (b.get("status") == "refused" and rc == 1 and not out.exists()):
            out.unlink(missing_ok=True)
            raise N.NightlyError(f"perf rank {case['rank']}: build-aot-probe exited {rc} with status {b.get('status')!r}")
        b.update({
            "discover_sha256": expected_inputs["discover_sha256"],
            "k10_artifacts_sha256": expected_inputs["k10_artifacts_sha256"],
            "rom_sha256": expected_inputs["rom_sha256"],
        })
        N.write_json(receipt, b)
        return b

    # -- measuring --

    def probe_args(self, rom: Path, case: dict, record: Path) -> list[str]:
        return ["--rom", str(rom), "--fields", str(FIELDS), "--timeout-secs", str(TIMEOUT_S),
                "--field-replay", str(case["pads"]), "--record", str(record)]

    def timed(self, binary: Path, rom: Path, case: dict, n: int, src: Path) -> dict:
        d = N.private_dir(self.jdir / f"rank{case['rank']}" / f"trial{n}")
        record = d / "record.json"
        record.unlink(missing_ok=True)
        self.night.admit()
        load = os.getloadavg()[0]
        cmd = self.slotted("run", f"{case['rank']}-t{n}", [binary, *self.probe_args(rom, case, record)], src)
        p = subprocess.run(cmd, env=clean_env(**RUN_ENV), capture_output=True, text=True, timeout=TIMEOUT_S + 120 + SLOT_WAIT_S)
        text = (p.stdout + p.stderr).replace(str(rom), "<rom>")
        (d / "run.log").write_text(text)
        if p.returncode != 0 or not record.exists():
            row = {"rc": p.returncode, "outcome": "failed"}
            if sig_name := signature.build_slot_signal(text, rc=p.returncode):
                row["signal"] = sig_name
            if pm := re.search(r"panicked at ([^\n]*):\n([^\n]{0,300})", text):
                row["panic_loc"], row["panic_msg"] = pm.group(1).split("/crates/")[-1], pm.group(2)
                if sel := signature.combiner_selector(text[pm.start():]):
                    row["combiner_selector"] = sel
            if p.returncode != 0 and record.exists():
                try:
                    r = json.loads(record.read_text())
                except ValueError:
                    r = {}
                if isinstance(r, dict):
                    if (outcome := r.get("outcome")) and outcome != "completed":
                        row["outcome"] = outcome
                    if "vi_fields" in r:
                        row["vi_fields"] = r["vi_fields"]
            return row
        r = json.loads(record.read_text())
        cpu = r.get("field_cpu_ns") or []
        problems = [what for what, ok in (
            ("path", r.get("path") == "aot"), ("fn64_sha", r.get("fn64_sha") == self.sha),
            ("profile", r.get("profile") == self.preset), ("rom", r.get("rom_sha256") == case["sha256"]),
            ("replay", r.get("field_replay_sha256") == case["pads_sha256"]),
            ("fields", r.get("vi_fields") == FIELDS == len(cpu)), ("cpu", sum(cpu) > 0)) if not ok]
        if r.get("outcome") != "completed":
            return {"rc": p.returncode, "outcome": r.get("outcome"), "vi_fields": r.get("vi_fields")}
        if problems:
            raise N.NightlyError(f"perf rank {case['rank']} trial {n}: record.json disagrees on {', '.join(problems)}")
        return {"rc": 0, "outcome": "completed", "ms": statistics.mean(cpu) / 1e6, "load1": round(load, 1),
                "frames": hashlib.sha256(json.dumps(r.get("frame_hashes")).encode()).hexdigest(),
                "vi_irqs": r.get("vi_irqs"), "gfx_tasks": r.get("gfx_tasks"), "audio_tasks": r.get("audio_tasks"),
                "unique_presents": r.get("unique_presents")}

    def profile(self, binary: Path, rom: Path, case: dict, src: Path) -> list[dict]:
        d = N.private_dir(self.jdir / f"rank{case['rank']}" / "profile")
        summary = d / "summary.json"
        if not summary.exists():
            trace, xml = d / "cpu.trace", d / "cpu.xml"
            shutil.rmtree(trace, ignore_errors=True)
            stage = N.private_dir(Path(os.environ.get("FN64_PERF_STAGE_ROOT") or STAGE_ROOT)
                                  / f"{self.sha[:12]}-rank{case['rank']}-{os.getpid()}")
            try:
                staged_bin, staged_rom = stage / binary.name, stage / rom.name
                shutil.copy2(binary, staged_bin)
                shutil.copy2(rom, staged_rom)
                env = {**RUN_ENV, "TMPDIR": str(N.private_dir(stage / "tmp"))}
                env_flags = [x for k, v in env.items() for x in ("--env", f"{k}={v}")]
                self.night.admit()
                cmd = self.slotted("run", f"{case['rank']}-profile",
                                   ["xcrun", "xctrace", "record", "--template", "CPU Profiler", "--output", trace,
                                    "--target-stdout", str(d / "target.log"), *env_flags, "--launch", "--",
                                    staged_bin, *self.probe_args(staged_rom, case, d / "record.json")], src)
                p = subprocess.run(cmd, env=clean_env(TMPDIR=str(self.tmp), **RUN_ENV), capture_output=True, text=True,
                                   timeout=TIMEOUT_S * 3 + SLOT_WAIT_S)
            finally:
                shutil.rmtree(stage, ignore_errors=True)
            (d / "xctrace.log").write_text((p.stdout + p.stderr).replace(str(staged_rom), "<rom>").replace(str(rom), "<rom>"))
            if p.returncode != 0 or not trace.exists():
                raise N.NightlyError(f"perf rank {case['rank']}: xctrace record exited {p.returncode}; see {d / 'xctrace.log'}")
            p = subprocess.run(["xcrun", "xctrace", "export", "--input", str(trace), "--xpath",
                                '/trace-toc/run[@number="1"]/data/table[@schema="cpu-profile"]', "--output", str(xml)],
                               capture_output=True, text=True, env=clean_env(TMPDIR=str(self.tmp)))
            if p.returncode != 0:
                raise N.NightlyError(f"perf rank {case['rank']}: xctrace export exited {p.returncode}: {p.stderr.strip()[-300:]}")
            p = subprocess.run([sys.executable, str(src / "tools/summarize_xctrace_time_profile.py"), str(xml),
                                "--image", binary.name, "--top", "200", "--output", str(summary)],
                               capture_output=True, text=True)
            if p.returncode != 0:
                raise N.NightlyError(f"perf rank {case['rank']}: profile summary failed: {p.stderr.strip()[-300:]}")
            shutil.rmtree(trace, ignore_errors=True)
            xml.unlink(missing_ok=True)
        return hotspots(json.loads(summary.read_text()))

    def row(self, case: dict, rom: Path, discover: Path, k10: Path, src: Path) -> dict:
        base = {"fn64_sha": self.sha, "sha256": case["sha256"], "rank": case["rank"], "mode": "aot", "preset": self.preset}
        b = self.build(case, rom, discover, k10, src)
        if b["status"] == "refused":
            return {**base, "build": "refused", "reason": str(b.get("reason") or b.get("error") or "refused")[:300]}
        binary = self.work / "bin" / self.sha[:12] / str(case["rank"])
        trials = [self.timed(binary, rom, case, n, src) for n in range(1, self.trials + 1)]
        bad = next((t for t in trials if t["outcome"] != "completed"), None)
        common = {"binary_sha256": b["binary_sha256"], "build_secs": b.get("build_secs"), "units": b.get("units")}
        if bad:
            return {**base, **common, **{k: v for k, v in bad.items() if k != "ms"}}
        first = trials[0]
        return {**base, **common, "rc": 0, "outcome": "completed", "vi_fields": FIELDS,
                "vi_irqs": first["vi_irqs"], "gfx_tasks": first["gfx_tasks"], "audio_tasks": first["audio_tasks"],
                "unique_presents": first["unique_presents"],
                "ms_per_vi": round(statistics.mean(t["ms"] for t in trials), 4),
                "trials_ms": [round(t["ms"], 4) for t in trials], "load1": [t["load1"] for t in trials],
                "trials_match": len({t["frames"] for t in trials}) == 1,
                "hotspots": self.profile(binary, rom, case, src)}

    def run(self) -> list[Path]:
        cases = load_cases(Path(self.job["cases"]))
        paths = {e["sha256"]: Path(e["path"]) for e in self.night.index(limit=False)}
        missing = [c["rank"] for c in cases if c["sha256"] not in paths]
        if missing:
            raise N.NightlyError(f"perf: ranks {missing} are not in the ROM index")
        rows_path = self.jdir / "perf-aot.jsonl"
        done = {json.loads(line)["rank"] for line in rows_path.read_text().splitlines() if line.strip()} \
            if rows_path.exists() else set()
        todo = [c for c in cases if c["rank"] not in done]
        if self.night.roms_limit:
            todo = todo[:self.night.roms_limit]
        N.log(self.night.dir, f"{self.job['id']}: {len(todo)} ranks to measure, {len(done)} already done")
        if todo:
            src = self.src()
            discover, k10 = self.tools(src)
            for case in todo:
                N.append_jsonl(rows_path, self.row(case, paths[case["sha256"]], discover, k10, src))
        self.night.record(self.job, rows_path, flags=f"--fields {FIELDS} --field-replay --profile {self.preset}",
                          binary=None, knobs=f"nightly {self.night.dir.name}: AOT ms/VI, mean of {self.trials} timed "
                                             f"trials per rank, {' '.join(f'{k}={v}' for k, v in RUN_ENV.items())}; "
                                             f"hotspots from one xctrace CPU Profiler run")
        self.prune()
        return [rows_path]

    def prune(self) -> None:
        """Binaries of other nights are rebuildable; keep tonight's only."""
        for d in (self.work / "bin", self.work / "tools"):
            for old in d.iterdir() if d.exists() else []:
                if old.is_dir() and old.name != self.sha[:12]:
                    shutil.rmtree(old)
