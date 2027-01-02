#!/usr/bin/env python3
"""Shared, versioned launch-scoreboard metrics and verdicts for real-app play reports.

Single source of truth consumed by both `scripts/check-app-play.py` and
`scripts/nightly-20-card.py` so their denominators, cadence/coverage gates,
effective CPU lane identity, and absolute real-time budget verdicts stay
identical.

Why this module exists:
- Dividing HD/widescreen counts only by `submitted_presents` hides catastrophic
  presentation collapse (e.g., 75/300 submitted presents still reports 97% HD
  per submission while 75% of fields were never presented). Both denominators
  (`hd_per_field` and `hd_per_submission`, plus `ws_per_field` and
  `ws_per_submission`) and explicit `submission_coverage = submitted_presents /
  fields_run` are always computed and gated.
- Emulation-thread speed alone cannot prove playable cadence. Worst-second field
  cadence (`wall_ms.worst_second_fps`) is gated against regional targets
  (`>= 59.5` for 60 Hz NTSC/MPAL, `>= 49.5` for 50 Hz PAL) AND against baseline
  drops.
- Relative baseline regression alone cannot prove a real-time product budget
  (comparing against an already-slow baseline can still pass relatively). Every
  report therefore receives an explicit absolute product verdict (`<= 16.67 ms`
  at 60 Hz / `<= 20.00 ms` at 50 Hz, regional cadence floor, submission coverage
  floor, effective CPU lane consistency, and active audio underrun ceiling)
  alongside relative baseline comparison.
"""
from __future__ import annotations

import dataclasses
import math
from typing import Any, Mapping

METRICS_SCHEMA = "fn64.app-play-metrics.v1"
METRICS_VERSION = 1

PRODUCT_BUDGET_60HZ_MS = 16.67
PRODUCT_BUDGET_50HZ_MS = 20.0

REGIONAL_TARGETS: dict[int, dict[str, float]] = {
    60: {
        "min_worst_second_fps": 59.5,
        "field_budget_ms": PRODUCT_BUDGET_60HZ_MS,
    },
    50: {
        "min_worst_second_fps": 49.5,
        "field_budget_ms": PRODUCT_BUDGET_50HZ_MS,
    },
}

NATIVE_EXECUTION_LANES = (
    "native-resident",
    "native-overlays",
    "linked-rs",
    "linked-c",
)


def is_finite_number(value: Any) -> bool:
    return type(value) in (int, float) and math.isfinite(float(value))


def is_strict_nonneg_int(value: Any) -> bool:
    return type(value) is int and value >= 0


def _validate_nonneg_finite(name: str, value: Any) -> float:
    if not is_finite_number(value) or float(value) < 0.0:
        raise ValueError(f"{name} must be finite and >= 0, got {value!r}")
    return float(value)


def _validate_positive_finite(name: str, value: Any) -> float:
    if not is_finite_number(value) or float(value) <= 0.0:
        raise ValueError(f"{name} must be finite and > 0, got {value!r}")
    return float(value)


def _validate_unit_interval(name: str, value: Any) -> float:
    if not is_finite_number(value) or not (0.0 <= float(value) <= 1.0):
        raise ValueError(f"{name} must be finite in [0, 1], got {value!r}")
    return float(value)


def resolve_target_hz(
    report: Mapping[str, Any] | None = None,
    scene_target_hz: int | None = None,
) -> int:
    """Resolve the regional field cadence target (60 Hz NTSC/MPAL or 50 Hz PAL)."""
    candidate: Any = scene_target_hz
    if candidate is None and report is not None:
        if "target_hz" in report and report["target_hz"] is not None:
            candidate = report["target_hz"]
        elif isinstance(report.get("tv_standard"), str):
            std = report["tv_standard"].strip().lower()
            if std == "pal":
                candidate = 50
            elif std in ("ntsc", "mpal", "m-pal"):
                candidate = 60
            else:
                raise ValueError(f"unsupported tv_standard {report['tv_standard']!r}")
    if candidate is None:
        return 60
    if type(candidate) is not int or candidate not in REGIONAL_TARGETS:
        raise ValueError(
            f"target_hz must be one of {sorted(REGIONAL_TARGETS)}, got {candidate!r}"
        )
    return candidate


