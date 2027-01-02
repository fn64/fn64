#!/usr/bin/env python3
"""Nightly 20-game real-app scorecard, append-only history, and regression alerting.

Evaluates a private panel manifest (`fn64.app-play-scenes.v1` or `fn64.flagship.v1`)
either by driving the release `fn64` app through `scripts/check-app-play.py` or by
ingesting saved `check-app-play.py` summary / per-scene `fn64.app-play-report.v1`
JSON reports.

Records per-game Play, Native share, HD %, Widescreen %, Active Audio underruns,
and Emulation ms/field p50/p95 into append-only history (`history.jsonl`) under a
configurable private state directory, compares against the last known-good
baseline, and emits a structured alert JSON + concise summary on ANY drop OR on
any stale, missing, incomplete, or corrupt run ("unknown is never a pass").

Usage:
  python3 scripts/nightly-20-card.py --self-test
  python3 scripts/nightly-20-card.py --scenes panel.json --bin target/release/fn64 --state-dir DIR
  python3 scripts/nightly-20-card.py --scenes panel.json --summary summary.json --state-dir DIR
  python3 scripts/nightly-20-card.py --scenes panel.json --reports-dir reports/ --state-dir DIR
  python3 scripts/nightly-20-card.py --check-freshness --state-dir DIR [--max-age-hours 36]
"""
from __future__ import annotations

import argparse
import dataclasses
from datetime import datetime, timezone
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
import re
import sys
import tempfile
import time
from typing import Any, Mapping, Sequence

ROOT = Path(__file__).resolve().parents[1]
HISTORY_SCHEMA_V1 = "fn64.nightly-20-history.v1"
BASELINE_SCHEMA_V1 = "fn64.nightly-20-baseline.v1"
ALERT_SCHEMA_V1 = "fn64.nightly-20-alert.v1"
BASELINE_AUDIT_SCHEMA_V1 = "fn64.nightly-20-baseline-audit.v1"
MAX_FUTURE_SKEW_SECS = 300.0

DEFAULT_STATE_DIR = (
    Path(os.getenv("FN64_NIGHTLY_20_STATE_DIR") or (Path(os.getenv("XDG_STATE_HOME", Path.home() / ".local/state")) / "pm/fn64-corpus-audit/nightly-20"))
)


def _load_check_app_play():
    path = Path(__file__).with_name("check-app-play.py")
    spec = importlib.util.spec_from_file_location("fn64_check_app_play", path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {path}")
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


CAP = _load_check_app_play()
APM = CAP.APM


def utc_now(override_iso: str | None = None) -> datetime:
    if override_iso is not None:
        return parse_utc_timestamp(override_iso)
    return datetime.now(timezone.utc)


def format_utc(dt: datetime) -> str:
    return dt.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def parse_utc_timestamp(raw: Any) -> datetime:
    if not isinstance(raw, str) or not raw.strip():
        raise ValueError(f"invalid UTC timestamp: {raw!r}")
    text = raw.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    dt = datetime.fromisoformat(text)
    if dt.tzinfo is None:
        raise ValueError(f"timestamp must include timezone: {raw!r}")
    return dt.astimezone(timezone.utc)


def _private_dir(path: Path) -> Path:
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(path, 0o700)
    return path


def _atomic_write_json(path: Path, payload: Mapping[str, Any]) -> None:
    _private_dir(path.parent)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(json.dumps(payload, indent=2, sort_keys=True) + "\n")
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp, path)


def _append_jsonl(path: Path, record: Mapping[str, Any]) -> None:
    _private_dir(path.parent)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    with os.fdopen(fd, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(record, sort_keys=True) + "\n")
        fh.flush()
        os.fsync(fh.fileno())


