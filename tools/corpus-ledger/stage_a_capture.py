#!/usr/bin/env python3
"""Opt-in, one-input Stage A capture pilot. See docs/CORPUS-LEDGER.md."""
from __future__ import annotations

import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import resource
import secrets
import signal
import stat
import subprocess
import sys
import tempfile
import time
import unicodedata

import nightly
import nightly_perf
import nightly_stage_a as cold
import romkey
import stage_a
import store

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
import cluster_packet_sources as blind

POLICY = "stage-a-capture-v1"
STOP = "stop_at_first_launch"
MODELED = "complete_modeled_tasks"
ASYNC_GRAPHICS = "async_graphics_v1"
ANALOG_MENU = "analog_menu_v1"
NEUTRAL = "neutral"
TITLE_ADVANCE_V1 = "title_advance_v1"
MENU_CONFIRM_V1 = "menu_confirm_v1"
MENU_NAVIGATE_V1 = "menu_navigate_v1"
LEGACY33600 = "legacy33600"
REALISTIC250K = "realistic250k"
NEUTRAL_LADDER = [(p, n, NEUTRAL, LEGACY33600)
                  for p in (STOP, MODELED) for n in (20_000_000, 200_000_000)]
SCRIPTED_LADDER = [(MODELED, n, TITLE_ADVANCE_V1, LEGACY33600) for n in (20_000_000, 200_000_000)]
CADENCE_LADDER = [(MODELED, 200_000_000, s, REALISTIC250K) for s in (NEUTRAL, TITLE_ADVANCE_V1)]
ANALOG_LADDER = [(ASYNC_GRAPHICS, 420_000_000, ANALOG_MENU, LEGACY33600)]
MENU_LADDER = [(MODELED, 800_000_000, MENU_CONFIRM_V1, REALISTIC250K),
               (MODELED, 1_200_000_000, MENU_NAVIGATE_V1, REALISTIC250K)]
LADDER = NEUTRAL_LADDER + SCRIPTED_LADDER + CADENCE_LADDER + ANALOG_LADDER + MENU_LADDER
# The selector may stop after any of these many attempts once one is scored.
TAIL_STARTS = (len(NEUTRAL_LADDER), len(NEUTRAL_LADDER) + len(SCRIPTED_LADDER),
               len(LADDER) - len(MENU_LADDER) - len(ANALOG_LADDER),
               len(LADDER) - len(MENU_LADDER))
MIB = 1 << 20
MAX_RECEIPT = 128 * MIB
MAX_BANKS = 4096
FLAGS = f"FN64_RECOMPILE_JOBS={cold.RECOMPILE_JOBS}"
PROFILE = (
    "v5-two-runs-first-zero-"
    + "-".join(f"{p}@{n}" + "".join(f"/{x}" for x in (s, c) if x not in (NEUTRAL, LEGACY33600))
               for p, n, s, c in LADDER)
    + f"-bytes{MAX_RECEIPT}-banks{MAX_BANKS}"
)


def run_metadata(revision: str, binary: str, capture: bool) -> dict:
    identity = cold.stage_a_identity(revision)
    if capture:
        identity["knobs"] = ["gate-rom-recompile", "select-boot-capture",
                             f"capture-profile={PROFILE}", f"jobs={cold.RECOMPILE_JOBS}"]
    return dict(fn64_sha=revision, binary_sha256=binary, kind="aot-gate", scope="main",
                mode="aot", flags=FLAGS, seed="none", identity=identity,
                policy=POLICY if capture else cold.STAGE_A_POLICY)


class InvalidEvidence(ValueError):
    pass


def require(condition: object, reason: str) -> None:
    if not condition:
        raise InvalidEvidence(reason)


def uint(x: object) -> bool:
    return type(x) is int and x >= 0


def digest(x: object) -> bool:
    return isinstance(x, str) and bool(store.HEX64.fullmatch(x))


def unique(pairs: list) -> dict:
    d = dict(pairs)
    require(len(d) == len(pairs), "duplicate JSON field")
    return d


def parse(data: bytes) -> dict:
    obj = json.loads(data.decode("utf8"), object_pairs_hook=unique)
    require(isinstance(obj, dict), "expected object")
    return obj


def bounded(path: Path, limit: int = MIB) -> bytes:
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as f:
        info = os.fstat(f.fileno())
        require(stat.S_ISREG(info.st_mode) and info.st_size <= limit, "invalid file or size")
        data = f.read(info.st_size + 1)
        require(len(data) == info.st_size, "changed size")
        return data


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


