#!/usr/bin/env python3
"""Tier 4 Slice 1F automated 120 Hz smooth 3D motion qualification driver.

Subcommands (spec §5.5):
  synthetic --slice 1 --rates 20,30,60,25,50 --out <dir>
  isolation --slice 1 --fields 600 --out <dir>
  metal     --slice 1 --scale 2 --samples 1 --hz 120 --runs 3 --out <dir>
  verify    --slice 1 --root <dir>

Fail-closed invariants:
- Synthetic inputs only (any external ROM, patch, or mod-profile argument is
  rejected with exit 2).
- Fresh/empty `--out` directory required on every generating subcommand (stale
  files from earlier runs can never contaminate a receipt).
- Any non-zero child exit code fails closed (never overridden by JSON files).
- `verify` has NO revision bypass, rejects dirty working trees / dirty
  manifests, re-verifies `binary_sha256`, pins every raw artifact SHA-256, and
  independently recomputes every synthetic, isolation, and Metal cadence/pixel
  verdict from raw per-case / per-slot data (never trusting self-reported
  `passed` booleans).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
MANIFEST_SCHEMA = "fn64.motion-qualification-manifest.v1"
VERDICT_SCHEMA = "fn64.motion-qualification-verdict.v1"
REQUIRED_RATES = [20, 30, 60, 25, 50]
REQUIRED_METAL_RATES = [20, 30, 60]
EXPECTED_10MIN_INTERIOR = {
    20: 60000,
    30: 54000,
    60: 36000,
    25: 69000,
    50: 66000,
}
REQUIRED_SYNTHETIC_CASES = [
    "discriminating_translation_midpoint",
    "discriminating_rotating_arm",
    "camera_yaw_and_rotating_object",
    "discontinuity_and_hazard_guards",
    "cadence_rates_and_virtual_10min",
    "mixed_stress_1024_tris_64_nodes",
    "shell_120hz_off_default_and_netplay_suspend",
]
REQUIRED_MUTATION_IDS = [
    "frozen_interior_frame",
    "screen_space_lerp_midpoint",
    "rotating_arm_chord_shrink",
    "wrong_matrix_transpose",
    "reused_old_z_occlusion_inversion",
    "shifted_protected_hud_byte",
    "one_frame_late_cut_corridor_residual",
    "duplicate_display_timestamp",
    "dropped_trace_row",
    "fallback_only_draws",
    "snatchable_lock_wait_fixture",
]
REQUIRED_ISOLATION_SAVE_FIELDS = [60, 300, 540]
DISALLOWED_FLAGS = (
    "--rom",
    "--patch",
    "--mod-profile",
    "--shard-root",
    "--boot-context",
)
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def git_head_sha(repo_root: Path = REPO_ROOT) -> str:
    res = subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=True,
    )
    return res.stdout.strip()


def git_is_dirty(repo_root: Path = REPO_ROOT) -> bool:
    res = subprocess.run(
        ["git", "status", "--porcelain"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=True,
    )
    return bool(res.stdout.strip())


def write_json(path: Path, data: Any) -> str:
    text = json.dumps(data, indent=2, sort_keys=True) + "\n"
    path.write_text(text, encoding="utf-8")
    return sha256_bytes(text.encode("utf-8"))


def prepare_fresh_out_dir(raw_out: str) -> Path:
    out_dir = Path(raw_out).resolve()
    if out_dir.exists():
        if not out_dir.is_dir():
            raise ValueError(f"--out exists and is not a directory: {out_dir}")
        if any(out_dir.iterdir()):
            raise ValueError(
                f"--out directory must be empty/fresh to prevent stale receipt contamination: {out_dir}"
            )
    else:
        out_dir.mkdir(parents=True, exist_ok=True)
    return out_dir


def has_build_slot_cli() -> bool:
    if os.environ.get("FN64_BUILD_SLOT") == "off":
        return False
    candidates = [
        os.environ.get("FN64_BUILD_SLOT_CLI", ""),
        str(Path.home() / ".config" / "pm" / "bin" / "build-slot.mjs"),
        str(Path(os.environ.get("FN64_CODE_ROOT") or "/Volumes/External/Code") / "pm/scripts/build-slot.mjs"),
    ]
    return any(bool(c) and Path(c).is_file() for c in candidates)


def run_with_slot(cmd: list[str], cwd: Path = REPO_ROOT) -> subprocess.CompletedProcess[str]:
    slot = REPO_ROOT / "scripts" / "pipeline-slot.sh"
    full_cmd = cmd
    if (
        slot.is_file()
        and os.access(slot, os.X_OK)
        and cmd
        and cmd[0] == "cargo"
        and has_build_slot_cli()
    ):
        full_cmd = [str(slot), "--pool", "build", "--class", "diag", *cmd]
    return subprocess.run(
        full_cmd,
        cwd=cwd,
        capture_output=True,
        text=True,
    )


def ensure_fn64_bin(override: Path | None) -> tuple[Path, list[str] | None]:
    if override is not None:
        if not override.is_file():
            raise RuntimeError(f"--fn64-bin does not exist: {override}")
        return override.resolve(), None
    build_cmd = [
        "cargo",
        "build",
        "-p",
        "fn64-shell",
        "--features",
        "motion-qualification",
        "--message-format=json",
    ]
    res = run_with_slot(build_cmd)
    if res.returncode != 0:
        raise RuntimeError(
            f"failed to build fn64-shell --features motion-qualification:\n{res.stderr}"
        )
    exe_path: Path | None = None
    for line in res.stdout.splitlines():
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if (
            msg.get("reason") == "compiler-artifact"
            and msg.get("target", {}).get("name") == "fn64"
            and msg.get("executable")
        ):
            exe_path = Path(msg["executable"])
    if exe_path is None or not exe_path.is_file():
        raise RuntimeError("cargo build succeeded but did not report fn64 executable path")
    return exe_path.resolve(), build_cmd


def ensure_metal_tool_bin(override: Path | None) -> tuple[Path, list[str] | None]:
    if override is not None:
        if not override.is_file():
            raise RuntimeError(f"--metal-tool-bin does not exist: {override}")
        return override.resolve(), None
    manifest = REPO_ROOT / "tools" / "motion-metal" / "Cargo.toml"
    build_cmd = [
        "cargo",
        "build",
        "--locked",
        "--manifest-path",
        str(manifest),
        "--message-format=json",
    ]
    res = run_with_slot(build_cmd)
    if res.returncode != 0:
        raise RuntimeError(f"failed to build tools/motion-metal:\n{res.stderr}")
    exe_path: Path | None = None
    for line in res.stdout.splitlines():
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if (
            msg.get("reason") == "compiler-artifact"
            and msg.get("target", {}).get("name") == "fn64-motion-metal"
            and msg.get("executable")
        ):
            exe_path = Path(msg["executable"])
    if exe_path is None or not exe_path.is_file():
        raise RuntimeError("cargo build succeeded but did not report fn64-motion-metal executable")
    return exe_path.resolve(), build_cmd


def load_authoritative_policy(metal_tool: Path) -> tuple[dict[str, Any], str]:
    res = subprocess.run(
        [str(metal_tool), "policy-json"],
        capture_output=True,
        text=True,
        check=True,
    )
    payload = json.loads(res.stdout)
    return payload["policy"], payload["policy_sha256"]


def collect_artifact_hashes(out_dir: Path, names: list[str]) -> dict[str, str]:
    hashes: dict[str, str] = {}
    for name in names:
        p = out_dir / name
        if p.is_file():
            hashes[name] = sha256_file(p)
    return hashes


def recompute_synthetic_raw(
    visual: dict[str, Any],
    mutation_report: dict[str, Any],
) -> tuple[list[str], list[str]]:
    """Independently recompute synthetic case verdicts from raw numeric data.

    NEVER trusts self-reported `passed` booleans!
    Returns `(observed_case_ids, error_reasons)`.
    """
    errors: list[str] = []
    if visual.get("schema") != "fn64.motion-synthetic-visual.v1":
        return [], [f"synthetic:unknown_visual_schema:{visual.get('schema')}"]
    raw_cases = visual.get("cases", [])
    if not isinstance(raw_cases, list):
        return [], ["synthetic:cases_not_a_list"]
    by_id: dict[str, dict[str, Any]] = {}
    observed: list[str] = []
    for c in raw_cases:
        if isinstance(c, dict) and isinstance(c.get("id"), str):
            cid = c["id"]
            observed.append(cid)
            by_id[cid] = c

    for req in REQUIRED_SYNTHETIC_CASES:
        if req not in by_id:
            errors.append(f"synthetic:missing_case:{req}")

    # 1. Discriminating translation midpoint: 160.0 px (<= 1/64 px error), NOT 150.0 px.
    if "discriminating_translation_midpoint" in by_id:
        c = by_id["discriminating_translation_midpoint"]
        mid_x = float(c.get("midpoint_x_px", -1.0))
        err_px = float(c.get("max_xy_err_px", 999.0))
        if abs(mid_x - 160.0) > (1.0 / 64.0) or err_px > (1.0 / 64.0) or abs(mid_x - 150.0) <= 5.0:
            errors.append(f"synthetic:midpoint_recompute_failed:mid_x={mid_x},err={err_px}")

    # 2. Discriminating rotating arm: 40.0 px radius (<= 1/64 px vertex error), NOT 34.641 px.
    if "discriminating_rotating_arm" in by_id:
        c = by_id["discriminating_rotating_arm"]
        rad = float(c.get("observed_radius_px", -1.0))
        err_px = float(c.get("max_xy_err_px", 999.0))
        if abs(rad - 40.0) > 0.05 or err_px > (1.0 / 64.0) or abs(rad - 34.641) <= 2.0:
            errors.append(f"synthetic:rotating_arm_recompute_failed:rad={rad},err={err_px}")

    # 3. Camera yaw + rotating object.
    if "camera_yaw_and_rotating_object" in by_id:
        c = by_id["camera_yaw_and_rotating_object"]
        if int(c.get("matched_draws", 0)) < 1:
            errors.append("synthetic:camera_yaw_zero_matched_draws")

    # 4. Discontinuity & hazard guards.
    if "discontinuity_and_hazard_guards" in by_id:
        guards = by_id["discontinuity_and_hazard_guards"].get("guards", {})
        for gname in (
            "explicit_cut",
            "articulated_parent_v1_reject",
            "translucent_hud_reject",
            "interlaced_reject",
            "fallback_or_lle_reject",
        ):
            if guards.get(gname) is not True:
                errors.append(f"synthetic:guard_failed:{gname}")

    # 5. Cadence rates & 10-minute virtual clock across ALL 5 required rates.
    if "cadence_rates_and_virtual_10min" in by_id:
        rates_raw = by_id["cadence_rates_and_virtual_10min"].get("rates", [])
        rate_map = {
            int(r.get("rate_hz", -1)): r for r in rates_raw if isinstance(r, dict)
        }
        for req_rate in REQUIRED_RATES:
            if req_rate not in rate_map:
                errors.append(f"synthetic:missing_cadence_rate:{req_rate}")
                continue
            r = rate_map[req_rate]
            if r.get("locked") is not True or r.get("monotonic_within_pairs") is not True:
                errors.append(f"synthetic:cadence_not_locked_or_nonmonotonic:{req_rate}")
            if int(r.get("virtual_10min_slots", 0)) != 72000:
                errors.append(f"synthetic:cadence_10min_slots_mismatch:{req_rate}")
            if int(r.get("virtual_10min_interior_slots", 0)) != EXPECTED_10MIN_INTERIOR[req_rate]:
                errors.append(f"synthetic:cadence_10min_interior_mismatch:{req_rate}")

    # 6. Mixed stress: 64 nodes, 1024 triangles.
    if "mixed_stress_1024_tris_64_nodes" in by_id:
        c = by_id["mixed_stress_1024_tris_64_nodes"]
        if int(c.get("nodes", 0)) < 64 or int(c.get("triangles", 0)) < 1024:
            errors.append("synthetic:stress_below_64_nodes_1024_tris")

    # 7. Shell 120 Hz off default & netplay auto-suspend.
    if "shell_120hz_off_default_and_netplay_suspend" in by_id:
        c = by_id["shell_120hz_off_default_and_netplay_suspend"]
        if (
            c.get("frame_rate_120_without_consent_blocked") is not True
            or c.get("netplay_auto_suspended") is not True
        ):
            errors.append("synthetic:shell_consent_or_netplay_suspend_failed")

    # 8. Negative-control mutation proofs (all 11 named mutations caught + baseline clean).
    if mutation_report.get("baseline_passed") is not True:
        errors.append("synthetic:negative_control_baseline_failed")
    mut_rows = {
        r.get("id"): r
        for r in mutation_report.get("rows", [])
        if isinstance(r, dict) and isinstance(r.get("id"), str)
    }
    for req_mut in REQUIRED_MUTATION_IDS:
        if req_mut not in mut_rows:
            errors.append(f"synthetic:missing_mutation_proof:{req_mut}")
        elif mut_rows[req_mut].get("detected") is not True:
            errors.append(f"synthetic:uncaught_mutation:{req_mut}")

    return observed, errors


def recompute_isolation_raw(
    guest_diff: dict[str, Any],
    min_fields: int = 600,
) -> tuple[list[str], list[str]]:
    """Independently recompute isolation pass/fail from raw records.

    Requires full 5-rate coverage (`20, 30, 60, 25, 50`) and never trusts
    top-level `passed` booleans alone.
    """
    errors: list[str] = []
    observed: list[str] = []
    if guest_diff.get("schema") != "fn64.motion-guest-diff.v1":
        return [], ["isolation:unknown_or_missing_guest_diff_schema"]
    if int(guest_diff.get("fields_per_rate", 0)) < min_fields:
        errors.append(f"isolation:fields_below_minimum:{guest_diff.get('fields_per_rate')}")
    if guest_diff.get("diffs") != []:
        errors.append(f"isolation:nonzero_guest_diffs:{len(guest_diff.get('diffs', []))}")

    sim = guest_diff.get("simulation", [])
    if not isinstance(sim, list) or not sim:
        errors.append("isolation:missing_simulation_rows")
    else:
        observed.append("simulation_bit_identity")
        rate_map = {int(r.get("rate_hz", -1)): r for r in sim if isinstance(r, dict)}
        for req_rate in REQUIRED_RATES:
            if req_rate not in rate_map:
                errors.append(f"isolation:missing_required_rate:{req_rate}")
                continue
            row = rate_map[req_rate]
            if int(row.get("fields", 0)) < min_fields:
                errors.append(f"isolation:rate_{req_rate}_fields_below_{min_fields}")
            if int(row.get("divergences", 1)) != 0:
                errors.append(f"isolation:rate_{req_rate}_divergences:{row.get('divergences')}")
            if row.get("off_and_120_only_zero_motion_work") is not True:
                errors.append(f"isolation:off_mode_had_motion_activity_rate_{req_rate}")
            if int(row.get("guarded_3d_interior_submissions", 0)) <= 0:
                errors.append(f"isolation:missing_positive_interior_submission_rate_{req_rate}")

    saves = guest_diff.get("save_states", {})
    checkpoints = saves.get("checkpoints", []) if isinstance(saves, dict) else []
    if checkpoints:
        observed.append("guest_kernel_save_states")
    cp_map = {
        int(cp.get("checkpoint_field", -1)): cp
        for cp in checkpoints
        if isinstance(cp, dict) and "checkpoint_field" in cp
    }
    for req in REQUIRED_ISOLATION_SAVE_FIELDS:
        if req not in cp_map:
            errors.append(f"isolation:missing_save_checkpoint:{req}")
            continue
        cp = cp_map[req]
        if (
            cp.get("blobs_byte_identical") is not True
            or cp.get("post_restore_60_fields_identical") is not True
            or int(cp.get("serialized_bytes", 0)) <= 0
        ):
            errors.append(f"isolation:save_checkpoint_failed:{req}")

    netplay = guest_diff.get("netplay", {})
    if isinstance(netplay, dict) and netplay:
        observed.append("netplay_handshake_and_suspend")
    for key in (
        "simulation_policy_digest_equal",
        "semantic_fingerprint_equal",
        "admission_gate_admitted",
        "mismatched_sim_setting_rejected",
        "netplay_auto_suspends_motion",
    ):
        if not isinstance(netplay, dict) or netplay.get(key) is not True:
            errors.append(f"isolation:netplay_invariant_failed:{key}")

    static_runner = guest_diff.get("static_runner", {})
    if isinstance(static_runner, dict) and static_runner:
        observed.append("static_synthetic_runner_dual_root")
    if (
        not isinstance(static_runner, dict)
        or static_runner.get("artifacts_byte_identical") is not True
        or int(static_runner.get("static_entry_count", 0)) <= 0
        or int(static_runner.get("dynamic_fallback_count", 1)) != 0
    ):
        errors.append("isolation:static_runner_invariant_violation")

    return observed, errors


def cmd_synthetic(args: argparse.Namespace) -> int:
    if args.slice != 1:
        print(f"[qualify-motion] unsupported slice {args.slice} (only slice 1 supported)", file=sys.stderr)
        return 2
    parsed_rates = [int(r.strip()) for r in args.rates.split(",") if r.strip()]
    if set(parsed_rates) != set(REQUIRED_RATES):
        print(
            f"[qualify-motion] Slice 1 synthetic gate requires all 5 rates {REQUIRED_RATES}, got {parsed_rates}",
            file=sys.stderr,
        )
        return 2
    try:
        out_dir = prepare_fresh_out_dir(args.out)
    except ValueError as exc:
        print(f"[qualify-motion] {exc}", file=sys.stderr)
        return 2

    fn64_bin, fn64_build_cmd = ensure_fn64_bin(args.fn64_bin)
    metal_bin, metal_build_cmd = ensure_metal_tool_bin(args.metal_tool_bin)
    policy, policy_sha = load_authoritative_policy(metal_bin)

    child_commands: list[list[str]] = []
    if fn64_build_cmd:
        child_commands.append(fn64_build_cmd)
    if metal_build_cmd:
        child_commands.append(metal_build_cmd)

    synth_cmd = [
        str(fn64_bin),
        "--qualify-motion",
        "synthetic",
        "--qualify-motion-slice",
        str(args.slice),
        "--qualify-motion-rates",
        args.rates,
        "--qualify-motion-out",
        str(out_dir),
    ]
    child_commands.append(synth_cmd)
    synth_res = subprocess.run(synth_cmd, capture_output=True, text=True)

    selftest_cmd = [str(metal_bin), "self-test"]
    child_commands.append(selftest_cmd)
    selftest_res = subprocess.run(selftest_cmd, capture_output=True, text=True)
    try:
        mutation_report = json.loads(selftest_res.stdout) if selftest_res.stdout.strip() else {}
    except json.JSONDecodeError:
        mutation_report = {"parse_error": selftest_res.stdout}
    write_json(out_dir / "mutation-self-test.json", mutation_report)

    visual_path = out_dir / "visual-diff.json"
    visual = json.loads(visual_path.read_text(encoding="utf-8")) if visual_path.is_file() else {}
    observed_cases, reasons = recompute_synthetic_raw(visual, mutation_report)
    if synth_res.returncode != 0:
        reasons.insert(0, f"synthetic_runner_exit_{synth_res.returncode}")
    if selftest_res.returncode != 0:
        reasons.append(f"mutation_self_test_exit_{selftest_res.returncode}")

    status = "pass" if not reasons else "fail"
    rev = git_head_sha()
    dirty = git_is_dirty()
    artifact_names = [
        "events.jsonl",
        "metrics.json",
        "visual-diff.json",
        "mutation-self-test.json",
    ]
    manifest = {
        "schema": MANIFEST_SCHEMA,
        "mode": "synthetic",
        "slice": args.slice,
        "fixture_version": 1,
        "git_revision": rev,
        "git_dirty": dirty,
        "rates": parsed_rates,
        "child_commands": child_commands,
        "binary_sha256": {
            "fn64": sha256_file(fn64_bin),
            "fn64_motion_metal": sha256_file(metal_bin),
        },
        "policy_sha256": policy_sha,
        "policy": policy,
        "required_cases": REQUIRED_SYNTHETIC_CASES,
        "observed_cases": observed_cases,
        "artifacts": collect_artifact_hashes(out_dir, artifact_names),
    }
    write_json(out_dir / "manifest.json", manifest)

    verdict = {
        "schema": VERDICT_SCHEMA,
        "mode": "synthetic",
        "slice": args.slice,
        "status": status,
        "git_revision": rev,
        "git_dirty": dirty,
        "policy_sha256": policy_sha,
        "reasons": reasons,
        "first_failure": reasons[0] if reasons else None,
        "mutation_count": len(mutation_report.get("rows", [])),
    }
    write_json(out_dir / "verdict.json", verdict)
    print(json.dumps(verdict, indent=2, sort_keys=True))
    return 0 if status == "pass" else 1


def cmd_isolation(args: argparse.Namespace) -> int:
    if args.slice != 1:
        print(f"[qualify-motion] unsupported slice {args.slice} (only slice 1 supported)", file=sys.stderr)
        return 2
    if args.fields < 600:
        print("[qualify-motion] --fields must be >= 600 per Slice 1F spec §5.3", file=sys.stderr)
        return 2
    try:
        out_dir = prepare_fresh_out_dir(args.out)
    except ValueError as exc:
        print(f"[qualify-motion] {exc}", file=sys.stderr)
        return 2

    fn64_bin, fn64_build_cmd = ensure_fn64_bin(args.fn64_bin)
    metal_bin, metal_build_cmd = ensure_metal_tool_bin(args.metal_tool_bin)
    policy, policy_sha = load_authoritative_policy(metal_bin)

    child_commands: list[list[str]] = []
    if fn64_build_cmd:
        child_commands.append(fn64_build_cmd)
    if metal_build_cmd:
        child_commands.append(metal_build_cmd)

    iso_cmd = [
        str(fn64_bin),
        "--qualify-motion",
        "isolation",
        "--qualify-motion-slice",
        str(args.slice),
        "--qualify-motion-rates",
        ",".join(str(r) for r in REQUIRED_RATES),
        "--qualify-motion-fields",
        str(args.fields),
        "--qualify-motion-out",
        str(out_dir),
    ]
    child_commands.append(iso_cmd)
    iso_res = subprocess.run(iso_cmd, capture_output=True, text=True)

    guest_diff_path = out_dir / "guest-diff.json"
    guest_diff = (
        json.loads(guest_diff_path.read_text(encoding="utf-8"))
        if guest_diff_path.is_file()
        else {}
    )
    observed_cases, reasons = recompute_isolation_raw(guest_diff, min_fields=600)
    if iso_res.returncode != 0:
        reasons.insert(0, f"isolation_runner_exit_{iso_res.returncode}")

    status = "pass" if not reasons else "fail"
    rev = git_head_sha()
    dirty = git_is_dirty()
    artifact_names = ["events.jsonl", "guest-diff.json", "metrics.json"]
    manifest = {
        "schema": MANIFEST_SCHEMA,
        "mode": "isolation",
        "slice": args.slice,
        "fixture_version": 1,
        "git_revision": rev,
        "git_dirty": dirty,
        "fields_per_rate": args.fields,
        "child_commands": child_commands,
        "binary_sha256": {
            "fn64": sha256_file(fn64_bin),
            "fn64_motion_metal": sha256_file(metal_bin),
        },
        "policy_sha256": policy_sha,
        "policy": policy,
        "required_cases": [
            "simulation_bit_identity",
            "guest_kernel_save_states",
            "netplay_handshake_and_suspend",
            "static_synthetic_runner_dual_root",
        ],
        "observed_cases": observed_cases,
        "artifacts": collect_artifact_hashes(out_dir, artifact_names),
    }
    write_json(out_dir / "manifest.json", manifest)

    verdict = {
        "schema": VERDICT_SCHEMA,
        "mode": "isolation",
        "slice": args.slice,
        "status": status,
        "git_revision": rev,
        "git_dirty": dirty,
        "policy_sha256": policy_sha,
        "reasons": reasons,
        "first_failure": reasons[0] if reasons else None,
        "fields_per_rate": args.fields,
    }
    write_json(out_dir / "verdict.json", verdict)
    print(json.dumps(verdict, indent=2, sort_keys=True))
    return 0 if status == "pass" else 1


def cmd_metal(args: argparse.Namespace) -> int:
    if args.slice != 1:
        print(f"[qualify-motion] unsupported slice {args.slice} (only slice 1 supported)", file=sys.stderr)
        return 2
    if args.scale != 2 or args.samples != 1 or args.hz != 120:
        print(
            "[qualify-motion] Slice 1 Metal gate requires --scale 2 --samples 1 --hz 120",
            file=sys.stderr,
        )
        return 2
    if args.runs < 3:
        print("[qualify-motion] Slice 1 Metal gate requires --runs >= 3", file=sys.stderr)
        return 2
    try:
        out_dir = prepare_fresh_out_dir(args.out)
    except ValueError as exc:
        print(f"[qualify-motion] {exc}", file=sys.stderr)
        return 2

    fn64_bin, fn64_build_cmd = ensure_fn64_bin(args.fn64_bin)
    metal_bin, metal_build_cmd = ensure_metal_tool_bin(args.metal_tool_bin)
    policy, policy_sha = load_authoritative_policy(metal_bin)

    child_commands: list[list[str]] = []
    if fn64_build_cmd:
        child_commands.append(fn64_build_cmd)
    if metal_build_cmd:
        child_commands.append(metal_build_cmd)

    metal_cmd = [
        str(fn64_bin),
        "--qualify-motion",
        "metal",
        "--qualify-motion-slice",
        str(args.slice),
        "--qualify-motion-scale",
        str(args.scale),
        "--qualify-motion-samples",
        str(args.samples),
        "--qualify-motion-hz",
        str(args.hz),
        "--qualify-motion-runs",
        str(args.runs),
        "--qualify-motion-out",
        str(out_dir),
    ]
    child_commands.append(metal_cmd)
    metal_res = subprocess.run(metal_cmd, capture_output=True, text=True)

    metrics_path = out_dir / "metrics.json"
    metrics = json.loads(metrics_path.read_text(encoding="utf-8")) if metrics_path.is_file() else {}
    qualified_env = bool(metrics.get("qualified_environment", False))
    reasons: list[str] = list(metrics.get("unqualified_reasons", []))
    status = "unqualified"
    observed_cases: list[str] = []
    extra_artifacts: list[str] = []

    if metal_res.returncode not in (0, 3):
        status = "fail"
        reasons.insert(0, f"metal_runner_exit_{metal_res.returncode}")
    elif qualified_env and args.xctrace_dir is not None:
        xctrace_root = Path(args.xctrace_dir).resolve()
        # Expect per-run subdirectories (`run-1`, `run-2`, `run-3` ...) each
        # holding display-surface-swap.xml, ca-client-presented-handler.xml,
        # gpu-intervals.json, runtime-telemetry.json, and contention.xml,
        # plus visual-flight.json for pixel/fiducial/HUD/cut analysis.
        run_dirs = sorted([p for p in xctrace_root.iterdir() if p.is_dir() and p.name.startswith("run-")])
        if len(run_dirs) < args.runs:
            status = "fail"
            reasons = [f"insufficient_xctrace_run_dirs:{len(run_dirs)}<{args.runs}"]
        else:
            graded_runs: list[dict[str, Any]] = []
            run_errors: list[str] = []
            for idx, rdir in enumerate(run_dirs):
                rate_hz = REQUIRED_METAL_RATES[idx % len(REQUIRED_METAL_RATES)]
                run_id = rdir.name
                trace_rel = f"{run_id}-trace.json"
                trace_out = out_dir / trace_rel
                contention_xml = rdir / "contention.xml"
                import_cmd = [
                    str(metal_bin),
                    "import-xctrace",
                    "--export-dir",
                    str(rdir),
                    "--run-id",
                    run_id,
                    "--source-hz",
                    str(rate_hz),
                    "--host-hz",
                    str(args.hz),
                    "--contention-xml",
                    str(contention_xml),
                    "--out",
                    str(trace_out),
                ]
                child_commands.append(import_cmd)
                imp_res = subprocess.run(import_cmd, capture_output=True, text=True)
                if imp_res.returncode != 0:
                    run_errors.append(f"xctrace_import_failed:{run_id}:{imp_res.stderr.strip()}")
                    continue
                extra_artifacts.append(trace_rel)
                grade_cmd = [str(metal_bin), "grade-cadence", "--input", str(trace_out)]
                child_commands.append(grade_cmd)
                grade_res = subprocess.run(grade_cmd, capture_output=True, text=True)
                grade_json = json.loads(grade_res.stdout) if grade_res.stdout.strip() else {}
                grade_rel = f"{run_id}-cadence-grade.json"
                write_json(out_dir / grade_rel, grade_json)
                extra_artifacts.append(grade_rel)
                graded_runs.append({"run_id": run_id, "source_rate_hz": rate_hz, "trace_file": trace_rel})
                if grade_res.returncode != 0 or not grade_json.get("passed", False):
                    run_errors.append(f"cadence_grade_failed:{run_id}:{grade_json.get('failure_codes')}")

            # Mandatory offline pixel/fiducial/HUD/cut analysis.
            visual_flight_src = xctrace_root / "visual-flight.json"
            if not visual_flight_src.is_file():
                run_errors.append("missing_visual_flight_json_in_xctrace_dir")
            else:
                vf_dst = out_dir / "visual-flight.json"
                vf_dst.write_bytes(visual_flight_src.read_bytes())
                extra_artifacts.append("visual-flight.json")
                pix_cmd = [
                    str(metal_bin),
                    "analyze-pixels",
                    "--flight",
                    str(vf_dst),
                    "--out",
                    str(out_dir / "visual-diff.json"),
                ]
                child_commands.append(pix_cmd)
                pix_res = subprocess.run(pix_cmd, capture_output=True, text=True)
                extra_artifacts.append("visual-diff.json")
                if pix_res.returncode != 0:
                    run_errors.append(f"analyze_pixels_failed:{pix_res.stderr.strip()}")

            metrics["runs"] = graded_runs
            metrics["visual_flight_file"] = "visual-flight.json"
            if not run_errors:
                status = "pass"
                reasons = []
                metrics["status"] = "pass"
                metrics["passed"] = True
                metrics["unqualified_reasons"] = []
                observed_cases = ["live_120hz_metal_cadence_and_contention", "offline_pixel_fiducial_hud_cut"]
            else:
                status = "fail"
                reasons = run_errors
                metrics["status"] = "fail"
                metrics["passed"] = False
            write_json(metrics_path, metrics)

    rev = git_head_sha()
    dirty = git_is_dirty()
    artifact_names = ["events.jsonl", "metrics.json", *extra_artifacts]
    manifest = {
        "schema": MANIFEST_SCHEMA,
        "mode": "metal",
        "slice": args.slice,
        "fixture_version": 1,
        "git_revision": rev,
        "git_dirty": dirty,
        "capability_tuple": {
            "scale": args.scale,
            "samples": args.samples,
            "hz": args.hz,
            "runs": args.runs,
        },
        "child_commands": child_commands,
        "binary_sha256": {
            "fn64": sha256_file(fn64_bin),
            "fn64_motion_metal": sha256_file(metal_bin),
        },
        "policy_sha256": policy_sha,
        "policy": policy,
        "required_cases": [
            "live_120hz_metal_cadence_and_contention",
            "offline_pixel_fiducial_hud_cut",
        ],
        "observed_cases": observed_cases,
        "artifacts": collect_artifact_hashes(out_dir, artifact_names),
    }
    write_json(out_dir / "manifest.json", manifest)

    verdict = {
        "schema": VERDICT_SCHEMA,
        "mode": "metal",
        "slice": args.slice,
        "status": status,
        "git_revision": rev,
        "git_dirty": dirty,
        "policy_sha256": policy_sha,
        "reasons": reasons,
        "first_failure": reasons[0] if reasons else None,
    }
    write_json(out_dir / "verdict.json", verdict)
    print(json.dumps(verdict, indent=2, sort_keys=True))
    if status == "pass":
        return 0
    if status == "unqualified":
        return 3
    return 1


def verify_subreceipt(
    sub_dir: Path,
    expected_mode: str,
    expected_slice: int,
    expected_rev: str,
    expected_policy_sha: str,
    expected_metal_bin_sha: str,
    expected_fn64_bin_sha: str | None,
    metal_bin: Path,
) -> list[str]:
    errors: list[str] = []
    if not sub_dir.is_dir():
        return [f"{expected_mode}:missing_directory:{sub_dir.name}"]
    manifest_path = sub_dir / "manifest.json"
    verdict_path = sub_dir / "verdict.json"
    if not manifest_path.is_file():
        return [f"{expected_mode}:missing_manifest.json"]
    if not verdict_path.is_file():
        return [f"{expected_mode}:missing_verdict.json"]
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        verdict = json.loads(verdict_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        return [f"{expected_mode}:invalid_json:{exc}"]

    if manifest.get("schema") != MANIFEST_SCHEMA:
        errors.append(f"{expected_mode}:unknown_manifest_schema:{manifest.get('schema')}")
    if verdict.get("schema") != VERDICT_SCHEMA:
        errors.append(f"{expected_mode}:unknown_verdict_schema:{verdict.get('schema')}")
    if manifest.get("mode") != expected_mode or verdict.get("mode") != expected_mode:
        errors.append(f"{expected_mode}:mode_mismatch")
    if manifest.get("slice") != expected_slice or verdict.get("slice") != expected_slice:
        errors.append(f"{expected_mode}:slice_mismatch")
    if manifest.get("git_revision") != expected_rev or verdict.get("git_revision") != expected_rev:
        errors.append(
            f"{expected_mode}:stale_git_revision:manifest={manifest.get('git_revision')} expected={expected_rev}"
        )
    if manifest.get("git_dirty") is not False or verdict.get("git_dirty") is not False:
        errors.append(f"{expected_mode}:dirty_git_tree_receipt_rejected")
    if (
        manifest.get("policy_sha256") != expected_policy_sha
        or verdict.get("policy_sha256") != expected_policy_sha
    ):
        errors.append(f"{expected_mode}:altered_threshold_policy_sha256")
    if verdict.get("status") != "pass":
        errors.append(f"{expected_mode}:verdict_not_pass:{verdict.get('status')}")

    bin_hashes = manifest.get("binary_sha256", {})
    if not isinstance(bin_hashes, dict):
        errors.append(f"{expected_mode}:missing_binary_sha256")
    else:
        fn64_sha = str(bin_hashes.get("fn64", ""))
        metal_sha = str(bin_hashes.get("fn64_motion_metal", ""))
        if not HEX64_RE.match(fn64_sha):
            errors.append(f"{expected_mode}:invalid_fn64_binary_sha256")
        elif expected_fn64_bin_sha is not None and fn64_sha != expected_fn64_bin_sha:
            errors.append(f"{expected_mode}:mismatched_fn64_binary_sha256")
        if metal_sha != expected_metal_bin_sha:
            errors.append(f"{expected_mode}:mismatched_motion_metal_binary_sha256")

    artifacts = manifest.get("artifacts", {})
    if not isinstance(artifacts, dict) or not artifacts:
        errors.append(f"{expected_mode}:missing_artifact_digests")
    else:
        for rel_name, pinned_sha in artifacts.items():
            art_path = sub_dir / rel_name
            if not art_path.is_file():
                errors.append(f"{expected_mode}:missing_artifact:{rel_name}")
            else:
                actual_sha = sha256_file(art_path)
                if actual_sha != pinned_sha:
                    errors.append(f"{expected_mode}:tampered_artifact_sha256:{rel_name}")

    # Mode-specific independent raw-evidence recomputation (NEVER trusting `passed` flags!).
    if expected_mode == "synthetic":
        for req_file in ("events.jsonl", "metrics.json", "visual-diff.json", "mutation-self-test.json"):
            if req_file not in artifacts:
                errors.append(f"synthetic:missing_required_artifact:{req_file}")
        metrics_path = sub_dir / "metrics.json"
        if metrics_path.is_file():
            metrics = json.loads(metrics_path.read_text(encoding="utf-8"))
            if metrics.get("schema") != "fn64.motion-synthetic-metrics.v1":
                errors.append("synthetic:unknown_metrics_schema")
        visual_path = sub_dir / "visual-diff.json"
        mut_path = sub_dir / "mutation-self-test.json"
        if visual_path.is_file() and mut_path.is_file():
            visual = json.loads(visual_path.read_text(encoding="utf-8"))
            mut = json.loads(mut_path.read_text(encoding="utf-8"))
            _, syn_errors = recompute_synthetic_raw(visual, mut)
            errors.extend(syn_errors)

    elif expected_mode == "isolation":
        for req_file in ("events.jsonl", "guest-diff.json", "metrics.json"):
            if req_file not in artifacts:
                errors.append(f"isolation:missing_required_artifact:{req_file}")
        gd_path = sub_dir / "guest-diff.json"
        if gd_path.is_file():
            gd = json.loads(gd_path.read_text(encoding="utf-8"))
            _, iso_errors = recompute_isolation_raw(gd, min_fields=600)
            errors.extend(iso_errors)

    elif expected_mode == "metal":
        for req_file in ("events.jsonl", "metrics.json"):
            if req_file not in artifacts:
                errors.append(f"metal:missing_required_artifact:{req_file}")
        metrics_path = sub_dir / "metrics.json"
        if metrics_path.is_file():
            metrics = json.loads(metrics_path.read_text(encoding="utf-8"))
            if metrics.get("schema") != "fn64.motion-metal-metrics.v1":
                errors.append("metal:unknown_metrics_schema")
            if metrics.get("qualified_environment") is not True:
                errors.append("metal:unqualified_environment")
            runs = metrics.get("runs", [])
            if not isinstance(runs, list) or len(runs) < 3:
                errors.append(f"metal:insufficient_runs:{len(runs) if isinstance(runs, list) else 0}")
            else:
                seen_run_ids: set[str] = set()
                seen_rates: set[int] = set()
                seen_windows: list[tuple[int, int]] = []
                for idx, run in enumerate(runs):
                    trace_rel = run.get("trace_file")
                    if not trace_rel:
                        errors.append(f"metal:run_{idx}_missing_trace_file")
                        continue
                    if trace_rel not in artifacts:
                        errors.append(f"metal:run_{idx}_trace_unpinned:{trace_rel}")
                    trace_path = sub_dir / trace_rel
                    if not trace_path.is_file():
                        errors.append(f"metal:run_{idx}_trace_missing:{trace_rel}")
                        continue
                    trace_obj = json.loads(trace_path.read_text(encoding="utf-8"))
                    rid = str(trace_obj.get("run_id", ""))
                    if not rid or rid in seen_run_ids:
                        errors.append(f"metal:run_{idx}_duplicate_or_empty_run_id:{rid}")
                    seen_run_ids.add(rid)
                    seen_rates.add(int(trace_obj.get("source_rate_hz", 0)))
                    ts_list = [
                        int(s["display_on_ns"])
                        for s in trace_obj.get("slots", [])
                        if isinstance(s, dict) and s.get("display_on_ns") is not None
                    ]
                    if ts_list:
                        seen_windows.append((min(ts_list), max(ts_list)))
                    grade_res = subprocess.run(
                        [str(metal_bin), "grade-cadence", "--input", str(trace_path)],
                        capture_output=True,
                        text=True,
                    )
                    if grade_res.returncode != 0:
                        errors.append(f"metal:run_{idx}_recomputed_cadence_failed")
                    else:
                        g = json.loads(grade_res.stdout)
                        if g.get("passed") is not True:
                            errors.append(f"metal:run_{idx}_cadence_failures:{g.get('failure_codes')}")
                for req_rate in REQUIRED_METAL_RATES:
                    if req_rate not in seen_rates:
                        errors.append(f"metal:missing_required_rate:{req_rate}")
                # Require distinct non-overlapping run timestamps (prevents copying one run 3×).
                seen_windows.sort()
                for (a0, a1), (b0, _b1) in zip(seen_windows, seen_windows[1:]):
                    if b0 <= a1:
                        errors.append(f"metal:overlapping_or_copied_run_timestamps:{a1}>={b0}")

            # Independent recomputation of offline pixel/fiducial/HUD/cut analysis.
            vf_rel = metrics.get("visual_flight_file")
            if not vf_rel or vf_rel not in artifacts:
                errors.append("metal:missing_or_unpinned_visual_flight")
            else:
                vf_path = sub_dir / vf_rel
                if not vf_path.is_file():
                    errors.append(f"metal:missing_visual_flight:{vf_rel}")
                else:
                    pix_res = subprocess.run(
                        [str(metal_bin), "analyze-pixels", "--flight", str(vf_path)],
                        capture_output=True,
                        text=True,
                    )
                    if pix_res.returncode != 0:
                        errors.append("metal:recomputed_pixel_analysis_failed")
                    else:
                        pix_json = json.loads(pix_res.stdout)
                        if pix_json.get("passed") is not True:
                            errors.append(f"metal:pixel_analysis_failures:{pix_json.get('failure_codes')}")
    return errors


def cmd_verify(args: argparse.Namespace) -> int:
    if args.slice != 1:
        print(f"[qualify-motion] unsupported slice {args.slice} (only slice 1 supported)", file=sys.stderr)
        return 2
    root = Path(args.root).resolve()
    metal_bin, _ = ensure_metal_tool_bin(args.metal_tool_bin)
    _, expected_policy_sha = load_authoritative_policy(metal_bin)
    expected_metal_sha = sha256_file(metal_bin)
    expected_fn64_sha = sha256_file(args.fn64_bin.resolve()) if args.fn64_bin else None
    expected_rev = git_head_sha()

    all_errors: list[str] = []
    if git_is_dirty():
        all_errors.append("verify:dirty_working_tree_rejected")
    for mode in ("synthetic", "isolation", "metal"):
        all_errors.extend(
            verify_subreceipt(
                root / mode,
                expected_mode=mode,
                expected_slice=args.slice,
                expected_rev=expected_rev,
                expected_policy_sha=expected_policy_sha,
                expected_metal_bin_sha=expected_metal_sha,
                expected_fn64_bin_sha=expected_fn64_sha,
                metal_bin=metal_bin,
            )
        )
    summary = {
        "schema": "fn64.motion-qualification-verify.v1",
        "slice": args.slice,
        "root": str(root),
        "git_revision": expected_rev,
        "policy_sha256": expected_policy_sha,
        "passed": len(all_errors) == 0,
        "errors": all_errors,
    }
    print(json.dumps(summary, indent=2, sort_keys=True))
    return 0 if not all_errors else 1


def reject_external_inputs(argv: list[str]) -> str | None:
    for arg in argv:
        lower = arg.lower()
        for bad in DISALLOWED_FLAGS:
            if lower == bad or lower.startswith(bad + "="):
                return f"external input flag `{arg}` is forbidden; Slice 1F accepts built-in synthetic scenes only"
        if lower.endswith((".z64", ".n64", ".v64", ".bps", ".ips")):
            return f"external ROM/patch path `{arg}` is forbidden; Slice 1F accepts built-in synthetic scenes only"
    return None


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="qualify-motion.py",
        description="Tier 4 Slice 1F synthetic & Metal 120 Hz smooth 3D motion qualification harness",
    )
    sub = p.add_subparsers(dest="subcommand", required=True)

    def add_common_bins(sp: argparse.ArgumentParser) -> None:
        sp.add_argument("--fn64-bin", type=Path, default=None, help=argparse.SUPPRESS)
        sp.add_argument("--metal-tool-bin", type=Path, default=None, help=argparse.SUPPRESS)

    sp_syn = sub.add_parser("synthetic", help="Run Slice 1 synthetic oracle & negative-control proofs")
    sp_syn.add_argument("--slice", type=int, required=True)
    sp_syn.add_argument("--rates", default="20,30,60,25,50")
    sp_syn.add_argument("--out", required=True)
    add_common_bins(sp_syn)
    sp_syn.set_defaults(func=cmd_synthetic)

    sp_iso = sub.add_parser("isolation", help="Run >=600-field bit-identical simulation/save/netplay/static-runner gate")
    sp_iso.add_argument("--slice", type=int, required=True)
    sp_iso.add_argument("--fields", type=int, default=600)
    sp_iso.add_argument("--out", required=True)
    add_common_bins(sp_iso)
    sp_iso.set_defaults(func=cmd_isolation)

    sp_met = sub.add_parser("metal", help="Run live Apple Silicon 120 Hz Metal qualification (fail-closed)")
    sp_met.add_argument("--slice", type=int, required=True)
    sp_met.add_argument("--scale", type=int, default=2)
    sp_met.add_argument("--samples", type=int, default=1)
    sp_met.add_argument("--hz", type=int, default=120)
    sp_met.add_argument("--runs", type=int, default=3)
    sp_met.add_argument("--xctrace-dir", type=Path, default=None)
    sp_met.add_argument("--out", required=True)
    add_common_bins(sp_met)
    sp_met.set_defaults(func=cmd_metal)

    sp_ver = sub.add_parser("verify", help="Independently recompute and verify receipts under --root")
    sp_ver.add_argument("--slice", type=int, required=True)
    sp_ver.add_argument("--root", required=True)
    add_common_bins(sp_ver)
    sp_ver.set_defaults(func=cmd_verify)

    return p


def main(argv: list[str] | None = None) -> int:
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    bad = reject_external_inputs(raw_argv)
    if bad is not None:
        print(f"[qualify-motion] {bad}", file=sys.stderr)
        return 2
    parser = build_parser()
    args = parser.parse_args(raw_argv)
    try:
        return int(args.func(args))
    except Exception as exc:  # noqa: BLE001
        print(f"[qualify-motion] error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