def regional_target_for_hz(target_hz: int) -> dict[str, float]:
    if type(target_hz) is not int or target_hz not in REGIONAL_TARGETS:
        raise ValueError(
            f"target_hz must be one of {sorted(REGIONAL_TARGETS)}, got {target_hz!r}"
        )
    return dict(REGIONAL_TARGETS[target_hz])


def resolve_effective_cpu_lane(report: Mapping[str, Any]) -> tuple[str, list[str]]:
    """Classify the actual executed CPU lane (`native` vs `dynamic`) and report any mislabeling.

    Never labels a run `native` unless `engine_mode == 'native'`, `execution_lane`
    is a recognized native lane, AND executed native instructions are positive.
    """
    errors: list[str] = []
    engine_mode = report.get("engine_mode")
    execution_lane = report.get("execution_lane")

    native_raw = report.get("native_instructions")
    play_native_raw = report.get("play_native_instructions")
    dynamic_raw = report.get("dynamic_instructions")
    has_counts = (
        is_strict_nonneg_int(native_raw)
        and is_strict_nonneg_int(play_native_raw)
    )
    native_ins = int(native_raw) if is_strict_nonneg_int(native_raw) else None
    play_native = int(play_native_raw) if is_strict_nonneg_int(play_native_raw) else None
    dynamic_ins = int(dynamic_raw) if is_strict_nonneg_int(dynamic_raw) else None

    if engine_mode == "native":
        if execution_lane not in NATIVE_EXECUTION_LANES:
            errors.append(
                f"cpu lane mismatch: engine_mode='native' has execution_lane={execution_lane!r}"
            )
        if has_counts and (native_ins == 0 or play_native == 0):
            errors.append(
                "cpu lane mismatch: engine_mode='native' recorded zero native instructions "
                f"(native_instructions={native_ins}, play_native_instructions={play_native})"
            )
        if errors:
            if has_counts and native_ins == 0 and play_native == 0 and (
                dynamic_ins is None or dynamic_ins > 0
            ):
                return "dynamic", errors
            return "invalid", errors
        return "native", []

    if engine_mode == "dynamic":
        if execution_lane != "dynamic":
            errors.append(
                f"cpu lane mismatch: engine_mode='dynamic' has execution_lane={execution_lane!r}"
            )
        if has_counts and (native_ins != 0 or play_native != 0):
            errors.append(
                "cpu lane mismatch: engine_mode='dynamic' recorded non-zero native instructions "
                f"(native_instructions={native_ins}, play_native_instructions={play_native})"
            )
        if errors:
            return "invalid", errors
        return "dynamic", []

    errors.append(f"cpu lane mismatch: invalid engine_mode={engine_mode!r}")
    return "invalid", errors


@dataclasses.dataclass(frozen=True)
class MetricThresholds:
    max_emulation_slowdown_pct: float = 5.0
    max_emulation_cpu_slowdown_pct: float = 5.0
    emulation_abs_floor_ms: float = 0.15
    max_emulation_p95_ms: float | None = None
    min_worst_second_fps: float | None = None
    max_worst_fps_drop: float = 2.0
    min_submission_coverage: float = 0.90
    max_submission_coverage_drop: float = 0.05
    max_hd_share_drop: float = 0.02
    max_ws_share_drop: float = 0.02
    max_hd_sd_switch_increase: int = 0
    max_native_share_drop: float = 0.01
    max_non_idle_native_share_drop: float = 0.01
    max_audio_active_underrun_abs: int = 0
    max_audio_active_underrun_delta: int = 0

    def __post_init__(self) -> None:
        _validate_nonneg_finite("max_emulation_slowdown_pct", self.max_emulation_slowdown_pct)
        _validate_nonneg_finite("max_emulation_cpu_slowdown_pct", self.max_emulation_cpu_slowdown_pct)
        _validate_nonneg_finite("emulation_abs_floor_ms", self.emulation_abs_floor_ms)
        if self.max_emulation_p95_ms is not None:
            _validate_positive_finite("max_emulation_p95_ms", self.max_emulation_p95_ms)
        if self.min_worst_second_fps is not None:
            _validate_positive_finite("min_worst_second_fps", self.min_worst_second_fps)
        _validate_nonneg_finite("max_worst_fps_drop", self.max_worst_fps_drop)
        _validate_unit_interval("min_submission_coverage", self.min_submission_coverage)
        _validate_unit_interval("max_submission_coverage_drop", self.max_submission_coverage_drop)
        _validate_unit_interval("max_hd_share_drop", self.max_hd_share_drop)
        _validate_unit_interval("max_ws_share_drop", self.max_ws_share_drop)
        _validate_unit_interval("max_native_share_drop", self.max_native_share_drop)
        _validate_unit_interval("max_non_idle_native_share_drop", self.max_non_idle_native_share_drop)
        for int_key in (
            "max_hd_sd_switch_increase",
            "max_audio_active_underrun_abs",
            "max_audio_active_underrun_delta",
        ):
            val = getattr(self, int_key)
            if not is_strict_nonneg_int(val):
                raise ValueError(f"{int_key} must be a non-negative int, got {val!r}")