COUNTERS = {"banks", "emitted_banks", "pack_blocks", "pack_words", "emitted_code_bytes",
            "exact_aot_bytes", "block_aot_bytes", "dynamic_mips_destinations",
            "unsupported_destinations", "total_destinations"}
STUBS = {"impossible_target_stubs", "absent_device_target_stubs"}
REPORT_FIELDS = COUNTERS | STUBS | {
    "schema", "schema_version", "gate_input", "boot_capture_rsp_modeled_tasks",
    "boot_capture_rsp_launch_policy", "boot_capture_input_schedule", "boot_capture_vi_cadence", "rustc_compiles", "harness_runs",
    "runner_sha256",
    "unreached_overlay_banks", "normalized_rom_sha256", "internal_name",
    "unsupported_destination_reasons",
}


def check_report(g: dict, lane: str, tasks: int, input_schedule: str = NEUTRAL,
                 vi_cadence: str = LEGACY33600, policy: str = STOP) -> None:
    require(g["schema"] == cold.STAGE_A_ROW_SCHEMA and uint(g["schema_version"])
            and g["schema_version"] == 1 and g["gate_input"] == lane
            and uint(g["boot_capture_rsp_modeled_tasks"]) and g["boot_capture_rsp_modeled_tasks"] == tasks
            and g["rustc_compiles"] is True and g["harness_runs"] is True and digest(g["runner_sha256"]),
            "invalid gate evidence")
    if lane == "capture" and policy == ASYNC_GRAPHICS:
        require(g.get("boot_capture_rsp_launch_policy") == policy, "RSP policy mismatch")
    else:
        require("boot_capture_rsp_launch_policy" not in g, "unexpected RSP policy")
    if lane == "cold" or input_schedule == NEUTRAL:
        require("boot_capture_input_schedule" not in g, "unexpected input schedule")
    else:
        require(g.get("boot_capture_input_schedule") == input_schedule, "input schedule mismatch")
    if lane == "cold" or vi_cadence == LEGACY33600:
        require("boot_capture_vi_cadence" not in g, "unexpected VI cadence")
    else:
        require(g.get("boot_capture_vi_cadence") == vi_cadence, "VI cadence mismatch")
    for key in COUNTERS | (STUBS & g.keys()):
        require(uint(g[key]), "invalid counter")
    require(0 < g["emitted_banks"] <= g["banks"] and 0 < g["pack_blocks"] <= g["pack_words"]
            and g["pack_words"] * 4 == g["emitted_code_bytes"]
            and g["unsupported_destinations"] <= g["total_destinations"]
            and isinstance(g["unreached_overlay_banks"], list)
            and all(isinstance(bank, str) for bank in g["unreached_overlay_banks"]), "inconsistent report")


def check_cold(row: dict, revision: str, raw: str, key: str) -> None:
    check_report(row, "cold", 0)
    count = row["unsupported_destinations"]
    require(row["sha256"] == raw and row.get("normalized_rom_sha256", key) == key
            and row["fn64_sha"] == revision and type(row["rc"]) is int and row["rc"] == 1
            and row["passed"] is False and count > 0 and row.get("timeout", False) is False
            and row.get("gate_timeout", False) is False
            and row.keys() <= REPORT_FIELDS | {"sha256", "fn64_sha", "rc", "passed", "secs",
                                               "err_tail", "timeout", "gate_timeout"}
            and row["err_tail"] == f"gate_rom_recompile: FAILED: {count} unsupported destination(s) block a full-game gate",
            "not a completed cold refusal")
    reasons = row["unsupported_destination_reasons"]
    outside = "outside_all_mappings"
    edges = reasons["by_edge_kind"]
    domains = reasons.get("by_hardware_domain", {})
    require(set(reasons) <= {"by_reason", "by_edge_kind", "by_reason_and_edge_kind", "by_hardware_domain"}
            and reasons["by_reason"] == {outside: count} and edges
            and domains.keys() <= {"expansion_pak_rdram", "rsp_dmem", "rsp_imem"}
            and reasons["by_reason_and_edge_kind"] == {f"{outside}:{k}": v for k, v in edges.items()}
            and all(uint(n) and n > 0 for group in reasons.values() for n in group.values())
            and sum(edges.values()) >= count and sum(domains.values()) <= count,
            "mixed or ambiguous refusal")


def lexical(path: Path) -> Path:
    # The Studio volume can equate different Unicode spellings and case.
    return Path(unicodedata.normalize("NFD", os.path.normpath(str(path))).casefold())