def _unique_object_pairs(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate JSON object key")
    return obj


def _strict_json_loads(text: str) -> Any:
    def reject_constant(token: str) -> Any:
        raise ValueError(f"non-finite JSON constant {token!r}")

    return json.loads(text, object_pairs_hook=_unique_object_pairs, parse_constant=reject_constant)


def _is_finite(value: Any) -> bool:
    if type(value) not in (int, float):
        return False
    try:
        return math.isfinite(float(value))
    except OverflowError:
        return False


def _is_strict_nonneg_int(value: Any) -> bool:
    return type(value) is int and value >= 0


def _is_hex_lower(value: Any, length: int) -> bool:
    return isinstance(value, str) and len(value) == length and re.fullmatch(r"[0-9a-f]+", value) is not None


def _validate_positive_finite(name: str, value: Any) -> float:
    if not _is_finite(value) or float(value) <= 0.0:
        raise ValueError(f"{name} must be finite and > 0, got {value!r}")
    return float(value)


def _validate_nonneg_finite(name: str, value: Any) -> float:
    if not _is_finite(value) or float(value) < 0.0:
        raise ValueError(f"{name} must be finite and >= 0, got {value!r}")
    return float(value)


@dataclasses.dataclass(frozen=True)
class AlertThresholds:
    max_native_share_drop: float = 0.01
    max_hd_pct_drop: float = 1.0
    max_ws_pct_drop: float = 1.0
    max_hd_sd_switch_increase: int = 0
    max_active_audio_underruns: int = 0
    max_emulation_regression_pct: float = 10.0
    emulation_abs_floor_ms: float = 0.15
    max_emulation_p95_ms: float | None = None
    min_worst_second_fps: float | None = None
    max_worst_fps_drop: float = 2.0
    min_submission_coverage: float = 0.90
    max_submission_coverage_drop: float = 0.05
    max_age_hours: float = 36.0

    def __post_init__(self) -> None:
        _validate_nonneg_finite("max_native_share_drop", self.max_native_share_drop)
        _validate_nonneg_finite("max_hd_pct_drop", self.max_hd_pct_drop)
        _validate_nonneg_finite("max_ws_pct_drop", self.max_ws_pct_drop)
        _validate_nonneg_finite("max_emulation_regression_pct", self.max_emulation_regression_pct)
        _validate_nonneg_finite("emulation_abs_floor_ms", self.emulation_abs_floor_ms)
        if self.max_emulation_p95_ms is not None:
            _validate_positive_finite("max_emulation_p95_ms", self.max_emulation_p95_ms)
        if self.min_worst_second_fps is not None:
            _validate_positive_finite("min_worst_second_fps", self.min_worst_second_fps)
        _validate_nonneg_finite("max_worst_fps_drop", self.max_worst_fps_drop)
        if not _is_finite(self.min_submission_coverage) or not (0.0 <= float(self.min_submission_coverage) <= 1.0):
            raise ValueError(
                f"min_submission_coverage must be finite in [0, 1], got {self.min_submission_coverage!r}"
            )
        if not _is_finite(self.max_submission_coverage_drop) or not (0.0 <= float(self.max_submission_coverage_drop) <= 1.0):
            raise ValueError(
                f"max_submission_coverage_drop must be finite in [0, 1], got {self.max_submission_coverage_drop!r}"
            )
        _validate_positive_finite("max_age_hours", self.max_age_hours)
        if not _is_strict_nonneg_int(self.max_hd_sd_switch_increase):
            raise ValueError(
                f"max_hd_sd_switch_increase must be a non-negative int, got {self.max_hd_sd_switch_increase!r}"
            )
        if not _is_strict_nonneg_int(self.max_active_audio_underruns):
            raise ValueError(
                f"max_active_audio_underruns must be a non-negative int, got {self.max_active_audio_underruns!r}"
            )

    def to_metric_thresholds(self) -> Any:
        return APM.MetricThresholds(
            max_emulation_slowdown_pct=self.max_emulation_regression_pct,
            max_emulation_cpu_slowdown_pct=self.max_emulation_regression_pct,
            emulation_abs_floor_ms=self.emulation_abs_floor_ms,
            max_emulation_p95_ms=self.max_emulation_p95_ms,
            min_worst_second_fps=self.min_worst_second_fps,
            max_worst_fps_drop=self.max_worst_fps_drop,
            min_submission_coverage=self.min_submission_coverage,
            max_submission_coverage_drop=self.max_submission_coverage_drop,
            max_hd_share_drop=min(1.0, self.max_hd_pct_drop / 100.0),
            max_ws_share_drop=min(1.0, self.max_ws_pct_drop / 100.0),
            max_hd_sd_switch_increase=self.max_hd_sd_switch_increase,
            max_native_share_drop=self.max_native_share_drop,
            max_non_idle_native_share_drop=self.max_native_share_drop,
            max_audio_active_underrun_abs=self.max_active_audio_underruns,
            max_audio_active_underrun_delta=0,
        )

    def with_scene_overrides(self, scene_overrides: Mapping[str, Any] | None) -> "AlertThresholds":
        """Apply per-scene manifest threshold overrides (always keeping stricter product limits)."""
        if not scene_overrides:
            return self
        # Validate override keys against CAP.Thresholds first.
        CAP.Thresholds().with_overrides(scene_overrides)
        data = dataclasses.asdict(self)
        if "min_worst_second_fps" in scene_overrides and scene_overrides["min_worst_second_fps"] is not None:
            v = float(scene_overrides["min_worst_second_fps"])
            data["min_worst_second_fps"] = v if data["min_worst_second_fps"] is None else max(float(data["min_worst_second_fps"]), v)
        if "max_emulation_p95_ms" in scene_overrides and scene_overrides["max_emulation_p95_ms"] is not None:
            v = float(scene_overrides["max_emulation_p95_ms"])
            data["max_emulation_p95_ms"] = v if data["max_emulation_p95_ms"] is None else min(float(data["max_emulation_p95_ms"]), v)
        if "min_submission_coverage" in scene_overrides:
            data["min_submission_coverage"] = max(float(data["min_submission_coverage"]), float(scene_overrides["min_submission_coverage"]))
        if "max_submission_coverage_drop" in scene_overrides:
            data["max_submission_coverage_drop"] = min(float(data["max_submission_coverage_drop"]), float(scene_overrides["max_submission_coverage_drop"]))
        if "max_worst_fps_drop" in scene_overrides:
            data["max_worst_fps_drop"] = min(float(data["max_worst_fps_drop"]), float(scene_overrides["max_worst_fps_drop"]))
        if "max_hd_share_drop" in scene_overrides:
            data["max_hd_pct_drop"] = min(float(data["max_hd_pct_drop"]), float(scene_overrides["max_hd_share_drop"]) * 100.0)
        if "max_ws_share_drop" in scene_overrides:
            data["max_ws_pct_drop"] = min(float(data["max_ws_pct_drop"]), float(scene_overrides["max_ws_share_drop"]) * 100.0)
        if "max_hd_sd_switch_increase" in scene_overrides:
            data["max_hd_sd_switch_increase"] = min(int(data["max_hd_sd_switch_increase"]), int(scene_overrides["max_hd_sd_switch_increase"]))
        if "max_native_share_drop" in scene_overrides:
            data["max_native_share_drop"] = min(float(data["max_native_share_drop"]), float(scene_overrides["max_native_share_drop"]))
        if "max_non_idle_native_share_drop" in scene_overrides:
            data["max_native_share_drop"] = min(float(data["max_native_share_drop"]), float(scene_overrides["max_non_idle_native_share_drop"]))
        if "max_audio_active_underrun_abs" in scene_overrides:
            data["max_active_audio_underruns"] = min(int(data["max_active_audio_underruns"]), int(scene_overrides["max_audio_active_underrun_abs"]))
        if "max_emulation_slowdown_pct" in scene_overrides:
            data["max_emulation_regression_pct"] = min(float(data["max_emulation_regression_pct"]), float(scene_overrides["max_emulation_slowdown_pct"]))
        if "max_emulation_cpu_slowdown_pct" in scene_overrides:
            data["max_emulation_regression_pct"] = min(float(data["max_emulation_regression_pct"]), float(scene_overrides["max_emulation_cpu_slowdown_pct"]))
        if "emulation_abs_floor_ms" in scene_overrides:
            data["emulation_abs_floor_ms"] = min(float(data["emulation_abs_floor_ms"]), float(scene_overrides["emulation_abs_floor_ms"]))
        return AlertThresholds(**data)


def _alert_key(run_id: str, engine_sha: str | None, scene_id: str, kind: str) -> str:
    body = json.dumps([run_id, engine_sha or "", scene_id, kind], separators=(",", ":"))
    return hashlib.sha256(body.encode("utf-8")).hexdigest()[:24]


def make_alert(
    *,
    run_id: str,
    recorded_at: str,
    engine_sha: str | None,
    scene_id: str,
    kind: str,
    severity: str,
    summary: str,
    measured: Any = None,
    baseline: Any = None,
    limit: Any = None,
) -> dict[str, Any]:
    return {
        "alert_key": _alert_key(run_id, engine_sha, scene_id, kind),
        "run_id": run_id,
        "recorded_at": recorded_at,
        "engine_sha": engine_sha,
        "scene_id": scene_id,
        "kind": kind,
        "severity": severity,
        "summary": summary,
        "measured": measured,
        "baseline": baseline,
        "limit": limit,
    }


def extract_game_metrics(
    report: Mapping[str, Any],
    *,
    target_hz: int | None = None,
    thresholds: AlertThresholds | None = None,
) -> dict[str, Any]:
    metric_thresholds = (thresholds or AlertThresholds()).to_metric_thresholds()
    shared = APM.compute_metrics(report, target_hz=target_hz, thresholds=metric_thresholds)
    return {
        "play_ok": True,
        "outcome": report["outcome"],
        "metrics_schema": shared["metrics_schema"],
        "metrics_version": shared["metrics_version"],
        "target_hz": shared["target_hz"],
        "field_budget_ms": shared["field_budget_ms"],
        "min_worst_second_fps": shared["min_worst_second_fps"],
        "engine_sha": report["engine_sha"],
        "platform": report["platform"],
        "gpu_backend": report["gpu_backend"],
        "engine_mode": report["engine_mode"],
        "execution_lane": report["execution_lane"],
        "effective_cpu_lane": shared["effective_cpu_lane"],
        "cpu_lane_consistent": shared["cpu_lane_consistent"],
        "cpu_lane_errors": shared["cpu_lane_errors"],
        "rom_sha256": report["rom_sha256"],
        "play_script_sha256": report["play_script_sha256"],
        "scale": int(report["scale"]),
        "msaa": report["msaa"],
        "widescreen": report["widescreen"],
        "texture_pack_active": bool(report["texture_pack_active"]),
        "texture_pack_overrides": int(report["texture_pack_overrides"]),
        "target_fields": int(report["target_fields"]),
        "play_start_field": int(report["play_start_field"]),
        "play_end_field": int(report["play_end_field"]),
        "fields_run": shared["fields_run"],
        "submitted_presents": shared["submitted_presents"],
        "unique_presents": shared["unique_presents"],
        "submission_coverage": shared["submission_coverage"],
        "submission_coverage_pct": shared["submission_coverage_pct"],
        "window_visible_all_seconds": bool(report["window_visible_all_seconds"]),
        "native_instructions": int(report["native_instructions"]),
        "play_native_instructions": int(report["play_native_instructions"]),
        "play_native_share": shared["play_native_share"],
        "non_idle_native_share": shared["non_idle_native_share"],
        "hd_fields": shared["hd_fields"],
        "hd_per_field": shared["hd_per_field"],
        "hd_per_field_pct": shared["hd_per_field_pct"],
        "hd_per_submission": shared["hd_per_submission"],
        "hd_per_submission_pct": shared["hd_per_submission_pct"],
        "hd_pct": shared["hd_pct"],
        "hd_sd_switches": shared["hd_sd_switches"],
        "ws_fields": shared["ws_fields"],
        "ws_per_field": shared["ws_per_field"],
        "ws_per_field_pct": shared["ws_per_field_pct"],
        "ws_per_submission": shared["ws_per_submission"],
        "ws_per_submission_pct": shared["ws_per_submission_pct"],
        "ws_pct": shared["ws_pct"],
        "refusal_reasons": dict(sorted(report["refusal_reasons"].items())),
        "audio_enabled": bool(report["audio_enabled"]),
        "audio_callbacks": int(report["audio_callbacks"]),
        "audio_active_underrun_slots": shared["audio_active_underrun_slots"],
        "audio_underrun_slots": int(report["audio_underrun_slots"]),
        "audio_idle_silence_ms": round(float(report["audio_idle_silence_ms"]), 3),
        "emulation_ms_p50": shared["emulation_ms_p50"],
        "emulation_ms_p95": shared["emulation_ms_p95"],
        "emulation_cpu_ms_p50": shared["emulation_cpu_ms_p50"],
        "emulation_cpu_ms_p95": shared["emulation_cpu_ms_p95"],
        "wall_ms_p95": shared["wall_ms_p95"],
        "wall_ms_worst_second_fps": shared["wall_ms_worst_second_fps"],
        "emulation_within_16_67ms": shared["emulation_within_16_67ms"],
        "emulation_within_field_budget": shared["emulation_within_field_budget"],
        "product_verdict": shared["product_verdict"],
        "product_verdict_reasons": shared["product_verdict_reasons"],
        "pin_hashes": dict(sorted(report["pin_hashes"].items())),
        "hd_pin_hashes": dict(sorted(report["hd_pin_hashes"].items())),
        "validation_errors": [],
    }


def _validate_baseline_game(sid: Any, entry: Any) -> None:
    if not isinstance(sid, str) or not sid.strip():
        raise ValueError(f"invalid baseline scene id: {sid!r}")
    if not isinstance(entry, dict):
        raise ValueError(f"baseline[{sid!r}] must be an object")
    if entry.get("play_ok") is not True:
        raise ValueError(f"baseline[{sid!r}].play_ok must be true (got {entry.get('play_ok')!r})")
    if entry.get("outcome") != "completed":
        raise ValueError(f"baseline[{sid!r}].outcome must be 'completed' (got {entry.get('outcome')!r})")
    for sha_key in ("rom_sha256", "play_script_sha256"):
        if not _is_hex_lower(entry.get(sha_key), 64):
            raise ValueError(f"baseline[{sid!r}].{sha_key} must be a 64-hex lowercase digest")
    for str_key in ("platform", "gpu_backend", "engine_mode", "execution_lane", "msaa", "widescreen"):
        val = entry.get(str_key)
        if not isinstance(val, str) or not val.strip():
            raise ValueError(f"baseline[{sid!r}].{str_key} must be a non-empty string")
    if type(entry.get("texture_pack_active")) is not bool:
        raise ValueError(f"baseline[{sid!r}].texture_pack_active must be a bool")
    for int_key in (
        "scale",
        "play_start_field",
        "play_end_field",
        "fields_run",
        "submitted_presents",
        "unique_presents",
        "native_instructions",
        "play_native_instructions",
        "hd_fields",
        "ws_fields",
        "hd_sd_switches",
        "audio_active_underrun_slots",
    ):
        if not _is_strict_nonneg_int(entry.get(int_key)):
            raise ValueError(f"baseline[{sid!r}].{int_key} must be a non-negative int (got {entry.get(int_key)!r})")
    if entry["scale"] < 1 or entry["fields_run"] < 1 or entry["play_end_field"] < entry["play_start_field"]:
        raise ValueError(f"baseline[{sid!r}] has invalid scale/field bounds")
    for pct_key in ("hd_pct", "ws_pct"):
        val = entry.get(pct_key)
        if not _is_finite(val) or not (0.0 <= float(val) <= 100.0):
            raise ValueError(f"baseline[{sid!r}].{pct_key} must be a finite number in [0, 100] (got {val!r})")
    for unit_key in (
        "submission_coverage",
        "hd_per_field",
        "hd_per_submission",
        "ws_per_field",
        "ws_per_submission",
    ):
        if unit_key in entry:
            val = entry[unit_key]
            if not _is_finite(val) or not (0.0 <= float(val) <= 1.0):
                raise ValueError(
                    f"baseline[{sid!r}].{unit_key} must be a finite number in [0, 1] (got {val!r})"
                )
    metric_errs = APM.validate_metrics_input(entry, is_baseline=True, require_mean=False)
    if metric_errs:
        raise ValueError(f"baseline[{sid!r}]: " + "; ".join(metric_errs))
    pins = entry.get("pin_hashes")
    if not isinstance(pins, dict) or not pins:
        raise ValueError(f"baseline[{sid!r}].pin_hashes must be a non-empty map")
    for fk, fv in pins.items():
        if not isinstance(fk, str) or not fk.isdigit() or not _is_hex_lower(fv, 16):
            raise ValueError(f"baseline[{sid!r}].pin_hashes[{fk!r}] must be a 16-hex digest")
    hd_pins = entry.get("hd_pin_hashes")
    if not isinstance(hd_pins, dict):
        raise ValueError(f"baseline[{sid!r}].hd_pin_hashes must be a map")
    for fk, fv in hd_pins.items():
        if not isinstance(fk, str) or not fk.isdigit() or (fv is not None and not _is_hex_lower(fv, 16)):
            raise ValueError(f"baseline[{sid!r}].hd_pin_hashes[{fk!r}] must be null or 16-hex digest")
    if entry["scale"] > 1 and entry["hd_fields"] > 0 and not any(_is_hex_lower(v, 16) for v in hd_pins.values()):
        raise ValueError(f"baseline[{sid!r}].hd_pin_hashes missing 4x digests despite scale>1 and hd_fields>0")
    refusals = entry.get("refusal_reasons")
    if not isinstance(refusals, dict):
        raise ValueError(f"baseline[{sid!r}].refusal_reasons must be a map")
    for rk, rv in refusals.items():
        if not isinstance(rk, str) or not rk.strip() or not _is_strict_nonneg_int(rv):
            raise ValueError(f"baseline[{sid!r}].refusal_reasons[{rk!r}] invalid")


def load_baseline(path: Path) -> dict[str, Any]:
    if not path.is_file():
        raise FileNotFoundError(f"missing baseline: {path}")
    data = _strict_json_loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or data.get("schema") != BASELINE_SCHEMA_V1:
        raise ValueError(f"invalid baseline schema (expected {BASELINE_SCHEMA_V1!r})")
    games = data.get("games")
    if not isinstance(games, dict) or not games:
        raise ValueError("baseline missing non-empty `games` map")
    if "game_count" in data and (type(data["game_count"]) is not int or data["game_count"] != len(games)):
        raise ValueError(f"baseline game_count={data['game_count']!r} does not match len(games)={len(games)}")
    for sid, entry in games.items():
        _validate_baseline_game(sid, entry)
    return data


def write_baseline(
    state_dir: Path,
    baseline_path: Path,
    *,
    engine_sha: str | None,
    recorded_at: str,
    run_id: str,
    games: Mapping[str, Mapping[str, Any]],
) -> dict[str, Any]:
    if not games:
        raise ValueError("cannot write empty nightly-20 baseline")
    archived_name = None
    prev_sha = None
    if baseline_path.is_file():
        old_bytes = baseline_path.read_bytes()
        prev_sha = hashlib.sha256(old_bytes).hexdigest()
        archive_dir = _private_dir(state_dir / "baseline-archive")
        stamp = recorded_at.replace(":", "").replace("-", "")
        archived_name = f"baseline-{stamp}-{prev_sha[:12]}.json"
        dest = archive_dir / archived_name
        seq = 1
        while dest.exists():
            dest = archive_dir / f"baseline-{stamp}-{prev_sha[:12]}-{seq}.json"
            seq += 1
        fd = os.open(dest, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "wb") as fh:
            fh.write(old_bytes)
            fh.flush()
            os.fsync(fh.fileno())
    payload = {
        "schema": BASELINE_SCHEMA_V1,
        "recorded_at": recorded_at,
        "run_id": run_id,
        "engine_sha": engine_sha,
        "game_count": len(games),
        "games": {sid: dict(metrics) for sid, metrics in sorted(games.items())},
    }
    _atomic_write_json(baseline_path, payload)
    new_sha = hashlib.sha256(baseline_path.read_bytes()).hexdigest()
    _append_jsonl(
        state_dir / "baseline-updates.jsonl",
        {
            "schema": BASELINE_AUDIT_SCHEMA_V1,
            "at": recorded_at,
            "run_id": run_id,
            "engine_sha": engine_sha,
            "game_count": len(games),
            "previous_baseline_sha256": prev_sha,
            "baseline_sha256": new_sha,
            "archived_baseline": archived_name,
        },
    )
    return payload


def _load_existing_alert_keys(alerts_log: Path) -> set[str]:
    keys: set[str] = set()
    if not alerts_log.is_file():
        return keys
    for line in alerts_log.read_text(encoding="utf-8", errors="replace").splitlines():
        if not line.strip():
            continue
        try:
            rec = json.loads(line)
        except ValueError:
            continue
        if isinstance(rec, dict) and isinstance(rec.get("alert_key"), str):
            keys.add(rec["alert_key"])
    return keys


def persist_alerts(state_dir: Path, alerts: Sequence[Mapping[str, Any]]) -> int:
    """Append each unseen alert (keyed by alert_key) to alerts.jsonl exactly once."""
    alerts_log = state_dir / "alerts.jsonl"
    seen = _load_existing_alert_keys(alerts_log)
    emitted = 0
    for item in alerts:
        key = str(item["alert_key"])
        if key in seen:
            continue
        _append_jsonl(alerts_log, item)
        seen.add(key)
        emitted += 1
    return emitted


def _compare_game_metrics(
    *,
    run_id: str,
    recorded_at: str,
    engine_sha: str | None,
    scene_id: str,
    actual: Mapping[str, Any],
    base: Mapping[str, Any],
    thresholds: AlertThresholds,
) -> list[dict[str, Any]]:
    alerts: list[dict[str, Any]] = []

    def add(kind: str, severity: str, summary: str, measured: Any, baseline: Any, limit: Any) -> None:
        alerts.append(
            make_alert(
                run_id=run_id,
                recorded_at=recorded_at,
                engine_sha=engine_sha,
                scene_id=scene_id,
                kind=kind,
                severity=severity,
                summary=summary,
                measured=measured,
                baseline=baseline,
                limit=limit,
            )
        )

    # 0. Identity / configuration consistency against baseline.
    for key in (
        "rom_sha256",
        "play_script_sha256",
        "platform",
        "gpu_backend",
        "engine_mode",
        "scale",
        "msaa",
        "widescreen",
        "texture_pack_active",
        "play_start_field",
        "play_end_field",
        "fields_run",
    ):
        if key not in base or type(actual.get(key)) is not type(base.get(key)) or actual.get(key) != base.get(key):
            add(
                "baseline_mismatch",
                "critical",
                f"{scene_id}: baseline mismatch on {key} (got {actual.get(key)!r}, baseline {base.get(key)!r})",
                actual.get(key),
                base.get(key),
                "exact match",
            )
            return alerts
    if "target_hz" in base and actual.get("target_hz") != base.get("target_hz"):
        add(
            "baseline_mismatch",
            "critical",
            f"{scene_id}: baseline mismatch on target_hz (got {actual.get('target_hz')!r}, baseline {base.get('target_hz')!r})",
            actual.get("target_hz"),
            base.get("target_hz"),
            "exact match",
        )
        return alerts

    # 1. Deterministic 1x and 4x pin hashes.
    base_pins = base.get("pin_hashes") or {}
    actual_pins = actual.get("pin_hashes") or {}
    for field_key, expected in sorted(base_pins.items()):
        if expected is not None and actual_pins.get(field_key) != expected:
            add(
                "pin_hash_mismatch",
                "critical",
                f"{scene_id}: 1x pin hash mismatch at field {field_key}",
                actual_pins.get(field_key),
                expected,
                "exact match",
            )
            break

    base_hd_pins = base.get("hd_pin_hashes") or {}
    actual_hd_pins = actual.get("hd_pin_hashes") or {}
    for field_key, expected in sorted(base_hd_pins.items()):
        if expected is not None and actual_hd_pins.get(field_key) != expected:
            add(
                "hd_pin_hash_mismatch",
                "high",
                f"{scene_id}: 4x HD pin hash mismatch at field {field_key}",
                actual_hd_pins.get(field_key),
                expected,
                "exact match",
            )
            break

    # 2. New 4x refusal reasons.
    base_refusals = set((base.get("refusal_reasons") or {}).keys())
    actual_refusals = set((actual.get("refusal_reasons") or {}).keys())
    new_refusals = sorted(actual_refusals - base_refusals)
    if new_refusals:
        add(
            "new_refusal_reason",
            "high",
            f"{scene_id}: new 4x refusal reason(s): {', '.join(new_refusals)}",
            new_refusals,
            sorted(base_refusals),
            "no new refusal reasons",
        )

    # 3. Shared metric comparisons (both HD/WS denominators, submission coverage,
    # worst-second cadence, effective CPU lane, native share, active audio, and emu ms).
    metric_thresholds = thresholds.to_metric_thresholds()
    target_hz = actual.get("target_hz")
    try:
        base_metrics = APM.compute_metrics(
            base, target_hz=target_hz, thresholds=metric_thresholds, is_baseline=True
        )
    except (ValueError, KeyError, TypeError) as exc:
        add("corrupt_report", "critical", f"{scene_id}: malformed baseline metrics: {exc}", None, None, None)
        return alerts

    rel_findings = APM.evaluate_relative_gates(
        actual,
        base_metrics,
        metric_thresholds,
        check_mean=False,
    )
    emitted_native = False
    for finding in rel_findings:
        kind = finding.kind
        if kind in ("native_share_drop", "non_idle_native_share_drop"):
            if emitted_native:
                continue
            emitted_native = True
            kind = "native_share_drop"
        if kind == "active_audio_underrun":
            a_audio = int(actual["audio_active_underrun_slots"])
            b_audio = int(base.get("audio_active_underrun_slots", 0))
            allowed = max(thresholds.max_active_audio_underruns, b_audio)
            if a_audio <= allowed:
                continue
            add(
                "active_audio_underrun",
                "high",
                f"{scene_id}: active audio underruns {a_audio} > allowed {allowed}",
                a_audio,
                b_audio,
                allowed,
            )
            continue
        add(
            kind,
            finding.severity,
            f"{scene_id}: {finding.message}",
            finding.measured,
            finding.baseline,
            finding.limit,
        )

    return alerts


def _classify_failure_kind(msg: str) -> str:
    low = msg.lower()
    if "submitted_presents=0" in low or "zero submitted presents" in low or "submission_coverage" in low:
        return "submission_coverage_low"
    if "worst_second_fps" in low:
        return "worst_second_fps_below_target"
    if (
        "cpu lane mismatch" in low
        or "inconsistent execution_lane" in low
        or "engine_mode mismatch" in low
        or "dynamic mode reported non-zero native instructions" in low
        or "native_by_origin conservation mismatch" in low
    ):
        return "cpu_lane_mismatch"
    if "audio_active_underrun" in low:
        return "active_audio_underrun"
    if "audio_enabled" in low or "audio_callbacks" in low or "audio_observation_drops" in low or "unobserved audio" in low:
        return "audio_failure"
    if (
        "disturbed" in low
        or "occluded" in low
        or "unfocused" in low
        or "window_visible" in low
        or "host is busy" in low
        or "loadavg" in low
    ):
        return "disturbed_host"
    if "zero native" in low or "native mode reported zero" in low:
        return "native_share_drop"
    if (
        "missing required keys" in low
        or "malformed" in low
        or "unexpected report schema" in low
        or "incompatible metrics_" in low
        or "mismatch" in low
        or "non-integer" in low
        or "out of range" in low
        or "conservation" in low
    ):
        return "corrupt_report"
    return "play_failure"


def _extract_summary_reports_and_errors(
    summary: Mapping[str, Any],
    panel_ids: set[str],
) -> tuple[dict[str, Any], str, list[tuple[str, str, str]]]:
    """Validate summary status + every scene entry status/failures; never discard failures."""
    raw_reports: dict[str, Any] = {}
    errors: list[tuple[str, str, str]] = []
    raw_status = summary.get("status")
    run_status = raw_status if isinstance(raw_status, str) else ""
    raw_top_failures = summary.get("failures")
    if raw_top_failures is not None and not isinstance(raw_top_failures, list):
        errors.append(("__panel__", "corrupt_report", "summary has malformed `failures` field"))
        top_failures: list[str] = []
    else:
        top_failures = [str(x) for x in (raw_top_failures or [])]

    if raw_status == "disturbed_host":
        errors.append(("__panel__", "disturbed_host", f"summary status is disturbed_host ({summary.get('host_check')})"))
    elif raw_status != "pass":
        detail = ""
        if top_failures:
            detail = ": " + "; ".join(top_failures[:4])
        errors.append(
            ("__panel__", "play_failure", f"summary status is {raw_status!r} (expected 'pass'){detail}")
        )
    elif top_failures:
        detail = "; ".join(top_failures[:4])
        errors.append(
            (
                "__panel__",
                "corrupt_report",
                f"contradictory summary: status is 'pass' with {len(top_failures)} failure(s): {detail}",
            )
        )
        for msg in top_failures:
            if msg.strip():
                errors.append(("__panel__", _classify_failure_kind(msg), f"summary failure: {msg}"))

    entries = summary.get("scenes")
    if not isinstance(entries, list):
        errors.append(("__panel__", "corrupt_report", "summary `scenes` is not a list"))
        return raw_reports, run_status, errors

    seen: set[str] = set()
    for entry in entries:
        if not isinstance(entry, dict) or not isinstance(entry.get("id"), str) or not entry["id"].strip():
            errors.append(("__panel__", "corrupt_report", "malformed scene entry in summary"))
            continue
        sid = entry["id"]
        if sid in seen:
            errors.append((sid, "corrupt_report", f"{sid}: duplicate scene entry in summary"))
            continue
        seen.add(sid)

        if sid not in panel_ids:
            errors.append((sid, "corrupt_report", f"{sid}: unexpected scene not in panel manifest"))

        entry_status = entry.get("status")
        raw_entry_failures = entry.get("failures")
        if raw_entry_failures is not None and not isinstance(raw_entry_failures, list):
            errors.append((sid, "corrupt_report", f"{sid}: malformed `failures` field in summary entry"))
            entry_failures: list[str] = []
        else:
            entry_failures = [str(f) for f in (raw_entry_failures or [])]

        if entry_status == "pass" and entry_failures:
            detail = "; ".join(entry_failures[:4])
            errors.append(
                (
                    sid,
                    "corrupt_report",
                    f"{sid}: contradictory scene entry: status is 'pass' with {len(entry_failures)} failure(s): {detail}",
                )
            )
            for msg in entry_failures:
                if msg.strip():
                    errors.append((sid, _classify_failure_kind(msg), f"{sid}: {msg}"))
        elif entry_status != "pass":
            if entry_failures:
                for msg in entry_failures:
                    errors.append((sid, _classify_failure_kind(msg), f"{sid}: {msg}"))
            else:
                errors.append((sid, "play_failure", f"{sid}: scene status is {entry_status!r} (expected 'pass')"))

        rep = entry.get("report")
        if rep is not None:
            raw_reports[sid] = rep
        elif entry_status == "pass" and not entry_failures:
            errors.append((sid, "missing_report", f"{sid}: summary entry missing play report (status={entry_status!r})"))

    return raw_reports, run_status, errors


def _load_saved_inputs(
    scenes: Sequence[Any],
    *,
    summary_path: Path | None = None,
    reports_dir: Path | None = None,
) -> tuple[dict[str, Any], str | None, datetime | None, list[tuple[str, str, str]]]:
    """Load saved per-scene reports from either a check-app-play summary or a reports directory.

    Returns `(raw_reports_by_scene_id, run_status, generated_at_dt, load_errors)` where
    `load_errors` is `[(scene_id, alert_kind, message), ...]`.
    """
    panel_ids = {scene.scene_id for scene in scenes}
    raw_reports: dict[str, Any] = {}
    load_errors: list[tuple[str, str, str]] = []
    run_status: str | None = None
    generated_at: datetime | None = None

    if summary_path is not None:
        if not summary_path.is_file():
            return {}, "missing", None, [("__panel__", "missing_report", f"missing summary file: {summary_path.name}")]
        try:
            summary = _strict_json_loads(summary_path.read_text(encoding="utf-8"))
        except Exception as exc:
            return {}, "corrupt", None, [("__panel__", "corrupt_report", f"unreadable summary JSON: {exc}")]
        if not isinstance(summary, dict) or summary.get("schema") != CAP.SUMMARY_SCHEMA_V1:
            return {}, "corrupt", None, [
                ("__panel__", "corrupt_report", f"unexpected summary schema {summary.get('schema') if isinstance(summary, dict) else type(summary).__name__!r}")
            ]
        if "generated_at" in summary:
            try:
                generated_at = parse_utc_timestamp(summary["generated_at"])
            except ValueError as exc:
                load_errors.append(("__panel__", "corrupt_report", str(exc)))
        else:
            generated_at = datetime.fromtimestamp(summary_path.stat().st_mtime, tz=timezone.utc)
        raw_reports, run_status, summary_errors = _extract_summary_reports_and_errors(summary, panel_ids)
        load_errors.extend(summary_errors)
        return raw_reports, run_status, generated_at, load_errors

    assert reports_dir is not None
    if not reports_dir.is_dir():
        return {}, "missing", None, [("__panel__", "missing_report", f"missing reports directory: {reports_dir.name}")]
    mtimes: list[float] = []
    for scene in scenes:
        rpath = reports_dir / f"{scene.scene_id}.report.json"
        if not rpath.is_file():
            continue
        mtimes.append(rpath.stat().st_mtime)
        try:
            raw_reports[scene.scene_id] = _strict_json_loads(rpath.read_text(encoding="utf-8"))
        except Exception as exc:
            load_errors.append((scene.scene_id, "corrupt_report", f"{scene.scene_id}: corrupt JSON report: {exc}"))
    for extra_path in sorted(reports_dir.glob("*.report.json")):
        extra_sid = extra_path.name.removesuffix(".report.json")
        if extra_sid not in panel_ids:
            load_errors.append(
                (extra_sid, "corrupt_report", f"{extra_sid}: unexpected report file {extra_path.name} not in panel manifest")
            )
    if mtimes:
        generated_at = datetime.fromtimestamp(min(mtimes), tz=timezone.utc)
    return raw_reports, "reports_dir", generated_at, load_errors


def evaluate_panel(
    *,
    scenes: Sequence[Any],
    state_dir: Path,
    baseline_path: Path,
    thresholds: AlertThresholds,
    raw_reports: Mapping[str, Any] | None = None,
    summary_path: Path | None = None,
    reports_dir: Path | None = None,
    generated_at: datetime | None = None,
    load_errors: Sequence[tuple[str, str, str]] = (),
    expected_count: int | None = None,
    expected_engine_sha: str | None = None,
    require_clean: bool = True,
    allow_no_audio: bool = False,
    write_baseline_mode: bool = False,
    run_id: str | None = None,
    now_dt: datetime | None = None,
) -> tuple[int, dict[str, Any]]:
    """Validate reports, append history, compare against baseline, and persist deduped alerts.

    Returns `(exit_code, result_dict)` where exit_code is `0` on clean pass and `1` on any alert.
    """
    now = now_dt or utc_now()
    recorded_at = format_utc(now)
    state_dir = _private_dir(state_dir)

    all_load_errors = list(load_errors)
    if raw_reports is None:
        raw_reports, _status, loaded_ts, file_errors = _load_saved_inputs(
            scenes, summary_path=summary_path, reports_dir=reports_dir
        )
        all_load_errors.extend(file_errors)
        if generated_at is None:
            generated_at = loaded_ts

    # Determine dominant engine_sha from valid reports for run/alert identity.
    observed_shas = sorted({
        str(rep.get("engine_sha"))
        for rep in raw_reports.values()
        if isinstance(rep, Mapping) and isinstance(rep.get("engine_sha"), str) and rep.get("engine_sha")
    })
    engine_sha = expected_engine_sha or (observed_shas[0] if len(observed_shas) == 1 else (observed_shas[0] if observed_shas else None))
    effective_run_id = run_id or f"{now.strftime('%Y%m%dT%H%M%SZ')}-{(engine_sha or 'unknown')[:12]}"

    alerts: list[dict[str, Any]] = []
    seen_alert_sigs: set[tuple[str, str, str]] = set()
    games_record: dict[str, dict[str, Any]] = {}
    panel_ids = {scene.scene_id for scene in scenes}

    def push_alert(scene_id: str, kind: str, severity: str, summary: str, measured=None, baseline=None, limit=None) -> None:
        sig = (scene_id, kind, summary)
        if sig in seen_alert_sigs:
            return
        seen_alert_sigs.add(sig)
        alerts.append(
            make_alert(
                run_id=effective_run_id,
                recorded_at=recorded_at,
                engine_sha=engine_sha,
                scene_id=scene_id,
                kind=kind,
                severity=severity,
                summary=summary,
                measured=measured,
                baseline=baseline,
                limit=limit,
            )
        )

    for sid, kind, msg in all_load_errors:
        push_alert(sid, kind, "critical", msg)

    for extra_sid in sorted(set(raw_reports) - panel_ids):
        if not any(err_sid == extra_sid and err_kind == "corrupt_report" for err_sid, err_kind, _ in all_load_errors):
            push_alert(
                extra_sid,
                "corrupt_report",
                "critical",
                f"{extra_sid}: unexpected scene report not in panel manifest",
                extra_sid,
                sorted(panel_ids),
                "panel scenes only",
            )

    if expected_count is not None and len(scenes) < expected_count:
        push_alert(
            "__panel__",
            "incomplete_panel",
            "critical",
            f"panel defines {len(scenes)} scene(s), fewer than required {expected_count}",
            len(scenes),
            expected_count,
            expected_count,
        )

    if len(observed_shas) > 1:
        push_alert(
            "__panel__",
            "corrupt_report",
            "critical",
            f"mixed engine_sha values across panel reports: {', '.join(s[:12] for s in observed_shas)}",
            observed_shas,
            engine_sha,
            "single engine_sha per run",
        )

    # Freshness check ("unknown is never a pass": missing, future, or stale timestamp alerts!).
    stale_hours: float | None = None
    if generated_at is None:
        push_alert(
            "__panel__",
            "stale_run",
            "critical",
            "run timestamp unavailable; cannot verify freshness",
            None,
            None,
            thresholds.max_age_hours,
        )
    else:
        age_secs = (now - generated_at).total_seconds()
        stale_hours = round(age_secs / 3600.0, 3)
        if age_secs < -MAX_FUTURE_SKEW_SECS:
            push_alert(
                "__panel__",
                "stale_run",
                "critical",
                f"nightly run timestamp is in the future ({-age_secs:.1f}s ahead > skew allowance {MAX_FUTURE_SKEW_SECS:.0f}s)",
                stale_hours,
                None,
                f">= -{MAX_FUTURE_SKEW_SECS:.0f}s",
            )
        elif age_secs > thresholds.max_age_hours * 3600.0:
            push_alert(
                "__panel__",
                "stale_run",
                "critical",
                f"nightly run is stale ({stale_hours:.2f}h old > limit {thresholds.max_age_hours:.1f}h)",
                stale_hours,
                None,
                thresholds.max_age_hours,
            )

    cap_thresholds = CAP.Thresholds()
    present_valid = 0
    for scene in scenes:
        sid = scene.scene_id
        scene_load_errors = [msg for err_sid, _, msg in all_load_errors if err_sid == sid]
        if sid not in raw_reports:
            if not scene_load_errors:
                push_alert(sid, "missing_report", "critical", f"{sid}: missing play report")
            games_record[sid] = {
                "play_ok": False,
                "outcome": "missing",
                "validation_errors": scene_load_errors or ["missing play report"],
            }
            continue

        rep = raw_reports[sid]
        scene_thresholds = cap_thresholds.with_overrides(scene.thresholds)
        val_errors = CAP.validate_report(
            rep,
            scene,
            scene_thresholds,
            require_clean=require_clean,
            allow_no_audio=allow_no_audio,
            expected_engine_sha=expected_engine_sha,
        )
        if val_errors:
            games_record[sid] = {
                "play_ok": False,
                "outcome": rep.get("outcome") if isinstance(rep, Mapping) else "corrupt",
                "validation_errors": scene_load_errors + val_errors,
            }
            for msg in val_errors:
                push_alert(sid, _classify_failure_kind(msg), "critical", f"{sid}: {msg}")
            continue

        scene_alert_thresholds = thresholds.with_scene_overrides(scene.thresholds)
        try:
            metrics = extract_game_metrics(
                rep, target_hz=scene.target_hz, thresholds=scene_alert_thresholds
            )
        except (ValueError, KeyError, TypeError) as exc:
            msg = f"malformed report metrics: {exc}"
            games_record[sid] = {
                "play_ok": False,
                "outcome": "corrupt",
                "validation_errors": scene_load_errors + [msg],
            }
            push_alert(sid, "corrupt_report", "critical", f"{sid}: {msg}")
            continue
        counted_valid = not scene_load_errors
        if scene_load_errors:
            metrics["play_ok"] = False
            metrics["validation_errors"] = list(scene_load_errors)
        else:
            present_valid += 1

        # Unconditional absolute product gates (even without baseline):
        # submission coverage, regional worst-second cadence, <= 16.67ms/20ms budget,
        # effective CPU lane consistency, and active audio underrun ceiling.
        abs_findings = APM.evaluate_absolute_gates(
            metrics, scene_alert_thresholds.to_metric_thresholds()
        )
        if abs_findings:
            if counted_valid:
                present_valid -= 1
                counted_valid = False
            metrics["play_ok"] = False
            metrics["validation_errors"] = list(metrics["validation_errors"]) + [
                f.message for f in abs_findings
            ]
            for finding in abs_findings:
                push_alert(
                    sid,
                    finding.kind,
                    finding.severity,
                    f"{sid}: {finding.message}",
                    finding.measured,
                    finding.baseline,
                    finding.limit,
                )
        games_record[sid] = metrics

    # Compare against baseline (unless bootstrapping/updating baseline).
    baseline_data: dict[str, Any] | None = None
    if write_baseline_mode:
        if not alerts and present_valid == len(scenes):
            baseline_data = write_baseline(
                state_dir,
                baseline_path,
                engine_sha=engine_sha,
                recorded_at=recorded_at,
                run_id=effective_run_id,
                games=games_record,
            )
    else:
        try:
            baseline_data = load_baseline(baseline_path)
        except FileNotFoundError:
            push_alert(
                "__panel__",
                "missing_baseline",
                "critical",
                "missing known-good baseline (run with --write-baseline on a clean verified run first)",
                None,
                None,
                "present baseline",
            )
        except Exception as exc:
            push_alert(
                "__panel__",
                "corrupt_report",
                "critical",
                f"corrupt baseline JSON: {exc}",
            )

    if baseline_data is not None and not write_baseline_mode:
        base_games = baseline_data["games"]
        for missing_sid in sorted(set(base_games) - panel_ids):
            push_alert(
                missing_sid,
                "incomplete_panel",
                "critical",
                f"{missing_sid}: present in known-good baseline ({len(base_games)} games) "
                f"but missing from evaluated panel ({len(scenes)} games)",
                len(scenes),
                len(base_games),
                len(base_games),
            )
        for scene in scenes:
            sid = scene.scene_id
            actual = games_record.get(sid)
            if not actual or not actual.get("play_ok") and actual.get("outcome") in ("missing", "corrupt"):
                continue
            if "emulation_ms_p50" not in actual:
                continue
            base_entry = base_games.get(sid)
            if base_entry is None:
                push_alert(
                    sid,
                    "missing_baseline",
                    "critical",
                    f"{sid}: absent from known-good baseline",
                )
                continue
            comp_alerts = _compare_game_metrics(
                run_id=effective_run_id,
                recorded_at=recorded_at,
                engine_sha=engine_sha,
                scene_id=sid,
                actual=actual,
                base=base_entry,
                thresholds=thresholds.with_scene_overrides(scene.thresholds),
            )
            # Deduplicate active_audio_underrun already emitted unconditionally above.
            existing_keys = {a["alert_key"] for a in alerts}
            for item in comp_alerts:
                if item["alert_key"] not in existing_keys:
                    alerts.append(item)
                    existing_keys.add(item["alert_key"])

    panel_scenes_expected = expected_count if expected_count is not None else len(scenes)
    if baseline_data is not None and not write_baseline_mode:
        panel_scenes_expected = max(panel_scenes_expected, len(baseline_data["games"]))

    # Append-only history record (always recorded so gaps/failures stay visible).
    history_entry = {
        "schema": HISTORY_SCHEMA_V1,
        "run_id": effective_run_id,
        "recorded_at": recorded_at,
        "generated_at": format_utc(generated_at) if generated_at is not None else None,
        "stale_hours": stale_hours,
        "engine_sha": engine_sha,
        "panel_scenes_expected": panel_scenes_expected,
        "panel_scenes_present": present_valid,
        "status": "pass" if not alerts else "alert",
        "alert_count": len(alerts),
        "games": games_record,
    }
    _append_jsonl(state_dir / "history.jsonl", history_entry)

    emitted_new = persist_alerts(state_dir, alerts) if alerts else 0
    result = {
        "schema": ALERT_SCHEMA_V1,
        "run_id": effective_run_id,
        "recorded_at": recorded_at,
        "generated_at": history_entry["generated_at"],
        "stale_hours": stale_hours,
        "engine_sha": engine_sha,
        "status": history_entry["status"],
        "panel_scenes_expected": history_entry["panel_scenes_expected"],
        "panel_scenes_present": present_valid,
        "alert_count": len(alerts),
        "emitted_new_alerts": emitted_new,
        "alerts": alerts,
        "games": games_record,
    }
    run_dir = _private_dir(state_dir / "runs" / effective_run_id)
    _atomic_write_json(run_dir / "alert.json", result)
    return (0 if not alerts else 1), result


def check_freshness(
    *,
    state_dir: Path,
    baseline_path: Path | None = None,
    max_age_hours: float = 36.0,
    expected_count: int | None = None,
    expected_engine_mode: str | None = None,
    now_dt: datetime | None = None,
) -> tuple[int, dict[str, Any]]:
    """Verify the latest history entry is present, fresh, complete against baseline, lane-consistent, and passing."""
    _validate_positive_finite("max_age_hours", max_age_hours)
    if expected_count is not None and (type(expected_count) is not int or expected_count <= 0):
        raise ValueError(f"expected_count must be a positive int, got {expected_count!r}")
    if expected_engine_mode is not None and expected_engine_mode not in CAP.VALID_ENGINE_MODES:
        raise ValueError(
            f"expected_engine_mode must be 'dynamic' or 'native', got {expected_engine_mode!r}"
        )
    now = now_dt or utc_now()
    recorded_at = format_utc(now)
    state_dir = _private_dir(state_dir)
    resolved_baseline = baseline_path if baseline_path is not None else (state_dir / "baseline.json")
    history_path = state_dir / "history.jsonl"
    alerts: list[dict[str, Any]] = []
    latest: dict[str, Any] | None = None

    if not history_path.is_file():
        alerts.append(
            make_alert(
                run_id=f"freshness-{now.strftime('%Y%m%d')}",
                recorded_at=recorded_at,
                engine_sha=None,
                scene_id="__panel__",
                kind="missing_report",
                severity="critical",
                summary="nightly-20 history.jsonl is missing; no completed nightly run recorded",
            )
        )
    else:
        lines = [line for line in history_path.read_text(encoding="utf-8").splitlines() if line.strip()]
        if not lines:
            alerts.append(
                make_alert(
                    run_id=f"freshness-{now.strftime('%Y%m%d')}",
                    recorded_at=recorded_at,
                    engine_sha=None,
                    scene_id="__panel__",
                    kind="missing_report",
                    severity="critical",
                    summary="nightly-20 history.jsonl is empty",
                )
            )
        else:
            try:
                parsed = _strict_json_loads(lines[-1])
                if not isinstance(parsed, dict) or parsed.get("schema") != HISTORY_SCHEMA_V1:
                    raise ValueError("unexpected history schema")
                latest = parsed
            except Exception as exc:
                alerts.append(
                    make_alert(
                        run_id=f"freshness-{now.strftime('%Y%m%d')}",
                        recorded_at=recorded_at,
                        engine_sha=None,
                        scene_id="__panel__",
                        kind="corrupt_report",
                        severity="critical",
                        summary=f"corrupt latest history entry: {exc}",
                    )
                )

    stale_hours: float | None = None
    expected_out = expected_count or 0
    present_out = 0
    if latest is not None:
        rid = str(latest.get("run_id") or f"freshness-{now.strftime('%Y%m%d')}")
        sha = latest.get("engine_sha")
        ts_raw = latest.get("generated_at") or latest.get("recorded_at")
        try:
            ts = parse_utc_timestamp(ts_raw)
            age_secs = (now - ts).total_seconds()
            stale_hours = round(age_secs / 3600.0, 3)
            if age_secs < -MAX_FUTURE_SKEW_SECS:
                alerts.append(
                    make_alert(
                        run_id=rid,
                        recorded_at=recorded_at,
                        engine_sha=sha,
                        scene_id="__panel__",
                        kind="stale_run",
                        severity="critical",
                        summary=(
                            f"latest nightly-20 run {rid} timestamp is in the future "
                            f"({-age_secs:.1f}s ahead > skew allowance {MAX_FUTURE_SKEW_SECS:.0f}s)"
                        ),
                        measured=stale_hours,
                        limit=f">= -{MAX_FUTURE_SKEW_SECS:.0f}s",
                    )
                )
            elif age_secs > max_age_hours * 3600.0:
                alerts.append(
                    make_alert(
                        run_id=rid,
                        recorded_at=recorded_at,
                        engine_sha=sha,
                        scene_id="__panel__",
                        kind="stale_run",
                        severity="critical",
                        summary=f"latest nightly-20 run {rid} is stale ({stale_hours:.2f}h > {max_age_hours:.1f}h)",
                        measured=stale_hours,
                        limit=max_age_hours,
                    )
                )
        except ValueError as exc:
            alerts.append(
                make_alert(
                    run_id=rid,
                    recorded_at=recorded_at,
                    engine_sha=sha,
                    scene_id="__panel__",
                    kind="stale_run",
                    severity="critical",
                    summary=f"latest nightly-20 run {rid} has invalid timestamp: {exc}",
                )
            )

        latest_games = latest.get("games")
        if not isinstance(latest_games, dict):
            alerts.append(
                make_alert(
                    run_id=rid,
                    recorded_at=recorded_at,
                    engine_sha=sha,
                    scene_id="__panel__",
                    kind="corrupt_report",
                    severity="critical",
                    summary=f"latest nightly-20 run {rid} missing valid `games` map",
                )
            )
            latest_games = {}

        base_data: dict[str, Any] | None = None
        base_game_ids: set[str] | None = None
        try:
            base_data = load_baseline(resolved_baseline)
            base_game_ids = set(base_data["games"])
        except FileNotFoundError:
            alerts.append(
                make_alert(
                    run_id=rid,
                    recorded_at=recorded_at,
                    engine_sha=sha,
                    scene_id="__panel__",
                    kind="missing_baseline",
                    severity="critical",
                    summary="missing known-good baseline for nightly-20 freshness check",
                )
            )
        except Exception as exc:
            alerts.append(
                make_alert(
                    run_id=rid,
                    recorded_at=recorded_at,
                    engine_sha=sha,
                    scene_id="__panel__",
                    kind="corrupt_report",
                    severity="critical",
                    summary=f"corrupt baseline JSON during freshness check: {exc}",
                )
            )

        if base_data is not None and base_game_ids is not None:
            base_games = base_data["games"]
            if expected_engine_mode is not None:
                for sid in sorted(base_game_ids):
                    base_entry = base_games[sid]
                    base_lane, _ = APM.resolve_effective_cpu_lane(base_entry)
                    if base_entry.get("engine_mode") != expected_engine_mode or base_lane != expected_engine_mode:
                        alerts.append(
                            make_alert(
                                run_id=rid,
                                recorded_at=recorded_at,
                                engine_sha=sha,
                                scene_id=sid,
                                kind="baseline_mismatch",
                                severity="critical",
                                summary=(
                                    f"{sid}: baseline lane/mode ({base_lane}/{base_entry.get('engine_mode')!r}) "
                                    f"!= expected {expected_engine_mode!r}"
                                ),
                                measured=base_lane,
                                baseline=expected_engine_mode,
                                limit=expected_engine_mode,
                            )
                        )
            for missing_sid in sorted(base_game_ids - set(latest_games)):
                alerts.append(
                    make_alert(
                        run_id=rid,
                        recorded_at=recorded_at,
                        engine_sha=sha,
                        scene_id=missing_sid,
                        kind="incomplete_panel",
                        severity="critical",
                        summary=(
                            f"{missing_sid}: missing from latest nightly-20 history entry "
                            f"(baseline expects {len(base_game_ids)} games)"
                        ),
                        measured=len(latest_games),
                        baseline=len(base_game_ids),
                        limit=len(base_game_ids),
                    )
                )
            for extra_sid in sorted(set(latest_games) - base_game_ids):
                alerts.append(
                    make_alert(
                        run_id=rid,
                        recorded_at=recorded_at,
                        engine_sha=sha,
                        scene_id=extra_sid,
                        kind="corrupt_report",
                        severity="critical",
                        summary=f"{extra_sid}: unexpected game in latest nightly-20 history entry not in baseline",
                    )
                )
            for sid in sorted(base_game_ids & set(latest_games)):
                entry = latest_games[sid]
                if not isinstance(entry, dict) or entry.get("play_ok") is not True:
                    alerts.append(
                        make_alert(
                            run_id=rid,
                            recorded_at=recorded_at,
                            engine_sha=sha,
                            scene_id=sid,
                            kind="play_failure",
                            severity="critical",
                            summary=f"{sid}: latest nightly-20 history entry did not pass play_ok",
                        )
                    )
                    continue
                entry_lane, lane_errs = APM.resolve_effective_cpu_lane(entry)
                for share_key in ("play_native_share", "non_idle_native_share"):
                    if share_key not in entry:
                        lane_errs.append(f"cpu lane mismatch: missing {share_key}")
                base_entry = base_games[sid]
                base_lane, _ = APM.resolve_effective_cpu_lane(base_entry)
                if (
                    lane_errs
                    or ("cpu_lane_consistent" in entry and entry["cpu_lane_consistent"] is not True)
                    or ("effective_cpu_lane" in entry and entry["effective_cpu_lane"] != entry_lane)
                ):
                    detail = "; ".join(lane_errs) if lane_errs else f"effective_cpu_lane={entry.get('effective_cpu_lane')!r} != {entry_lane!r}"
                    alerts.append(
                        make_alert(
                            run_id=rid,
                            recorded_at=recorded_at,
                            engine_sha=sha,
                            scene_id=sid,
                            kind="cpu_lane_mismatch",
                            severity="critical",
                            summary=f"{sid}: latest nightly-20 history entry has inconsistent CPU lane ({detail})",
                            measured=entry_lane,
                            baseline=base_lane,
                            limit="consistent engine_mode/execution_lane/instructions",
                        )
                    )
                elif entry.get("engine_mode") != base_entry.get("engine_mode") or entry_lane != base_lane:
                    alerts.append(
                        make_alert(
                            run_id=rid,
                            recorded_at=recorded_at,
                            engine_sha=sha,
                            scene_id=sid,
                            kind="cpu_lane_mismatch",
                            severity="critical",
                            summary=(
                                f"{sid}: latest nightly-20 history lane/mode ({entry_lane}/{entry.get('engine_mode')!r}) "
                                f"mismatches baseline ({base_lane}/{base_entry.get('engine_mode')!r})"
                            ),
                            measured=entry_lane,
                            baseline=base_lane,
                            limit=base_lane,
                        )
                    )
                elif expected_engine_mode is not None and (
                    entry.get("engine_mode") != expected_engine_mode or entry_lane != expected_engine_mode
                ):
                    alerts.append(
                        make_alert(
                            run_id=rid,
                            recorded_at=recorded_at,
                            engine_sha=sha,
                            scene_id=sid,
                            kind="cpu_lane_mismatch",
                            severity="critical",
                            summary=(
                                f"{sid}: latest nightly-20 history lane/mode ({entry_lane}/{entry.get('engine_mode')!r}) "
                                f"!= expected {expected_engine_mode!r}"
                            ),
                            measured=entry_lane,
                            baseline=expected_engine_mode,
                            limit=expected_engine_mode,
                        )
                    )
        elif expected_engine_mode is not None:
            for sid, entry in sorted(latest_games.items()):
                if not isinstance(entry, dict):
                    continue
                entry_lane, lane_errs = APM.resolve_effective_cpu_lane(entry)
                if lane_errs or entry.get("engine_mode") != expected_engine_mode or entry_lane != expected_engine_mode:
                    alerts.append(
                        make_alert(
                            run_id=rid,
                            recorded_at=recorded_at,
                            engine_sha=sha,
                            scene_id=sid,
                            kind="cpu_lane_mismatch",
                            severity="critical",
                            summary=(
                                f"{sid}: latest nightly-20 history lane/mode ({entry_lane}/{entry.get('engine_mode')!r}) "
                                f"!= expected {expected_engine_mode!r}"
                            ),
                            measured=entry_lane,
                            baseline=expected_engine_mode,
                            limit=expected_engine_mode,
                        )
                    )

        raw_expected = latest.get("panel_scenes_expected")
        raw_present = latest.get("panel_scenes_present")
        recorded_expected = raw_expected if _is_strict_nonneg_int(raw_expected) else 0
        recorded_present = raw_present if _is_strict_nonneg_int(raw_present) else 0
        passing_games = sum(
            1 for v in latest_games.values() if isinstance(v, dict) and v.get("play_ok") is True
        )
        expected_out = max(
            expected_count or 0,
            recorded_expected,
            len(base_game_ids) if base_game_ids is not None else 0,
        )
        present_out = min(recorded_present, passing_games)
        if expected_out <= 0 or present_out < expected_out:
            alerts.append(
                make_alert(
                    run_id=rid,
                    recorded_at=recorded_at,
                    engine_sha=sha,
                    scene_id="__panel__",
                    kind="incomplete_panel",
                    severity="critical",
                    summary=f"latest nightly-20 run {rid} incomplete ({present_out}/{expected_out} valid scenes)",
                    measured=present_out,
                    baseline=expected_out,
                    limit=expected_out,
                )
            )
        if latest.get("status") != "pass":
            alerts.append(
                make_alert(
                    run_id=rid,
                    recorded_at=recorded_at,
                    engine_sha=sha,
                    scene_id="__panel__",
                    kind="play_failure",
                    severity="critical",
                    summary=f"latest nightly-20 run {rid} did not pass (status={latest.get('status')!r}, alerts={latest.get('alert_count')})",
                    measured=latest.get("status"),
                    baseline="pass",
                )
            )
        elif not _is_strict_nonneg_int(latest.get("alert_count")) or latest.get("alert_count", 0) > 0:
            alerts.append(
                make_alert(
                    run_id=rid,
                    recorded_at=recorded_at,
                    engine_sha=sha,
                    scene_id="__panel__",
                    kind="corrupt_report",
                    severity="critical",
                    summary=(
                        f"latest nightly-20 run {rid} has contradictory status='pass' "
                        f"with alert_count={latest.get('alert_count')!r}"
                    ),
                    measured=latest.get("alert_count"),
                    baseline=0,
                )
            )

    emitted_new = persist_alerts(state_dir, alerts) if alerts else 0
    result = {
        "schema": ALERT_SCHEMA_V1,
        "run_id": latest["run_id"] if latest else f"freshness-{now.strftime('%Y%m%d')}",
        "recorded_at": recorded_at,
        "generated_at": latest.get("generated_at") if latest else None,
        "stale_hours": stale_hours,
        "engine_sha": latest.get("engine_sha") if latest else None,
        "status": "pass" if not alerts else "alert",
        "panel_scenes_expected": expected_out,
        "panel_scenes_present": present_out,
        "alert_count": len(alerts),
        "emitted_new_alerts": emitted_new,
        "alerts": alerts,
        "games": latest.get("games", {}) if latest else {},
    }
    return (0 if not alerts else 1), result


def format_summary_markdown(result: Mapping[str, Any]) -> str:
    sha = str(result.get("engine_sha") or "unknown")[:12]
    lines = [
        f"### Nightly 20-Game Card: {str(result['status']).upper()} (`{result['run_id']}` @ `{sha}`)",
        "",
        f"- Valid scenes: {result['panel_scenes_present']}/{result['panel_scenes_expected']}",
        f"- Alerts: {result['alert_count']} (new persisted: {result['emitted_new_alerts']})",
    ]
    if result.get("stale_hours") is not None:
        lines.append(f"- Run age: {result['stale_hours']:.2f}h")
    games = result.get("games") or {}
    if games:
        lines.extend([
            "",
            "| Scene | Play | Lane | Native % (diag) | Submits % | HD/field (HD/sub) | Wide/field (Wide/sub) | Worst FPS | Active Audio Underruns | Emu p50 / p95 (ms) | Budget Verdict |",
            "|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|",
        ])
        for sid, g in sorted(games.items()):
            if "emulation_ms_p50" not in g:
                lines.append(f"| `{sid}` | FAIL ({g.get('outcome', 'invalid')}) | - | - | - | - | - | - | - | - | FAIL |")
            else:
                play = "PASS" if g.get("play_ok") else "FAIL"
                lane = str(g.get("effective_cpu_lane") or g.get("engine_mode") or "unknown")
                raw_nat = g.get("play_native_share")
                nat_str = f"{100.0 * float(raw_nat):.1f}%" if _is_finite(raw_nat) else "-"
                sub_pct = float(g.get("submission_coverage_pct", 100.0)) if _is_finite(g.get("submission_coverage_pct", 100.0)) else 0.0
                hd_pf_raw = g.get("hd_per_field_pct", g.get("hd_pct"))
                hd_ps_raw = g.get("hd_per_submission_pct", g.get("hd_pct"))
                ws_pf_raw = g.get("ws_per_field_pct", g.get("ws_pct"))
                ws_ps_raw = g.get("ws_per_submission_pct", g.get("ws_pct"))
                hd_pf = float(hd_pf_raw) if _is_finite(hd_pf_raw) else 0.0
                hd_ps = float(hd_ps_raw) if _is_finite(hd_ps_raw) else 0.0
                ws_pf = float(ws_pf_raw) if _is_finite(ws_pf_raw) else 0.0
                ws_ps = float(ws_ps_raw) if _is_finite(ws_ps_raw) else 0.0
                wfps = float(g.get("wall_ms_worst_second_fps", 0.0)) if _is_finite(g.get("wall_ms_worst_second_fps", 0.0)) else 0.0
                budget_ms = float(g.get("field_budget_ms", APM.PRODUCT_BUDGET_60HZ_MS)) if _is_finite(g.get("field_budget_ms", APM.PRODUCT_BUDGET_60HZ_MS)) else APM.PRODUCT_BUDGET_60HZ_MS
                verdict = str(g.get("product_verdict", "pass")).upper()
                emu_p50 = float(g["emulation_ms_p50"]) if _is_finite(g.get("emulation_ms_p50")) else 0.0
                emu_p95 = float(g["emulation_ms_p95"]) if _is_finite(g.get("emulation_ms_p95")) else 0.0
                audio_u = int(g["audio_active_underrun_slots"]) if _is_strict_nonneg_int(g.get("audio_active_underrun_slots")) else -1
                lines.append(
                    f"| `{sid}` | {play} | `{lane}` | {nat_str} | {sub_pct:.1f}% | "
                    f"{hd_pf:.1f}% ({hd_ps:.1f}%) | {ws_pf:.1f}% ({ws_ps:.1f}%) | "
                    f"{wfps:.2f} | {audio_u} | "
                    f"{emu_p50:.2f} / {emu_p95:.2f} | "
                    f"{verdict} (<={budget_ms:.2f}ms) |"
                )
    if result.get("alerts"):
        lines.extend(["", "#### Alerts", ""])
        for a in result["alerts"]:
            lines.append(f"- `[{a['severity'].upper()}]` `{a['scene_id']}` `{a['kind']}`: {a['summary']}")
    return "\n".join(lines)


def run_self_test() -> int:
    import unittest

    test_path = Path(__file__).with_name("test-nightly-20-card.py")
    spec = importlib.util.spec_from_file_location("fn64_test_nightly_20_card", test_path)
    if spec is None or spec.loader is None:
        print(f"nightly-20: missing test module {test_path}", file=sys.stderr)
        return 2
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    suite = unittest.defaultTestLoader.loadTestsFromModule(mod)
    res = unittest.TextTestRunner(verbosity=1).run(suite)
    return 0 if res.wasSuccessful() else 1


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--self-test", action="store_true", help="run planted-regression self-test suite")
    p.add_argument("--check-freshness", action="store_true", help="verify latest history entry is fresh, complete, and passing")
    p.add_argument("--scenes", type=Path, help="private scene manifest (`fn64.app-play-scenes.v1` or `fn64.flagship.v1`)")
    p.add_argument("--bin", type=Path, help="release fn64 binary for live execution")
    p.add_argument("--summary", type=Path, help="evaluate an existing check-app-play summary JSON")
    p.add_argument("--reports-dir", type=Path, help="evaluate a directory of <scene_id>.report.json files")
    p.add_argument("--rom-dir", type=Path, help="optional fallback directory for relative ROM paths")
    p.add_argument("--script-dir", type=Path, help="optional fallback directory for relative play-script paths")
    p.add_argument("--profile-dir", type=Path, help="optional fn64 --profile-dir for live execution")
    p.add_argument("--state-dir", type=Path, default=DEFAULT_STATE_DIR, help="private state directory for history, baseline, and alerts")
    p.add_argument("--baseline", type=Path, help="path to baseline JSON (default: <state-dir>/baseline.json)")
    p.add_argument("--write-baseline", action="store_true", help="pin or update known-good baseline when all scenes pass")
    p.add_argument("--alert-out", type=Path, help="optional path to write structured alert JSON")
    p.add_argument("--format", choices=["markdown", "json"], default="markdown")
    p.add_argument("--expected-count", type=int, help="minimum expected scene count in the panel (e.g. 20)")
    p.add_argument(
        "--expected-engine-mode",
        choices=CAP.VALID_ENGINE_MODES,
        default=None,
        help="override expected engine_mode for all scenes ('dynamic' or 'native'); omitted scenes default to 'dynamic' (Decision #30)",
    )
    p.add_argument("--expected-engine-sha", type=str, help="exact 40-hex engine commit SHA required on reports")
    p.add_argument("--run-id", type=str, help="explicit run identifier (useful for idempotent replay)")
    p.add_argument("--now-utc", type=str, help="explicit UTC ISO-8601 timestamp for deterministic freshness checks")
    p.add_argument("--max-age-hours", type=float, default=AlertThresholds.max_age_hours)
    p.add_argument("--max-native-drop", type=float, default=AlertThresholds.max_native_share_drop)
    p.add_argument("--max-hd-drop-pct", type=float, default=AlertThresholds.max_hd_pct_drop)
    p.add_argument("--max-ws-drop-pct", type=float, default=AlertThresholds.max_ws_pct_drop)
    p.add_argument("--max-emulation-regression-pct", type=float, default=AlertThresholds.max_emulation_regression_pct)
    p.add_argument("--emulation-abs-floor-ms", type=float, default=AlertThresholds.emulation_abs_floor_ms)
    p.add_argument("--max-active-audio-underruns", type=int, default=AlertThresholds.max_active_audio_underruns)
    p.add_argument("--allow-dirty", action="store_true", help="diagnostic only: allow dirty/unstamped builds")
    p.add_argument("--allow-no-audio", action="store_true", help="diagnostic only: allow audio_enabled=false")
    p.add_argument("--allow-busy-host", action="store_true", help="diagnostic only: bypass quiet-host load check")
    p.add_argument("--timeout-secs", type=float, default=300.0)
    return p.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()

    now_dt = utc_now(args.now_utc)
    state_dir = args.state_dir.expanduser()
    baseline_path = args.baseline.expanduser() if args.baseline else (state_dir / "baseline.json")

    if args.check_freshness:
        rc, result = check_freshness(
            state_dir=state_dir,
            baseline_path=baseline_path,
            max_age_hours=args.max_age_hours,
            expected_count=args.expected_count,
            expected_engine_mode=args.expected_engine_mode,
            now_dt=now_dt,
        )
    else:
        if args.scenes is None:
            print("nightly-20: --scenes PATH is required (or pass --check-freshness / --self-test)", file=sys.stderr)
            return 2
        sources = sum(x is not None for x in (args.bin, args.summary, args.reports_dir))
        if sources != 1:
            print("nightly-20: specify exactly one of --bin, --summary, or --reports-dir", file=sys.stderr)
            return 2
        _validate_positive_finite("timeout_secs", args.timeout_secs)
        scenes = CAP.load_scenes(
            args.scenes,
            rom_dir=args.rom_dir,
            script_dir=args.script_dir,
            expected_engine_mode=args.expected_engine_mode,
        )
        thresholds = AlertThresholds(
            max_native_share_drop=args.max_native_drop,
            max_hd_pct_drop=args.max_hd_drop_pct,
            max_ws_pct_drop=args.max_ws_drop_pct,
            max_active_audio_underruns=args.max_active_audio_underruns,
            max_emulation_regression_pct=args.max_emulation_regression_pct,
            emulation_abs_floor_ms=args.emulation_abs_floor_ms,
            max_age_hours=args.max_age_hours,
        )
        if args.bin is not None:
            app_bin = args.bin.resolve()
            if not app_bin.is_file():
                print(f"nightly-20: app binary not found at {app_bin}", file=sys.stderr)
                return 2
            run_id = args.run_id or now_dt.strftime("%Y%m%dT%H%M%SZ")
            reports_out = _private_dir(state_dir / "runs" / run_id / "reports")
            suite_ok, summary = CAP.run_suite(
                [str(app_bin)],
                scenes,
                CAP.Thresholds(),
                baseline_data=None,
                reports_dir=reports_out,
                profile_dir=args.profile_dir,
                require_clean=not args.allow_dirty,
                expected_engine_sha=args.expected_engine_sha,
                allow_busy_host=args.allow_busy_host,
                allow_no_audio=args.allow_no_audio,
                timeout_secs=args.timeout_secs,
            )
            raw_reports = dict(summary.pop("_raw_reports", {}) or {})
            panel_ids = {s.scene_id for s in scenes}
            summary_reports, _status, live_errors = _extract_summary_reports_and_errors(summary, panel_ids)
            for sid, rep in summary_reports.items():
                raw_reports.setdefault(sid, rep)
            if not suite_ok and not live_errors:
                live_errors.append(
                    ("__panel__", "play_failure", f"live check-app-play suite returned failure (status={summary.get('status')!r})")
                )
            rc, result = evaluate_panel(
                scenes=scenes,
                state_dir=state_dir,
                baseline_path=baseline_path,
                thresholds=thresholds,
                raw_reports=raw_reports,
                generated_at=now_dt,
                load_errors=live_errors,
                expected_count=args.expected_count,
                expected_engine_sha=args.expected_engine_sha,
                require_clean=not args.allow_dirty,
                allow_no_audio=args.allow_no_audio,
                write_baseline_mode=args.write_baseline,
                run_id=run_id,
                now_dt=now_dt,
            )
        else:
            rc, result = evaluate_panel(
                scenes=scenes,
                state_dir=state_dir,
                baseline_path=baseline_path,
                thresholds=thresholds,
                summary_path=args.summary,
                reports_dir=args.reports_dir,
                expected_count=args.expected_count,
                expected_engine_sha=args.expected_engine_sha,
                require_clean=not args.allow_dirty,
                allow_no_audio=args.allow_no_audio,
                write_baseline_mode=args.write_baseline,
                run_id=args.run_id,
                now_dt=now_dt,
            )

    if args.alert_out is not None:
        _atomic_write_json(args.alert_out, result)
    if args.format == "json":
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        print(format_summary_markdown(result))
    if rc != 0:
        for alert in result["alerts"]:
            print(f"NIGHTLY-20 ALERT [{alert['kind']}] {alert['scene_id']}: {alert['summary']}", file=sys.stderr)
    return rc


if __name__ == "__main__":
    os.umask(0o077)
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, TypeError) as err:
        print(f"nightly-20: setup failed ({type(err).__name__}: {err})", file=sys.stderr)
        sys.exit(2)