@dataclasses.dataclass(frozen=True)
class MetricFinding:
    kind: str
    severity: str
    message: str
    measured: Any = None
    baseline: Any = None
    limit: Any = None


def _timing_field(source: Mapping[str, Any], block_key: str, flat_prefix: str, stat: str) -> float | None:
    block = source.get(block_key)
    if isinstance(block, Mapping) and stat in block and is_finite_number(block[stat]):
        return float(block[stat])
    flat_key = f"{flat_prefix}_{stat}"
    if flat_key in source and is_finite_number(source[flat_key]):
        return float(source[flat_key])
    return None


def compute_metrics(
    report: Mapping[str, Any],
    *,
    target_hz: int | None = None,
    thresholds: MetricThresholds | None = None,
) -> dict[str, Any]:
    """Compute canonical versioned scoreboard metrics from a raw report or baseline entry."""
    resolved_hz = resolve_target_hz(report, scene_target_hz=target_hz)
    regional = regional_target_for_hz(resolved_hz)
    thr = thresholds or MetricThresholds()

    budget_ms = (
        float(thr.max_emulation_p95_ms)
        if thr.max_emulation_p95_ms is not None
        else regional["field_budget_ms"]
    )
    min_fps = (
        float(thr.min_worst_second_fps)
        if thr.min_worst_second_fps is not None
        else regional["min_worst_second_fps"]
    )

    fields_run = int(report["fields_run"])
    submitted = int(report["submitted_presents"])
    unique_presents = int(report["unique_presents"])
    hd_fields = int(report["hd_fields"])
    ws_fields = int(report["ws_fields"])
    hd_sd_switches = int(report["hd_sd_switches"])
    active_audio_underruns = int(report.get("audio_active_underrun_slots", 0))

    submission_coverage = round(submitted / fields_run, 6) if fields_run > 0 else 0.0
    submission_coverage_pct = round(100.0 * submitted / fields_run, 2) if fields_run > 0 else 0.0

    hd_per_field = round(hd_fields / fields_run, 6) if fields_run > 0 else 0.0
    hd_per_field_pct = round(100.0 * hd_fields / fields_run, 2) if fields_run > 0 else 0.0
    hd_per_submission = round(hd_fields / submitted, 6) if submitted > 0 else 0.0
    hd_per_submission_pct = round(100.0 * hd_fields / submitted, 2) if submitted > 0 else 0.0

    ws_per_field = round(ws_fields / fields_run, 6) if fields_run > 0 else 0.0
    ws_per_field_pct = round(100.0 * ws_fields / fields_run, 2) if fields_run > 0 else 0.0
    ws_per_submission = round(ws_fields / submitted, 6) if submitted > 0 else 0.0
    ws_per_submission_pct = round(100.0 * ws_fields / submitted, 2) if submitted > 0 else 0.0

    emu_p50 = _timing_field(report, "emulation_ms", "emulation_ms", "p50")
    emu_p95 = _timing_field(report, "emulation_ms", "emulation_ms", "p95")
    emu_mean = _timing_field(report, "emulation_ms", "emulation_ms", "mean")
    cpu_p50 = _timing_field(report, "emulation_cpu_ms", "emulation_cpu_ms", "p50")
    cpu_p95 = _timing_field(report, "emulation_cpu_ms", "emulation_cpu_ms", "p95")
    cpu_mean = _timing_field(report, "emulation_cpu_ms", "emulation_cpu_ms", "mean")
    wall_p95 = _timing_field(report, "wall_ms", "wall_ms", "p95")
    worst_fps = _timing_field(report, "wall_ms", "wall_ms", "worst_second_fps")

    effective_lane, lane_errors = resolve_effective_cpu_lane(report)

    within_16_67 = (
        emu_p95 is not None
        and emu_p95 <= PRODUCT_BUDGET_60HZ_MS
        and (cpu_p95 is None or cpu_p95 <= PRODUCT_BUDGET_60HZ_MS)
    )
    within_field_budget = (
        emu_p95 is not None
        and emu_p95 <= budget_ms
        and (cpu_p95 is None or cpu_p95 <= budget_ms)
    )

    metrics: dict[str, Any] = {
        "metrics_schema": METRICS_SCHEMA,
        "metrics_version": METRICS_VERSION,
        "target_hz": resolved_hz,
        "field_budget_ms": round(budget_ms, 2),
        "min_worst_second_fps": round(min_fps, 2),
        "fields_run": fields_run,
        "submitted_presents": submitted,
        "unique_presents": unique_presents,
        "submission_coverage": submission_coverage,
        "submission_coverage_pct": submission_coverage_pct,
        "hd_fields": hd_fields,
        "hd_per_field": hd_per_field,
        "hd_per_field_pct": hd_per_field_pct,
        "hd_per_submission": hd_per_submission,
        "hd_per_submission_pct": hd_per_submission_pct,
        "hd_pct": hd_per_field_pct,
        "hd_sd_switches": hd_sd_switches,
        "ws_fields": ws_fields,
        "ws_per_field": ws_per_field,
        "ws_per_field_pct": ws_per_field_pct,
        "ws_per_submission": ws_per_submission,
        "ws_per_submission_pct": ws_per_submission_pct,
        "ws_pct": ws_per_field_pct,
        "engine_mode": report.get("engine_mode"),
        "execution_lane": report.get("execution_lane"),
        "effective_cpu_lane": effective_lane,
        "cpu_lane_consistent": len(lane_errors) == 0,
        "cpu_lane_errors": lane_errors,
        "play_native_share": round(float(report["play_native_share"]), 6),
        "non_idle_native_share": round(float(report["non_idle_native_share"]), 6),
        "audio_active_underrun_slots": active_audio_underruns,
        "emulation_ms_p50": round(emu_p50, 3) if emu_p50 is not None else None,
        "emulation_ms_p95": round(emu_p95, 3) if emu_p95 is not None else None,
        "emulation_ms_mean": round(emu_mean, 3) if emu_mean is not None else None,
        "emulation_cpu_ms_p50": round(cpu_p50, 3) if cpu_p50 is not None else None,
        "emulation_cpu_ms_p95": round(cpu_p95, 3) if cpu_p95 is not None else None,
        "emulation_cpu_ms_mean": round(cpu_mean, 3) if cpu_mean is not None else None,
        "wall_ms_p95": round(wall_p95, 3) if wall_p95 is not None else None,
        "wall_ms_worst_second_fps": round(worst_fps, 2) if worst_fps is not None else None,
        "emulation_within_16_67ms": within_16_67,
        "emulation_within_field_budget": within_field_budget,
    }

    abs_findings = evaluate_absolute_gates(metrics, thr)
    metrics["product_verdict"] = "pass" if not abs_findings else "fail"
    metrics["product_verdict_reasons"] = [f.message for f in abs_findings]
    return metrics