def exclusions(block: dict) -> tuple[set[str], set[Path]]:
    # Resolving an excluded path would itself stat the sealed input.
    def group(*fields: str) -> list:
        items = []
        for field in fields:
            values = block.get(field, [])
            require(isinstance(values, list), "invalid exclusion list")
            items.extend(values)
        return items

    require(block["excluded_unseen_candidate_paths"] and block["excluded_unseen_candidate_sha256"],
            "missing strict exclusions")
    hashes = group("excluded_unseen_candidate_sha256", "quarantined_prefix_only_non_historical_sha256",
                   "excluded_sha256")
    names = group("excluded_unseen_candidate_paths", "quarantined_prefix_only_non_historical_paths",
                  "excluded_invalid_or_oversize_paths", "excluded_paths")
    require(all(isinstance(k, str) and digest(k.lower()) for k in hashes)
            and all(isinstance(n, str) and Path(n).is_absolute() for n in names), "invalid exclusion")
    keys = {k.lower() for k in hashes}
    paths = {lexical(Path(n)) for n in names}
    require(min(len(keys), len(paths)) >= blind.MIN_BLIND_EXCLUSIONS, "incomplete exclusions")
    if "fn64_455_state_dir" in block:
        directory = Path(block["fn64_455_state_dir"])
        require(directory.is_absolute(), "invalid excluded directory")
        paths.add(lexical(directory))
    return keys, paths


def authorized(req: dict) -> tuple[Path, str]:
    raw, aliases = req["sha256"], req["aliases"]
    require(all(digest(k) and digest(v) for k, v in aliases.items()), "invalid aliases")
    key = aliases[raw]
    block = parse(bounded(Path(req["exclusions"]), 16 * MIB))["strict_exclusions_for_697"]
    sealed, paths = exclusions(block)
    sealed = blind.expand_blind_keys(sealed, aliases)
    require(raw not in sealed and key not in sealed, "excluded identity")
    entries = parse(bounded(Path(req["index"]), 16 * MIB))["entries"]
    matches = [e for e in entries if aliases[e["sha256"]] == key]
    require(len(matches) == 1 and matches[0]["sha256"] == raw, "ambiguous or unauthorized input")
    path = Path(matches[0]["path"])
    name = lexical(path)
    require(path.anchor == "/" and ".." not in path.parts
            and not any(name.is_relative_to(p) for p in paths)
            and all(lexical(Path(e["path"])) != name for e in entries if e is not matches[0]),
            "excluded or ambiguous path")
    # Walk top down. Never resolve a link into a sealed directory or file.
    for component in (*reversed(path.parents), path):
        require(not stat.S_ISLNK(component.lstat().st_mode), "symlink in input path")
    return path, key


@dataclass(frozen=True)
class Pilot:
    revision: str
    raw: str
    key: str
    source: Path
    exe: Path
    artifacts: Path
    binary: str
    cargo: str
    cold_sha: str

    def check_build(self) -> None:
        require(nightly.file_sha256(self.exe) == self.binary
                and nightly.file_sha256(self.artifacts) == self.cargo, "build changed")


def admit(req: dict) -> Pilot:
    require(req.keys() == {"run", "sha256", "aliases", "index", "exclusions", "cold", "artifacts",
                           "artifacts_sha256", "cold_sha256"}, "invalid pilot request")
    run = req["run"]
    revision, binary = run["fn64_sha"], run["binary_sha256"]
    require(store.HEX40.fullmatch(revision) and digest(binary)
            and store.canonical(run) == store.canonical(run_metadata(revision, binary, False)),
            "unexpected cold identity")
    source, key = authorized(req)
    data = bounded(Path(req["cold"]), 32 * MIB)
    require(sha(data) == req["cold_sha256"], "changed cold evidence")
    rows = [parse(line) for line in data.splitlines() if line.strip()]
    matches = [r for r in rows if req["aliases"][r["sha256"]] == key]
    require(len(matches) == 1, "missing or duplicate refusal")
    check_cold(matches[0], revision, req["sha256"], key)
    artifacts = Path(req["artifacts"]).resolve(strict=True)
    require(nightly.file_sha256(artifacts) == req["artifacts_sha256"]
            and nightly_perf.PerfJob._last_ok(artifacts), "invalid Cargo build")
    exe = nightly_perf.PerfJob._exe(artifacts, "fn64-discover")
    require(exe.is_absolute(), "ambiguous executable")
    job = Pilot(revision, req["sha256"], key, source, exe, artifacts, binary,
                req["artifacts_sha256"], req["cold_sha256"])
    job.check_build()
    return job