def evaluate_absolute_gates(
    metrics: Mapping[str, Any],
    thresholds: MetricThresholds,
) -> list[MetricFinding]:
    """Evaluate absolute product gates that apply with or without a baseline."""
    findings: list[MetricFinding] = []
    target_hz = int(metrics["target_hz"])
    regional = regional_target_for_hz(target_hz)
    budget_ms = (
        float(thresholds.max_emulation_p95_ms)
        if thresholds.max_emulation_p95_ms is not None
        else regional["field_budget_ms"]
    )
    min_fps = (
        float(thresholds.min_worst_second_fps)
        if thresholds.min_worst_second_fps is not None
        else regional["min_worst_second_fps"]
    )

    # 1. Effective CPU lane consistency (never silently mislabel dynamic as native).
    if not metrics.get("cpu_lane_consistent", True):
        for err in metrics.get("cpu_lane_errors") or ["cpu lane mismatch"]:
            findings.append(
                MetricFinding(
                    kind="cpu_lane_mismatch",
                    severity="critical",
                    message=err,
                    measured=metrics.get("effective_cpu_lane"),
                    baseline=metrics.get("engine_mode"),
                    limit="consistent engine_mode/execution_lane/instructions",
                )
            )

    # 2. Submission coverage (submitted_presents / fields_run).
    submitted = int(metrics["submitted_presents"])
    fields_run = int(metrics["fields_run"])
    cov = float(metrics["submission_coverage"])
    if submitted < 1 or fields_run < 1:
        findings.append(
            MetricFinding(
                kind="submission_coverage_low",
                severity="critical",
                message=(
                    f"zero submitted presents: submitted_presents={submitted}/{fields_run} "
                    f"(coverage={cov:.4f}, required >= {thresholds.min_submission_coverage:.2f})"
                ),
                measured=cov,
                baseline=1.0,
                limit=thresholds.min_submission_coverage,
            )
        )
    elif cov < thresholds.min_submission_coverage:
        findings.append(
            MetricFinding(
                kind="submission_coverage_low",
                severity="high",
                message=(
                    f"submission_coverage below floor: {cov:.4f} ({submitted}/{fields_run}) "
                    f"< min {thresholds.min_submission_coverage:.4f} "
                    f"(hd_per_field={metrics['hd_per_field_pct']:.2f}%, "
                    f"hd_per_submission={metrics['hd_per_submission_pct']:.2f}%)"
                ),
                measured=cov,
                baseline=1.0,
                limit=thresholds.min_submission_coverage,
            )
        )

    # 3. Worst-second field cadence against regional target (59.5 for 60Hz / 49.5 for 50Hz).
    worst_fps = metrics.get("wall_ms_worst_second_fps")
    if worst_fps is None or not is_finite_number(worst_fps):
        findings.append(
            MetricFinding(
                kind="corrupt_report",
                severity="critical",
                message="wall_ms.worst_second_fps missing or non-finite",
                measured=worst_fps,
                limit=min_fps,
            )
        )
    elif float(worst_fps) < min_fps:
        findings.append(
            MetricFinding(
                kind="worst_second_fps_below_target",
                severity="high",
                message=(
                    f"wall_ms.worst_second_fps below {target_hz}Hz regional target: "
                    f"{float(worst_fps):.2f} < {min_fps:.2f} fps"
                ),
                measured=float(worst_fps),
                baseline=float(target_hz),
                limit=min_fps,
            )
        )

    # 4. Explicit absolute real-time emulation budget verdict (<= 16.67 ms at 60Hz / <= 20.0 ms at 50Hz).
    emu_p95 = metrics.get("emulation_ms_p95")
    if emu_p95 is None or not is_finite_number(emu_p95):
        findings.append(
            MetricFinding(
                kind="corrupt_report",
                severity="critical",
                message="emulation_ms.p95 missing or non-finite",
                measured=emu_p95,
                limit=budget_ms,
            )
        )
    elif float(emu_p95) > budget_ms:
        findings.append(
            MetricFinding(
                kind="emulation_budget_exceeded",
                severity="high",
                message=(
                    f"emulation_ms.p95 exceeded {target_hz}Hz field budget: "
                    f"{float(emu_p95):.3f}ms > {budget_ms:.2f}ms"
                ),
                measured=float(emu_p95),
                baseline=budget_ms,
                limit=budget_ms,
            )
        )

    cpu_p95 = metrics.get("emulation_cpu_ms_p95")
    if cpu_p95 is not None and is_finite_number(cpu_p95) and float(cpu_p95) > budget_ms:
        findings.append(
            MetricFinding(
                kind="emulation_cpu_budget_exceeded",
                severity="high",
                message=(
                    f"emulation_cpu_ms.p95 exceeded {target_hz}Hz field budget: "
                    f"{float(cpu_p95):.3f}ms > {budget_ms:.2f}ms"
                ),
                measured=float(cpu_p95),
                baseline=budget_ms,
                limit=budget_ms,
            )
        )

    # 5. Active audio underrun absolute ceiling.
    active_audio = int(metrics["audio_active_underrun_slots"])
    if active_audio > thresholds.max_audio_active_underrun_abs:
        findings.append(
            MetricFinding(
                kind="active_audio_underrun",
                severity="high",
                message=(
                    f"audio_active_underrun_slots={active_audio} exceeded absolute ceiling "
                    f"{thresholds.max_audio_active_underrun_abs}"
                ),
                measured=active_audio,
                baseline=0,
                limit=thresholds.max_audio_active_underrun_abs,
            )
        )

    return findings