def selection(report: dict, key: str, rc: int) -> tuple[int | None, int | None]:
    attempts = report["attempts"]
    require(report.keys() == {"normalized_rom_sha256", "attempts", "selected_index"}
            and report["normalized_rom_sha256"] == key and isinstance(attempts, list)
            and 1 <= len(attempts) <= len(LADDER), "invalid selection")
    best = winner = None
    for i, a in enumerate(attempts):
        policy, budget, schedule, cadence = LADDER[i]
        require(best != 0 and a["rsp_launch_policy"] == policy and uint(a["instruction_budget"])
                and a["instruction_budget"] == budget, "invalid ladder")
        status = a["status"]
        fields = {"instruction_budget", "rsp_launch_policy", "status"}
        if schedule == NEUTRAL:
            require("input_schedule" not in a, "unexpected input schedule")
        else:
            fields.add("input_schedule")
            require(a.get("input_schedule") == schedule, "invalid input schedule")
        if cadence == LEGACY33600:
            require("vi_cadence" not in a, "unexpected VI cadence")
        else:
            fields.add("vi_cadence")
            require(a.get("vi_cadence") == cadence, "invalid VI cadence")
        if status != "capture_refused":
            fields.add("rsp_modeled_tasks")
            tasks = a["rsp_modeled_tasks"]
            require(uint(tasks) and tasks <= budget and (policy in (MODELED, ASYNC_GRAPHICS) or not tasks), "invalid tasks")
        if status == "prepared":
            score = a["unsupported_destinations"]
            require(uint(score) and a.keys() == fields | {"unsupported_destinations"}, "invalid score")
            if best is None or score < best:
                best, winner = score, i
        else:
            require(status in ("capture_refused", "preparation_refused") and isinstance(a["error"], str)
                    and a["error"] and a.keys() == fields | {"error"}, "invalid refusal")
    index = report["selected_index"]
    # Each longer group can be skipped once no outside-mapping targets remain.
    finished = (
        best == 0
        or len(attempts) == len(LADDER)
        or (best is not None and len(attempts) in TAIL_STARTS)
    )
    require(finished and index == winner and (index is None or uint(index))
            and rc == int(winner is None), "inconsistent selection")
    return winner, best


def check_receipt(path: Path, key: str, attempt: dict) -> str:
    data = bounded(path, MAX_RECEIPT)
    # Limit JSON container and element allocations before decoding even a compact file.
    require(data.count(b"{") <= MAX_BANKS + 1 and data.count(b"[") <= 2 * MAX_BANKS + 1
            and data.count(b",") <= 10 * MIB + 10 * MAX_BANKS
            and data.count(b'"') <= 24 * MAX_BANKS + 32, "receipt allocation limit")
    r = parse(data)
    budget, tasks = r["instruction_budget"], r.get("rsp_modeled_tasks", 0)
    schedule = attempt.get("input_schedule", NEUTRAL)
    cadence = attempt.get("vi_cadence", LEGACY33600)
    legacy = (schedule, cadence) == (NEUTRAL, LEGACY33600) and attempt["rsp_launch_policy"] != ASYNC_GRAPHICS
    version = "v1" if legacy else "v2"
    schema_ok = (r["schema"] == f"fn64.boot-capture-receipt.{version}"
                 and (r.get("input_schedule") == schedule if schedule != NEUTRAL
                      else "input_schedule" not in r)
                 and (r.get("vi_cadence") == cadence if cadence != LEGACY33600
                      else "vi_cadence" not in r))
    require(schema_ok and r["normalized_rom_sha256"] == key
            and uint(r["deterministic_runs"]) and r["deterministic_runs"] == 2
            and uint(budget) and budget == attempt["instruction_budget"]
            and r.get("rsp_launch_policy", STOP) == attempt["rsp_launch_policy"]
            and uint(tasks) and tasks == attempt["rsp_modeled_tasks"]
            and uint(r["retired_instructions"]) and tasks <= r["retired_instructions"] <= budget,
            "receipt provenance mismatch")
    banks = r["banks"]
    require(isinstance(banks, list) and 0 < len(banks) <= MAX_BANKS, "receipt bank limit")
    # Banks must fit together in RDRAM only within a generation. Superseded
    # images reuse physical addresses but still cost JSON allocations.
    sizes: dict[int, int] = {}
    roots = 0
    for bank in banks:
        require(isinstance(bank, dict) and isinstance(bank.get("bytes"), list)
                and isinstance(bank.get("seed_roots"), list), "invalid receipt bank")
        generation = bank.get("generation", 0)
        require(uint(generation) and generation < 1 << 32, "invalid receipt generation")
        sizes[generation] = sizes.get(generation, 0) + len(bank["bytes"])
        roots += len(bank["seed_roots"])
    require(max(sizes.values()) <= 8 * MIB and roots <= 2 * MIB
            and sum(sizes.values()) + roots <= 10 * MIB, "receipt geometry limit")
    return sha(data)