def evaluate_relative_gates(
    actual: Mapping[str, Any],
    base: Mapping[str, Any],
    thresholds: MetricThresholds,
    *,
    check_mean: bool = False,
) -> list[MetricFinding]:
    """Compare canonical metrics against a known-good baseline entry."""
    findings: list[MetricFinding] = []

    # 1. Effective CPU lane stability.
    a_lane = actual.get("effective_cpu_lane")
    b_lane = base.get("effective_cpu_lane")
    if a_lane != b_lane:
        findings.append(
            MetricFinding(
                kind="cpu_lane_mismatch",
                severity="critical",
                message=f"effective_cpu_lane changed: {b_lane!r} -> {a_lane!r}",
                measured=a_lane,
                baseline=b_lane,
                limit="exact match",
            )
        )

    # 2. Submission coverage drop vs baseline.
    a_cov = float(actual["submission_coverage"])
    b_cov = float(base["submission_coverage"])
    if a_cov + thresholds.max_submission_coverage_drop < b_cov:
        findings.append(
            MetricFinding(
                kind="submission_coverage_drop",
                severity="high",
                message=(
                    f"submission_coverage dropped: {b_cov:.4f} ({base['submitted_presents']}/{base['fields_run']}) "
                    f"-> {a_cov:.4f} ({actual['submitted_presents']}/{actual['fields_run']}, "
                    f"drop {b_cov - a_cov:.4f} > {thresholds.max_submission_coverage_drop:.4f})"
                ),
                measured=a_cov,
                baseline=b_cov,
                limit=round(b_cov - thresholds.max_submission_coverage_drop, 6),
            )
        )

    # 3. Worst-second field cadence drop vs baseline.
    a_fps = actual.get("wall_ms_worst_second_fps")
    b_fps = base.get("wall_ms_worst_second_fps")
    if (
        a_fps is not None
        and b_fps is not None
        and is_finite_number(a_fps)
        and is_finite_number(b_fps)
        and float(b_fps) > 0.0
        and float(a_fps) + thresholds.max_worst_fps_drop < float(b_fps)
    ):
        findings.append(
            MetricFinding(
                kind="worst_second_fps_drop",
                severity="high",
                message=(
                    f"wall_ms.worst_second_fps regressed: {float(a_fps):.2f} vs baseline {float(b_fps):.2f} "
                    f"(drop {float(b_fps) - float(a_fps):.2f} > {thresholds.max_worst_fps_drop:.2f})"
                ),
                measured=float(a_fps),
                baseline=float(b_fps),
                limit=round(float(b_fps) - thresholds.max_worst_fps_drop, 2),
            )
        )

    # 4. Native share drops (play window + full non-idle).
    a_play_nat = float(actual["play_native_share"])
    b_play_nat = float(base["play_native_share"])
    if a_play_nat + thresholds.max_native_share_drop < b_play_nat:
        findings.append(
            MetricFinding(
                kind="native_share_drop",
                severity="high",
                message=(
                    f"play_native_share dropped: {b_play_nat:.4f} -> {a_play_nat:.4f} "
                    f"(drop {b_play_nat - a_play_nat:.4f} > {thresholds.max_native_share_drop:.4f})"
                ),
                measured=a_play_nat,
                baseline=b_play_nat,
                limit=round(b_play_nat - thresholds.max_native_share_drop, 6),
            )
        )
    a_non_idle_nat = float(actual["non_idle_native_share"])
    b_non_idle_nat = float(base["non_idle_native_share"])
    if a_non_idle_nat + thresholds.max_non_idle_native_share_drop < b_non_idle_nat:
        findings.append(
            MetricFinding(
                kind="non_idle_native_share_drop",
                severity="high",
                message=(
                    f"non_idle_native_share dropped: {b_non_idle_nat:.4f} -> {a_non_idle_nat:.4f} "
                    f"(drop {b_non_idle_nat - a_non_idle_nat:.4f} > {thresholds.max_non_idle_native_share_drop:.4f})"
                ),
                measured=a_non_idle_nat,
                baseline=b_non_idle_nat,
                limit=round(b_non_idle_nat - thresholds.max_non_idle_native_share_drop, 6),
            )
        )

    # 5. HD share (primary: per-field; secondary: per-submission) + switches.
    a_hd_pf = float(actual["hd_per_field"])
    b_hd_pf = float(base["hd_per_field"])
    a_hd_ps = float(actual["hd_per_submission"])
    b_hd_ps = float(base["hd_per_submission"])
    if a_hd_pf + thresholds.max_hd_share_drop < b_hd_pf:
        findings.append(
            MetricFinding(
                kind="hd_pct_drop",
                severity="high",
                message=(
                    f"hd_share dropped: per_field {b_hd_pf:.4f} ({base['hd_fields']}/{base['fields_run']}) "
                    f"-> {a_hd_pf:.4f} ({actual['hd_fields']}/{actual['fields_run']}), "
                    f"per_submission {b_hd_ps:.4f} -> {a_hd_ps:.4f} "
                    f"(max drop {thresholds.max_hd_share_drop:.4f})"
                ),
                measured={"per_field_pct": actual["hd_per_field_pct"], "per_submission_pct": actual["hd_per_submission_pct"]},
                baseline={"per_field_pct": base["hd_per_field_pct"], "per_submission_pct": base["hd_per_submission_pct"]},
                limit=round(100.0 * (b_hd_pf - thresholds.max_hd_share_drop), 2),
            )
        )
    elif a_hd_ps + thresholds.max_hd_share_drop < b_hd_ps:
        findings.append(
            MetricFinding(
                kind="hd_pct_drop",
                severity="high",
                message=(
                    f"hd_share dropped: per_submission {b_hd_ps:.4f} ({base['hd_fields']}/{base['submitted_presents']}) "
                    f"-> {a_hd_ps:.4f} ({actual['hd_fields']}/{actual['submitted_presents']}), "
                    f"per_field {b_hd_pf:.4f} -> {a_hd_pf:.4f} "
                    f"(max drop {thresholds.max_hd_share_drop:.4f})"
                ),
                measured={"per_field_pct": actual["hd_per_field_pct"], "per_submission_pct": actual["hd_per_submission_pct"]},
                baseline={"per_field_pct": base["hd_per_field_pct"], "per_submission_pct": base["hd_per_submission_pct"]},
                limit=round(100.0 * (b_hd_ps - thresholds.max_hd_share_drop), 2),
            )
        )

    a_sw = int(actual["hd_sd_switches"])
    b_sw = int(base["hd_sd_switches"])
    if a_sw > b_sw + thresholds.max_hd_sd_switch_increase:
        findings.append(
            MetricFinding(
                kind="hd_sd_switches_increase",
                severity="high",
                message=(
                    f"hd_sd_switches increased: {a_sw} vs baseline {b_sw} "
                    f"(allowed +{thresholds.max_hd_sd_switch_increase})"
                ),
                measured=a_sw,
                baseline=b_sw,
                limit=b_sw + thresholds.max_hd_sd_switch_increase,
            )
        )

    # 6. Widescreen share (primary: per-field; secondary: per-submission).
    a_ws_pf = float(actual["ws_per_field"])
    b_ws_pf = float(base["ws_per_field"])
    a_ws_ps = float(actual["ws_per_submission"])
    b_ws_ps = float(base["ws_per_submission"])
    if a_ws_pf + thresholds.max_ws_share_drop < b_ws_pf:
        findings.append(
            MetricFinding(
                kind="ws_pct_drop",
                severity="high",
                message=(
                    f"ws_share dropped: per_field {b_ws_pf:.4f} ({base['ws_fields']}/{base['fields_run']}) "
                    f"-> {a_ws_pf:.4f} ({actual['ws_fields']}/{actual['fields_run']}), "
                    f"per_submission {b_ws_ps:.4f} -> {a_ws_ps:.4f} "
                    f"(max drop {thresholds.max_ws_share_drop:.4f})"
                ),
                measured={"per_field_pct": actual["ws_per_field_pct"], "per_submission_pct": actual["ws_per_submission_pct"]},
                baseline={"per_field_pct": base["ws_per_field_pct"], "per_submission_pct": base["ws_per_submission_pct"]},
                limit=round(100.0 * (b_ws_pf - thresholds.max_ws_share_drop), 2),
            )
        )
    elif a_ws_ps + thresholds.max_ws_share_drop < b_ws_ps:
        findings.append(
            MetricFinding(
                kind="ws_pct_drop",
                severity="high",
                message=(
                    f"ws_share dropped: per_submission {b_ws_ps:.4f} ({base['ws_fields']}/{base['submitted_presents']}) "
                    f"-> {a_ws_ps:.4f} ({actual['ws_fields']}/{actual['submitted_presents']}), "
                    f"per_field {b_ws_pf:.4f} -> {a_ws_pf:.4f} "
                    f"(max drop {thresholds.max_ws_share_drop:.4f})"
                ),
                measured={"per_field_pct": actual["ws_per_field_pct"], "per_submission_pct": actual["ws_per_submission_pct"]},
                baseline={"per_field_pct": base["ws_per_field_pct"], "per_submission_pct": base["ws_per_submission_pct"]},
                limit=round(100.0 * (b_ws_ps - thresholds.max_ws_share_drop), 2),
            )
        )

    # 7. Active audio underruns vs baseline.
    a_audio = int(actual["audio_active_underrun_slots"])
    b_audio = int(base["audio_active_underrun_slots"])
    allowed_audio = b_audio + thresholds.max_audio_active_underrun_delta
    if a_audio > allowed_audio:
        findings.append(
            MetricFinding(
                kind="active_audio_underrun",
                severity="high",
                message=(
                    f"audio_active_underrun_slots regressed: {a_audio} vs baseline {b_audio} "
                    f"(allowed +{thresholds.max_audio_active_underrun_delta})"
                ),
                measured=a_audio,
                baseline=b_audio,
                limit=allowed_audio,
            )
        )

    # 8. Emulation wall & CPU timing regressions.
    stats = ("p50", "p95", "mean") if check_mean else ("p50", "p95")
    for prefix, max_pct in (
        ("emulation_ms", thresholds.max_emulation_slowdown_pct),
        ("emulation_cpu_ms", thresholds.max_emulation_cpu_slowdown_pct),
    ):
        for stat in stats:
            key = f"{prefix}_{stat}"
            a_val = actual.get(key)
            b_val = base.get(key)
            if a_val is None or b_val is None or not (is_finite_number(a_val) and is_finite_number(b_val)) or float(b_val) < 0.0:
                findings.append(
                    MetricFinding(
                        kind="corrupt_report",
                        severity="critical",
                        message=f"malformed or non-finite timing value for {prefix}.{stat}",
                        measured=a_val,
                        baseline=b_val,
                        limit="finite >= 0",
                    )
                )
                continue
            a_ms = float(a_val)
            b_ms = float(b_val)
            limit = b_ms * (1.0 + max_pct / 100.0)
            delta = a_ms - b_ms
            if (b_ms == 0.0 and a_ms > thresholds.emulation_abs_floor_ms) or (
                b_ms > 0.0 and a_ms > limit and delta > thresholds.emulation_abs_floor_ms
            ):
                pct = (delta / b_ms * 100.0) if b_ms > 0.0 else 100.0
                findings.append(
                    MetricFinding(
                        kind=f"{prefix}_{stat}_regression",
                        severity="high",
                        message=(
                            f"{prefix}.{stat} regressed: {a_ms:.3f}ms vs baseline {b_ms:.3f}ms "
                            f"(+{pct:.1f}%, limit +{max_pct:.1f}%)"
                        ),
                        measured=a_ms,
                        baseline=b_ms,
                        limit=round(limit, 3),
                    )
                )

    return findings