def invoke(cmd: list, env: dict, out: Path, label: str, deadline: float) -> int:
    with (out / f"{label}.stdout").open("xb") as stdout, (out / f"{label}.stderr").open("xb") as stderr:
        if time.monotonic() >= deadline:
            raise TimeoutError
        # Keep rustup on the repository toolchain when the gate invokes rustc.
        with subprocess.Popen(cmd, env=env, cwd=ROOT, stdin=subprocess.DEVNULL, stdout=stdout,
                              stderr=stderr, start_new_session=True) as proc:
            try:
                return proc.wait(timeout=max(0, deadline - time.monotonic()))
            except BaseException:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                raise


def gate_evidence(
    out: Path, key: str, tasks: int, rc: int, input_schedule: str = NEUTRAL,
    vi_cadence: str = LEGACY33600, policy: str = STOP,
) -> dict:
    report = out / "gate.json"
    require(rc == 0, "incomplete gate after zero selection")
    data = bounded(report)
    g = parse(data)
    check_report(g, "capture", tasks, input_schedule, vi_cadence, policy)
    require(g["normalized_rom_sha256"] == key and g["unsupported_destinations"] == 0
            and "unsupported_destination_reasons" not in g, "gate mismatch")
    lines = bounded(out / "gate.stdout", 16 * MIB).decode().splitlines()
    expected = (f"generated runners: banks={g['emitted_banks']} sha256={g['runner_sha256']} "
                "rustc_compiles=true harness_runs=true")
    require([s for s in lines if s.startswith("generated runners:")] == [expected]
            and [s for s in lines if s.startswith("rom_sha256=")] == [f"rom_sha256={key}"]
            and any(s.startswith("runner: bank=") and " first_pc=" in s for s in lines)
            and any(s.startswith("runner: bank=") and s.endswith(" typed_fault=AddressErrorLoad") for s in lines),
            "missing or inconsistent runner evidence")
    require(g.keys() <= REPORT_FIELDS and isinstance(g["internal_name"], str), "unexpected report metadata")
    return {k: v for k, v in g.items() if k not in cold.REPORT_DROP} | {
        "rc": rc, "passed": True, "report_sha256": sha(data)}


def retry(job: Pilot, out: Path, tmp: Path, deadline: float) -> dict:
    source = tmp / "input"
    source.write_bytes(bounded(job.source, 64 * MIB))
    key, _, raw = romkey.normalized_sha256(source)
    require((key, raw) == (job.key, job.raw), "stale input")
    source.chmod(0o400)
    receipt = out / "receipt.json"
    job.check_build()
    env = nightly_perf.clean_env(TMPDIR=str(tmp), TMP=str(tmp), TEMP=str(tmp))
    env.pop("FN64_RUN_SLOT", None)
    rc = invoke([job.exe, "select-boot-capture", "--rom", source, "--output", receipt],
                env, out, "selector", deadline)
    job.check_build()
    data = bounded(out / "selector.stdout")
    report = parse(data)
    index, best = selection(report, key, rc)
    result = dict(selector_sha256=sha(data), selected_index=index, minimum_unsupported=best,
                  selector_rc=rc, attempts=[{k: v for k, v in a.items() if k != "error"}
                                            for a in report["attempts"]])
    if index is None:
        diagnostics = bounded(out / "selector.stderr").splitlines()
        require(not os.path.lexists(receipt) and diagnostics
                and not any(b"panicked at" in line for line in diagnostics)
                and diagnostics[-1] == b"no capture passed gate preparation",
                "inconsistent selector failure")
        return result | dict(stage="capture", rc=1, passed=False)
    attempt = report["attempts"][index]
    schedule = attempt.get("input_schedule", NEUTRAL)
    cadence = attempt.get("vi_cadence", LEGACY33600)
    receipt_sha = check_receipt(receipt, key, attempt)
    receipt.chmod(0o400)
    result.update(receipt_sha256=receipt_sha, receipt_fn64_sha=job.revision,
                  boot_capture_rsp_modeled_tasks=attempt["rsp_modeled_tasks"])
    if attempt["rsp_launch_policy"] == ASYNC_GRAPHICS:
        result["boot_capture_rsp_launch_policy"] = ASYNC_GRAPHICS
    if schedule != NEUTRAL:
        result["boot_capture_input_schedule"] = schedule
    if cadence != LEGACY33600:
        result["boot_capture_vi_cadence"] = cadence
    if best != 0:
        return result | dict(stage="capture", rc=1, passed=False)
    env.update(FN64_DISCOVER_ROM=str(source), FN64_CARGO_ARTIFACTS=str(job.artifacts),
               FN64_BOOT_CAPTURE_RECEIPT=str(receipt), FN64_RECOMPILE_REPORT=str(out / "gate.json"),
               FN64_RECOMPILE_JOBS=str(cold.RECOMPILE_JOBS))
    require(nightly.file_sha256(source) == raw and nightly.file_sha256(receipt) == receipt_sha
            and not os.path.lexists(out / "gate.json"), "changed replay input")
    job.check_build()
    rc = invoke([job.exe, "gate-rom-recompile"], env, out, "gate", deadline)
    job.check_build()
    require(nightly.file_sha256(source) == raw and nightly.file_sha256(receipt) == receipt_sha,
            "changed replay input")
    return result | gate_evidence(out, key, attempt["rsp_modeled_tasks"], rc, schedule, cadence, attempt["rsp_launch_policy"])


def execute(job: Pilot, out: Path, start: float) -> int:
    out.mkdir(mode=0o700)
    meta = run_metadata(job.revision, job.binary, True)
    store.write_private(out / "run.json", store.canonical(meta) + "\n")
    row = dict(sha256=job.raw, rom_key=job.key, fn64_sha=job.revision, gate_input="capture",
               binary_sha256=job.binary, artifacts_sha256=job.cargo, cold_sha256=job.cold_sha,
               capture_profile=PROFILE)
    deadline = start + cold.GATE_TIMEOUT_S
    try:
        with tempfile.TemporaryDirectory(dir=out) as tmp:
            evidence = retry(job, out, Path(tmp), deadline)
        if time.monotonic() >= deadline:
            raise TimeoutError
        require(stage_a.verdict(row | evidence, job.revision, "capture") is not None,
                "incomplete gate evidence")
    except (subprocess.TimeoutExpired, TimeoutError):
        evidence = dict(rc=-15, passed=False, timeout=True)
    row.update(evidence, secs=round(time.monotonic() - start, 3))
    store.write_private(out / "aot-gate.jsonl", store.canonical(row) + "\n")
    return 2 if row.get("timeout") else int(not row["passed"])


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--audit-root", required=True, type=Path)
    parser.add_argument("--request", required=True, type=Path)
    parser.add_argument("--out", required=True, help="new directory name inside the audit root")
    args = parser.parse_args()
    os.umask(0o077)
    if os.environ.get("FN64_RUN_SLOT_HELD") != "1":
        slot = ROOT / "scripts/pipeline-slot.sh"
        env = nightly_perf.clean_env()
        env.pop("FN64_RUN_SLOT", None)
        os.execve(slot, [str(slot), "--pool", "run", "--holder", "capture-" + secrets.token_hex(8),
                         "--wait-sec", str(nightly_perf.SLOT_WAIT_S), "--", sys.executable, "-B",
                         str(Path(__file__).resolve()), *sys.argv[1:]], env)
    start = time.monotonic()
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    root = args.audit_root.resolve(strict=True)
    require(root.is_dir() and not root.is_relative_to(ROOT) and args.out not in ("", ".", "..")
            and Path(args.out).name == args.out, "invalid output")
    def expired(signum, frame):
        raise TimeoutError

    signal.signal(signal.SIGALRM, expired)
    # Give the shared subprocess deadline time to tear down its process group.
    signal.alarm(cold.GATE_TIMEOUT_S + 60)
    try:
        job = admit(parse(bounded(args.request)))
        return execute(job, root / args.out, start)
    finally:
        signal.alarm(0)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        # Rust diagnostics, JSON exceptions and filesystem errors can all carry private material.
        reason = str(error) if isinstance(error, InvalidEvidence) else type(error).__name__
        print(f"capture pilot incomplete ({reason})", file=sys.stderr)
        sys.exit(2)
